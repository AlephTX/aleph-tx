use super::super::FILLS_BACKFILL_MAX_WEIGHT;
use super::super::fills::FillsCursorState;
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::{CanaryLoopOptions, LeaseRecoveryCtx, recover_cancel_lease};
use super::super::reconcile::verify_canceled_makers;
use super::super::venues::ensure_rh_standard_account;
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::execution::ExecutionJournal;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, IpReadBucketGuard,
    LighterStandardBudget,
};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine,
};
use aleph_domain::{Clock, MonotonicNs, VirtualClock};
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

#[derive(Clone)]
struct CountingVirtualClock {
    inner: VirtualClock,
    unix_ms_reads: Arc<AtomicUsize>,
    unix_ms_notify: Arc<Notify>,
}

impl CountingVirtualClock {
    fn new(inner: VirtualClock) -> Self {
        Self {
            inner,
            unix_ms_reads: Arc::new(AtomicUsize::new(0)),
            unix_ms_notify: Arc::new(Notify::new()),
        }
    }
}

impl Clock for CountingVirtualClock {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        self.inner.now_monotonic_ns()
    }

    fn now_unix_ns(&self) -> u64 {
        self.inner.now_unix_ns()
    }

    fn now_unix_ms(&self) -> u64 {
        self.unix_ms_reads.fetch_add(1, Ordering::SeqCst);
        self.unix_ms_notify.notify_waiters();
        self.inner.now_unix_ms()
    }
}

