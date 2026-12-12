use super::tests::{d, lt_active, mk_disp, mk_meta};
use super::*;
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::ExecutionJournal;
use crate::execution::types::JournalNs;
use crate::runtime::live_dispatch::RelativeMonotonicClock;
use aleph_domain::{Clock, SizeLots, SystemClock};
use aleph_exec::ExposureReservationLedger;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct LighterMockHits {
    active: AtomicUsize,
    history: AtomicUsize,
    account: AtomicUsize,
}

async fn spawn_mock_lighter_server(
    handler: impl Fn(&str, &LighterMockHits) -> serde_json::Value + Send + Sync + 'static,
) -> (String, Arc<LighterMockHits>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(LighterMockHits::default());
    let hits_srv = Arc::clone(&hits);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut auth_ok = false;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).await.unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
                auth_ok |= hdr.eq_ignore_ascii_case("authorization: fixture-read-auth\r\n");
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let endpoint = path.split('?').next().unwrap_or("/");
            match endpoint {
                "/api/v1/accountActiveOrders" => {
                    assert!(auth_ok, "Lighter accountActiveOrders missing auth header");
                    hits_srv.active.fetch_add(1, Ordering::AcqRel);
                }
                "/api/v1/accountOrders" => {
                    assert!(auth_ok, "Lighter accountOrders missing auth header");
                    hits_srv.history.fetch_add(1, Ordering::AcqRel);
                }
                "/api/v1/account" => {
                    hits_srv.account.fetch_add(1, Ordering::AcqRel);
                }
                other => panic!("unexpected endpoint queried: {other}"),
            }
            let body = handler(endpoint, &hits_srv).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
        }
    });
    (url, hits, task)
}

fn mock_acct_json(tx_time: u64, pos: &str) -> serde_json::Value {
    serde_json::json!({
        "code": 200,
        "accounts": [{
            "index": 0,
            "transaction_time": tx_time,
            "positions": [{
                "market_id": 0,
                "symbol": "ETH",
                "sign": 1,
                "position": pos,
                "avg_entry_price": "100",
                "unrealized_pnl": "0",
                "liquidation_price": "0"
            }]
        }]
    })
}

fn mock_hist_json(
    coi: i64,
    acct: i64,
    status: &str,
    filled: &str,
    tx_time: u64,
) -> serde_json::Value {
    serde_json::json!({
        "code": 200,
        "orders": [{
            "client_order_index": coi,
            "market_index": 0,
            "owner_account_index": acct,
            "status": status,
            "filled_base_amount": filled,
            "transaction_time": tx_time
        }]
    })
}

#[tokio::test]
async fn lighter_reconcile_temporal_sequence_waits_through_live_open_and_stale_watermark() {
    let (url, hits, srv) = spawn_mock_lighter_server(|endpoint, h| match endpoint {
        "/api/v1/accountActiveOrders" => {
            if h.active.load(Ordering::Acquire) == 1 {
                let mut ord = lt_active(123);
                ord.owner_account_index = 0;
                ord.market_index = 0;
                serde_json::json!({"code": 200, "orders": [ord]})
            } else {
                serde_json::json!({"code": 200, "orders": []})
            }
        }
        "/api/v1/accountOrders" => {
            if h.history.load(Ordering::Acquire) == 1 {
                mock_hist_json(123, 0, "open", "0.2", 19_500)
            } else {
                mock_hist_json(123, 0, "filled", "0.5", 20_000)
            }
        }
        "/api/v1/account" => {
            if h.account.load(Ordering::Acquire) <= 2 {
                mock_acct_json(19_000, "0.0")
            } else {
                mock_acct_json(20_000, "0.5")
            }
        }
        _ => unreachable!(),
    })
    .await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let res =
        reconcile_lighter_order_with_watermark(&trading, "el-lt-seq", 123, true, d("0"), d("1.0"))
            .await
            .unwrap();
    srv.abort();
    assert_eq!(res, (d("0.5"), "filled".to_owned()));
    assert_eq!(hits.active.load(Ordering::Acquire), 4);
    assert_eq!(hits.history.load(Ordering::Acquire), 3);
    assert_eq!(hits.account.load(Ordering::Acquire), 3);
}

