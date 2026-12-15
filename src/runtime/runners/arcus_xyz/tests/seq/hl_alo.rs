use super::*;
use crate::exchanges::hyperliquid::{HyperliquidPrivateWsEvent, LocatedOrder, OpenOrder, UserFill};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::runners::arcus_xyz::live_exec_hl_alo::should_use_hl_alo;
use crate::runtime::runners::arcus_xyz::live_exec_pair::PairOrderMeta;
use crate::runtime::runners::arcus_xyz::live_exec_seq::execute_sequential_hl_first;
use crate::runtime::runners::arcus_xyz::pegs::PegSnapshot;
use crate::runtime::runners::entropy_lighter::ws_state::SharedHlPrivateWs;
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::mpsc;

fn make_alo_entry_meta(journal: &BasisJournal, val: &Valuation) -> PairOrderMeta {
    PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        timed_out: false,
        q: Decimal::ONE,
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: format!("alo-{}", val.sampled_ms),
        kind: "entry_pair",
        arc_px: d("100.1"),
        arc_side: ArcusSide::Buy,
        arc_touch: val.arc.ask_px,
        hl_touch: val.hl.bbo.bid,
        xyz_limit_px: d("100.0"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: false,
            hedge_leg_is_buy: true,
            hedge_fee_bps: 2.25,
            avoided_arcus_taker_on_hedge: false,
            rationale: "test_hl_alo".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00003,
        eval_now_ms: val.sampled_ms,
        lease_ok: false,
    }
}

#[derive(Default)]
struct AloMockState {
    hl_pos: Decimal,
    arc_pos: Decimal,
    hl_open_oid: Option<(u64, String)>,
    hl_orders: BTreeMap<String, Value>,
    hl_info_counts: BTreeMap<String, usize>,
    hl_last_tif: Option<String>,
    hl_last_px: Option<Decimal>,
    hl_cancel_fast: Option<bool>,
    hl_reject_post_only: bool,
    hl_race_fill_on_cancel: Option<Decimal>,
    arc_placed: Vec<(bool, bool, Decimal)>,
    arc_orders: Vec<Value>,
    arc_fills: Vec<Value>,
}