#[tokio::test]
async fn cancel_lease_recovery_waits_for_ip_budget_then_backfills_completely() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("cl_fills_wait");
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
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 120,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::with_clock(srv.base_url.clone(), clock.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut rh_budget = LighterStandardBudget::default();
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut daily_loss = DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        500.0,
        utc_day_from_ms(clock.now_unix_ms()),
    )
    .unwrap();
    let mut cursor = FillsCursorState::default();
    let mut prev_tx = Some(100);
    let mut obs_eq = 500.0;
    let mut pnl_ref = 0.0;

    let mut ip_bucket = IpReadBucketGuard::default();
    let start_ms = clock.now_unix_ms();
    let drain = ip_bucket.capacity() - FILLS_BACKFILL_MAX_WEIGHT - ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
        + ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE
        + 25;
    assert!(ip_bucket.try_acquire(start_ms, drain).is_allowed());
    let probe_clock = CountingVirtualClock::new(clock.clone());
    let started_ns = clock.now_monotonic_ns().0;
    let wall_started = Instant::now();
    let srv_state = srv.state.clone();
    let adv_clock = clock.clone();
    let unix_ms_reads = probe_clock.unix_ms_reads.clone();
    let unix_ms_notify = probe_clock.unix_ms_notify.clone();
    let clock_driver = tokio::spawn(async move {
        // Causally wait until `/v1/openOrders` completed AND `mandatory_fills_backfill`
        // performed its pre-sleep `clock.now_unix_ms()` check (4th `now_unix_ms` read in
        // `recover_cancel_lease`), eliminating any wall-clock race under loaded CI.
        loop {
            let notified = unix_ms_notify.notified();
            if srv_state.lock().await.open_orders_reads >= 1
                && unix_ms_reads.load(Ordering::SeqCst) >= 4
            {
                break;
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        // Step 1: advance only +500ms (still underfunded) and prove `/v1/fills` stays blocked.
        tokio::time::sleep(Duration::from_millis(250)).await;
        adv_clock.advance_ms(500);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !srv_state
                .lock()
                .await
                .seen_paths
                .iter()
                .any(|p| p.starts_with("GET /v1/fills")),
            "mandatory_fills_backfill must stay blocked on IP budget after +500ms"
        );
        // Step 2: reach +1_000ms so the post-sleep bucket check succeeds when the 1s wait ends.
        adv_clock.advance_ms(500);
    });
    let lease = {
        let mut lctx = LeaseRecoveryCtx {
            api: &api,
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
        recover_cancel_lease(&mut lctx, &probe_clock)
            .await
            .expect("recovery completes once the bucket can fund a full backfill")
    };
    clock_driver.await.expect("clock_driver assertions passed");
    assert!(lease.allows_new_exposure(clock_to_monotonic_instant(&clock)));
    let elapsed = Duration::from_nanos(clock.now_monotonic_ns().0.saturating_sub(started_ns));
    assert!(
        elapsed >= Duration::from_millis(1_000),
        "virtual clock must advance full budget window"
    );
    assert!(
        wall_started.elapsed() >= Duration::from_millis(900),
        "mandatory_fills_backfill must actually wait for IP budget refill"
    );
    let fills_calls = srv
        .state
        .lock()
        .await
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("GET /v1/fills"))
        .count();
    assert_eq!(fills_calls, 1);

    let mut slow_bucket = IpReadBucketGuard::new(1_500, 1, 10_000, 5).unwrap();
    assert!(
        slow_bucket
            .try_acquire(clock.now_unix_ms(), 1_480)
            .is_allowed()
    );
    let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let started_b_ns = clock.now_monotonic_ns().0;
    let wall_started_b = Instant::now();
    let mut lctx_b = LeaseRecoveryCtx {
        api: &api,
        cfg: &cfg,
        ip_bucket: &mut slow_bucket,
        rh_budget: &mut rh_budget,
        engine: &mut engine_b,
        oms: &mut oms,
        journal: &mut journal,
        daily_loss: &mut daily_loss,
        cursor: &mut cursor,
        prev_rh_tx_time: &mut prev_tx,
        observed_dual_eq: &mut obs_eq,
        pnl_at_last_refresh: &mut pnl_ref,
    };
    let Err(err) = recover_cancel_lease(&mut lctx_b, &clock).await else {
        panic!("an unrecoverable IP budget must fail CancelLease recovery closed");
    };
    assert!(
        err.to_string().contains("to fund a fills backfill"),
        "err={err}"
    );
    assert!(engine_b.is_halted());
    let elapsed_b = Duration::from_nanos(clock.now_monotonic_ns().0.saturating_sub(started_b_ns));
    assert!(elapsed_b < Duration::from_millis(500));
    assert!(wall_started_b.elapsed() < Duration::from_millis(500));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancel_lease_recovery_polls_async_cancels_and_halts_on_unhedged_net() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("cl_async_net");
    let shm_path = dir.join("bbo.shm");
    let cfg = base_live_test_cfg(&dir, &shm_path);
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut rh_budget = LighterStandardBudget::default();
    let mut daily_loss = DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        500.0,
        utc_day_from_ms(clock.now_unix_ms()),
    )
    .unwrap();
    let mut cursor = FillsCursorState::default();
    let mut prev_tx = Some(100);
    let (mut obs_eq, mut pnl_ref) = (500.0, 0.0);
    let resting = json!({
        "orderId": "slow-1", "clientId": "a-0001-000000000001", "marketId": 1,
        "side": "BUY", "status": "OPEN", "price": "99.98", "originalSize": "1.0",
        "remainingSize": "1.0", "updatedAt": 1,
    });

    let srv = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 120,
        arcus_open_orders: vec![resting],
        clear_open_orders_after_reads: Some(1),
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::with_clock(srv.base_url.clone(), clock.clone());
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut ip_bucket = IpReadBucketGuard::default();
    let lease = {
        let mut lctx = LeaseRecoveryCtx {
            api: &api,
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
        recover_cancel_lease(&mut lctx, &clock)
            .await
            .expect("asynchronous cancel completes on the second read")
    };
    assert!(lease.allows_new_exposure(clock_to_monotonic_instant(&clock)));
    assert_eq!(srv.state.lock().await.open_orders_reads, 2);

    let srv_b = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 130,
        arcus_pos: 0.5,
        rh_pos: 0.0,
        ..Default::default()
    })
    .await;
    let api_b = HttpFakeVenueApi::with_clock(srv_b.base_url.clone(), clock.clone());
    let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    let mut ip_bucket_b = IpReadBucketGuard::default();
    let mut lctx_b = LeaseRecoveryCtx {
        api: &api_b,
        cfg: &cfg,
        ip_bucket: &mut ip_bucket_b,
        rh_budget: &mut rh_budget,
        engine: &mut engine_b,
        oms: &mut oms,
        journal: &mut journal,
        daily_loss: &mut daily_loss,
        cursor: &mut cursor,
        prev_rh_tx_time: &mut prev_tx,
        observed_dual_eq: &mut obs_eq,
        pnl_at_last_refresh: &mut pnl_ref,
    };
    let Err(err) = recover_cancel_lease(&mut lctx_b, &clock).await else {
        panic!("an unhedged venue net position must halt CancelLease recovery");
    };
    assert!(err.to_string().contains("unhedged"), "err={err}");
    assert!(engine_b.is_halted());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_startup_refuses_non_standard_or_unknown_rh_account_type() {
    let clock = VirtualClock::new(1_704_067_200_000);
    for (label, account_type) in [("premium", json!(1)), ("missing", serde_json::Value::Null)] {
        let dir = test_dir(&format!("rh_account_type_{label}"));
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
        let server = spawn_fake_venue(FakeVenueState {
            rh_account_type: Some(account_type),
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            ..Default::default()
        })
        .await;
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
        .expect_err("non-Standard RH account must refuse live startup");
        assert!(
            err.to_string().contains("account_type"),
            "{label}: err={err}"
        );
        assert_eq!(
            server.state.lock().await.cancel_all_calls,
            0,
            "{label}: startup rejection before entering live loop must not issue account-wide arcus_cancel_all"
        );
        let _ = fs::remove_dir_all(&dir);
    }
    let cfg = ArcusRhTurnoverConfig::default();
    assert!(ensure_rh_standard_account(Some(0), &cfg).is_ok());
}

