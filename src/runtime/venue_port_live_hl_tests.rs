use super::super::verification::tests::mock_exchange;
use super::*;
use crate::exchanges::hyperliquid::MarginSummary;
use serde_json::{Value, json};

fn acct(val: &str, used: &str) -> HlAccountState {
    HlAccountState {
        margin_summary: MarginSummary {
            account_value: val.into(),
            total_ntl_pos: "0".into(),
            total_margin_used: used.into(),
        },
        asset_positions: Vec::new(),
        withdrawable: val.into(),
        time: 1_700_000_000_000,
    }
}

#[test]
fn manual_mode_isolates_hip3_dex_equity_without_double_counting_core() {
    let core = acct("18.00", "0.0");
    let xyz = acct("50.45", "5.0");
    let io = acct("21.92", "2.0");

    let (xyz_eq, xyz_used) =
        compute_hl_port_equity_and_margin("xyz", Some("disabled"), &core, &xyz, None).unwrap();
    let (io_eq, io_used) =
        compute_hl_port_equity_and_margin("io", Some("disabled"), &core, &io, None).unwrap();
    assert_eq!(xyz_eq, Decimal::new(5045, 2));
    assert_eq!(xyz_used, Decimal::new(50, 1));
    assert_eq!(io_eq, Decimal::new(2192, 2));
    assert_eq!(io_used, Decimal::new(20, 1));

    let spot = SpotClearinghouseState {
        balances: vec![crate::exchanges::hyperliquid::SpotBalance {
            coin: "USDC".into(),
            token: 0,
            total: "100.00".into(),
            hold: "0".into(),
        }],
    };
    let (uni_eq, _) =
        compute_hl_port_equity_and_margin("xyz", Some("unifiedAccount"), &core, &xyz, Some(&spot))
            .unwrap();
    assert_eq!(uni_eq, Decimal::new(10000, 2));
}

#[test]
fn shared_nonce_pool_reuses_same_monotonic_pool_per_signer_address() {
    let p1 = shared_hl_nonce_pool_for_signer("0xAbCd000000000000000000000000000000000001");
    let p2 = shared_hl_nonce_pool_for_signer("0xabcd000000000000000000000000000000000001");
    let n1 = p1.next_nonce_now(1_700_000_000_000).unwrap();
    let n2 = p2.next_nonce_now(1_700_000_000_000).unwrap();
    assert!(n2 > n1, "shared pool must strictly advance across ports");
}

#[tokio::test]
async fn account_cache_invalidation_evicts_target_dex_only() {
    let addr = "0xdeadbeef00000000000000000000000000000001";
    account::SHARED_HL_ACCOUNT_SNAP.seed_cached_arc(
        (addr.to_owned(), "xyz".to_owned()),
        Arc::new((acct("50.0", "0.0"), Vec::new())),
    );
    account::SHARED_HL_ACCOUNT_SNAP.seed_cached_arc(
        (addr.to_owned(), "io".to_owned()),
        Arc::new((acct("22.0", "0.0"), Vec::new())),
    );
    invalidate_hl_account_cache(addr, "xyz").await;
    assert!(
        account::SHARED_HL_ACCOUNT_SNAP
            .get_cached(&(addr.to_owned(), "xyz".to_owned()))
            .is_none()
    );
    assert!(
        account::SHARED_HL_ACCOUNT_SNAP
            .get_cached(&(addr.to_owned(), "io".to_owned()))
            .is_some()
    );
}

#[test]
fn growth_mode_validation_fails_closed_when_growth_mode_is_not_enabled() {
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", Some("enabled")).is_ok());
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", None).is_err());
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", Some("disabled")).is_err());
    assert!(validate_hl_live_growth_mode("default", "BTC", None).is_ok());
}

