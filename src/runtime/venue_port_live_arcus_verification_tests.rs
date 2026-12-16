use super::super::LiveVenuePort;
use super::super::verification::tests::mock_exchange;
use super::*;
use serde_json::{Value, json};

fn fixture_port(address: &str, url: String) -> ArcusLivePort {
    ArcusLivePort {
        spec: serde_json::from_value(json!({"venue":"arcus","market":"TEST-USD",
            "maker_fee_bps":0,"taker_fee_bps":1}))
        .unwrap(),
        info: ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(url),
        trading: None,
        account: ArcusAccount::new(address, 1).unwrap(),
        cache_key: (address.to_owned(), 1),
        market: serde_json::from_value(json!({"marketId":7,"marketDisplayName":"TEST-USD",
            "status":"ONLINE","type":"PERPETUAL","baseAsset":"TEST","quoteAsset":"USD",
            "tickSize":"1","stepSize":"1","minOrderSize":"1","maxOrderSize":"10",
            "minOrderNotional":"1"}))
        .unwrap(),
        shm: None,
        max_shm_age_ms: 0,
    }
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
        let reads = ports.iter().map(|p| p.cancel_all_since(round, fence));
        for (idx, result) in futures::future::join_all(reads)
            .await
            .into_iter()
            .enumerate()
        {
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
    let cache = SHARED_ARCUS_ACCOUNT_SNAP.get().unwrap().lock().await;
    assert!(cache[&key].positions_by_market.is_empty());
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
