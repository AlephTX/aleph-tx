use super::super::live_ops::{
    CanaryLoopOptions, HedgeOrderSpec, HedgeVerifyCtx, HedgeVerifyState, verify_rh_hedge_fill,
};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, due_books, test_dir, write_test_shm_file};
use crate::execution::ExecutionJournal;
use crate::order_budget::LighterStandardBudget;
use crate::runtime::live_gateway::{DirectLegGatewayBackend, LiveVenueGateway};
use crate::strategy::arcus_rh_turnover::{ArcusRhTurnoverEngine, HedgeDispatch, OrderSide};
use aleph_domain::{Clock, SystemClock};
use serde_json::json;
use std::fs;

#[tokio::test]
async fn rh_hedge_verification_clears_300ms_speed_bump_and_handles_zero_fill_ioc() {
    let clock = SystemClock;
    let dir = test_dir("rh_300ms_bump");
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
    cfg.hedge_delay_ms = 330;

    let fill_ts_us = now_us + 10_000;
    let srv_fill = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 1.0,
        advance_rh_tx_on_send: true,
        rh_send_tx_bump_ms: 300,
        arcus_fills: vec![json!({
            "tradeId": "tr-bump-1",
            "orderId": "oid-bump-1",
            "clientId": "a-0001-000000000001",
            "marketId": 1,
            "side": "BUY",
            "size": "1.0",
            "price": "99.99",
            "fee": "0",
            "role": "MAKER",
            "createdAt": fill_ts_us,
        })],
        ..Default::default()
    })
    .await;
    let api_fill = HttpFakeVenueApi::new(srv_fill.base_url.clone());

    let jpath = dir.join("j_a.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a, r) = due_books(1_400);
    let dispatch = engine.on_book(1_400, a, r).unwrap().hedge_dispatch.unwrap();
    let mut rh_budget = LighterStandardBudget::default();
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    let opts = CanaryLoopOptions::default();
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api_fill,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-test-fill".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap();
    }
    assert_eq!(engine.metrics().hedges_completed, 1);
    assert!((engine.metrics().rh_confirmed_pos - (-1.0)).abs() < 1e-9);
    {
        let st = srv_fill.state.lock().await;
        let active_polls = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("GET /api/v1/accountActiveOrders"))
            .count();
        assert_eq!(active_polls, 1);
    }

    let srv_zero = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.0,
        advance_rh_tx_on_send: false,
        rh_send_tx_bump_ms: 300,
        ..Default::default()
    })
    .await;
    let api_zero = HttpFakeVenueApi::new(srv_zero.base_url.clone());
    let mut engine_zero = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine_zero
        .on_passive_fill(2_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a2, r2) = due_books(2_400);
    let dispatch_zero = engine_zero
        .on_book(2_400, a2, r2)
        .unwrap()
        .hedge_dispatch
        .unwrap();
    let mut rh_budget_zero = LighterStandardBudget::default();
    let mut prev_pos_zero = 0.0;
    let mut prev_tx_zero = Some(100);
    let mut unverified_zero = false;
    let mut recheck_zero = None;
    let opts_zero = CanaryLoopOptions {
        hedge_verify_max_attempts: 2,
        hedge_verify_retry_ms: 20,
        ..Default::default()
    };
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api_zero,
            cfg: &cfg,
            rh_budget: &mut rh_budget_zero,
            engine: &mut engine_zero,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts_zero,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos_zero,
            prev_rh_tx_time: &mut prev_tx_zero,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_zero,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: dispatch_zero,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-test-zero".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap();
    }
    assert!(unverified_zero);
    assert_eq!(engine_zero.metrics().hedges_completed, 0);
    assert_eq!(engine_zero.metrics().orphan_retries, 1);

    let mut rh_budget_cap = LighterStandardBudget::default();
    rh_budget_cap.record_dispatch(clock.now_unix_ms(), 60);
    let mut engine_cap = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine_cap
        .on_passive_fill(3_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a3, r3) = due_books(3_400);
    let dispatch_cap = engine_cap
        .on_book(3_400, a3, r3)
        .unwrap()
        .hedge_dispatch
        .unwrap();
    let mut prev_pos_cap = 0.0;
    let mut prev_tx_cap = Some(100);
    let mut unverified_cap = false;
    let mut recheck_cap = None;
    let opts_cap = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        ..Default::default()
    };
    let err = {
        let mut hctx = HedgeVerifyCtx {
            api: &api_zero,
            cfg: &cfg,
            rh_budget: &mut rh_budget_cap,
            engine: &mut engine_cap,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts_cap,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos_cap,
            prev_rh_tx_time: &mut prev_tx_cap,
            rh_unverified_zero_fill_pending: &mut unverified_cap,
            rh_zero_fill_recheck_at_ms: &mut recheck_cap,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: dispatch_cap,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-test-cap".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap_err()
    };
    assert!(err.to_string().contains("hard-cap"), "{err}");
    assert!(engine_cap.is_halted());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rh_hedge_overfill_halts_instead_of_clamping() {
    let clock = SystemClock;
    let dir = test_dir("rh_overfill");
    let shm_path = dir.join("bbo.shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.hedge_delay_ms = 20;
    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        rh_fill_qty_on_send: 2.0,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a, r) = due_books(1_100);
    let dispatch = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
    let mut rh_budget = LighterStandardBudget::default();
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        ..Default::default()
    };
    let err = {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-overfill".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap_err()
    };
    assert!(err.to_string().contains("outside hedge bounds"), "{err}");
    assert!(engine.is_halted());
    assert!(prev_pos.abs() < 1e-12);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rh_retry_hedge_halts_on_late_fill_of_zero_fill_ioc() {
    let clock = SystemClock;
    let dir = test_dir("rh_late_fill");
    let shm_path = dir.join("bbo.shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.hedge_delay_ms = 20;
    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.0,
        advance_rh_tx_on_send: false,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a, r) = due_books(1_100);
    let first = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
    let mut rh_budget = LighterStandardBudget::default();
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 1,
        ..Default::default()
    };
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: first,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-first".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap();
    }
    assert_eq!(engine.metrics().orphan_retries, 1);
    assert!(unverified_zero);

    srv.state.lock().await.rh_pos = -1.0;
    let t_retry = clock.now_unix_ms() + cfg.hedge_delay_ms + 1;
    let (a, r) = due_books(t_retry);
    let retry = engine
        .on_book(t_retry, a, r)
        .unwrap()
        .hedge_dispatch
        .unwrap();
    assert!(retry.retry_attempt > 0);
    let sends_before = srv
        .state
        .lock()
        .await
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    let err = {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: retry,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-retry".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap_err()
    };
    assert!(err.to_string().contains("late fill"), "{err}");
    assert!(engine.is_halted());
    let sends_after = srv
        .state
        .lock()
        .await
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert_eq!(sends_after, sends_before);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rh_zero_fill_flag_blocks_opposite_side_new_hedge_and_advances_tx_time_on_precheck() {
    let clock = SystemClock;
    let dir = test_dir("rh_zero_opp_hedge");
    let shm_path = dir.join("bbo.shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.hedge_delay_ms = 20;

    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.0,
        advance_rh_tx_on_send: false,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
        .unwrap();
    let (a, r) = due_books(1_100);
    let h1 = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
    assert_eq!(h1.retry_attempt, 0);

    let mut rh_budget = LighterStandardBudget::default();
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 1,
        ..Default::default()
    };
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: h1,
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-z1".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap();
    }
    assert!(unverified_zero);
    assert!(recheck_at.is_some());

    {
        let mut s = srv.state.lock().await;
        s.rh_pos = -1.0;
        s.rh_tx_time = 110;
    }
    let sends_before = srv
        .state
        .lock()
        .await
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    let err = {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: HedgeDispatch {
                    hedge_id: 99,
                    side: OrderSide::Buy,
                    qty: 1.0,
                    limit_price: 100.06,
                    retry_attempt: 0,
                    ref_maker_px: 100.01,
                },
                qty: 1.0,
                px: 100.06,
                intent_id: "rh-opp-new".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap_err()
    };
    assert!(err.to_string().contains("late fill"), "{err}");
    assert!(engine.is_halted());
    let sends_after = srv
        .state
        .lock()
        .await
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert_eq!(sends_after, sends_before);

    let srv_b = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 115,
        rh_fill_qty_on_send: 1.0,
        advance_rh_tx_on_send: false,
        ..Default::default()
    })
    .await;
    let api_b = HttpFakeVenueApi::new(srv_b.base_url.clone());
    let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let mut prev_pos_b = 0.0;
    let mut prev_tx_b = Some(100);
    let mut unverified_b = true;
    let mut recheck_b = Some(1_000);
    let err_b = {
        let mut hctx = HedgeVerifyCtx {
            api: &api_b,
            cfg: &cfg,
            rh_budget: &mut rh_budget,
            engine: &mut engine_b,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos_b,
            prev_rh_tx_time: &mut prev_tx_b,
            rh_unverified_zero_fill_pending: &mut unverified_b,
            rh_zero_fill_recheck_at_ms: &mut recheck_b,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch: HedgeDispatch {
                    hedge_id: 2,
                    side: OrderSide::Sell,
                    qty: 1.0,
                    limit_price: 99.95,
                    retry_attempt: 1,
                    ref_maker_px: 100.01,
                },
                qty: 1.0,
                px: 99.95,
                intent_id: "rh-stale-precheck".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .unwrap_err()
    };
    assert!(err_b.to_string().contains("transaction_time"), "{err_b}");
    assert_eq!(prev_tx_b, Some(115));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fresh_flat_account_without_matching_rh_order_keeps_signed_coi_and_blocks_retry() {
    let clock = SystemClock;
    let dir = test_dir("rh_history_missing");
    let mut cfg = base_live_test_cfg(&dir, &dir.join("book"));
    cfg.hedge_delay_ms = 20;
    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        advance_rh_tx_on_send: true,
        omit_rh_order_history: true,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    let (a, r) = due_books(1_500);
    let dispatch = engine.on_book(1_500, a, r).unwrap().hedge_dispatch.unwrap();
    let mut budget = LighterStandardBudget::default();
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 1,
        ..Default::default()
    };
    let mut hctx = HedgeVerifyCtx {
        api: &api,
        cfg: &cfg,
        rh_budget: &mut budget,
        engine: &mut engine,
        journal: &mut journal,
        gateway: None::<&LiveVenueGateway<SystemClock>>,
        opts: &opts,
    };
    let mut hstate = HedgeVerifyState {
        prev_rh_pos: &mut 0.0,
        prev_rh_tx_time: &mut Some(100),
        rh_unverified_zero_fill_pending: &mut false,
        rh_zero_fill_recheck_at_ms: &mut None,
    };
    let err = verify_rh_hedge_fill(
        &mut hctx,
        HedgeOrderSpec {
            dispatch,
            qty: 1.0,
            px: 100.0,
            intent_id: "missing-rh".to_owned(),
        },
        &mut hstate,
        &clock,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("matching terminal order"));
    assert!(journal.is_unresolved("missing-rh"));
    assert_eq!(engine.metrics().orphan_retries, 0);
    let raw = fs::read_to_string(&cfg.journal_path).unwrap();
    assert!(raw.contains("signed_pre_send"));
    assert!(!raw.contains("intent_terminal"));
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn hedge_without_rpc_response_records_signing_but_no_wire_or_ack_sample() {
    use aleph_domain::{PipelineLatencyStage, VenueId};
    use std::sync::Arc;
    let clock = SystemClock;
    let dir = test_dir("rh_hedge_no_ack");
    let mut cfg = base_live_test_cfg(&dir, &dir.join("book"));
    cfg.hedge_delay_ms = 20;
    let api = HttpFakeVenueApi::new("http://127.0.0.1:0".into());
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    let (a, r) = due_books(1_500);
    let dispatch = engine.on_book(1_500, a, r).unwrap().hedge_dispatch.unwrap();
    let gateway =
        LiveVenueGateway::http_only(VenueId::ARCUS, clock, Arc::new(DirectLegGatewayBackend))
            .unwrap();
    let mut ctx = HedgeVerifyCtx {
        api: &api,
        cfg: &cfg,
        rh_budget: &mut LighterStandardBudget::default(),
        engine: &mut engine,
        journal: &mut journal,
        gateway: Some(&gateway),
        opts: &CanaryLoopOptions::default(),
    };
    let mut state = HedgeVerifyState {
        prev_rh_pos: &mut 0.0,
        prev_rh_tx_time: &mut None,
        rh_unverified_zero_fill_pending: &mut false,
        rh_zero_fill_recheck_at_ms: &mut None,
    };
    let res = verify_rh_hedge_fill(
        &mut ctx,
        HedgeOrderSpec {
            dispatch,
            qty: 1.0,
            px: 100.0,
            intent_id: "rh-wire-unknown".into(),
        },
        &mut state,
        &clock,
    )
    .await;
    assert!(res.is_err());
    let hist = gateway.latency_histogram();
    assert_eq!(hist.snapshot(PipelineLatencyStage::RiskToSigned).count, 1);
    assert_eq!(hist.snapshot(PipelineLatencyStage::SignedToWire).count, 0);
    assert_eq!(hist.snapshot(PipelineLatencyStage::DecisionToAck).count, 0);
    fs::remove_dir_all(dir).unwrap();
}