#[test]
fn multi_dex_collateral_guard_rejects_unified_or_unknown_abstraction_and_allows_disabled() {
    let a = Some("0x1111111111111111111111111111111111111111");
    // TradeXYZ + Entropy on same account with unifiedAccount -> MUST reject!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("unifiedAccount")),
            (VenueKind::Entropy, a, Some("unifiedAccount")),
        ])
        .is_err()
    );
    // portfolioMargin or unknown None -> MUST reject!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("portfolioMargin")),
            (VenueKind::Entropy, a, Some("portfolioMargin")),
        ])
        .is_err()
    );
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, None),
            (VenueKind::Entropy, a, None),
        ])
        .is_err()
    );
    // Isolated standard/disabled mode -> allowed!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("disabled")),
            (VenueKind::Entropy, a, Some("disabled")),
        ])
        .is_ok()
    );
    // Single HL DEX (e.g. Arcus <-> TradeXYZ) with unifiedAccount -> single DEX, no double-count!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::Arcus, None, None),
            (VenueKind::TradeXyz, a, Some("unifiedAccount")),
        ])
        .is_ok()
    );
}

async fn mock_hl(handler: impl Fn(Value) -> Value + Send + 'static) -> HyperliquidInfo {
    let url = mock_exchange(move |_, body| handler(body)).await;
    HyperliquidInfo::new(HlNetwork::Testnet)
        .unwrap()
        .with_test_url(url)
}