async fn spawn_alo_servers(
    cfg: &ArcusXyzBasisConfig,
    mock: Arc<Mutex<AloMockState>>,
    arc_bid: Decimal,
    arc_ask: Decimal,
    hl_bid: Decimal,
    hl_ask: Decimal,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    String,
    tokio::task::JoinHandle<()>,
) {
    let seq = Arc::new(AtomicU64::new(1));
    let arc_sym = cfg.arcus_symbol.clone();
    let m_arc = Arc::clone(&mock);
    let seq_arc = Arc::clone(&seq);
    let arc_fut = spawn_mock_json(move |path, body| {
        let ep = path.split('?').next().unwrap_or(path);
        let now_us = SystemClock.now_unix_ms().saturating_mul(1_000);
        match ep {
            "/v1/placeOrder" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let cid = v["clientId"].as_str().unwrap().to_owned();
                let is_buy = v["orderSide"].as_str().unwrap() == "BUY";
                let ro = v["reduceOnly"].as_bool().unwrap();
                let qty = d(v["quantity"].as_str().unwrap());
                let px = d(v["price"].as_str().unwrap());
                let fill_px = if is_buy { arc_ask } else { arc_bid };
                let idx = seq_arc.fetch_add(1, Ordering::Relaxed);
                let oid = format!("arc-alo-ord-{idx}");
                let mut g = m_arc.lock().unwrap();
                g.arc_placed.push((is_buy, ro, qty));
                g.arc_pos = if is_buy { g.arc_pos + qty } else { g.arc_pos - qty };
                g.arc_orders.push(json!({
                    "orderId": oid, "clientId": cid, "marketId": 7,
                    "side": if is_buy { "BUY" } else { "SELL" }, "status": "FILLED",
                    "price": px.normalize().to_string(), "originalSize": qty.normalize().to_string(),
                    "remainingSize": "0", "createdAt": now_us, "updatedAt": now_us,
                }));
                g.arc_fills.push(json!({
                    "tradeId": format!("arc-alo-fill-{idx}"), "orderId": format!("arc-alo-ord-{idx}"),
                    "clientId": v["clientId"], "marketId": 7,
                    "side": if is_buy { "BUY" } else { "SELL" },
                    "size": qty.normalize().to_string(), "price": fill_px.normalize().to_string(),
                    "fee": "0.01", "role": "TAKER", "createdAt": now_us,
                }));
                (
                    202,
                    "Accepted",
                    json!({"status": "ACCEPTED", "orderId": format!("arc-alo-ord-{idx}"), "clientId": v["clientId"]}).to_string(),
                )
            }
            p if p.starts_with("/v1/order/") => {
                let oid = p.trim_start_matches("/v1/order/");
                let g = m_arc.lock().unwrap();
                match g.arc_orders.iter().find(|o| o["orderId"].as_str() == Some(oid)) {
                    Some(ord) => (200, "OK", ord.to_string()),
                    None => (404, "Not Found", "{}".to_owned()),
                }
            }
            "/v1/openOrders" => (200, "OK", json!({"orders": []}).to_string()),
            "/v1/orders" => (
                200,
                "OK",
                json!({"orders": m_arc.lock().unwrap().arc_orders}).to_string(),
            ),
            "/v1/fills" => (
                200,
                "OK",
                json!({"fills": m_arc.lock().unwrap().arc_fills}).to_string(),
            ),
            "/v1/account" => (
                200,
                "OK",
                json!({
                    "accountIndex": 0, "address": ACCOUNT_ADDR,
                    "netQuoteBalance": "1000", "equity": "1000", "freeCollateral": "1000", "sequenceNumber": 1
                })
                .to_string(),
            ),
            "/v1/positions" => {
                let pos = m_arc.lock().unwrap().arc_pos;
                let mut positions = BTreeMap::new();
                if !pos.is_zero() {
                    positions.insert(
                        "7".to_owned(),
                        json!({
                            "marketId": 7, "marketDisplayName": arc_sym,
                            "side": if pos > Decimal::ZERO { "LONG" } else { "SHORT" },
                            "size": pos.normalize().to_string(),
                        }),
                    );
                }
                (200, "OK", json!({"positions": positions}).to_string())
            }
            p if p.starts_with("/v1/bbo/") => (
                200,
                "OK",
                json!({
                    "bestBid": {"price": arc_bid.to_string(), "size": "5"},
                    "bestAsk": {"price": arc_ask.to_string(), "size": "5"},
                    "lastSequenceId": 1, "globalSequenceId": 1, "timestamp": now_us,
                })
                .to_string(),
            ),
            other => panic!("unexpected Arcus endpoint: {other}"),
        }
    });

    let hl_coin = cfg.hl_coin.clone();
    let m_hl = Arc::clone(&mock);
    let hl_fut = spawn_mock_json(move |path, body| {
        let now_ms = SystemClock.now_unix_ms();
        match path.split('?').next().unwrap_or(path) {
            "/info" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let req_type = v["type"].as_str().unwrap_or("");
                *m_hl
                    .lock()
                    .unwrap()
                    .hl_info_counts
                    .entry(req_type.to_owned())
                    .or_insert(0) += 1;
                match req_type {
                    "clearinghouseState" => {
                        let g = m_hl.lock().unwrap();
                        let pos = if v["dex"].as_str().unwrap_or("") == "xyz" {
                            g.hl_pos
                        } else {
                            Decimal::ZERO
                        };
                        (200, "OK", hl_state_json(&hl_coin, pos, now_ms))
                    }
                    "openOrders" => {
                        let g = m_hl.lock().unwrap();
                        let rows: Vec<Value> = g
                            .hl_open_oid
                            .as_ref()
                            .map(|(oid, cloid)| {
                                vec![json!({
                                    "coin": hl_coin, "side": "A", "limitPx": hl_ask.to_string(),
                                    "sz": "1", "oid": oid, "timestamp": now_ms, "cloid": cloid
                                })]
                            })
                            .unwrap_or_default();
                        (200, "OK", json!(rows).to_string())
                    }
                    "l2Book" => (
                        200,
                        "OK",
                        json!({
                            "coin": hl_coin, "time": now_ms,
                            "levels": [
                                [{"px": hl_bid.to_string(), "sz": "5", "n": 1}],
                                [{"px": hl_ask.to_string(), "sz": "5", "n": 1}],
                            ]
                        })
                        .to_string(),
                    ),
                    "orderStatus" => {
                        let key = v["oid"]
                            .as_str()
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| v["oid"].to_string());
                        let g = m_hl.lock().unwrap();
                        match g.hl_orders.get(&key) {
                            Some(ord) => (
                                200,
                                "OK",
                                json!({"status": "order", "order": ord}).to_string(),
                            ),
                            None => (200, "OK", json!({"status": "unknownOid"}).to_string()),
                        }
                    }
                    other => panic!("unexpected HL /info query: {other}"),
                }
            }
            "/exchange" => {
                let v: Value = serde_json::from_str(body).unwrap();
                let kind = v["action"]["type"].as_str().unwrap_or("");
                if kind == "cancelByCloid" {
                    let mut g = m_hl.lock().unwrap();
                    g.hl_cancel_fast = v["action"]["f"].as_bool();
                    let cloid = v["action"]["cancels"][0]["cloid"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    let oid = g.hl_open_oid.take().map_or(9001, |(o, _)| o);
                    let race_fill = g.hl_race_fill_on_cancel.unwrap_or(Decimal::ZERO);
                    if race_fill > Decimal::ZERO {
                        g.hl_pos -= race_fill;
                    }
                    let rem = (Decimal::ONE - race_fill).max(Decimal::ZERO);
                    g.hl_orders.insert(
                        cloid.clone(),
                        json!({
                            "order": {
                                "coin": hl_coin, "side": "A",
                                "limitPx": hl_ask.to_string(),
                                "sz": rem.normalize().to_string(),
                                "oid": oid, "timestamp": now_ms, "cloid": cloid,
                                "origSz": "1",
                            },
                            "status": if rem.is_zero() { "filled" } else { "canceled" },
                            "statusTimestamp": now_ms,
                        }),
                    );
                    return (
                        200,
                        "OK",
                        json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}})
                            .to_string(),
                    );
                }
                let ord = &v["action"]["orders"][0];
                let is_buy = ord["b"].as_bool().unwrap();
                let qty = d(ord["s"].as_str().unwrap());
                let cloid = ord["c"].as_str().unwrap().to_owned();
                let tif = ord["t"]["limit"]["tif"].as_str().unwrap().to_owned();
                let px = d(ord["p"].as_str().unwrap());
                let mut g = m_hl.lock().unwrap();
                g.hl_last_tif = Some(tif);
                g.hl_last_px = Some(px);
                if g.hl_reject_post_only {
                    return (
                        200,
                        "OK",
                        json!({
                            "status": "ok",
                            "response": {"type": "order", "data": {"statuses": [{
                                "error": "Post only order would have immediately matched, bbo was 100.2@100.3. asset=100000"
                            }]}}
                        })
                        .to_string(),
                    );
                }
                let oid = 9001_u64;
                g.hl_open_oid = Some((oid, cloid.clone()));
                g.hl_orders.insert(
                    cloid.clone(),
                    json!({
                        "order": {
                            "coin": hl_coin, "side": if is_buy { "B" } else { "A" },
                            "limitPx": px.normalize().to_string(),
                            "sz": qty.normalize().to_string(),
                            "oid": oid, "timestamp": now_ms, "cloid": cloid,
                            "origSz": qty.normalize().to_string(),
                        },
                        "status": "open",
                        "statusTimestamp": now_ms,
                    }),
                );
                (
                    200,
                    "OK",
                    json!({
                        "status": "ok",
                        "response": {"type": "order", "data": {"statuses": [{
                            "resting": {"oid": oid}
                        }]}}
                    })
                    .to_string(),
                )
            }
            other => panic!("unexpected HL endpoint: {other}"),
        }
    });
    let ((au, at), (hu, ht)) = tokio::join!(arc_fut, hl_fut);
    (au, at, hu, ht)
}

