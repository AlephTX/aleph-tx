use super::super::LiveVenuePort;
use super::super::compute_arcus_order_vwap;
use super::super::verification::tests::mock_exchange;
use super::*;
use serde_json::{Value, json};

impl ArcusLivePort {
    pub(in super::super) fn for_test(
        spec: VenueMarketSpec,
        info: ArcusInfo,
        trading: Option<Arc<ArcusTrading>>,
        account: ArcusAccount,
    ) -> Self {
        let cache_key = (account.address().to_ascii_lowercase(), account.index());
        let market = serde_json::from_value(serde_json::json!({
            "marketId": 53, "marketDisplayName": spec.market, "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "TEST", "quoteAsset": "USD",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "10", "minOrderNotional": "1"
        }))
        .unwrap();
        Self {
            meta: super::super::meta::VenueMetaHandle::empty(&spec.market, "arcus"),
            spec,
            info,
            trading,
            account,
            cache_key,
            market,
            shm: None,
            max_shm_age_ms: 0,
            conflicts: Default::default(),
            passive_witness: None,
            last_submit_ack_rtt_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }
}

fn fixture_port(address: &str, url: String) -> ArcusLivePort {
    let mut port = ArcusLivePort::for_test(
        serde_json::from_value(
            json!({"venue":"arcus","market":"TEST-USD","maker_fee_bps":0,"taker_fee_bps":1}),
        )
        .unwrap(),
        ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(url),
        None,
        ArcusAccount::new(address, 1).unwrap(),
    );
    port.market = serde_json::from_value(json!({"marketId":7,"marketDisplayName":"TEST-USD","status":"ONLINE","type":"PERPETUAL","baseAsset":"TEST","quoteAsset":"USD","tickSize":"1","stepSize":"1","minOrderSize":"1","maxOrderSize":"10","minOrderNotional":"1"})).unwrap();
    port
}

#[tokio::test]
async fn pair_basis_arcus_cancel_sweep_lists_once_and_keeps_market_scope() {
    let address = format!("0x{}", "fe".repeat(20));
    let calls = Arc::new(StdMutex::new((0, 0)));
    let url = mock_exchange({
        let calls = calls.clone();
        move |path, body| {
            let mut counts = calls.lock().unwrap();
            match path {
                "/v1/openOrders" => {
                    counts.0 += 1;
                    let order = json!({"orderId":"mock", "marketId":7, "side":"BUY", "status":"open",
                        "price":"1","originalSize":"1","remainingSize":"1","updatedAt":1800000000000000_u64});
                    match counts.0 {
                        1 => json!({"orders":[order]}),
                        2 => json!({"orders":vec![order; 1_000]}),
                        _ => json!({"orders":[]}),
                    }
                }
                "/v1/cancelAllOrders" if body["marketId"] == 7 => {
                    counts.1 += 1;
                    json!({"status":"accepted"})
                }
                _ => Value::Null,
            }
        }
    }).await;
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), &address, 1).unwrap();
    let trading = Arc::new(
        ArcusTrading::new(ArcusNetwork::Testnet, signer)
            .unwrap()
            .with_test_url(url.clone()),
    );
    let ports: Vec<_> = (7..30)
        .map(|id| {
            let mut p = fixture_port(&address, url.clone());
            p.market.market_id = id;
            p.trading = Some(trading.clone());
            LiveVenuePort::Arcus(p)
        })
        .collect();
    for round in 1..=3 {
        let fence = Instant::now();
        // A fenced pass reads only the authoritative order index. An order on
        // market 7 must never spill into market 8 or trigger an action.
        for (idx, p) in ports.iter().enumerate() {
            let proof = p.shutdown_open_orders_absent_since(round, fence).await;
            let blocked = round == 2 || (round == 1 && idx == 0);
            assert_eq!(proof.ok(), (!blocked).then_some(0));
        }
        assert_eq!(*calls.lock().unwrap(), (round, usize::from(round > 1)));
        let reads = ports.iter().map(|p| p.cancel_all_since(round, fence));
        let results = futures::future::join_all(reads).await;
        for (idx, result) in results.into_iter().enumerate() {
            if round == 2 {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), usize::from(idx == 0 && round == 1));
            }
        }
        assert_eq!(*calls.lock().unwrap(), (round, 1));
    }
}

