use super::super::fills::{
    FillsCursorState, FillsSyncCtx, PollFillsReq, poll_arcus_fills_paginated,
};
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::{CanaryLoopOptions, LeaseRecoveryCtx, recover_cancel_lease};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::execution::ExecutionJournal;
use crate::order_budget::{IpReadBucketGuard, LighterStandardBudget};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, MakerPlaceSubmit, OrderSide,
    VenueBook,
};
use aleph_domain::{Clock, SystemClock, VirtualClock};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::time::Duration;

#[tokio::test]
async fn startup_loss_then_recovery_cannot_rearm_the_same_day_or_send_venue_writes() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("restart_loss");
    let shm_path = dir.join("bbo.shm");
    let book = Some((99.99, 100.01, 5.0, 5.0, clock.now_unix_ns()));
    write_test_shm_file(&shm_path, 1005, 7, 8, book, book);
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.daily_loss_limit_pct = 0.05;
    let day = crate::daily_loss::utc_day_from_ms(clock.now_unix_ms());
    DailyLossGuard::open(Some(cfg.daily_loss_state_path.clone()), 0.05, 500.0, day).unwrap();
    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 200.0,
        rh_equity: 200.0,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone());
    for balance in [200.0, 350.0] {
        server.state.lock().await.arcus_equity = balance;
        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(1),
                ..Default::default()
            },
            &clock,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("daily loss"), "{err:#}");
        ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap();
        assert!(
            server
                .state
                .lock()
                .await
                .seen_paths
                .iter()
                .all(|req| req.starts_with("GET "))
        );
    }
    DailyLossGuard::check_startup(&cfg.daily_loss_state_path, 0.05, 550.0, day + 1).unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_first_lease_receipt_blocks_restart_before_any_further_venue_request() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("first_lease_unknown");
    let shm_path = dir.join("bbo.shm");
    let book = Some((99.99, 100.01, 5.0, 5.0, clock.now_unix_ns()));
    write_test_shm_file(&shm_path, 1005, 7, 8, book, book);
    let cfg = base_live_test_cfg(&dir, &shm_path);
    let mut venue = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        ..Default::default()
    };
    venue
        .next_schedule_responses
        .push_back((200, json!({"unexpected":"receipt"})));
    let server = spawn_fake_venue(venue).await;
    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone());
    let run = || {
        run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(1),
                ..Default::default()
            },
            &clock,
        )
    };
    assert!(run().await.is_err());
    let after_first = server.state.lock().await.seen_paths.clone();
    let writes: Vec<_> = after_first
        .iter()
        .filter(|req| req.starts_with("POST "))
        .collect();
    assert_eq!(writes, ["POST /v1/scheduleCancel"]);
    assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
    let err = run().await.unwrap_err();
    assert!(err.to_string().contains("dirty journal"), "{err:#}");
    assert_eq!(server.state.lock().await.seen_paths, after_first);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn fake_venue_arcus_429_writes_shutdown_unverified_and_blocks_restart() {
    assert_eq!(
        replay_arcus_rate_limit().await,
        replay_arcus_rate_limit().await,
        "replaying the same 429 must reproduce the execution journal"
    );
}

async fn replay_arcus_rate_limit() -> String {
    let clock = VirtualClock::new(1_704_067_200_000); // 2024-01-01 UTC
    let dir = test_dir("arcus_429");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let cfg = base_live_test_cfg(&dir, &shm_path);

    let mut init = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        ..Default::default()
    };
    init.next_place_responses.push_back((
        429,
        json!({ "error": "rate_limited", "reason": "ip", "retryAfterMs": 10000 }),
    ));
    let server = spawn_fake_venue(init).await;
    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone());

    let err = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(5),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("expected 429 rate-limit error to halt canary");
    assert!(err.to_string().contains("429"), "err={err}");

    let journal_raw = fs::read_to_string(&cfg.journal_path).unwrap();
    assert!(
        journal_raw.contains("\"event\":\"shutdown_unverified\""),
        "expected ShutdownUnverified in journal:\n{journal_raw}"
    );
    let restart_err = ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap_err();
    assert!(
        restart_err.to_string().contains("dirty journal"),
        "restart_err={restart_err}"
    );
    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(&cfg.daily_loss_state_path).unwrap()).unwrap();
    assert_eq!(persisted["utc_day"], 738886); // Gregorian day from CE
    let prior_requests = server.state.lock().await.seen_paths.len();
    clock.advance_ms(86_400_000);
    let next_day_restart = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(1),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("a new UTC day must not clear unverified orders");
    assert!(next_day_restart.to_string().contains("dirty journal"));
    assert_eq!(server.state.lock().await.seen_paths.len(), prior_requests);
    assert_eq!(fs::read_to_string(&cfg.journal_path).unwrap(), journal_raw);
    let after_restart: serde_json::Value =
        serde_json::from_slice(&fs::read(&cfg.daily_loss_state_path).unwrap()).unwrap();
    assert_eq!(after_restart, persisted);
    let _ = fs::remove_dir_all(&dir);
    journal_raw
}