#[tokio::test]
async fn lighter_reconcile_short_circuits_on_order_contradiction_without_retrying() {
    let (url, hits, srv) = spawn_mock_lighter_server(|endpoint, _| match endpoint {
        "/api/v1/accountActiveOrders" => serde_json::json!({"code": 200, "orders": []}),
        "/api/v1/accountOrders" => mock_hist_json(123, 99, "filled", "0.5", 20_000),
        "/api/v1/account" => mock_acct_json(20_000, "0.5"),
        _ => unreachable!(),
    })
    .await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let err =
        reconcile_lighter_order_with_watermark(&trading, "el-lt-bad", 123, true, d("0"), d("1.0"))
            .await
            .unwrap_err();
    srv.abort();
    assert!(err.to_string().contains("another account"));
    assert_eq!(hits.active.load(Ordering::Acquire), 1);
    assert_eq!(hits.history.load(Ordering::Acquire), 1);
    assert_eq!(hits.account.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn lighter_reconcile_fails_closed_when_account_watermark_never_catches_up() {
    let (url, hits, srv) = spawn_mock_lighter_server(|endpoint, _| match endpoint {
        "/api/v1/accountActiveOrders" => serde_json::json!({"code": 200, "orders": []}),
        "/api/v1/accountOrders" => mock_hist_json(123, 0, "filled", "0.5", 20_000),
        "/api/v1/account" => mock_acct_json(19_000, "0.0"),
        _ => unreachable!(),
    })
    .await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let err =
        reconcile_lighter_order_with_watermark(&trading, "el-lt-lag", 123, true, d("0"), d("1.0"))
            .await
            .unwrap_err();
    srv.abort();
    assert!(err.to_string().contains("watermark confirmation"));
    assert_eq!(hits.active.load(Ordering::Acquire), 6);
    assert_eq!(hits.history.load(Ordering::Acquire), 6);
    assert_eq!(hits.account.load(Ordering::Acquire), 6);
}

#[tokio::test]
async fn lighter_shutdown_temporal_sequence_retains_on_lagging_watermark_and_journal_failure() {
    let (url, hits, srv) = spawn_mock_lighter_server(|endpoint, h| match endpoint {
        "/api/v1/accountActiveOrders" => serde_json::json!({"code": 200, "orders": []}),
        "/api/v1/accountOrders" => mock_hist_json(123, 0, "filled", "0.5", 20_000),
        "/api/v1/account" => {
            if h.account.load(Ordering::Acquire) == 1 {
                mock_acct_json(19_000, "0.0")
            } else {
                mock_acct_json(20_000, "0.5")
            }
        }
        _ => unreachable!(),
    })
    .await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let sys_clock = SystemClock;
    let clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-tsh-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut active: HashMap<String, TrackedReservation> = HashMap::new();
    let disp = mk_disp(
        "el-lt-sh",
        SequentialLeg::Lighter,
        10,
        &mut risk,
        &mut journal,
        &ledger,
        &clock,
    );
    let _ = settle_dispatched_leg_outcome::<()>(
        disp,
        Err(LegDispatchError::Uncertain {
            err: anyhow::anyhow!("submit timeout"),
            meta: Box::new(mk_meta(
                "el-lt-sh",
                SequentialLeg::Lighter,
                "1.0",
                "0.0",
                None,
                Some(123),
            )),
        }),
        &mut active,
    );

    let (lt_open, lt_hist, lt_ev) = tokio::join!(
        trading.get_active_orders(),
        trading.account_orders_by_client_ids(&[123]),
        trading.position_evidence(),
    );
    let s1 = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&lt_open.unwrap()),
        Some(&lt_ev.unwrap()),
        Some(&lt_hist.unwrap()),
        |_, _, _, _| Ok(()),
    );
    assert!(s1.is_empty());
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    let (lt_open, lt_hist, lt_ev) = tokio::join!(
        trading.get_active_orders(),
        trading.account_orders_by_client_ids(&[123]),
        trading.position_evidence(),
    );
    let (lt_open, lt_hist, lt_ev) = (lt_open.unwrap(), lt_hist.unwrap(), lt_ev.unwrap());
    let s2 = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&lt_open),
        Some(&lt_ev),
        Some(&lt_hist),
        |_, _, _, _| anyhow::bail!("disk full"),
    );
    assert!(s2.is_empty());
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    let s3 = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        None,
        &HashMap::new(),
        Some(&lt_open),
        Some(&lt_ev),
        Some(&lt_hist),
        |meta, filled, _avg_px, status| {
            journal.append(&ExecutionJournalRecord::IntentTerminal {
                client_id: meta.client_id.clone(),
                order_id: meta.lighter_coi.map(|id| id.to_string()),
                status: format!("shutdown_reconciled:{status}"),
                filled_qty: filled.to_string(),
                avg_price: Some(meta.limit_price.to_string()),
                journal_ns: JournalNs(sys_clock.now_unix_ns()),
                positions: None,
            })
        },
    );
    srv.abort();
    assert_eq!(
        s3,
        vec![("el-lt-sh".to_owned(), d("0.5"), "filled".to_owned())]
    );
    assert!(active.is_empty());
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
    assert!(
        std::fs::read_to_string(&jpath)
            .unwrap()
            .contains("shutdown_reconciled:filled")
    );
    assert_eq!(hits.account.load(Ordering::Acquire), 2);
    let _ = std::fs::remove_file(&jpath);
}