#[tokio::test]
async fn pair_basis_arcus_invalid_cid_is_rejected_before_journal_or_http() {
    let address = format!("0x{}", "ef".repeat(20));
    let requests = Arc::new(StdMutex::new(0));
    let url = mock_exchange({
        let requests = requests.clone();
        move |_, _| {
            *requests.lock().unwrap() += 1;
            Value::Null
        }
    })
    .await;
    let mut arcus = fixture_port(&address, url.clone());
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), &address, 1).unwrap();
    arcus.trading = Some(Arc::new(
        ArcusTrading::new(ArcusNetwork::Testnet, signer)
            .unwrap()
            .with_test_url(url),
    ));
    let port = LiveVenuePort::Arcus(arcus);
    let mut order = VenueOrderReq {
        client_order_id: "a".repeat(37),
        is_buy: true,
        qty: Decimal::ONE,
        limit_price: Decimal::from(10),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    let mut calls = 0;
    let rejected = port
        .submit_with_journal(&order, &mut |_, _| {
            calls += 1;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(rejected.status, VenueOrderStatus::Rejected);
    assert_eq!(
        rejected.reason.as_deref(),
        Some("arcus_local_prepare_failed")
    );
    assert_eq!(calls, 0);
    // The same order with a valid CID reaches the pre-send hook. Stop it there.
    order.client_order_id.pop();
    let blocked = port
        .submit_with_journal(&order, &mut |_, market| {
            assert_eq!(market, Some(7));
            calls += 1;
            anyhow::bail!("injected journal error")
        })
        .await;
    assert!(blocked.is_err());
    assert_eq!(calls, 1);
    assert_eq!(*requests.lock().unwrap(), 0);
}

#[tokio::test]
async fn pair_basis_arcus_reads_once_per_round_including_errors_without_ttl_reuse() {
    let address = format!("0x{}", "af".repeat(20));
    let requests = Arc::new(StdMutex::new(BTreeMap::<String, usize>::new()));
    let url = mock_exchange({
        let (requests, address) = (requests.clone(), address.clone());
        move |path, _| {
            let mut counts = requests.lock().unwrap();
            let count = counts.entry(path.to_owned()).or_default();
            *count += 1;
            match path {
                "/v1/account" => json!({"address":address, "accountIndex":1, "netQuoteBalance":"5",
                    "equity":"15", "freeCollateral":"8", "sequenceNumber":1}),
                "/v1/openOrders" if *count == 3 => Value::Null,
                "/v1/openOrders" => json!({"orders":[]}),
                "/v1/positions" if *count == 1 => json!({"positions":{}}),
                "/v1/positions" => json!({"positions":{"7":{"marketId":7,
                    "marketDisplayName":"TEST-USD","side":"buy","size":"1"}}}),
                _ => Value::Null,
            }
        }
    })
    .await;
    let key = (address.clone(), 1);
    let port = LiveVenuePort::Arcus(fixture_port(&address, url));

    // Seed ordinary reconciliation with a false zero. Six rounds must issue exactly
    // eighteen additional GETs even if all 23 Arcus legs share the failing round.
    assert!(port.fetch_account(1).await.unwrap().position_qty.is_zero());
    for round in 1..=6 {
        let fence = Instant::now();
        let reads = (0..23).map(|_| port.fetch_account_since(round, fence));
        for result in futures::future::join_all(reads).await {
            if round == 2 {
                assert!(result.is_err());
            } else {
                let snapshot = result.unwrap();
                assert!(snapshot.is_authoritative);
                assert_eq!(snapshot.position_qty, Decimal::ONE);
                assert_eq!(snapshot.equity_usd, 15.0);
                assert_eq!(snapshot.observed_at_ms, round);
            }
        }
    }
    assert_eq!(
        *requests.lock().unwrap(),
        BTreeMap::from([
            ("/v1/account".into(), 7),
            ("/v1/openOrders".into(), 7),
            ("/v1/positions".into(), 7)
        ])
    );
    let cached = SHARED_ARCUS_ACCOUNT_SNAP.get_cached(&key).unwrap();
    assert!(cached.positions_by_market.is_empty());
}

mod recovery {
    use super::*;
    use crate::runtime::venue_port::RecoveryLookup;
    use aleph_domain::JournalNs;

    const SENT_US: u64 = 1_700_000_000_000_000;
    const INTENT: JournalNs = JournalNs(SENT_US * 1_000);
    const CID: &str = "recovery-test";

    fn request() -> VenueOrderReq {
        VenueOrderReq {
            client_order_id: CID.into(),
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::from(10),
            tif: OrderTimeInForce::Ioc,
            reduce_only: false,
        }
    }

    fn row(id: u64) -> Value {
        json!({"orderId":id.to_string(), "marketId":7, "marketDisplayName":"TEST-USD",
            "address":format!("0x{}", "ab".repeat(20)), "accountIndex":1,
            "clientId":format!("other-{id}"), "side":"BUY", "status":"CANCELED",
            "price":"10", "originalSize":"1", "remainingSize":"1", "updatedAt":SENT_US+id})
    }

    async fn history(pages: Vec<Value>) -> ArcusLivePort {
        let pages = StdMutex::new(pages.into_iter());
        let url = mock_exchange(move |path, _| {
            assert!(path == "/v1/orders" || path == "/v1/order/1");
            pages.lock().unwrap().next().expect("unexpected extra page")
        })
        .await;
        fixture_port(&format!("0x{}", "ab".repeat(20)), url)
    }

    #[tokio::test]
    async fn only_complete_short_pages_without_oid_allow_negative_ioc_lookup() {
        let port = history(vec![
            json!({"orders":[],"total":0}),
            json!({"orders":[row(1)],"total":1}),
            json!({"orders":[]}),
        ])
        .await;
        let mut req = request();
        for _ in 0..2 {
            assert_eq!(
                port.lookup_recovery(&req, None, 7, INTENT).await.unwrap(),
                RecoveryLookup::NotFound
            );
        }
        req.tif = OrderTimeInForce::PostOnly;
        assert_eq!(
            port.lookup_recovery(&req, None, 7, INTENT).await.unwrap(),
            RecoveryLookup::Inconclusive
        );
    }

    #[tokio::test]
    async fn invalid_time_truncated_or_mismatched_history_never_attests() {
        let port = history(vec![]).await;
        for ns in [0, SENT_US, u64::MAX] {
            assert_eq!(
                port.lookup_recovery(&request(), None, 7, JournalNs(ns))
                    .await
                    .unwrap(),
                RecoveryLookup::Inconclusive
            );
        }
        let mut missing_cid = row(1);
        missing_cid.as_object_mut().unwrap().remove("clientId");
        let mut wrong_market = row(1);
        wrong_market["marketId"] = json!(8);
        let mut wrong_account = row(1);
        wrong_account["accountIndex"] = json!(2);
        let mut stale = row(1);
        stale["updatedAt"] = json!(SENT_US - 60_000_001);
        for page in [
            json!({}),
            json!({"orders":null}),
            json!({"orders":[], "total":1}),
            json!({"orders":[], "hasMore":true}),
            json!({"orders":[], "error":"unknown"}),
            json!({"orders":[missing_cid]}),
            json!({"orders":[wrong_market]}),
            json!({"orders":[wrong_account]}),
            json!({"orders":[stale]}),
            json!({"orders":[row(1),row(2)]}),
        ] {
            let port = history(vec![page]).await;
            assert!(matches!(
                port.lookup_recovery(&request(), None, 7, INTENT).await,
                Err(_) | Ok(RecoveryLookup::Inconclusive)
            ));
        }
    }

    #[tokio::test]
    async fn only_a_fully_covered_overlap_can_establish_absence() {
        let first: Vec<_> = (1..=1000).rev().map(row).collect();
        for (next, expected) in [
            (vec![row(0)], RecoveryLookup::Inconclusive),
            (vec![row(1), row(0)], RecoveryLookup::NotFound),
        ] {
            let port = history(vec![json!({"orders":first}), json!({"orders":next})]).await;
            assert_eq!(
                port.lookup_recovery(&request(), None, 7, INTENT)
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn full_page_total_must_be_covered_by_distinct_orders_after_overlap() {
        let first: Vec<_> = (251..=1250).rev().map(row).collect();
        let next: Vec<_> = (1..=251).rev().map(row).collect();
        for (total, tail_total, expected) in [
            (1_000, 251, RecoveryLookup::NotFound),
            (1_250, 251, RecoveryLookup::NotFound),
            (1_251, 251, RecoveryLookup::Inconclusive),
            (1_250, 252, RecoveryLookup::Inconclusive),
            (999, 251, RecoveryLookup::Inconclusive),
        ] {
            let port = history(vec![
                json!({"orders":first, "total":total}),
                json!({"orders":next, "total":tail_total}),
            ])
            .await;
            assert_eq!(
                port.lookup_recovery(&request(), None, 7, INTENT)
                    .await
                    .unwrap(),
                expected,
                "total={total}, tail_total={tail_total}"
            );
        }
    }

    #[tokio::test]
    async fn later_window_count_includes_all_ties_and_allows_a_unique_terminal() {
        let mut first: Vec<_> = (1002..=2001).rev().map(row).collect();
        first[998]["updatedAt"] = json!(SENT_US + 1002);
        first[998]["clientId"] = Value::Null;
        let mut next: Vec<_> = (4..=1003).rev().map(row).collect();
        next[0] = first[998].clone();
        let mut target = row(1);
        target["clientId"] = json!(CID);
        for total in [1003, 1004] {
            let port = history(vec![
                json!({"orders":first, "total":2001}),
                json!({"orders":next, "total":total}),
                json!({"orders":[row(4), row(3), row(2), target], "total":4}),
            ])
            .await;
            let result = port
                .lookup_recovery(&request(), None, 7, INTENT)
                .await
                .unwrap();
            if total == 1003 {
                assert!(matches!(result, RecoveryLookup::Terminal(_)));
            } else {
                assert_eq!(result, RecoveryLookup::Inconclusive);
            }
        }
    }

    #[tokio::test]
    async fn unrelated_null_cid_permits_positive_terminal_but_never_proves_absence() {
        let mut other = row(2);
        other["clientId"] = Value::Null;
        let mut target = row(1);
        target["clientId"] = json!(CID);
        let mut filled = target.clone();
        filled["status"] = json!("FILLED");
        filled["remainingSize"] = json!("0");
        let mut invalid = other.clone();
        invalid["clientId"] = json!("");
        let port = history(vec![
            json!({"orders":[other, target]}),
            json!({"orders":[other, filled]}),
            json!({"orders":[other, row(1)]}),
            json!({"orders":[invalid, target]}),
        ])
        .await;
        for expected in [VenueOrderStatus::Rejected, VenueOrderStatus::Filled] {
            let result = port
                .lookup_recovery(&request(), None, 7, INTENT)
                .await
                .unwrap();
            assert!(matches!(result, RecoveryLookup::Terminal(o) if o.status == expected));
        }
        for _ in 0..2 {
            assert_eq!(
                port.lookup_recovery(&request(), None, 7, INTENT)
                    .await
                    .unwrap(),
                RecoveryLookup::Inconclusive
            );
        }
    }

    #[tokio::test]
    async fn full_page_requires_complete_overlap_and_unique_matching_order() {
        let mut first: Vec<_> = (1..=1000).rev().map(row).collect();
        first.last_mut().unwrap()["clientId"] = json!(CID);
        let edge = first.last().unwrap().clone();
        let mut duplicate = row(0);
        duplicate["clientId"] = json!(CID);
        let mut conflict = edge.clone();
        conflict["status"] = json!("OPEN");
        for next in [
            json!([]),
            json!([row(0)]),
            json!([edge, duplicate]),
            json!([conflict]),
        ] {
            let port = history(vec![json!({"orders":first}), json!({"orders":next})]).await;
            assert!(matches!(
                port.lookup_recovery(&request(), None, 7, INTENT).await,
                Err(_) | Ok(RecoveryLookup::Inconclusive)
            ));
        }
        let port = history(vec![
            json!({"orders":first}),
            json!({"orders":[edge,row(0)]}),
        ])
        .await;
        assert!(matches!(
            port.lookup_recovery(&request(), None, 7, INTENT)
                .await
                .unwrap(),
            RecoveryLookup::Terminal(VenueOrderResult {
                status: VenueOrderStatus::Rejected,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn an_explicit_oid_still_needs_a_matching_positive_terminal() {
        let mut matching = row(1);
        matching["clientId"] = json!(CID);
        let port = history(vec![row(1), matching]).await;
        assert!(
            port.lookup_recovery(&request(), Some("1"), 7, INTENT)
                .await
                .is_err()
        );
        assert!(matches!(
            port.lookup_recovery(&request(), Some("1"), 7, INTENT)
                .await
                .unwrap(),
            RecoveryLookup::Terminal(_)
        ));
    }
}

#[test]
fn arcus_order_vwap_is_order_independent_even_with_conflicting_evidence() {
    use crate::exchanges::arcus::Fill;
    use ArcusSide::{Buy, Sell};
    let fill = |id: &str, size: Decimal, price: Decimal, side| Fill {
        trade_id: id.into(),
        order_id: "o".into(),
        client_id: None,
        market_id: 42,
        side,
        size,
        price,
        fee: Decimal::ZERO,
        role: "taker".into(),
        created_at: 1,
    };
    let d = Decimal::from;
    for (other, qty, expected) in [
        (fill("a", d(1), d(100), Buy), d(1), Some(d(100))),
        (fill("b", d(1), d(104), Buy), d(2), Some(d(102))),
        (fill("b", d(1), d(104), Buy), d(3), None),
        (fill("a", d(1), d(104), Buy), d(1), None),
        (fill("a", d(2), d(100), Buy), d(1), None),
        (fill("a", d(1), d(100), Sell), d(1), None),
        (fill("b", d(1), d(104), Sell), d(2), None),
        (fill(" ", d(1), d(100), Buy), d(1), None),
        (fill("b", Decimal::MAX, d(2), Buy), Decimal::MAX, None),
    ] {
        let mut rows = [fill("a", d(1), d(100), Buy), other];
        for _ in 0..2 {
            assert_eq!(
                compute_arcus_order_vwap(&rows, "o", 42, qty),
                expected,
                "failed order independence for {rows:?}"
            );
            rows.reverse();
        }
    }
}

#[test]
fn extract_arcus_market_account_state_isolates_positions_and_open_orders_per_market() {
    let mut positions = BTreeMap::new();
    positions.insert(46, Decimal::new(-7, 1));
    positions.insert(86, Decimal::new(13, 2));
    let mut orders = BTreeMap::new();
    orders.insert(46, 2);
    let snap = CachedArcusAccountSnap {
        equity_usd: 100.88,
        available_margin_usd: 82.40,
        positions_by_market: positions,
        open_orders_by_market: orders,
    };
    let rklb = extract_arcus_market_account_state(&snap, 46, 1_700_000_000_000);
    assert_eq!(rklb.position_qty, Decimal::new(-7, 1));
    assert_eq!(rklb.open_orders_count, 2);
    assert!((rklb.equity_usd - 100.88).abs() < 1e-9);
    assert!(rklb.is_authoritative);

    let nbis = extract_arcus_market_account_state(&snap, 86, 1_700_000_000_000);
    assert_eq!(nbis.position_qty, Decimal::new(13, 2));
    assert_eq!(nbis.open_orders_count, 0);

    let flat = extract_arcus_market_account_state(&snap, 99, 1_700_000_000_000);
    assert!(flat.position_qty.is_zero());
    assert_eq!(flat.open_orders_count, 0);
}

#[tokio::test]
async fn invalidate_arcus_account_cache_clears_only_target_account_key() {
    let k1 = ("0xaaa_test_cache".to_owned(), 0_u8);
    let k2 = ("0xbbb_test_cache".to_owned(), 0_u8);
    let snap = CachedArcusAccountSnap {
        equity_usd: 100.0,
        available_margin_usd: 90.0,
        positions_by_market: BTreeMap::new(),
        open_orders_by_market: BTreeMap::new(),
    };
    SHARED_ARCUS_ACCOUNT_SNAP.seed_cached_arc(k1.clone(), Arc::new(snap.clone()));
    SHARED_ARCUS_ACCOUNT_SNAP.seed_cached_arc(k2.clone(), Arc::new(snap));
    invalidate_arcus_account_cache(&k1).await;
    assert!(SHARED_ARCUS_ACCOUNT_SNAP.get_cached(&k1).is_none());
    assert!(SHARED_ARCUS_ACCOUNT_SNAP.get_cached(&k2).is_some());
    invalidate_arcus_account_cache(&k2).await;
}

#[test]
fn arcus_order_vwap_deduplicates_trades_and_fails_closed_on_incomplete_fills() {
    use crate::exchanges::arcus::Fill as ArcusFill;
    let mk_fill = |tid: &str, oid: &str, mkt: u16, sz: Decimal, px: Decimal| ArcusFill {
        trade_id: tid.into(),
        order_id: oid.into(),
        client_id: Some("pb-1".into()),
        market_id: mkt,
        side: ArcusSide::Buy,
        size: sz,
        price: px,
        fee: Decimal::ZERO,
        role: "taker".into(),
        created_at: 1_700_000_000_000,
    };
    let fills = vec![
        mk_fill("t1", "oid-1", 46, Decimal::new(1, 1), Decimal::from(100)),
        mk_fill("t1", "oid-1", 46, Decimal::new(1, 1), Decimal::from(100)),
        mk_fill("t2", "oid-1", 46, Decimal::new(3, 1), Decimal::from(104)),
        mk_fill("t3", "oid-other", 46, Decimal::from(1), Decimal::from(200)),
    ];
    let vwap = compute_arcus_order_vwap(&fills, "oid-1", 46, Decimal::new(4, 1)).unwrap();
    assert_eq!(vwap, Decimal::from(103));
    assert!(compute_arcus_order_vwap(&fills, "oid-1", 46, Decimal::new(5, 1)).is_none());
    assert!(compute_arcus_order_vwap(&fills, "oid-1", 86, Decimal::new(4, 1)).is_none());
}

#[test]
fn arcus_transmission_failed_maps_to_rejected_while_uncertain_halts() {
    let tx_failed = ArcusExecErr::TransmissionFailed {
        path: "/orders",
        message: "order not delivered to engine".to_owned(),
    };
    let res_tx = classify_arcus_submit_err("pb-1", tx_failed.into());
    assert_eq!(res_tx.status, VenueOrderStatus::Rejected);
    assert_eq!(
        res_tx.reason.as_deref(),
        Some("order not delivered to engine")
    );
    let rej = ArcusExecErr::Rejected {
        path: "/orders",
        status: reqwest::StatusCode::BAD_REQUEST,
        message: "insufficient margin".to_owned(),
    };
    assert_eq!(
        classify_arcus_submit_err("pb-2", rej.into()).status,
        VenueOrderStatus::Rejected
    );
    let unc = ArcusExecErr::Uncertain {
        path: "/orders",
        message: "gateway timeout".to_owned(),
    };
    assert_eq!(
        classify_arcus_submit_err("pb-3", unc.into()).status,
        VenueOrderStatus::UncertainTimeout
    );
}

#[tokio::test]
async fn pair_basis_arcus_tiered_ticks_quantize_wire_price_and_match_strategy_helper() {
    use crate::exchanges::arcus::{Market, TickTier, validate_price_tick};
    #[cfg(feature = "legacy-routes")]
    use crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price;
    use std::str::FromStr;

    let address = format!("0x{}", "cd".repeat(20));
    let seen_prices = Arc::new(StdMutex::new(Vec::<(String, String)>::new()));
    let url = mock_exchange({
        let seen_prices = seen_prices.clone();
        move |path, body| match path {
            "/v1/placeOrder" => {
                let px = body["price"].as_str().unwrap_or_default().to_owned();
                let side = body["orderSide"].as_str().unwrap_or("BUY").to_owned();
                seen_prices.lock().unwrap().push((side, px));
                json!({"status": "accepted", "orderId": "tier-oid-1"})
            }
            "/v1/order" => {
                let (side, px) = seen_prices
                    .lock()
                    .unwrap()
                    .last()
                    .cloned()
                    .unwrap_or_else(|| ("BUY".to_owned(), "0".to_owned()));
                json!({
                    "orderId": "tier-oid-1",
                    "clientId": body["clientId"],
                    "marketId": 7,
                    "side": side,
                    "status": "cancelled",
                    "price": px,
                    "originalSize": "0.1",
                    "remainingSize": "0.1",
                    "updatedAt": 1_800_000_000_000_000_u64
                })
            }
            _ => Value::Null,
        }
    })
    .await;

    let market: Market = serde_json::from_value(json!({
        "marketId": 7,
        "marketDisplayName": "TEST-USD",
        "status": "ONLINE",
        "type": "PERPETUAL",
        "baseAsset": "TEST",
        "quoteAsset": "USD",
        "tickSize": "0.01",
        "stepSize": "0.001",
        "minOrderSize": "0.001",
        "maxOrderSize": "10",
        "minOrderNotional": "5",
        "tickTiers": [
            {"upToPrice": "100", "tick": "0.01"},
            {"tick": "0.1"}
        ]
    }))
    .unwrap();
    let mut arcus = fixture_port(&address, url.clone());
    arcus.market = market.clone();
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[9; 32]), &address, 1).unwrap();
    arcus.trading = Some(Arc::new(
        ArcusTrading::new(ArcusNetwork::Testnet, signer)
            .unwrap()
            .with_test_url(url),
    ));
    let port = LiveVenuePort::Arcus(arcus);

    assert_eq!(
        port.price_tick_at(Decimal::from(99)),
        Some(Decimal::new(1, 2))
    );
    assert_eq!(
        port.price_tick_at(Decimal::from(100)),
        Some(Decimal::new(1, 2))
    );
    assert_eq!(
        port.price_tick_at(Decimal::from(125)),
        Some(Decimal::new(1, 1))
    );

    // Full 4-case tiered matrix matching 8bp and 25bp around $125.
    let cases = [
        (true, "125.10", "125.1"),
        (true, "125.3125", "125.3"),
        (false, "124.90", "124.9"),
        (false, "124.6875", "124.7"),
    ];
    for (idx, (is_buy, raw_str, exp_str)) in cases.into_iter().enumerate() {
        let raw = Decimal::from_str(raw_str).unwrap();
        let expected = Decimal::from_str(exp_str).unwrap();
        let via_port = port.quantize_limit_price(raw, is_buy).unwrap();
        assert_eq!(via_port, expected, "raw={raw_str} buy={is_buy}");
        #[cfg(feature = "legacy-routes")]
        {
            let via_strat = quantize_arcus_limit_price(raw, &market, is_buy).unwrap();
            assert_eq!(via_strat, expected, "parity raw={raw_str} buy={is_buy}");
        }
        assert!(validate_price_tick(via_port, market.tick_size, &market.tick_tiers).is_ok());

        let mut journaled_px = None;
        let req = VenueOrderReq {
            client_order_id: format!("tier-{idx}"),
            is_buy,
            qty: Decimal::new(1, 1),
            limit_price: raw,
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        };
        let res = port
            .submit_with_journal(&req, &mut |wire, mkt| {
                assert_eq!(mkt, Some(7));
                journaled_px = Some(wire.limit_price);
                Ok(())
            })
            .await
            .unwrap();
        assert_ne!(
            res.reason.as_deref(),
            Some("arcus_local_prepare_failed"),
            "tiered price must never fail local signer validation"
        );
        assert_eq!(journaled_px, Some(expected));
        let wire_seen = Decimal::from_str(&seen_prices.lock().unwrap().last().unwrap().1).unwrap();
        assert_eq!(wire_seen, expected);
    }

    // Bounded ladder out-of-range fails closed BEFORE journal/HTTP.
    let mut bounded_arcus = fixture_port(&address, "http://127.0.0.1:1".to_owned());
    bounded_arcus.market.tick_size = Decimal::new(1, 2);
    bounded_arcus.market.tick_tiers = vec![TickTier {
        up_to_price: Some(Decimal::from(100)),
        tick: Decimal::new(1, 2),
    }];
    let signer2 = ArcusSigner::new(SigningKey::from_bytes(&[9; 32]), &address, 1).unwrap();
    bounded_arcus.trading = Some(Arc::new(
        ArcusTrading::new(ArcusNetwork::Testnet, signer2)
            .unwrap()
            .with_test_url("http://127.0.0.1:1".to_owned()),
    ));
    let bounded_port = LiveVenuePort::Arcus(bounded_arcus);
    let mut called = 0usize;
    let out = bounded_port
        .submit_with_journal(
            &VenueOrderReq {
                client_order_id: "tier-oob".to_owned(),
                is_buy: false,
                qty: Decimal::ONE,
                limit_price: Decimal::from_str("100.5").unwrap(),
                tif: OrderTimeInForce::Ioc,
                reduce_only: true,
            },
            &mut |_, _| {
                called += 1;
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(out.status, VenueOrderStatus::Rejected);
    assert_eq!(
        out.reason.as_deref(),
        Some("arcus_local_price_quantize_failed")
    );
    assert_eq!(called, 0);
}