#[tokio::test]
async fn pair_basis_hl_vault_reads_cancel_and_entry_checks_use_one_account() {
    const COIN: &str = "xyz:SYNTHETIC";
    let master = format!("0x{}", "ac".repeat(20));
    let vault = format!("0x{}", "bd".repeat(20));
    let env = BTreeMap::from([
        ("HYPERLIQUID_ACCOUNT_ADDRESS".into(), master.clone()),
        ("HYPERLIQUID_VAULT_ADDRESS".into(), vault.clone()),
        ("HYPERLIQUID_AGENT_PRIVATE_KEY".into(), "01".repeat(32)),
    ]);
    let spec: VenueMarketSpec = serde_json::from_value(json!({
        "venue": "trade_xyz", "market": COIN, "maker_fee_bps": 0, "taker_fee_bps": 1
    }))
    .unwrap();
    let ordinary = json!({"name":COIN, "maxLeverage":10, "szDecimals":3});
    let isolated = json!({"universe":[{"name":COIN, "maxLeverage":10, "onlyIsolated":true}]});
    let active = json!({"user":vault, "coin":COIN, "leverage":{"type":"isolated","value":2}});
    let replies = Arc::new(StdMutex::new((isolated.clone(), active.clone())));
    let cancel_statuses = Arc::new(StdMutex::new(json!(["success"])));
    let extra_orders = Arc::new(StdMutex::new(0_u64));
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let info = mock_hl({
        let (master, vault, ordinary) = (master.clone(), vault.clone(), ordinary.clone());
        let (replies, calls) = (replies.clone(), calls.clone());
        let cancel_statuses = cancel_statuses.clone();
        let extra_orders = extra_orders.clone();
        move |body| {
            let kind = body["type"].as_str().or_else(|| body["action"]["type"].as_str()).unwrap();
            calls.lock().unwrap().push(kind.to_owned());
            let is_vault = body["user"] == vault;
            match kind {
                "userRole" => json!({"role":"agent","data":{"user":master}}),
                "userAbstraction" => json!(if is_vault { "disabled" } else { "standard" }),
                "perpDexs" => json!([null,{"name":"xyz"}]),
                "metaAndAssetCtxs" => json!([{"universe":[ordinary]},
                    [{"funding":"0","markPx":"1","oraclePx":"1","openInterest":"1"}]]),
                "meta" if body["dex"] == "xyz" => replies.lock().unwrap().0.clone(),
                "activeAssetData" if is_vault && body["coin"] == COIN => replies.lock().unwrap().1.clone(),
                "clearinghouseState" => {
                    let positions = if is_vault {
                        json!([{"position":{"coin":COIN,"szi":"2","unrealizedPnl":"0"}}])
                    } else { json!([]) };
                    json!({"marginSummary":{"accountValue":"10","totalNtlPos":"0","totalMarginUsed":"0"},
                           "assetPositions":positions,"withdrawable":"10","time":1})
                }
                "openOrders" if is_vault => {
                    let mut rows = vec![json!({"coin":"xyz:OTHER","oid":100,"side":"B","limitPx":"1","sz":"2","timestamp":1})];
                    rows.extend((0..=*extra_orders.lock().unwrap()).map(|i|
                        json!({"coin":COIN,"oid":99+2*i,"side":"B","limitPx":"1","sz":"2","timestamp":1})));
                    Value::Array(rows)
                }
                "openOrders" => json!([]),
                "orderStatus" if is_vault => json!({"status":"unknownOid"}),
                "cancel" if body["vaultAddress"] == vault => {
                    let batch = body["action"]["cancels"].as_array().unwrap();
                    let offset = if batch.len() == 1 && *extra_orders.lock().unwrap() == 100 { 100 } else { 0 };
                    for (i, row) in batch.iter().enumerate() {
                        assert_eq!(*row, json!({"a":110000,"o":99+2*(offset+i)}));
                    }
                    let statuses = if batch.len() == 100 { json!(vec!["success";100]) }
                        else { cancel_statuses.lock().unwrap().clone() };
                    json!({"status":"ok","response":{"type":"cancel","data":{"statuses":statuses}}})
                }
                _ => Value::Null,
            }
        }
    }).await;
    let connect = |env| {
        HyperliquidLivePort::connect_with_info(spec.clone(), env, None, 250, false, info.clone())
    };
    let mut no_vault = env.clone();
    no_vault.remove("HYPERLIQUID_VAULT_ADDRESS");
    let master_port = connect(&no_vault).await.unwrap();
    assert!(
        master_port
            .fetch_account(1)
            .await
            .unwrap()
            .position_qty
            .is_zero()
    );
    let hl = connect(&env).await.unwrap();
    assert_eq!(hl.user_abstraction(), Some("disabled"));
    assert_eq!(hl.account_address(), vault);
    let state = hl.fetch_account(1).await.unwrap();
    assert_eq!(state.position_qty, Decimal::from(2));
    assert_eq!(state.open_orders_count, 1);
    assert!(
        hl.query_order_terminal("fake", Some("99"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s.as_str(), "updateLeverage" | "cancel" | "activeAssetData"))
    );
    let port = LiveVenuePort::Hyperliquid(hl);
    let refs = [(&spec, &port), (&spec, &port)];
    calls.lock().unwrap().clear();
    validate_hl_entry_leverage(&refs).await.unwrap();
    assert_eq!(*calls.lock().unwrap(), ["meta", "activeAssetData"]);

    for meta in [
        json!({}),
        json!({"universe":[]}),
        json!({"universe":[ordinary,ordinary]}),
        json!({"universe":[{"name":"xyz:OTHER","maxLeverage":10}]}),
        json!({"universe":[{"name":COIN,"maxLeverage":3}]}),
        json!({"universe":[{"name":COIN,"maxLeverage":10,"onlyIsolated":"false"}]}),
        json!({"universe":[{"name":COIN,"maxLeverage":10,"marginMode":"unknown"}]}),
    ] {
        replies.lock().unwrap().0 = meta;
        assert!(validate_hl_entry_leverage(&refs).await.is_err());
    }
    replies.lock().unwrap().0 = json!({"universe":[ordinary]});
    calls.lock().unwrap().clear();
    validate_hl_entry_leverage(&refs).await.unwrap();
    assert_eq!(*calls.lock().unwrap(), ["meta"]);
    for mode in ["noCross", "strictIsolated"] {
        replies.lock().unwrap().0 =
            json!({"universe":[{"name":COIN,"maxLeverage":10,"marginMode":mode}]});
        calls.lock().unwrap().clear();
        validate_hl_entry_leverage(&refs).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), ["meta", "activeAssetData"]);
    }
    replies.lock().unwrap().0 = isolated;
    for (key, value) in [
        ("user", json!(master)),
        ("coin", json!("io:SYNTHETIC")),
        ("leverage", json!({"type":"cross","value":1})),
        ("leverage", json!({"type":"isolated","value":0})),
        ("leverage", json!({"type":"isolated","value":3})),
        ("leverage", json!({"type":"isolated","value":"2"})),
        ("leverage", Value::Null),
    ] {
        replies.lock().unwrap().1[key] = value;
        assert!(validate_hl_entry_leverage(&refs).await.is_err());
        replies.lock().unwrap().1 = active.clone();
    }
    // A failed leverage proof must never disable market-scoped risk reduction.
    replies.lock().unwrap().1 = Value::Null;
    assert!(validate_hl_entry_leverage(&refs).await.is_err());
    assert_eq!(port.cancel_all().await.unwrap(), 1);
    *cancel_statuses.lock().unwrap() =
        json!([{"error":"Order was never placed, already canceled, or filled."}]);
    assert_eq!(port.cancel_all().await.unwrap(), 1);
    for reply in [json!([]), json!([{"error":"synthetic rejection"}])] {
        *cancel_statuses.lock().unwrap() = reply;
        assert!(port.cancel_all().await.is_err());
    }
    calls.lock().unwrap().clear();
    assert_eq!(master_port.cancel_all().await.unwrap(), 0);
    assert_eq!(*calls.lock().unwrap(), ["openOrders"]);
    calls.lock().unwrap().clear();
    let fence = Instant::now();
    assert_eq!(
        master_port
            .shutdown_open_orders_absent_since(3, fence)
            .await
            .unwrap(),
        0
    );
    assert!(
        port.shutdown_open_orders_absent_since(3, fence)
            .await
            .is_err()
    );
    assert_eq!(*calls.lock().unwrap(), ["openOrders", "openOrders"]);
    let empty_slots = (0..34).map(|_| master_port.cancel_all_since(3, fence));
    for result in futures::future::join_all(empty_slots).await {
        assert_eq!(result.unwrap(), 0);
    }
    *cancel_statuses.lock().unwrap() = json!(["success"]);
    assert_eq!(port.cancel_all_since(3, fence).await.unwrap(), 1);
    assert_eq!(
        *calls.lock().unwrap(),
        ["openOrders", "openOrders", "cancel"]
    );
    *cancel_statuses.lock().unwrap() = json!([]);
    assert!(port.cancel_all_since(4, Instant::now()).await.is_err());
    assert_eq!(calls.lock().unwrap().len(), 5);
    *extra_orders.lock().unwrap() = 99;
    assert_eq!(port.cancel_all().await.unwrap(), 100);
    *extra_orders.lock().unwrap() = 100;
    calls.lock().unwrap().clear();
    assert!(port.cancel_all_since(5, Instant::now()).await.is_err());
    assert_eq!(*calls.lock().unwrap(), ["openOrders", "cancel", "cancel"]);
    *cancel_statuses.lock().unwrap() = json!(["success"]);
    assert_eq!(port.cancel_all_since(6, Instant::now()).await.unwrap(), 101);
    let mut invalid = env.clone();
    invalid.insert("HYPERLIQUID_VAULT_ADDRESS".into(), "invalid".into());
    assert!(connect(&invalid).await.is_err());
}