#[tokio::test]
async fn fake_venue_rh_429_and_405_write_shutdown_unverified_and_block_restart() {
    let clock = SystemClock;
    for status_code in [429_u16, 405_u16] {
        let dir = test_dir(&format!("rh_{status_code}"));
        let shm_path = dir.join("bbo.shm");
        let now_ns = clock.now_unix_ns();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;

        let fill_ts_us = now_ns / 1_000 + 100_000;
        let mut init = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            arcus_fills: vec![json!({
                "tradeId": "t-rh-rl",
                "orderId": "oid-a-0001-000000000001",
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
        };
        init.next_rh_send_tx.push_back((
            status_code,
            json!({ "error": format!("HTTP {status_code} rate limited") }),
        ));
        let server = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(server.base_url.clone());

        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 0,
                max_ticks: Some(20),
                ..Default::default()
            },
            &clock,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains(&status_code.to_string()),
            "err={err}"
        );
        let st = server.state.lock().await;
        assert_eq!(st.rh_bbo_calls, 0, "RH REST BBO must NEVER be called");
        drop(st);
        let journal_raw = fs::read_to_string(&cfg.journal_path).unwrap();
        assert!(
            journal_raw.contains("\"event\":\"shutdown_unverified\""),
            "expected ShutdownUnverified in journal:\n{journal_raw}"
        );
        let restart_err = ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap_err();
        assert!(
            restart_err.to_string().contains("dirty journal"),
            "restart_err={restart_err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn fake_venue_cancel_lease_recovery_requires_empty_orders_and_reconciles_slots() {
    let clock = SystemClock;
    let dir = test_dir("lease_recovery");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let cfg = base_live_test_cfg(&dir, &shm_path);

    let init_dirty = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        arcus_open_orders: vec![json!({
            "orderId": "stuck-1",
            "clientId": "a-0001-000000000001",
            "marketId": 1,
            "side": "BUY",
            "status": "OPEN",
            "price": "99.98",
            "originalSize": "1.0",
            "remainingSize": "1.0",
            "updatedAt": now_ns / 1_000,
        })],
        ..Default::default()
    };
    let srv_dirty = spawn_fake_venue(init_dirty).await;
    let api_dirty = HttpFakeVenueApi::new(srv_dirty.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut rh_budget = LighterStandardBudget::default();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut daily_loss =
        DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 500.0, utc_day_now()).unwrap();
    let mut cursor = FillsCursorState::default();
    let mut prev_tx = Some(100);
    let mut obs_eq = 500.0;
    let mut pnl_ref = 0.0;

    let mut lctx_dirty = LeaseRecoveryCtx {
        api: &api_dirty,
        cfg: &cfg,
        ip_bucket: &mut ip_bucket,
        rh_budget: &mut rh_budget,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        daily_loss: &mut daily_loss,
        cursor: &mut cursor,
        prev_rh_tx_time: &mut prev_tx,
        observed_dual_eq: &mut obs_eq,
        pnl_at_last_refresh: &mut pnl_ref,
    };
    let Err(err) = recover_cancel_lease(&mut lctx_dirty, &clock).await else {
        panic!("expected CancelLease recovery to reject non-empty openOrders");
    };
    assert!(err.to_string().contains("open order"), "err={err}");

    let init_clean = FakeVenueState {
        arcus_equity: 255.0,
        rh_equity: 245.0,
        arcus_pos: 0.5,
        rh_pos: -0.5,
        rh_tx_time: 120,
        arcus_order_history: vec![json!({
            "orderId": "synthetic-clean-order", "clientId": "a-0001-000000000001",
            "marketId": 1, "side": "BUY", "status": "CANCELED", "price": "99.98",
            "originalSize": "1", "remainingSize": "1", "updatedAt": clock.now_unix_ms() * 1000
        })],
        ..Default::default()
    };
    let srv_clean = spawn_fake_venue(init_clean).await;
    let api_clean = HttpFakeVenueApi::new(srv_clean.base_url.clone());
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: "a-0001-000000000001".to_owned(),
        intent_id: "a-0001-000000000001".to_owned(),
        price: 99.98,
        qty: 1.0,
        now_ms: 1_000,
    });
    engine
        .on_book(
            10_000,
            VenueBook {
                bid_px: 99.98,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 10_000,
                receipt_ms: 10_000,
            },
            VenueBook {
                bid_px: 99.99,
                ask_px: 100.01,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 10_000,
                receipt_ms: 10_000,
            },
        )
        .unwrap();
    assert!(engine.arc_worst_case_bounds().0 > 0.0);

    let mut lctx_clean = LeaseRecoveryCtx {
        api: &api_clean,
        cfg: &cfg,
        ip_bucket: &mut ip_bucket,
        rh_budget: &mut rh_budget,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        daily_loss: &mut daily_loss,
        cursor: &mut cursor,
        prev_rh_tx_time: &mut prev_tx,
        observed_dual_eq: &mut obs_eq,
        pnl_at_last_refresh: &mut pnl_ref,
    };
    let lease = recover_cancel_lease(&mut lctx_clean, &clock).await.unwrap();
    assert!(lease.allows_new_exposure(clock_to_monotonic_instant(&clock)));
    assert!(oms.is_empty());
    assert!((engine.metrics().arc_confirmed_pos - 0.5).abs() < 1e-9);
    assert!((engine.metrics().rh_confirmed_pos - (-0.5)).abs() < 1e-9);
    assert!((engine.arc_worst_case_bounds().0 - 0.5).abs() < 1e-9);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fake_venue_202_cancel_order_not_found_stays_pending_until_open_and_disarms() {
    let clock = SystemClock;
    let dir = test_dir("202_onf_disarm");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let cfg = base_live_test_cfg(&dir, &shm_path);

    let mut init = FakeVenueState {
        publish_maker_cancel_proofs: true,
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        ..Default::default()
    };
    init.next_cancel_responses
        .push_back((400, json!({ "error": "ORDER_NOT_FOUND" })));
    init.next_cancel_responses
        .push_back((200, json!({ "status": "canceled" })));
    init.arcus_order_lookup.insert(
        "oid-a-0001-000000000001".to_owned(),
        vec![
            (404, json!({ "error": "not found" })),
            (
                200,
                json!({
                    "orderId": "oid-a-0001-000000000001",
                    "clientId": "a-0001-000000000001",
                    "marketId": 1,
                    "side": "BUY",
                    "status": "OPEN",
                    "price": "99.98",
                    "originalSize": "1.0",
                    "remainingSize": "1.0",
                    "updatedAt": now_ns / 1_000,
                }),
            ),
        ],
    );
    let server = spawn_fake_venue(init).await;
    let api = HttpFakeVenueApi::new(server.base_url.clone());

    let shm_clone = shm_path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        write_test_shm_file(
            &shm_clone,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, 1_000_000)),
            Some((99.99, 100.01, 5.0, 5.0, 1_000_000)),
        );
    });

    run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(8),
            ..Default::default()
        },
        &clock,
    )
    .await
    .unwrap();

    let st = server.state.lock().await;
    assert!(st.arm_calls >= 1);
    assert_eq!(st.disarm_calls, 1, "clean shutdown must disarm CancelLease");
    drop(st);
    ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap();

    let init_fail_disarm = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        fail_disarm: true,
        ..Default::default()
    };
    let srv_fail = spawn_fake_venue(init_fail_disarm).await;
    let api_fail = HttpFakeVenueApi::new(srv_fail.base_url.clone());
    let err = run_canary_live_with_api(
        &cfg,
        true,
        &api_fail,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(1),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("expected disarm failure to fail shutdown");
    assert!(err.to_string().contains("disarm"), "err={err}");
    assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fake_venue_daily_loss_uses_unified_equity_and_rh_hedge_verifies_watermark() {
    let clock = SystemClock;
    let dir = test_dir("rh_watermark");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.hedge_delay_ms = 20;

    let fill_ts_us = now_ns / 1_000 + 100_000;
    let init_stale_wm = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 500,
        advance_rh_tx_on_send: false,
        rh_fill_qty_on_send: 1.0,
        arcus_fills: vec![json!({
            "tradeId": "t-wm-1",
            "orderId": "oid-1",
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
    };
    let srv_wm = spawn_fake_venue(init_stale_wm).await;
    let api_wm = HttpFakeVenueApi::new(srv_wm.base_url.clone());
    let err_wm = run_canary_live_with_api(
        &cfg,
        true,
        &api_wm,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 0,
            hedge_verify_max_attempts: 2,
            hedge_verify_retry_ms: 10,
            max_ticks: Some(15),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("expected stale RH transaction_time watermark to fail closed");
    assert!(
        err_wm.to_string().contains("transaction_time"),
        "err={err_wm}"
    );
    assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
    let _ = fs::remove_dir_all(&dir);

    let dir2 = test_dir("unified_daily_loss");
    let shm_path2 = dir2.join("bbo.shm");
    write_test_shm_file(
        &shm_path2,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let cfg2 = base_live_test_cfg(&dir2, &shm_path2);
    let init_dl = FakeVenueState {
        arcus_equity: 200.0,
        rh_equity: 200.0,
        rh_tx_time: 100,
        ..Default::default()
    };
    let srv_dl = spawn_fake_venue(init_dl).await;
    let api_dl = HttpFakeVenueApi::new(srv_dl.base_url.clone());
    let st_clone = srv_dl.state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut s = st_clone.lock().await;
        s.rh_equity = 170.0;
    });

    let err_dl = run_canary_live_with_api(
        &cfg2,
        true,
        &api_dl,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            valuation_refresh_interval_ms: 20,
            max_ticks: Some(20),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("expected unified daily loss breach to halt canary");
    assert!(
        err_dl.to_string().contains("daily loss limit"),
        "err={err_dl}"
    );
    let dl_raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg2.daily_loss_state_path).unwrap()).unwrap();
    assert!((dl_raw["start_equity"].as_f64().unwrap() - 400.0).abs() < 1e-6);
    assert_eq!(dl_raw["breached"], true);
    let _ = fs::remove_dir_all(&dir2);
}

#[tokio::test]
async fn fake_venue_sliding_cursor_paginates_over_50_fills() {
    let clock = SystemClock;
    let dir = test_dir("paginated_fills");
    let jpath = dir.join("journal.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let cfg = ArcusRhTurnoverConfig::default();
    let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut ip_bucket = IpReadBucketGuard::default();

    let base_ts = 1_700_000_000_000_000_u64;
    let mut fills = Vec::new();
    for i in 0..1_030_u64 {
        let market_id = if i < 1_000 { 99 } else { 1 };
        fills.push(json!({
            "tradeId": format!("tr-{i:03}"),
            "orderId": "oid-1",
            "clientId": "a-0001-000000000001",
            "marketId": market_id,
            "side": "BUY",
            "size": "0.01",
            "price": "100.0",
            "fee": "0",
            "role": "MAKER",
            "createdAt": base_ts + i * 1_000,
        }));
    }
    let server = spawn_fake_venue(FakeVenueState {
        arcus_fills: fills,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(server.base_url.clone());

    let mut cursor = FillsCursorState {
        seen_trade_ids: HashSet::new(),
        last_fill_ts_us: base_ts,
        last_fills_poll_ms: 0,
    };
    let mut fctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut ip_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    poll_arcus_fills_paginated(
        &mut fctx,
        1_700_000_100_000,
        PollFillsReq {
            force_poll: false,
            min_interval_ms: 1_000,
            from_us_override: None,
        },
        &clock,
    )
    .await
    .unwrap();

    assert_eq!(
        cursor.seen_trade_ids.len(),
        30,
        "must paginate beyond the 1,000-fill page limit"
    );
    assert_eq!(engine.metrics().passive_fills, 30);
    assert!((engine.metrics().arc_confirmed_pos - 0.30).abs() < 1e-9);
    assert_eq!(cursor.last_fill_ts_us, base_ts + 1_029 * 1_000);
    let st = server.state.lock().await;
    let fills_req_count = st
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("GET /v1/fills"))
        .count();
    assert_eq!(
        fills_req_count, 2,
        "must issue 2 paginated /v1/fills requests"
    );
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}
