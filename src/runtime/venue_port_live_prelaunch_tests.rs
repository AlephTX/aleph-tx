//! Pre-launch red-team regression suite for live venue ports, SHM freshness, HL private-WS
//! monotonicity, TTL cache generation fencing, and BULK pre-send & duplicate-position guards.

use super::arcus::ArcusLivePort;
#[cfg(feature = "venue-bulk")]
use super::bulk::BulkLivePort;
use super::hl::HyperliquidLivePort;
use super::*;
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Network as ArcusNetwork,
    Order as ArcusOrder, Side as ArcusSide,
};
#[cfg(feature = "venue-bulk")]
use crate::exchanges::bulk::{BulkInfo, BulkNetwork, BulkSigner, BulkTrading, parse_full_account};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, LocatedOrder, Network as HlNetwork, OpenOrder, OrderLookup as HlOrderLookup,
    private_ws::HyperliquidPrivateWsEvent,
};
use crate::runtime::hl_private_ws::SharedHlPrivateWs;
use crate::runtime::venue_port::adapters::shm_book_is_fresh;
use crate::runtime::venue_port::{OrderTimeInForce, VenueOrderStatus};
use crate::strategy::basis_core::NormalizedLegBook;
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const T0: u64 = 1_797_300_000_000;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_spec(venue: VenueKind, market: &str, min_ntl: f64) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some("USDC".to_owned()),
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: d("0.01"),
        min_order_size: d("0.01"),
        min_order_notional_usd: min_ntl,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

async fn mock_http_exchange(
    handler: impl Fn(&str, Value) -> (&'static str, Value, u64) + Send + Sync + 'static,
) -> String {
    mock_exchange_with_account_rounds(0, handler).await
}

async fn mock_exchange_with_account_rounds(
    rounds: usize,
    handler: impl Fn(&str, Value) -> (&'static str, Value, u64) + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    let batch = Arc::new((AtomicUsize::new(0), tokio::sync::Barrier::new(3)));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let batch = Arc::clone(&batch);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_owned();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                if len > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                let data = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, payload, delay_ms) = handler(&path, data);
                // watch_quota cancels sibling reads on the first 429. Force
                // all three requests onto the wire before releasing replies
                // when asserting exact coalesced counts under mixed failures.
                if rounds > 0 && batch.0.fetch_add(1, Ordering::SeqCst) < 3 * rounds {
                    batch.1.wait().await;
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let reply = payload.to_string();
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = reader.get_mut().write_all(resp.as_bytes()).await;
            });
        }
    });
    url
}

fn loopback_arcus_port(addr: String, url: String) -> LiveVenuePort {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), &addr, 1).unwrap();
    LiveVenuePort::Arcus(ArcusLivePort::for_test(
        mk_spec(VenueKind::Arcus, "TEST-USD", 5.0),
        ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(url.clone()),
        Some(Arc::new(
            ArcusTrading::new(ArcusNetwork::Testnet, signer)
                .unwrap()
                .with_test_url(url),
        )),
        ArcusAccount::new(&addr, 1).unwrap(),
    ))
}