fn fixture_port(
    info: &HyperliquidInfo,
    user: &str,
    venue: VenueKind,
    dex: &str,
    abstraction: &str,
) -> HyperliquidLivePort {
    let coin = format!("{dex}:TEST");
    HyperliquidLivePort {
        spec: serde_json::from_value(json!({
            "venue":venue,"market":coin,"maker_fee_bps":0,"taker_fee_bps":1
        }))
        .unwrap(),
        info: info.clone(),
        trading: None,
        private_ws: None,
        ws_exec: None,
        account_address: user.into(),
        dex: dex.into(),
        user_abstraction: Some(abstraction.into()),
        market: HlMarket {
            asset_id: if dex == "xyz" { 110000 } else { 120000 },
            asset: serde_json::from_value(json!({"name":coin,"szDecimals":3,"maxLeverage":10}))
                .unwrap(),
            collateral_token: None,
            mark_price: Decimal::ONE,
            oracle_price: Decimal::ONE,
            open_interest: Decimal::ONE,
            hourly_funding: Decimal::ZERO,
        },
        shm: None,
        max_shm_age_ms: 0,
        meta: super::super::meta::VenueMetaHandle::empty(&coin, "hyperliquid:test"),
    }
}

#[tokio::test]
async fn pair_basis_hl_verification_shares_only_matching_dex_round_and_extra_reads() {
    let user = format!("0x{}", "ae".repeat(20));
    let calls = Arc::new(StdMutex::new(BTreeMap::<String, usize>::new()));
    let info = mock_hl({
        let (user, calls) = (user.clone(), calls.clone());
        move |body| {
            assert!(body["user"] == user);
            let dex = body["dex"].as_str().unwrap_or("");
            let kind = body["type"].as_str().unwrap();
            let mut counts = calls.lock().unwrap();
            let count = counts.entry(format!("{dex}/{kind}")).or_default();
            *count += 1;
            match kind {
                "clearinghouseState" if dex == "io" && *count == 3 => Value::Null,
                "clearinghouseState" => json!({
                    "marginSummary":{"accountValue":"9","totalNtlPos":"0","totalMarginUsed":"1"},
                    "assetPositions":[{"position":{"coin":format!("{dex}:TEST"),
                        "szi":if dex == "xyz" {"1"} else {"2"},"unrealizedPnl":"0"}}],
                    "withdrawable":"8","time":1
                }),
                "openOrders" => json!([]),
                "spotClearinghouseState" => json!({"balances":[
                    {"coin":"USDC","token":0,"total":"22","hold":"0"}]}),
                _ => Value::Null,
            }
        }
    })
    .await;
    let make_port = |venue, dex: &str, abstraction: &str| {
        LiveVenuePort::Hyperliquid(fixture_port(&info, &user, venue, dex, abstraction))
    };
    let xyz = make_port(VenueKind::TradeXyz, "xyz", "disabled");
    let io = make_port(VenueKind::Entropy, "io", "disabled");
    let key = (user.clone(), "xyz".to_owned());
    let stale = Arc::new((acct("0", "0"), Vec::new()));
    account::SHARED_HL_ACCOUNT_SNAP.seed_cached_arc(key.clone(), Arc::clone(&stale));
    for round in 1..=6 {
        let fence = Instant::now();
        let legs = (0..45).map(|i| if i < 34 { &xyz } else { &io });
        let reads = legs.map(|p| p.fetch_account_since(round, fence));
        for (i, result) in futures::future::join_all(reads)
            .await
            .into_iter()
            .enumerate()
        {
            if i >= 34 && round == 3 {
                assert!(result.is_err());
            } else {
                let state = result.unwrap();
                assert_eq!(
                    state.position_qty,
                    Decimal::from(if i < 34 { 1 } else { 2 })
                );
                assert_eq!(state.equity_usd, 9.0);
                assert_eq!(state.observed_at_ms, round);
                assert!(state.is_authoritative);
            }
        }
    }
    assert!(Arc::ptr_eq(
        &account::SHARED_HL_ACCOUNT_SNAP.get_cached(&key).unwrap(),
        &stale
    ));
    {
        let mut counts = calls.lock().unwrap();
        assert_eq!(counts.len(), 4);
        assert!(counts.values().all(|&n| n == 6));
        counts.clear();
    }
    let unified = make_port(VenueKind::TradeXyz, "xyz", "unifiedAccount");
    let fence = Instant::now();
    let reads = (0..34).map(|_| unified.fetch_account_since(7, fence));
    for result in futures::future::join_all(reads).await {
        let state = result.unwrap();
        assert_eq!(state.equity_usd, 22.0);
        assert_eq!(state.available_margin_usd, 20.0);
    }
    let counts = calls.lock().unwrap();
    assert_eq!(counts.len(), 5);
    assert!(counts.values().all(|&n| n == 1));
}