#[tokio::test]
async fn hl_alo_resting_fills_via_ws_then_hedges_on_arcus_with_zero_extra_hl_order_status() {
    let root = std::env::temp_dir().join(format!("hl_alo_ws_fill_{}", uuid::Uuid::new_v4()));
    let mock = Arc::new(Mutex::new(AloMockState::default()));
    let mut base_cfg = example_cfg();
    base_cfg.hl_coin = "xyz:ANT".into();
    let (arc_url, arc_task, hl_url, hl_task) = spawn_alo_servers(
        &base_cfg,
        Arc::clone(&mock),
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    )
    .await;

    let (mut cfg, mut handles, journal, gateway, mut state, val) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    );
    cfg.live_peg_sources_enabled = false;
    cfg.oneleg_recovery.first_leg_override = Some(BasisVenue::Hyperliquid);
    cfg.oneleg_recovery.hl_leg1_passive_wait_ms = 2_000;
    cfg.oneleg_recovery.max_recovery_loss_bps = 25.0;

    let (ws_tx, ws_rx) = mpsc::channel(16);
    let ws = SharedHlPrivateWs::from_rx_for_test(ws_rx, &cfg.hl_coin);
    ws_tx
        .send(HyperliquidPrivateWsEvent::Ready {
            connection_epoch: 1,
        })
        .await
        .unwrap();
    while !ws.is_ready() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    handles.hl_private_ws = Some(ws);

    let mock_bg = Arc::clone(&mock);
    let hl_coin = cfg.hl_coin.clone();
    let ws_pusher = tokio::spawn(async move {
        let cloid = loop {
            if let Some((_, c)) = mock_bg.lock().unwrap().hl_open_oid.clone() {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let fill_ms = SystemClock.now_unix_ms();
        {
            let mut g = mock_bg.lock().unwrap();
            g.hl_open_oid = None;
            g.hl_pos = -Decimal::ONE;
            g.hl_orders.insert(
                cloid.clone(),
                json!({
                    "order": {
                        "coin": hl_coin, "side": "A", "limitPx": "100.2",
                        "sz": "0", "oid": 9001, "timestamp": fill_ms, "cloid": cloid, "origSz": "1",
                    },
                    "status": "filled",
                    "statusTimestamp": fill_ms,
                }),
            );
        }
        ws_tx
            .send(HyperliquidPrivateWsEvent::UserFills {
                connection_epoch: 1,
                is_snapshot: false,
                fills: vec![UserFill {
                    coin: hl_coin.clone(),
                    px: "100.2".into(),
                    sz: "1".into(),
                    side: "A".into(),
                    time: fill_ms,
                    oid: 9001,
                    tid: 1,
                    fee: "0.003".into(),
                    fee_token: Some("USDC".into()),
                    crossed: false,
                    cloid: Some(cloid.clone()),
                    closed_pnl: None,
                }],
            })
            .await
            .unwrap();
        ws_tx
            .send(HyperliquidPrivateWsEvent::OrderUpdate {
                connection_epoch: 1,
                is_snapshot: false,
                orders: vec![LocatedOrder {
                    order: OpenOrder {
                        coin: hl_coin,
                        side: "A".into(),
                        limit_px: "100.2".into(),
                        sz: "0".into(),
                        oid: 9001,
                        timestamp: fill_ms,
                        cloid: Some(cloid),
                        original_size: Some("1".into()),
                    },
                    status: "filled".into(),
                    status_timestamp: fill_ms,
                }],
            })
            .await
            .unwrap();
    });

    let (_peg_tx, peg_rx) = tokio::sync::watch::channel(PegSnapshot::default());
    let ctx = LiveStaticCtx {
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        pegs: peg_rx,
        clock: &SystemClock,
        shutdown_done: AtomicBool::new(false),
    };
    let latch = ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let panic_flag = AtomicBool::new(false);
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &panic_flag,
    };

    let meta = make_alo_entry_meta(&journal, &val);
    execute_sequential_hl_first(&ctx, &mut state, &val, &meta, &probe)
        .await
        .unwrap();
    ws_pusher.await.unwrap();

    let g = mock.lock().unwrap();
    assert_eq!(g.hl_last_tif.as_deref(), Some("Alo"));
    assert_eq!(g.hl_last_px, Some(d("100.2")));
    assert_eq!(g.arc_placed, vec![(true, false, Decimal::ONE)]);
    assert_eq!(g.hl_info_counts.get("orderStatus").copied().unwrap_or(0), 0);
    assert_eq!(
        g.hl_info_counts
            .get("metaAndAssetCtxs")
            .copied()
            .unwrap_or(0),
        0
    );
    assert_eq!(state.engine.inv_arc(), Decimal::ONE);
    assert_eq!(state.engine.inv_xyz(), -Decimal::ONE);
    assert_eq!(journal.unresolved_count(), 0);

    arc_task.abort();
    hl_task.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hl_alo_ttl_expiry_sends_fast_cancel_and_settles_zero_fill() {
    let root = std::env::temp_dir().join(format!("hl_alo_ttl_{}", uuid::Uuid::new_v4()));
    let mock = Arc::new(Mutex::new(AloMockState::default()));
    let mut base_cfg = example_cfg();
    base_cfg.hl_coin = "xyz:ANT".into();
    let (arc_url, arc_task, hl_url, hl_task) = spawn_alo_servers(
        &base_cfg,
        Arc::clone(&mock),
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    )
    .await;

    let (mut cfg, handles, journal, gateway, mut state, val) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    );
    cfg.live_peg_sources_enabled = false;
    cfg.oneleg_recovery.first_leg_override = Some(BasisVenue::Hyperliquid);
    cfg.oneleg_recovery.hl_leg1_passive_wait_ms = 120;

    let (_peg_tx, peg_rx) = tokio::sync::watch::channel(PegSnapshot::default());
    let ctx = LiveStaticCtx {
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        pegs: peg_rx,
        clock: &SystemClock,
        shutdown_done: AtomicBool::new(false),
    };
    let latch = ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let panic_flag = AtomicBool::new(false);
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &panic_flag,
    };

    let meta = make_alo_entry_meta(&journal, &val);
    execute_sequential_hl_first(&ctx, &mut state, &val, &meta, &probe)
        .await
        .unwrap();

    let g = mock.lock().unwrap();
    assert_eq!(g.hl_last_tif.as_deref(), Some("Alo"));
    assert_eq!(g.hl_cancel_fast, Some(true));
    assert!(g.arc_placed.is_empty());
    assert_eq!(state.engine.inv_arc(), Decimal::ZERO);
    assert_eq!(state.engine.inv_xyz(), Decimal::ZERO);
    assert_eq!(journal.unresolved_count(), 0);

    arc_task.abort();
    hl_task.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hl_alo_cancel_race_partial_fill_immediately_hedges_exact_qty_on_arcus() {
    let root = std::env::temp_dir().join(format!("hl_alo_race_{}", uuid::Uuid::new_v4()));
    let mock = Arc::new(Mutex::new(AloMockState {
        hl_race_fill_on_cancel: Some(d("0.6")),
        ..Default::default()
    }));
    let mut base_cfg = example_cfg();
    base_cfg.hl_coin = "xyz:ANT".into();
    let (arc_url, arc_task, hl_url, hl_task) = spawn_alo_servers(
        &base_cfg,
        Arc::clone(&mock),
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    )
    .await;

    let (mut cfg, handles, journal, gateway, mut state, val) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    );
    cfg.live_peg_sources_enabled = false;
    cfg.oneleg_recovery.first_leg_override = Some(BasisVenue::Hyperliquid);
    cfg.oneleg_recovery.hl_leg1_passive_wait_ms = 100;
    cfg.oneleg_recovery.max_recovery_loss_bps = 25.0;

    let (_peg_tx, peg_rx) = tokio::sync::watch::channel(PegSnapshot::default());
    let ctx = LiveStaticCtx {
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        pegs: peg_rx,
        clock: &SystemClock,
        shutdown_done: AtomicBool::new(false),
    };
    let latch = ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let panic_flag = AtomicBool::new(false);
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &panic_flag,
    };

    let meta = make_alo_entry_meta(&journal, &val);
    execute_sequential_hl_first(&ctx, &mut state, &val, &meta, &probe)
        .await
        .unwrap();

    let g = mock.lock().unwrap();
    assert_eq!(g.hl_cancel_fast, Some(true));
    assert_eq!(g.arc_placed, vec![(true, false, d("0.6"))]);
    assert_eq!(state.engine.inv_arc(), d("0.6"));
    assert_eq!(state.engine.inv_xyz(), d("-0.6"));
    assert_eq!(journal.unresolved_count(), 0);

    arc_task.abort();
    hl_task.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hl_alo_shutdown_latch_cancels_early_and_post_only_reject_settles_cleanly() {
    let root = std::env::temp_dir().join(format!("hl_alo_sd_{}", uuid::Uuid::new_v4()));
    let mock = Arc::new(Mutex::new(AloMockState::default()));
    let mut base_cfg = example_cfg();
    base_cfg.hl_coin = "xyz:ANT".into();
    let (arc_url, arc_task, hl_url, hl_task) = spawn_alo_servers(
        &base_cfg,
        Arc::clone(&mock),
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    )
    .await;

    let (mut cfg, handles, journal, gateway, mut state, mut val) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("99.9"),
        d("100.0"),
        d("100.1"),
        d("100.2"),
    );
    cfg.live_peg_sources_enabled = false;
    cfg.oneleg_recovery.first_leg_override = Some(BasisVenue::Hyperliquid);
    cfg.oneleg_recovery.hl_leg1_passive_wait_ms = 5_000;
    cfg.oneleg_recovery.hl_leg1_passive_exit_enabled = true;
    cfg.exit_bp = 4.0;

    let (_peg_tx, peg_rx) = tokio::sync::watch::channel(PegSnapshot::default());
    let ctx = LiveStaticCtx {
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        pegs: peg_rx,
        clock: &SystemClock,
        shutdown_done: AtomicBool::new(false),
    };
    // Buy HL at 100.1 vs Sell Arcus at 99.9 = -20 bp < exit_bp(4) -> IOC fallback.
    assert!(!should_use_hl_alo(&ctx, &val, true, true, false));
    // Sell HL at 100.2 vs Buy Arcus at 100.0 = +20 bp >= exit_bp(4) -> ALO enabled.
    assert!(should_use_hl_alo(&ctx, &val, false, true, false));
    // Timed-out exit ALWAYS forces IOC even when passive edge >= exit_bp(4).
    assert!(!should_use_hl_alo(&ctx, &val, false, true, true));

    // Exit-only mode: entries stay IOC, non-timed-out exits stay ALO.
    let mut exit_only_cfg = cfg.clone();
    exit_only_cfg.oneleg_recovery.hl_leg1_passive_entry_enabled = false;
    let exit_only_ctx = LiveStaticCtx {
        handles: ctx.handles,
        cfg: &exit_only_cfg,
        journal: ctx.journal,
        exposure_ledger: Arc::clone(&ctx.exposure_ledger),
        telemetry: ctx.telemetry,
        session_start_equity: ctx.session_start_equity,
        gateway: ctx.gateway,
        pegs: ctx.pegs.clone(),
        clock: ctx.clock,
        shutdown_done: AtomicBool::new(false),
    };
    assert!(!should_use_hl_alo(&exit_only_ctx, &val, true, false, false));
    assert!(should_use_hl_alo(&exit_only_ctx, &val, false, true, false));

    let latch = ShutdownLatch::new();
    let latch_bg = latch.clone();
    let mock_bg = Arc::clone(&mock);
    let trigger = tokio::spawn(async move {
        while mock_bg.lock().unwrap().hl_open_oid.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        latch_bg.trigger();
    });
    let sig = Arc::new(Mutex::new("SIGTERM"));
    let panic_flag = AtomicBool::new(false);
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &panic_flag,
    };

    let t0 = tokio::time::Instant::now();
    let meta = make_alo_entry_meta(&journal, &val);
    execute_sequential_hl_first(&ctx, &mut state, &val, &meta, &probe)
        .await
        .unwrap();
    trigger.await.unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "shutdown latch should interrupt 5s ALO wait immediately"
    );
    assert_eq!(mock.lock().unwrap().hl_cancel_fast, Some(true));
    assert_eq!(journal.unresolved_count(), 0);

    // Post-Only immediate reject settles cleanly without orphan.
    mock.lock().unwrap().hl_reject_post_only = true;
    mock.lock().unwrap().hl_last_tif = None;
    refresh_valuation_clock(&mut val);
    let latch2 = ShutdownLatch::new();
    let probe2 = ShutdownSignalProbe {
        latch: &latch2,
        signal_name: &sig,
        panic_flag: &panic_flag,
    };
    let meta2 = make_alo_entry_meta(&journal, &val);
    execute_sequential_hl_first(&ctx, &mut state, &val, &meta2, &probe2)
        .await
        .unwrap();
    assert_eq!(mock.lock().unwrap().hl_last_tif.as_deref(), Some("Alo"));
    assert!(mock.lock().unwrap().arc_placed.is_empty());
    assert_eq!(journal.unresolved_count(), 0);
    arc_task.abort();
    hl_task.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shared_hl_private_ws_wildcard_caches_multiple_portfolio_coins() {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let ws = SharedHlPrivateWs::from_rx_for_test(rx, "*");
    let mk = |coin: &str, oid: u64, cloid: &str| LocatedOrder {
        order: OpenOrder {
            coin: coin.into(),
            side: "B".into(),
            limit_px: "100".into(),
            sz: "0".into(),
            oid,
            timestamp: 1_700_000_000_000,
            original_size: Some("1".into()),
            cloid: Some(cloid.into()),
        },
        status: "filled".into(),
        status_timestamp: 1_700_000_000_010,
    };
    let _ = tx
        .send(HyperliquidPrivateWsEvent::Ready {
            connection_epoch: 1,
        })
        .await;
    let _ = tx
        .send(HyperliquidPrivateWsEvent::OrderUpdate {
            connection_epoch: 1,
            is_snapshot: false,
            orders: vec![mk("xyz:MU", 11, "c-mu"), mk("xyz:NVDA", 22, "c-nvda")],
        })
        .await;
    for _ in 0..50 {
        if ws.lookup_order("c-nvda", 22).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ws.lookup_order("c-mu", 11).unwrap().order.coin, "xyz:MU");
    let nvda = ws.lookup_order("c-nvda", 22).unwrap();
    assert_eq!(nvda.order.coin, "xyz:NVDA");
}