#[tokio::test]
async fn s1_p0_1_and_p0_2_arcus_receipt_429_budget_urgent_vwap_and_cancel_401() {
    let addr = format!("0x{}", "d4".repeat(20));
    let order_calls = Arc::new(AtomicUsize::new(0));
    let fills_calls = Arc::new(AtomicUsize::new(0));
    let url = mock_http_exchange({
        let order_calls = Arc::clone(&order_calls);
        let fills_calls = Arc::clone(&fills_calls);
        move |path, body| match path {
            "/v1/placeOrder" => {
                let cid = body["clientId"].as_str().unwrap_or("");
                let oid = match cid {
                    "cid-429" => "oid-429",
                    "cid-urgent" => "oid-urgent",
                    "cid-partial" => "oid-partial",
                    _ => "oid-other",
                };
                (
                    "200 OK",
                    json!({"status": "accepted", "orderId": oid, "clientId": cid}),
                    0,
                )
            }
            "/v1/order/oid-429" => {
                order_calls.fetch_add(1, Ordering::SeqCst);
                ("429 Too Many Requests", json!({"error": "rate_limited"}), 0)
            }
            "/v1/order/oid-urgent" => (
                "200 OK",
                json!({
                    "orderId": "oid-urgent", "clientId": "cid-urgent", "marketId": 53,
                    "side": "BUY", "status": "FILLED", "price": "100.00",
                    "originalSize": "0.10", "remainingSize": "0.00",
                    "updatedAt": 1_800_000_000_000_000_u64
                }),
                0,
            ),
            "/v1/order/oid-partial" => (
                "200 OK",
                json!({
                    "orderId": "oid-partial", "clientId": "cid-partial", "marketId": 53,
                    "side": "BUY", "status": "CANCELED", "price": "100.00",
                    "originalSize": "0.10", "remainingSize": "0.04",
                    "updatedAt": 1_800_000_000_000_000_u64
                }),
                0,
            ),
            "/v1/fills" => {
                fills_calls.fetch_add(1, Ordering::SeqCst);
                ("200 OK", json!({"fills": []}), 0)
            }
            "/v1/cancelOrder" => ("401 Unauthorized", json!({"error": "bad_key"}), 0),
            _ => ("404 Not Found", Value::Null, 0),
        }
    })
    .await;

    let port = loopback_arcus_port(addr, url);
    let mk_req = |cid: &str| VenueOrderReq {
        client_order_id: cid.to_owned(),
        is_buy: true,
        qty: d("0.10"),
        limit_price: d("100.00"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };

    // 1. Receipt 429 must bail on attempt #1 (never 6 rapid retries).
    let rl = port
        .submit_with_journal(&mk_req("cid-429"), &mut |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(rl.status, VenueOrderStatus::UncertainTimeout);
    assert_eq!(rl.reason.as_deref(), Some("arcus_receipt_rate_limited"));
    assert_eq!(order_calls.load(Ordering::SeqCst), 1);

    // 2. Urgent full fill & non-urgent partial fill & urgent terminal lookup MUST make 0 /v1/fills calls.
    let urg = port
        .submit_with_journal_urgent(&mk_req("cid-urgent"), &mut |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(urg.status, VenueOrderStatus::Filled);
    assert_eq!(urg.avg_fill_price, None);
    let part = port
        .submit_with_journal(&mk_req("cid-partial"), &mut |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(part.status, VenueOrderStatus::PartialFill);
    assert_eq!(part.filled_qty, d("0.06"));
    assert_eq!(part.avg_fill_price, None);
    let term_urg = port
        .query_order_terminal_urgent("cid-urgent", Some("oid-urgent"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(term_urg.status, VenueOrderStatus::Filled);
    assert_eq!(term_urg.avg_fill_price, None);
    assert_eq!(fills_calls.load(Ordering::SeqCst), 0);

    // 3. HTTP 401 on cancel_order must return Err (never Ok(())).
    assert!(
        port.cancel_order("cid-urgent", Some("oid-urgent"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn s1_p1_3_hl_unified_account_caches_spot_state_and_generation_blocks_stale_writeback() {
    let user = format!("0x{}", "e5".repeat(20));
    let spot_calls = Arc::new(AtomicUsize::new(0));
    let url = mock_http_exchange({
        let spot_calls = Arc::clone(&spot_calls);
        move |_path, body| {
            let kind = body["type"].as_str().unwrap_or("");
            match kind {
                "clearinghouseState" => (
                    "200 OK",
                    json!({
                        "marginSummary": {"accountValue": "100.0", "totalNtlPos": "0.0", "totalMarginUsed": "10.0"},
                        "withdrawable": "90.0",
                        "assetPositions": [],
                        "time": 1_800_000_000_000_u64
                    }),
                    0,
                ),
                "openOrders" => ("200 OK", json!([]), 0),
                "spotClearinghouseState" => {
                    spot_calls.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        json!({"balances": [{"coin": "USDC", "token": 0, "total": "25.0", "hold": "0.0"}]}),
                        0,
                    )
                }
                _ => ("200 OK", json!({}), 0),
            }
        }
    })
    .await;
    let info = HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(url);
    let port = LiveVenuePort::Hyperliquid(HyperliquidLivePort::for_unified_test(
        info,
        &user,
        VenueKind::TradeXyz,
        "xyz",
        "unifiedAccount",
    ));
    for i in 1..=10 {
        let st = port.fetch_account(T0 + i).await.unwrap();
        assert!(st.is_authoritative);
    }
    assert_eq!(
        spot_calls.load(Ordering::SeqCst),
        1,
        "unifiedAccount fetch_account must TTL-cache spotClearinghouseState across slots"
    );

    // Generation fencing: invalidating while an HTTP fetch is in flight MUST prevent stale writeback.
    let cache = Arc::new(TtlAccountCache::<&'static str, u32>::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let c1 = Arc::clone(&cache);
    let s1 = Arc::clone(&started);
    let r1 = Arc::clone(&release);
    let inflight = tokio::spawn(async move {
        c1.get_or_fetch("k", Duration::from_secs(60), async move {
            s1.notify_one();
            r1.notified().await;
            Ok(1u32)
        })
        .await
    });
    started.notified().await;
    cache.invalidate(&"k");
    release.notify_one();
    assert_eq!(*inflight.await.unwrap().unwrap(), 1);
    assert!(
        cache.get_cached(&"k").is_none(),
        "in-flight fetch after invalidate must not repopulate cache"
    );
    let fresh = cache
        .get_or_fetch("k", Duration::from_secs(60), async { Ok(2u32) })
        .await
        .unwrap();
    assert_eq!(*fresh, 2);
}

#[tokio::test]
async fn s1_p1_4_p1_5_p1_6_p1_7_p2_9_classifiers_shm_freshness_ws_and_bulk_guards() {
    // S1-P1-4: Arcus CANCELED with remaining=0 -> Filled.
    let req = VenueOrderReq {
        client_order_id: "arc-c-1".to_owned(),
        is_buy: true,
        qty: d("0.10"),
        limit_price: d("100.00"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let arc_ord = ArcusOrder {
        order_id: "oid-c1".to_owned(),
        client_id: Some("arc-c-1".to_owned()),
        market_id: 7,
        side: ArcusSide::Buy,
        status: "CANCELED".to_owned(),
        price: d("100.00"),
        cancel_reason: None,
        original_size: d("0.10"),
        remaining_size: Decimal::ZERO,
        created_at: None,
        updated_at: 1,
    };
    assert_eq!(
        terminal_arcus_order_fill(&arc_ord, &req, "oid-c1", 7, d("0.10"), d("100.00")),
        Some((VenueOrderStatus::Filled, d("0.10")))
    );

    // S1-P1-5: HL cancel-class status with sz=0 -> Filled, and IOC recovery omits limit_px.
    let hl_loc = LocatedOrder {
        order: OpenOrder {
            coin: "xyz:NVDA".to_owned(),
            side: "B".to_owned(),
            limit_px: "105.00".to_owned(),
            sz: "0".to_owned(),
            oid: 42,
            timestamp: 100,
            original_size: Some("0.10".to_owned()),
            cloid: Some(derive_hl_cloid("hl-c-1")),
        },
        status: "reduceOnlyCanceled".to_owned(),
        status_timestamp: 101,
    };
    let ioc_term = classify_hl_order_lookup_with_fill_px_policy(
        "hl-c-1",
        "xyz:NVDA",
        Some(42),
        HlOrderLookup::Found(hl_loc.clone()),
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(ioc_term.status, VenueOrderStatus::Filled);
    assert_eq!(ioc_term.filled_qty, d("0.10"));
    assert_eq!(ioc_term.avg_fill_price, None);
    let maker_term =
        classify_hl_order_lookup("hl-c-1", "xyz:NVDA", Some(42), HlOrderLookup::Found(hl_loc))
            .unwrap()
            .unwrap();
    assert_eq!(maker_term.avg_fill_price, Some(d("105.00")));

    // S1-P1-6: SHM freshness rejects future receipt_ms, frozen stale source_ms, and future source skew.
    let fresh =
        NormalizedLegBook::from_l1(T0 - 100, T0 - 50, d("100"), d("1"), d("101"), d("1")).unwrap();
    assert!(shm_book_is_fresh(&fresh, T0, 5_000, 5_000));
    let future_rx =
        NormalizedLegBook::from_l1(T0, T0 + 1, d("100"), d("1"), d("101"), d("1")).unwrap();
    assert!(!shm_book_is_fresh(&future_rx, T0, 5_000, 5_000));
    let frozen_src =
        NormalizedLegBook::from_l1(T0 - 10_001, T0 - 10, d("100"), d("1"), d("101"), d("1"))
            .unwrap();
    assert!(!shm_book_is_fresh(&frozen_src, T0, 5_000, 5_000));
    let future_src =
        NormalizedLegBook::from_l1(T0 + 5_001, T0, d("100"), d("1"), d("101"), d("1")).unwrap();
    assert!(!shm_book_is_fresh(&future_src, T0, 5_000, 5_000));

    // S1-P1-7: HL WS lookup merges cloid/oid records, normalizes hex case, and never regresses terminal->open.
    let (tx, rx) = mpsc::channel(8);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "xyz:NVDA");
    let open = LocatedOrder {
        order: OpenOrder {
            coin: "xyz:NVDA".to_owned(),
            side: "B".to_owned(),
            limit_px: "100".to_owned(),
            sz: "0.10".to_owned(),
            oid: 999,
            timestamp: 100,
            original_size: Some("0.10".to_owned()),
            cloid: Some("0xABCDEF".to_owned()),
        },
        status: "open".to_owned(),
        status_timestamp: 200,
    };
    let filled = LocatedOrder {
        order: OpenOrder {
            sz: "0".to_owned(),
            cloid: None,
            ..open.order.clone()
        },
        status: "filled".to_owned(),
        status_timestamp: 150,
    };
    let n1 = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::OrderUpdate {
        connection_epoch: 1,
        is_snapshot: false,
        orders: vec![open.clone(), filled, open],
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), n1)
        .await
        .unwrap();
    let seen = hl_ws.lookup_order("0xabcdef", 999).unwrap();
    assert_eq!(seen.status, "filled");

    // S1-P2-9: BULK duplicate position symbols fail closed (case-insensitive).
    #[cfg(feature = "venue-bulk")]
    {
        let dup = json!({
            "margin": {"totalMargin": 100.0, "availableMargin": 80.0},
            "positions": [
                {"symbol": "BTC-USD", "size": "0.1"},
                {"symbol": "btc-usd", "size": "0.2"}
            ],
            "openOrders": []
        });
        assert!(parse_full_account(&dup).is_err());
    }
}

#[cfg(feature = "venue-bulk")]
#[tokio::test]
async fn s1_p2_9_bulk_local_prepare_failure_rejects_before_journaling_and_caches_account() {
    let signer = BulkSigner::from_seed_bytes([17; 32], BulkNetwork::Testnet);
    let account = signer.pubkey_base58().to_owned();
    let acct_calls = Arc::new(AtomicUsize::new(0));
    let url = mock_http_exchange({
        let acct_calls = Arc::clone(&acct_calls);
        move |path, _| match path {
            "/account" => {
                acct_calls.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    json!({
                        "margin": {"totalMargin": 100.0, "availableMargin": 90.0},
                        "positions": [],
                        "openOrders": []
                    }),
                    0,
                )
            }
            _ => ("404 Not Found", Value::Null, 0),
        }
    })
    .await;
    let port = LiveVenuePort::Bulk(BulkLivePort::for_test(
        mk_spec(VenueKind::Bulk, "BTC-USD", 5.0),
        BulkInfo::with_base(Some(url.clone())).unwrap(),
        account.clone(),
        Some(Arc::new(
            BulkTrading::new(account, signer, Some(url)).unwrap(),
        )),
    ));
    // Trigger local 1e8 overflow in prepare_limit_order -> Rejected with before_send NOT called!
    let mut journaled = false;
    let huge = VenueOrderReq {
        client_order_id: "bulk-huge-1".to_owned(),
        is_buy: true,
        qty: Decimal::from(100_000_000_000_000_u64),
        limit_price: d("100.00"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let res = port
        .submit_with_journal(&huge, &mut |_, _| {
            journaled = true;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        !journaled,
        "local BULK signing/scaling failure must never journal"
    );
    assert_eq!(res.status, VenueOrderStatus::Rejected);
    assert_eq!(res.reason.as_deref(), Some("bulk_local_prepare_failed"));

    for i in 1..=5 {
        let _ = port.fetch_account(T0 + i).await.unwrap();
    }
    assert_eq!(acct_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn arcus_private_failures_never_forward_query_body_or_order_identifier() {
    let addr = format!("0x{}", "8f".repeat(20));
    let hits = Arc::new(AtomicUsize::new(0));
    let url = mock_exchange_with_account_rounds(2, {
        let hits = hits.clone();
        move |path, _| {
            hits.fetch_add(1, Ordering::SeqCst);
            let code = match path {
                "/v1/account" | "/v1/positions" => "500 Internal Server Error",
                "/v1/order/lookup-marker" | "/v1/orders" => "502 Bad Gateway",
                "/v1/cancelOrder" | "/v1/placeOrder" => "401 Unauthorized",
                _ => "429 Too Many Requests",
            };
            (code, json!({"error":"internal-body-marker"}), 0)
        }
    })
    .await;
    let port = loopback_arcus_port(addr.clone(), url);
    let request = VenueOrderReq {
        client_order_id: "client-marker".into(),
        is_buy: true,
        qty: d("0.1"),
        limit_price: d("100"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let check = |err: anyhow::Error, category: &str| {
        let rendered = format!("{err} {err:#} {err:?}");
        for private in [
            &addr[..],
            "address=",
            "accountIndex",
            "lookup-marker",
            "client-marker",
            "internal-body-marker",
            "http://",
        ] {
            assert!(
                !rendered.contains(private),
                "private value reached error chain"
            );
        }
        assert!(rendered.contains(category), "missing {category}");
        assert_eq!(
            super::super::looks_like_transient_outage(&rendered),
            category != "401"
        );
    };
    let oid = Some("lookup-marker");
    check(port.fetch_account(T0).await.unwrap_err(), "429");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    let fence = std::time::Instant::now();
    for _ in 0..38 {
        check(
            port.fetch_account_since(T0, fence).await.unwrap_err(),
            "429",
        );
        check(port.cancel_all_since(T0, fence).await.unwrap_err(), "429");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 7);
    check(port.cancel_all().await.unwrap_err(), "429");
    check(
        port.query_order_terminal("client-marker", oid)
            .await
            .unwrap_err(),
        "502",
    );
    check(
        port.query_order_terminal_urgent("client-marker", oid)
            .await
            .unwrap_err(),
        "502",
    );
    for id in [oid, None] {
        let intent = aleph_domain::JournalNs(1_700_000_000_000_000_000);
        check(
            port.recovery_lookup(&request, id, 53, intent)
                .await
                .unwrap_err(),
            "502",
        );
    }
    check(
        port.cancel_order("client-marker", oid).await.unwrap_err(),
        "401",
    );
    let result = port
        .submit_with_journal(&request, &mut |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(result.status, VenueOrderStatus::Rejected);
    assert_eq!(result.reason.as_deref(), Some("Arcus rejected HTTP 401"));
    assert_eq!(hits.load(Ordering::SeqCst), 14);
}

#[tokio::test]
async fn shutdown_hl_position_reads_own_dex_only_and_never_skips_orders() {
    let calls = Arc::new(AtomicUsize::new(0));
    let resting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let url = mock_http_exchange({
        let calls = calls.clone();
        let resting = resting.clone();
        move |path, body| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(path, "/info");
            if body["type"] == "orderStatus" {
                return ("200 OK", json!({"status":"unknownOid"}), 0);
            }
            assert_eq!(body["dex"], "xyz");
            let value = match body["type"].as_str().unwrap() {
                "clearinghouseState" => json!({
                    "marginSummary":{"accountValue":"100","totalNtlPos":"0","totalMarginUsed":"0"},
                    "withdrawable":"100","assetPositions":[],"time":T0
                }),
                "openOrders" if resting.load(Ordering::SeqCst) => json!([{
                    "coin":"xyz:TEST","side":"B","limitPx":"100","sz":"0.1","oid":42,"timestamp":T0
                }]),
                "openOrders" => json!([]),
                _ => panic!("unexpected extra proof endpoint"),
            };
            ("200 OK", value, 0)
        }
    })
    .await;
    let port = LiveVenuePort::Hyperliquid(HyperliquidLivePort::for_unified_test(
        HyperliquidInfo::new(HlNetwork::Testnet)
            .unwrap()
            .with_test_url(url),
        &format!("0x{}", "f1".repeat(20)),
        VenueKind::TradeXyz,
        "xyz",
        "unifiedAccount",
    ));
    let req = VenueOrderReq {
        client_order_id: "proof".into(),
        is_buy: true,
        qty: d("0.10"),
        limit_price: d("100"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    let lookup = port
        .recovery_lookup(&req, None, 1, aleph_domain::JournalNs(T0 * 1_000_000))
        .await
        .unwrap();
    assert_eq!(lookup, super::super::RecoveryLookup::NotFound);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for round in 1..=2 {
        let fence = Instant::now();
        resting.store(round == 2, Ordering::SeqCst);
        for pos in
            futures::future::join_all((0..38).map(|_| port.shutdown_position(T0, fence))).await
        {
            if round == 1 {
                assert_eq!(pos.unwrap(), (T0, Decimal::ZERO));
            } else {
                assert!(pos.is_err());
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1 + 2 * round);
    }
}

#[tokio::test]
async fn shutdown_arcus_proof_bounds_history_and_deduplicates_account_reads() {
    let addr = format!("0x{}", "df".repeat(20));
    let calls = Arc::new(AtomicUsize::new(0));
    let pages = Arc::new(AtomicUsize::new(0));
    let url = mock_http_exchange({
        let addr = addr.clone();
        let calls = calls.clone();
        let pages = pages.clone();
        move |path, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            let response = match path {
                "/v1/orders" => {
                    let page = pages.fetch_add(1, Ordering::SeqCst);
                    let end = 5_000 - page.saturating_sub(3) * 999;
                    let mut rows=(end-999..=end).rev().map(|id| json!({
                        "orderId":id.to_string(),"marketId":53,"marketDisplayName":"TEST-USD",
                        "address":addr,"accountIndex":1,"clientId":format!("other-{id}"),
                        "side":"BUY","status":"CANCELED","price":"10","originalSize":"1",
                        "remainingSize":"1","updatedAt":1_700_000_000_000_000u64+id as u64
                    })).collect::<Vec<_>>();
                    // Even a matching terminal cannot rescue a truncated window.
                    rows[0]["clientId"] = json!("proof");
                    if page == 1 || page == 2 {
                        rows.truncate(1);
                    }
                    let total = if page == 1 { 2 } else { rows.len() };
                    json!({"orders":rows,"total":total})
                }
                "/v1/account" => json!({"address":addr,"accountIndex":1,"netQuoteBalance":"5",
                    "equity":"15","freeCollateral":"8","sequenceNumber":1}),
                "/v1/positions" => json!({"positions":{"53":{"marketId":53,
                    "marketDisplayName":"TEST-USD","side":"buy","size":"1"}}}),
                "/v1/openOrders" => json!({"orders":[]}),
                _ => panic!("unexpected extra proof endpoint"),
            };
            ("200 OK", response, 0)
        }
    })
    .await;
    let port = loopback_arcus_port(addr, url);
    let req = VenueOrderReq {
        client_order_id: "proof".into(),
        is_buy: true,
        qty: Decimal::ONE,
        limit_price: d("10"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    use super::super::RecoveryLookup;
    let intent = aleph_domain::JournalNs(1_700_000_000_000_000_000);
    // Full, short-but-truncated and complete short pages each cost one attempt.
    for n in 1..=3 {
        let lookup = port.shutdown_lookup(&req, None, 53, intent).await.unwrap();
        if n < 3 {
            assert_eq!(lookup, RecoveryLookup::Inconclusive);
        } else {
            assert!(matches!(lookup, RecoveryLookup::Terminal(_)));
        }
        assert_eq!(pages.load(Ordering::SeqCst), n);
    }
    let lookup = port.recovery_lookup(&req, None, 53, intent).await.unwrap();
    assert_eq!(lookup, RecoveryLookup::Inconclusive);
    assert_eq!(pages.load(Ordering::SeqCst), 3 + 4);
    for round in 1..=2 {
        let fence = Instant::now();
        for pos in
            futures::future::join_all((0..38).map(|_| port.shutdown_position(T0, fence))).await
        {
            assert_eq!(pos.unwrap(), (T0, Decimal::ONE));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3 + 4 + 3 * round);
    }
}

#[tokio::test]
async fn shutdown_order_pool_is_fresh_scoped_and_redacted() {
    let address = format!("0x{}", "a7".repeat(20));
    let calls = Arc::new(std::sync::Mutex::new(0));
    let url = super::verification::tests::mock_exchange({
        let address = address.clone();
        let calls = calls.clone();
        move |path, _| {
            assert_eq!(path, "/v1/rateLimit");
            let mut n = calls.lock().unwrap();
            *n += 1;
            json!({"address":if *n==3 {"omit-private-details"} else {&address},
                "accountIndex": if *n==4 {0} else {1},
                "order":{"used":*n, "cap":if *n==2 {2} else {10}, "nextAvailableMs": if *n==2 || *n==5 {5000} else {0}},
                "cancel":{"used":0, "cap":20}})
        }
    })
    .await;
    let port = loopback_arcus_port(address.clone(), url);
    for expected in [(1, 10, Some(0)), (2, 2, Some(5000))] {
        let snap = port.shutdown_order_pool().await.unwrap().unwrap();
        assert_eq!((snap.used, snap.cap, snap.next_available_ms), expected);
    }
    // Wrong address, wrong account, then a positive timer despite available capacity.
    for _ in 0..3 {
        let err = port.shutdown_order_pool().await.unwrap_err();
        let detail = format!("{err:#}");
        assert!(!detail.contains("omit-private-details") && !detail.contains(&address));
    }
    assert_eq!(*calls.lock().unwrap(), 5);
}