mod recovery {
    use super::*;
    use crate::runtime::venue_port::RecoveryLookup;

    const CID: &str = "synthetic-recovery";
    const MARKET_ID: u32 = 110000;

    fn request(tif: OrderTimeInForce) -> VenueOrderReq {
        VenueOrderReq {
            client_order_id: CID.into(),
            is_buy: true,
            qty: Decimal::from(2),
            limit_price: Decimal::from(10),
            tif,
            reduce_only: false,
        }
    }

    async fn port(reply: impl Fn(Value) -> Value + Send + 'static) -> HyperliquidLivePort {
        let account = format!("0x{}", "af".repeat(20));
        let info = mock_hl({
            let user = account.clone();
            move |body| {
                assert_eq!(body["type"], "orderStatus");
                assert_eq!(body["user"], user);
                reply(body["oid"].clone())
            }
        })
        .await;
        fixture_port(&info, &account, VenueKind::TradeXyz, "xyz", "disabled")
    }

    #[tokio::test]
    async fn pair_basis_hl_unknown_oid_only_proves_absence_for_unacknowledged_ioc() {
        let hl = port(|_| json!({"status":"unknownOid"})).await;
        for tif in [
            OrderTimeInForce::Ioc,
            OrderTimeInForce::PostOnly,
            OrderTimeInForce::Gtc,
        ] {
            let req = request(tif);
            let expected = match tif {
                OrderTimeInForce::Ioc => RecoveryLookup::NotFound,
                _ => RecoveryLookup::Inconclusive,
            };
            assert_eq!(
                hl.lookup_recovery(&req, None, MARKET_ID).await.unwrap(),
                expected
            );
            assert_eq!(
                hl.lookup_recovery(&req, Some("42"), MARKET_ID)
                    .await
                    .unwrap(),
                RecoveryLookup::Inconclusive
            );
        }
    }