#[tokio::test]
async fn verify_canceled_makers_retries_transient_lag_and_fails_closed_when_still_open() {
    use super::super::fills::FillsSyncCtx;
    use crate::strategy::arcus_rh_turnover::{MakerPlaceSubmit, OrderSide};

    let clock = VirtualClock::new(1_704_067_200_000);
    for (tag, lag_until_canceled, expect_ok) in
        [("lag_recovers", true, true), ("stays_open", false, false)]
    {
        let dir = test_dir(&format!("verify_canceled_{tag}"));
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
        let cid = "a-0001-000000000001";
        let oid = "oid-lag-1";
        let open_row = json!({
            "orderId": oid, "clientId": cid, "marketId": 1, "side": "BUY",
            "status": "OPEN", "price": "100.0", "originalSize": "1.0",
            "remainingSize": "1.0", "updatedAt": 1
        });
        let canceled_row = json!({
            "orderId": oid, "clientId": cid, "marketId": 1, "side": "BUY",
            "status": "CANCELED", "price": "100.0", "originalSize": "1.0",
            "remainingSize": "1.0", "updatedAt": 2
        });
        let mut init = FakeVenueState::default();
        init.arcus_order_lookup.insert(
            oid.to_owned(),
            if lag_until_canceled {
                vec![(200, open_row), (200, canceled_row)]
            } else {
                vec![(200, open_row)]
            },
        );
        let srv = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::with_clock(srv.base_url.clone(), clock.clone());

        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let rec = crate::strategy::arcus_rh_turnover::turnover_intent_open_record(
            crate::strategy::arcus_rh_turnover::TurnoverIntentOpenInput {
                intent_id: cid,
                venue: "arcus",
                market_id: 1,
                kind: "arcus_alo_maker",
                side: OrderSide::Buy,
                qty: 1.0,
                price: 100.0,
                journal_ms: 1_000,
            },
        )
        .unwrap();
        journal.append(&rec).unwrap();

        let mut oms = ArcusMakerOms::new();
        oms.on_place_submit(MakerPlaceSubmit {
            order_seq: 1,
            side: OrderSide::Buy,
            client_id: cid.to_owned(),
            intent_id: cid.to_owned(),
            price: 100.0,
            qty: 1.0,
            now_ms: 1_000,
        });
        oms.on_place_receipt(1, 200, Some(oid.to_owned()), "OPEN");

        let mut ip_bucket = IpReadBucketGuard::default();
        let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
        let mut cursor = FillsCursorState {
            last_fill_ts_us: 1_700_000_000_000_000,
            ..Default::default()
        };
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        let res = verify_canceled_makers(&mut fctx, 2_000_000, &clock).await;
        assert_eq!(res.is_ok(), expect_ok, "{tag}: res={res:?}");
        if expect_ok {
            assert!(oms.is_empty());
            assert_eq!(journal.unresolved_count(), 0);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
