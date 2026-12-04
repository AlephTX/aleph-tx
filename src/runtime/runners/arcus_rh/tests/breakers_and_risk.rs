use super::super::fills::{
    FillsCursorState, FillsSyncCtx, mandatory_fills_backfill, try_nonblocking_cost_breaker_eval,
};
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::{CanaryLoopOptions, PretradeRiskParams, pretrade_risk_input};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, drained_ip_bucket, due_books, test_dir, write_test_shm_file};
use crate::execution::{
    DefensiveMode, ExecutionJournal, PreTradeRiskPipeline, RiskBlockReason, RiskVerdict,
};
use crate::order_budget::IpReadBucketGuard;
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverEngine, HaltReason, OrderSide,
};
use aleph_domain::{Clock, SystemClock};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::fs;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn mandatory_fills_backfill_recalculates_real_fill_cost_breaker() {
    let clock = SystemClock;
    let dir = test_dir("reconciled_cost_breaker");
    let shm_path = dir.join("bbo_shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.arcus_maker_fee_bps = 0.0;
    cfg.max_cost_per_million_usd = 5.0;
    cfg.min_cost_breaker_volume_usd = 100.0;

    let now_us = clock.now_unix_ms() * 1_000;
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        arcus_fills: vec![json!({
            "tradeId": "tr-cb-1",
            "orderId": "oid-cb-1",
            "clientId": "a-0001-000000000001",
            "marketId": 1,
            "side": "BUY",
            "size": "2.0",
            "price": "100.0",
            "fee": "0.05",
            "role": "MAKER",
            "createdAt": now_us,
        })],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut cursor = FillsCursorState::default();

    let mut fctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut ip_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    mandatory_fills_backfill(&mut fctx, &clock, "cost-breaker-test")
        .await
        .unwrap();

    assert!((engine.arcus_fees_usd() - 0.05).abs() < 1e-9);
    let cost = engine
        .evaluate_reconciled_cost_breaker(
            clock.now_unix_ms(),
            engine.metrics().arcus_volume_usd,
            engine.arcus_fees_usd(),
        )
        .unwrap()
        .unwrap();
    assert!((cost - 250.0).abs() < 1e-6, "got {cost}");
    assert_eq!(
        engine.halt_reason(),
        Some(HaltReason::CostPerMillionBreached)
    );
    assert!(!engine.metrics().rh_fees_reconciled);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn nonblocking_60s_cost_breaker_defers_without_sleeping_on_low_budget_or_pending_hedge() {
    let clock = SystemClock;
    let dir = test_dir("nonblocking_cost_breaker");
    let shm_path = dir.join("bbo.shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.arcus_maker_fee_bps = 0.0;
    cfg.max_cost_per_million_usd = 5.0;
    cfg.min_cost_breaker_volume_usd = 100.0;

    let now_ms = clock.now_unix_ms() - 1_000;
    let now_us = now_ms * 1_000;
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        arcus_fills: vec![json!({
            "tradeId": "tr-nb-1",
            "orderId": "oid-nb-1",
            "clientId": "a-0001-000000000001",
            "marketId": 1,
            "side": "BUY",
            "size": "2.0",
            "price": "100.0",
            "fee": "0.05",
            "role": "MAKER",
            "createdAt": now_us,
        })],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut cursor = FillsCursorState::default();
    let mut last_cb_ms = 0_u64;

    let mut low_bucket = drained_ip_bucket(5, now_ms);
    let t0_ns = clock.now_monotonic_ns().0;
    let ran_low = {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut low_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        try_nonblocking_cost_breaker_eval(&mut fctx, &mut last_cb_ms, now_ms, &clock)
            .await
            .unwrap()
    };
    assert!(!ran_low);
    let elapsed_ns = clock.now_monotonic_ns().0.saturating_sub(t0_ns);
    assert!(Duration::from_nanos(elapsed_ns) < Duration::from_millis(100));
    assert_eq!(last_cb_ms, 0);

    let mut full_bucket = IpReadBucketGuard::default();
    engine
        .on_passive_fill_with_actual_fee(now_ms, OrderSide::Buy, None, 1.0, 100.0, Some(0.0))
        .unwrap();
    assert!(engine.pending_hedge_net_qty().abs() > 0.5);
    let ran_pending = {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut full_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        try_nonblocking_cost_breaker_eval(&mut fctx, &mut last_cb_ms, now_ms + 1, &clock)
            .await
            .unwrap()
    };
    assert!(!ran_pending);
    assert_eq!(last_cb_ms, 0);

    let (arc_b, rh_b) = due_books(now_ms + 2);
    let step = engine.on_book(now_ms + 2, arc_b, rh_b).unwrap();
    let d = step.hedge_dispatch.unwrap();
    engine
        .on_hedge_complete(now_ms + 10, d.hedge_id, 1.0, 100.0, false)
        .unwrap();
    let ran_ok = {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut full_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        try_nonblocking_cost_breaker_eval(&mut fctx, &mut last_cb_ms, now_ms + 20, &clock)
            .await
            .unwrap()
    };
    assert!(ran_ok);
    assert!(last_cb_ms > 0);
    assert!(!engine.metrics().rh_fees_reconciled);
    assert_eq!(
        engine.halt_reason(),
        Some(HaltReason::CostPerMillionBreached)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cost_breaker_freshness_halts_after_stale_window_despite_deferrals() {
    let dir = test_dir("cost_breaker_stale");
    let shm_path = dir.join("bbo_shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.cost_breaker_eval_interval_ms = 60_000;
    cfg.max_cost_breaker_stale_ms = 180_000;
    assert!(cfg.validate().is_ok());
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    let base = 1_000_000_u64;
    assert!(!engine.enforce_cost_breaker_freshness(base + 180_000, base));
    assert!(!engine.is_halted());
    engine
        .evaluate_reconciled_cost_breaker(base + 170_000, 0.0, 0.0)
        .unwrap();
    assert!(!engine.enforce_cost_breaker_freshness(base + 349_000, base));
    assert!(engine.enforce_cost_breaker_freshness(base + 350_001, base));
    assert_eq!(engine.halt_reason(), Some(HaltReason::CostBreakerStale));

    let mut bad = cfg;
    bad.max_cost_breaker_stale_ms = bad.cost_breaker_eval_interval_ms - 1;
    assert!(bad.validate().is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cost_breaker_stale_hedges_pending_fill_and_cancels_before_halting() {
    let clock = SystemClock;
    let dir = test_dir("cost_breaker_stale_hedges_pending");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    let now_us = now_ns / 1_000;
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );

    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.cost_breaker_eval_interval_ms = 60;
    cfg.max_cost_breaker_stale_ms = 60;
    cfg.poll_interval_ms = 500;
    cfg.hedge_delay_ms = 300;
    cfg.validate_live_canary(true).unwrap();

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.25,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let st_for_ws = server.state.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());

    let ws_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-stale" })
                    .to_string()
                    .into(),
            ))
            .await;
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let ack = match v["channel"].as_str().unwrap_or("") {
                    "orders" => json!({
                        "type": "subscribed", "channel": "orders",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                    }),
                    "userFills" => json!({
                        "type": "subscribed", "channel": "userFills",
                        "contents": { "isSnapshot": true, "fills": [] }
                    }),
                    "positions" => json!({
                        "type": "subscribed", "channel": "positions",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                    }),
                    _ => json!({
                        "type": "subscribed", "channel": "account",
                        "contents": {
                            "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                            "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                        }
                    }),
                };
                let _ = ws.send(Message::Text(ack.to_string().into())).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_pos = 0.25;
        }
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-stale-pending",
                        "orderId": "oid-stale-1",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "size": "0.25",
                        "price": "99.99",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": now_us + 120_000,
                        "sequenceNumber": 101
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    });

    let api = HttpFakeVenueApi::new(server.base_url.clone());
    let err = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 5_000,
            hedge_verify_initial_delay_ms: Some(0),
            hedge_verify_max_attempts: 2,
            hedge_verify_retry_ms: 5,
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("stale breaker must halt after dispatching the pending RH hedge");
    let _ = ws_task.await;
    assert!(err.to_string().contains("CostBreakerStale"), "{err}");

    let st = server.state.lock().await;
    let send_tx_count = st
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert_eq!(send_tx_count, 1);
    assert!((st.rh_pos + 0.25).abs() < 1e-9);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn outer_daily_loss_breach_hedges_pending_fill_before_halting() {
    let clock = SystemClock;
    let dir = test_dir("outer_daily_loss_hedges_pending");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    let now_us = now_ns / 1_000;
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );

    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.poll_interval_ms = 500;
    cfg.hedge_delay_ms = 300;
    cfg.validate_live_canary(true).unwrap();

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.25,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let st_for_ws = server.state.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());

    let ws_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-dl" })
                    .to_string()
                    .into(),
            ))
            .await;
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let ack = match v["channel"].as_str().unwrap_or("") {
                    "orders" => json!({
                        "type": "subscribed", "channel": "orders",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                    }),
                    "userFills" => json!({
                        "type": "subscribed", "channel": "userFills",
                        "contents": { "isSnapshot": true, "fills": [] }
                    }),
                    "positions" => json!({
                        "type": "subscribed", "channel": "positions",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                    }),
                    _ => json!({
                        "type": "subscribed", "channel": "account",
                        "contents": {
                            "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                            "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                        }
                    }),
                };
                let _ = ws.send(Message::Text(ack.to_string().into())).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_pos = 0.25;
            s.rh_equity = 200.0;
        }
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-dl-pending",
                        "orderId": "oid-dl-1",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "size": "0.25",
                        "price": "99.99",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": now_us + 120_000,
                        "sequenceNumber": 101
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    });

    let api = HttpFakeVenueApi::new(server.base_url.clone());
    let err = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 5_000,
            hedge_verify_initial_delay_ms: Some(0),
            hedge_verify_max_attempts: 2,
            hedge_verify_retry_ms: 5,
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            valuation_refresh_interval_ms: 20,
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("daily loss breach must halt after dispatching the pending RH hedge");
    let _ = ws_task.await;
    assert!(err.to_string().contains("daily loss limit"), "{err}");
    let dl_raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg.daily_loss_state_path).unwrap()).unwrap();
    assert_eq!(dl_raw["breached"], true);

    let st = server.state.lock().await;
    let send_tx_count = st
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert_eq!(send_tx_count, 1);
    assert!((st.rh_pos + 0.25).abs() < 1e-9);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pretrade_pipeline_blocks_entries_and_always_admits_reducing_orders() {
    let dir = test_dir("pretrade_pipeline");
    let shm_path = dir.join("bbo.shm");
    let cfg = base_live_test_cfg(&dir, &shm_path);
    let max_inv = cfg.max_inventory_usd;
    let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
    let mut pipe = PreTradeRiskPipeline::new(max_inv).unwrap();
    let px = 100.0;
    let eval = |pipe: &mut PreTradeRiskPipeline,
                engine: &ArcusRhTurnoverEngine,
                reducing: bool,
                t_ms: u64,
                dl: bool,
                dms: bool,
                budget: bool,
                ws: bool| {
        let input = pretrade_risk_input(
            engine,
            &PretradeRiskParams {
                is_reducing: reducing,
                side: OrderSide::Buy,
                price: px,
                since_start_ns: u64::try_from(Duration::from_millis(t_ms).as_nanos())
                    .unwrap_or(u64::MAX),
                daily_loss_breached: dl,
                dms_valid: dms,
                rate_budget_allowed: budget,
                ws_recovery_active: ws,
            },
            pipe,
        );
        pipe.evaluate(&input)
    };

    assert!(eval(&mut pipe, &engine, false, 1, false, true, true, false).is_allowed());
    assert_eq!(
        eval(&mut pipe, &engine, false, 2, true, true, true, false),
        RiskVerdict::Blocked(RiskBlockReason::DailyLossBreached)
    );
    assert_eq!(
        eval(&mut pipe, &engine, false, 3, false, false, true, false),
        RiskVerdict::Blocked(RiskBlockReason::DmsInvalid)
    );
    assert_eq!(
        eval(&mut pipe, &engine, false, 4, false, true, false, false),
        RiskVerdict::Blocked(RiskBlockReason::RateBudgetBlocked)
    );
    assert_eq!(
        eval(&mut pipe, &engine, false, 5, false, true, true, true),
        RiskVerdict::Blocked(RiskBlockReason::DefensiveModeActive(
            DefensiveMode::ReduceOnly
        ))
    );
    assert!(eval(&mut pipe, &engine, false, 6, false, true, true, false).is_allowed());

    let over_qty = (max_inv / px) + 1.0;
    engine
        .reconcile_positions(1_000, over_qty, -over_qty)
        .unwrap();
    assert_eq!(
        eval(&mut pipe, &engine, false, 7, false, true, true, false),
        RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
    );

    assert!(eval(&mut pipe, &engine, true, 8, true, false, false, true).is_allowed());
    assert_eq!(
        eval(&mut pipe, &engine, false, 1, false, true, true, false),
        RiskVerdict::Blocked(RiskBlockReason::ClockRegression)
    );
    assert!(eval(&mut pipe, &engine, true, 9, false, true, true, false).is_allowed());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shutdown_keeps_maker_reserved_and_lease_armed_when_fills_or_terminal_proof_is_missing() {
    use super::super::live_ops::perform_clean_shutdown;
    use crate::strategy::arcus_rh_turnover::{MakerPlaceSubmit, turnover_intent_open_record};
    let clock = SystemClock;
    for failed_fills in [true, false] {
        let dir = test_dir("shutdown_unverified_maker");
        let cfg = base_live_test_cfg(&dir, &dir.join("books"));
        let srv = spawn_fake_venue(FakeVenueState {
            next_fills_status: failed_fills.then(|| (503, json!({"error":"transient"}))),
            rh_tx_time: 100,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let id = "a-0001-000000000001";
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 1,
            side: OrderSide::Buy,
            client_id: id.into(),
            intent_id: id.into(),
            price: 100.0,
            qty: 1.0,
            now_ms: clock.now_unix_ms(),
        });
        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        journal
            .write_session_start(
                "arcus_rh",
                "turnover",
                "synthetic",
                aleph_domain::JournalNs(1),
            )
            .unwrap();
        journal
            .append(
                &turnover_intent_open_record(
                    crate::strategy::arcus_rh_turnover::TurnoverIntentOpenInput {
                        intent_id: id,
                        venue: "arcus",
                        kind: "maker",
                        side: OrderSide::Buy,
                        qty: 1.0,
                        price: 100.0,
                        market_id: 1,
                        journal_ms: clock.now_unix_ms(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut cursor = FillsCursorState::default();
        let mut ctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        let err = perform_clean_shutdown(&mut ctx, &cfg, &clock, "synthetic")
            .await
            .unwrap_err();
        if failed_fills {
            assert!(format!("{err:#}").contains("503"), "{err:#}");
        } else {
            assert!(
                err.to_string().contains("without terminal evidence"),
                "{err:#}"
            );
        }
        assert!(journal.is_unresolved(id));
        assert!(oms.total_reserved_qty() > rust_decimal::Decimal::ZERO);
        assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
        assert_eq!(srv.state.lock().await.disarm_calls, 0);
        let _ = fs::remove_dir_all(dir);
    }
}