#[tokio::test]
async fn hl_cancel_lookup_falls_back_to_numeric_oid_and_private_ws_cache() {
    use super::super::ws_state::{SharedHlPrivateWs, resolve_hl_cancel_lookup};
    use super::tests::acct_state;
    use crate::exchanges::hyperliquid::{
        HyperliquidInfo, LocatedOrder, Network, OpenOrder, OrderLookup,
        private_ws::HyperliquidPrivateWsEvent,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let oid_found: u64 = 630_392_081_760;
    let oid_ws: u64 = 630_392_081_761;
    let acct = "0x1111111111111111111111111111111111111111";
    let cloid = "0x22222222222222222222222222222222";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let mut content_len = 0usize;
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                if let Some(rest) = line
                    .strip_prefix("Content-Length:")
                    .or_else(|| line.strip_prefix("content-length:"))
                {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                line.clear();
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body).await;
            let body_str = String::from_utf8_lossy(&body);
            let payload = if body_str.contains(&oid_found.to_string()) {
                serde_json::json!({
                    "status": "order",
                    "order": {
                        "order": {
                            "coin": "xyz:NVDA",
                            "side": "B",
                            "limitPx": "131.50",
                            "sz": "0.151",
                            "oid": oid_found,
                            "timestamp": 20_000,
                            "cloid": cloid,
                            "origSz": "0.151"
                        },
                        "status": "canceled",
                        "statusTimestamp": 20_005
                    }
                })
            } else {
                serde_json::json!({"status": "unknownOid"})
            };
            let json_bytes = serde_json::to_vec(&payload).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                json_bytes.len()
            );
            let mut sock = reader.into_inner();
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&json_bytes).await;
        }
    });

    let hl_info = HyperliquidInfo::new(Network::Testnet)
        .unwrap()
        .with_test_url(url);
    let ident = crate::live_hedge::IocIdentity {
        cloid,
        coin: "xyz:NVDA",
        is_buy: true,
        size: d("0.151"),
        limit_price: d("131.50"),
        sent_at_ms: 20_000,
    };

    // Case A: cloid Unknown -> numeric order_by_oid returns canceled @ 20_005.
    let resolved_a =
        resolve_hl_cancel_lookup(&hl_info, acct, None, cloid, oid_found, OrderLookup::Unknown)
            .await;
    assert!(matches!(resolved_a, OrderLookup::Found(_)));
    assert_eq!(
        verify_hl_resting_cancel_terminal_with_watermark(
            &ident,
            Some(oid_found),
            d("0"),
            &resolved_a,
            &[],
            &acct_state(20_004, "xyz:NVDA", "0"),
            "xyz:NVDA",
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_hl_resting_cancel_terminal_with_watermark(
            &ident,
            Some(oid_found),
            d("0"),
            &resolved_a,
            &[],
            &acct_state(20_005, "xyz:NVDA", "0"),
            "xyz:NVDA",
        )
        .unwrap(),
        Some(d("0"))
    );

    // Case B: both REST orderStatus unknownOid -> SharedHlPrivateWs cache supplies canceled status.
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "xyz:NVDA");
    tx.send(HyperliquidPrivateWsEvent::OrderUpdate {
        connection_epoch: 1,
        is_snapshot: false,
        orders: vec![LocatedOrder {
            order: OpenOrder {
                coin: "xyz:NVDA".into(),
                side: "B".into(),
                limit_px: "131.50".into(),
                sz: "0.151".into(),
                oid: oid_ws,
                timestamp: 20_000,
                cloid: Some(cloid.into()),
                original_size: Some("0.151".into()),
            },
            status: "canceled".into(),
            status_timestamp: 20_010,
        }],
    })
    .await
    .unwrap();
    tokio::task::yield_now().await;

    let resolved_b = resolve_hl_cancel_lookup(
        &hl_info,
        acct,
        Some(&hl_ws),
        cloid,
        oid_ws,
        OrderLookup::Unknown,
    )
    .await;
    srv.abort();
    assert!(matches!(resolved_b, OrderLookup::Found(_)));
    assert_eq!(
        verify_hl_resting_cancel_terminal_with_watermark(
            &ident,
            Some(oid_ws),
            d("0"),
            &resolved_b,
            &[],
            &acct_state(20_009, "xyz:NVDA", "0"),
            "xyz:NVDA",
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_hl_resting_cancel_terminal_with_watermark(
            &ident,
            Some(oid_ws),
            d("0"),
            &resolved_b,
            &[],
            &acct_state(20_010, "xyz:NVDA", "0"),
            "xyz:NVDA",
        )
        .unwrap(),
        Some(d("0"))
    );
}