    fn filled() -> Value {
        json!({"status":"order", "order":{
            "status":"filled", "statusTimestamp":2,
            "order":{"coin":"xyz:TEST","oid":42,"cloid":derive_hl_cloid(CID),
                "side":"B","limitPx":"10","origSz":"2","sz":"0","timestamp":1}
        }})
    }

    async fn cached_order(reply: &Value) -> SharedHlPrivateWs {
        use crate::exchanges::hyperliquid::HyperliquidPrivateWsEvent as Event;
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let cache = SharedHlPrivateWs::from_rx_for_test(rx, "xyz:TEST");
        tx.send(Event::Ready {
            connection_epoch: 1,
        })
        .await
        .unwrap();
        tx.send(Event::OrderUpdate {
            connection_epoch: 1,
            is_snapshot: false,
            orders: vec![serde_json::from_value(reply["order"].clone()).unwrap()],
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let cloid = derive_hl_cloid(CID);
            while cache.lookup_order(&cloid, 42).is_none() {
                cache.notified().await;
            }
        })
        .await
        .unwrap();
        assert!(cache.is_ready());
        cache
    }

    #[tokio::test]
    async fn pair_basis_hl_passive_cache_and_rest_bind_the_same_wire_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut req = request(OrderTimeInForce::PostOnly);
        // Three size decimals give a 0.001 price grid at this price.
        req.limit_price = Decimal::new(100009, 4);
        let reply = Arc::new(StdMutex::new(filled()));
        let hits = Arc::new(AtomicUsize::new(0));
        let mut hl = port({
            let reply = reply.clone();
            let hits = hits.clone();
            move |oid| {
                assert_eq!(oid, derive_hl_cloid(CID));
                hits.fetch_add(1, Ordering::Relaxed);
                reply.lock().unwrap().clone()
            }
        })
        .await;
        let mut good = filled();
        good["order"]["status"] = json!("canceled");
        good["order"]["order"]["sz"] = json!("1");
        for (field, value) in [
            ("side", json!("A")),
            ("limitPx", json!("10.0009")),
            ("limitPx", json!("10.001")),
            ("origSz", json!("1.5")),
            ("origSz", Value::Null),
        ] {
            let mut bad = good.clone();
            bad["order"]["order"][field] = value;
            *reply.lock().unwrap() = bad.clone();
            hl.private_ws = Some(cached_order(&bad).await);
            let adapter = LiveVenuePort::Hyperliquid(hl);
            let before = hits.load(Ordering::Relaxed);
            assert!(
                adapter
                    .try_poll_passive_terminal_fast(&req, Some("42"))
                    .is_none()
            );
            assert_eq!(hits.load(Ordering::Relaxed), before);
            assert!(
                adapter
                    .query_passive_terminal_urgent(&req, Some("42"))
                    .await
                    .is_err()
            );
            assert_eq!(hits.load(Ordering::Relaxed), before + 1);

            // A later matching response is usable even while the inconsistent frame is cached.
            *reply.lock().unwrap() = good.clone();
            let terminal = adapter
                .query_passive_terminal_urgent(&req, Some("42"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(hits.load(Ordering::Relaxed), before + 2);
            assert_eq!(terminal.status, VenueOrderStatus::PartialFill);
            assert_eq!(terminal.filled_qty, Decimal::ONE);
            assert_eq!(terminal.avg_fill_price, Some(Decimal::TEN));
            let LiveVenuePort::Hyperliquid(inner) = adapter else {
                unreachable!()
            };
            hl = inner;
        }
        // Verify the opposite rounding direction and no REST fallback for a valid cache.
        req.is_buy = false;
        good["order"]["order"]["side"] = json!("A");
        good["order"]["order"]["limitPx"] = json!("10.001");
        hl.private_ws = Some(cached_order(&good).await);
        let adapter = LiveVenuePort::Hyperliquid(hl);
        let before = hits.load(Ordering::Relaxed);
        let fast = adapter
            .try_poll_passive_terminal_fast(&req, Some("42"))
            .unwrap();
        assert_eq!(fast.avg_fill_price, Some(Decimal::new(10001, 3)));
        assert_eq!(
            adapter
                .query_passive_terminal_urgent(&req, Some("42"))
                .await
                .unwrap(),
            Some(fast)
        );
        assert_eq!(hits.load(Ordering::Relaxed), before);
    }

    #[tokio::test]
    async fn pair_basis_hl_passive_oid_fallback_still_checks_origin_and_remainder() {
        let reply = Arc::new(StdMutex::new(filled()));
        let hl = port({
            let reply = reply.clone();
            move |oid| {
                if oid == 42 {
                    reply.lock().unwrap().clone()
                } else {
                    assert_eq!(oid, derive_hl_cloid(CID));
                    json!({"status":"unknownOid"})
                }
            }
        })
        .await;
        let req = request(OrderTimeInForce::PostOnly);
        let mut partial = filled();
        partial["order"]["order"]["sz"] = json!("1");
        *reply.lock().unwrap() = partial.clone();
        assert!(
            hl.query_passive_terminal_urgent(&req, Some("42"))
                .await
                .is_err()
        );
        assert!(
            hl.lookup_recovery(&req, Some("42"), MARKET_ID)
                .await
                .is_err()
        );
        let ioc = request(OrderTimeInForce::Ioc);
        let RecoveryLookup::Terminal(fill) = hl
            .lookup_recovery(&ioc, Some("42"), MARKET_ID)
            .await
            .unwrap()
        else {
            panic!("IOC with unfilled remainder should resolve")
        };
        assert_eq!(fill.filled_qty, Decimal::ONE);
        assert_eq!(fill.avg_fill_price, None);
        partial["order"]["status"] = json!("canceled");
        partial["order"]["order"]["origSz"] = json!("1.5");
        *reply.lock().unwrap() = partial;
        assert!(
            hl.query_passive_terminal_urgent(&req, Some("42"))
                .await
                .is_err()
        );
        *reply.lock().unwrap() = filled();
        let terminal = hl
            .query_passive_terminal_urgent(&req, Some("42"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.status, VenueOrderStatus::Filled);
        assert_eq!(terminal.filled_qty, req.qty);
    }

    #[tokio::test]
    async fn pair_basis_hl_recovery_checks_oid_or_cloid_and_terminal_state() {
        let hl = port(|oid| {
            let mut result = filled();
            if oid == 42 {
                result["order"]["status"] = json!("canceled");
                result["order"]["order"]["sz"] = json!("1");
            } else {
                assert_eq!(oid, derive_hl_cloid(CID));
            }
            result
        })
        .await;
        let req = request(OrderTimeInForce::Ioc);
        for (oid, status, qty) in [
            (None, VenueOrderStatus::Filled, 2),
            (Some("42"), VenueOrderStatus::PartialFill, 1),
        ] {
            let RecoveryLookup::Terminal(result) =
                hl.lookup_recovery(&req, oid, MARKET_ID).await.unwrap()
            else {
                panic!("expected terminal order")
            };
            assert_eq!(result.client_order_id, CID);
            assert_eq!(result.exchange_order_id.as_deref(), Some("42"));
            assert_eq!(result.status, status);
            assert_eq!(result.filled_qty, Decimal::from(qty));
        }
    }

    #[tokio::test]
    async fn pair_basis_hl_recovery_rejects_mismatched_or_incomplete_evidence() {
        let reply = Arc::new(StdMutex::new(filled()));
        let hl = port({
            let reply = reply.clone();
            move |_| reply.lock().unwrap().clone()
        })
        .await;
        let req = request(OrderTimeInForce::Ioc);
        assert!(hl.lookup_recovery(&req, None, MARKET_ID + 1).await.is_err());
        for (field, value) in [
            ("coin", json!("io:TEST")),
            ("oid", json!(43)),
            ("cloid", json!(derive_hl_cloid("other"))),
            ("cloid", Value::Null),
            ("side", json!("A")),
            ("limitPx", json!("11")),
            ("origSz", json!("3")),
            ("origSz", Value::Null),
            ("sz", json!("3")),
        ] {
            let mut result = filled();
            result["order"]["order"][field] = value;
            *reply.lock().unwrap() = result;
            assert!(
                hl.lookup_recovery(&req, Some("42"), MARKET_ID)
                    .await
                    .is_err(),
                "{field}"
            );
        }
        let mut open = filled();
        open["order"]["status"] = json!("open");
        open["order"]["order"]["sz"] = json!("2");
        *reply.lock().unwrap() = open;
        assert_eq!(
            hl.lookup_recovery(&req, None, MARKET_ID).await.unwrap(),
            RecoveryLookup::Inconclusive
        );
        *reply.lock().unwrap() = json!({"status":"unrecognized"});
        assert!(hl.lookup_recovery(&req, None, MARKET_ID).await.is_err());
    }

    #[test]
    fn is_hl_cancel_already_terminal_rejects_arbitrary_errors_and_non_canceled_statuses() {
        assert!(is_hl_cancel_already_terminal(&ExecutionStatus::Canceled));
        for terminal_reason in [
            "Order was never placed, already canceled, or filled.",
            "Order already filled",
            "Already Canceled",
        ] {
            assert!(
                is_hl_cancel_already_terminal(&ExecutionStatus::Rejected {
                    reason: terminal_reason.to_owned(),
                }),
                "expected terminal for {terminal_reason}"
            );
        }
        for non_terminal in [
            ExecutionStatus::Rejected {
                reason: "rate limit exceeded".to_owned(),
            },
            ExecutionStatus::Rejected {
                reason: "invalid signature".to_owned(),
            },
            ExecutionStatus::Resting { order_id: 7 },
        ] {
            assert!(
                !is_hl_cancel_already_terminal(&non_terminal),
                "must not treat {non_terminal:?} as canceled"
            );
        }
    }
}
