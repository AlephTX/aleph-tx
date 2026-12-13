use super::*;

async fn run_session(
    cfg: &LighterQueueMmConfig,
    api: &MockVenueApi,
    start_ms: u64,
    steps: VecDeque<ScriptedStep>,
    seconds: u64,
) -> Result<serde_json::Value> {
    let clock = ManualClock::new(start_ms);
    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    run_canary_live_with_api(
        cfg,
        api,
        &mut ticks,
        &mut journal,
        ShutdownLatch::new(),
        Some(seconds),
        &clock,
        false,
    )
    .await
}

const START: u64 = 1_800_000_000_000;

async fn one_tick_shutdown(
    cfg: &LighterQueueMmConfig,
    api: &MockVenueApi,
) -> Result<serde_json::Value> {
    let steps = VecDeque::from([(1100, 690.0, 690.2, None)]);
    run_session(cfg, api, START, steps, 1).await
}

async fn disturbed_shutdown(reads: (usize, usize), snap: PrivateDrainSnapshot) {
    let dir = temp_dir("shutdown_disturbed");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    let fills = snap.new_fills.len();
    api.state.lock().drain_after_reads = Some((reads, snap));
    let result = one_tick_shutdown(&cfg, &api).await;
    assert!(result.is_err(), "shutdown ignored new evidence");
    assert!(api.state.lock().drain_after_reads.is_none());
    let log = std::fs::read_to_string(&cfg.journal_path).expect("read journal");
    assert!(!log.contains("\"event\":\"clean_shutdown\""));
    assert!(log.contains("\"event\":\"shutdown_unverified\""));
    assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
    let telemetry =
        std::fs::read_to_string(cfg.telemetry_path.expect("telemetry")).expect("read telemetry");
    assert_eq!(telemetry.matches("\"event\":\"fill\"").count(), fills);
    let _ = std::fs::remove_dir_all(dir);
}

fn late_fill() -> PrivateDrainSnapshot {
    PrivateDrainSnapshot {
        ws_ready: true,
        new_fills: vec![QueueFillEvent {
            trade_id: 42,
            coi: None,
            side: QuoteSide::Bid,
            price: 690.0,
            size: 0.02,
            fee_usd: 0.0,
            timestamp_ms: START + 1_100,
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn shutdown_consumes_fill_buffered_by_order_count() {
    disturbed_shutdown((3, 2), late_fill()).await;
}

#[tokio::test]
async fn shutdown_consumes_fill_during_final_position_read() {
    disturbed_shutdown((3, 3), late_fill()).await;
}

#[tokio::test]
async fn shutdown_rejects_disconnect_even_after_reconnect() {
    for ready in [true, false] {
        disturbed_shutdown(
            (3, 3),
            PrivateDrainSnapshot {
                ws_ready: ready,
                stream_lost_events: 1,
                ..Default::default()
            },
        )
        .await;
    }
}

#[tokio::test]
async fn shutdown_new_active_order_invalidates_earlier_zero() {
    disturbed_shutdown(
        (3, 3),
        PrivateDrainSnapshot {
            ws_ready: true,
            active_orders: vec![QueueActiveOrder {
                coi: 77,
                order_index: 42,
                remaining_qty: 0.02,
            }],
            ..Default::default()
        },
    )
    .await;
}

#[tokio::test]
async fn budget_io_error_after_order_still_cleans_up_once() {
    for fail_verification in [false, true] {
        let dir = temp_dir("quota_error");
        let mut cfg = sample_config(&dir);
        cfg.shared_quota_dir = Some(dir.clone());
        let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
        if fail_verification {
            api.state.lock().order_counts = VecDeque::from([
                Ok(0),
                Ok(0),
                Err(anyhow::anyhow!("final order count unavailable")),
            ]);
        }
        let inject = api.clone();
        let ledger = dir.join("lighter_rest.qta");
        let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
        steps.push_back((10, 690.0, 690.2, None));
        steps.push_back((
            10,
            690.0,
            690.2,
            Some(Box::new(move || {
                let mut st = inject.state.lock();
                assert!(!st.orders.is_empty());
                st.entry_blocked = true;
                std::fs::write(ledger, [0u8; 128]).expect("invalidate synthetic quota header");
            })),
        ));
        let err = run_session(&cfg, &api, START, steps, 1)
            .await
            .expect_err("budget failure");
        assert!(format!("{err:#}").contains("magic mismatch"));
        assert_eq!(api.state.lock().cancel_all_calls, 1);
        assert!(api.state.lock().orders.is_empty());
        assert_eq!(
            format!("{err:#}").contains("shutdown also failed"),
            fail_verification
        );
        assert_eq!(
            ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err(),
            fail_verification
        );
        let summary = std::fs::read_to_string(cfg.telemetry_path.expect("path")).expect("summary");
        assert!(summary.contains("loop_error"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn failed_periodic_rest_blocks_new_entries_until_recovery() {
    let dir = temp_dir("periodic_rest");
    let mut cfg = sample_config(&dir);
    cfg.rest_reconcile_interval_ms = 1_000;
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    api.state.lock().positions = VecDeque::from([
        Ok(0.0),
        Err(anyhow::anyhow!("first")),
        Err(anyhow::anyhow!("second")),
        Ok(0.0),
    ]);
    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((1_010, 690.0, 690.2, None));
    steps.push_back((1_010, 690.0, 690.2, None));
    let check = api.clone();
    steps.push_back((
        1_010,
        690.0,
        690.2,
        Some(Box::new(move || {
            assert!(
                check.state.lock().orders.is_empty(),
                "working entries after reconciliation failed"
            );
        })),
    ));
    steps.push_back((10, 690.0, 690.2, None));
    let report = run_session(&cfg, &api, START, steps, 4)
        .await
        .expect("shutdown");
    assert_eq!(report["reconcile_failures"], 2);
    assert_eq!(report["consecutive_reconcile_failures"], 0);
    assert!(
        api.state.lock().places > 2,
        "resume on complete reconciliation"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn meta_multiday_window_blocks_start_and_drains_open_session() {
    // 2026-11-27 11:00 ET, two hours before the holiday half-day close.
    const WINDOW: u64 = 1_795_795_200_000;
    let dir = temp_dir("meta_calendar");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    let result = run_session(&cfg, &api, WINDOW, VecDeque::new(), 1).await;
    assert!(result.is_err());
    assert_eq!(api.state.lock().places, 0);
    assert_eq!(api.state.lock().cancel_all_calls, 0);
    let steps = VecDeque::from([(10, 690.0, 690.2, None), (2_100, 690.0, 690.2, None)]);
    let report = run_session(&cfg, &api, WINDOW - 2_000, steps, 4)
        .await
        .expect("scheduled shutdown");
    assert_eq!(report["exit_reason"], "rwa_pre_close");
    let st = api.state.lock();
    assert!(st.places > 0);
    assert_eq!(st.cancel_all_calls, 1);
    assert!(st.orders.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn stop_signal_after_entry_runs_shutdown_once() {
    let dir = temp_dir("signal");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    let clock = ManualClock::new(START);
    let latch = ShutdownLatch::new();
    let stop = latch.clone();
    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps: VecDeque::new(),
    };
    ticks.steps.push_back((10, 690.0, 690.2, None));
    ticks
        .steps
        .push_back((10, 690.0, 690.2, Some(Box::new(move || stop.trigger()))));
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let result = run_canary_live_with_api(
        &cfg,
        &api,
        &mut ticks,
        &mut journal,
        latch,
        Some(1),
        &clock,
        false,
    )
    .await
    .unwrap();
    assert_eq!(result["exit_reason"], "shutdown_signal");
    assert_eq!(result["status"], "clean_shutdown");
    let st = api.state.lock();
    assert_eq!(st.cancel_all_calls, 1);
    assert!(st.places > 0 && st.orders.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pre_close_only_applies_to_robinhood_meta() {
    use super::super::preflight::meta_pre_close;
    let mut cfg = sample_config(&std::env::temp_dir());
    const WINDOW: u64 = 1_795_795_200_000;
    assert!(meta_pre_close(&cfg, WINDOW));
    assert!(!meta_pre_close(&cfg, WINDOW - 1));
    assert!(meta_pre_close(&cfg, u64::MAX));
    cfg.lighter_domain = "mainnet".to_owned();
    assert!(!meta_pre_close(&cfg, WINDOW));
    cfg.lighter_domain = "robinhood".to_owned();
    cfg.arm.symbol = "OTHER".to_owned();
    assert!(!meta_pre_close(&cfg, WINDOW));
}

#[tokio::test]
async fn late_private_position_overrides_earlier_flat_verification() {
    disturbed_shutdown(
        (3, 3),
        PrivateDrainSnapshot {
            ws_ready: true,
            position: Some(0.04),
            ..Default::default()
        },
    )
    .await;
}

#[tokio::test]
async fn flatten_once_requires_quiet_final_verification() {
    let dir = temp_dir("once_disturbed");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(START);
    for snap in [
        late_fill(),
        PrivateDrainSnapshot {
            ws_ready: true,
            position: Some(-0.04),
            ..Default::default()
        },
    ] {
        let api = MockVenueApi::new(50.0, (690.00, 690.20));
        api.state.lock().drain_after_reads = Some(((2, 3), snap));
        let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
        assert!(api.state.lock().drain_after_reads.is_none());
        assert!(result.is_err());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn flatten_once_accepts_authoritative_rest_when_ws_never_ready() {
    let dir = temp_dir("once_cold_ws");
    let cfg = sample_config(&dir);
    assert!(cfg.use_lighter_ws);
    let clock = ManualClock::new(START);
    for position in [0.0, -0.04, 0.04] {
        let api = MockVenueApi::new(50.0, (690.00, 690.20));
        {
            let mut state = api.state.lock();
            state.ws_cold = true;
            state.position = position;
        }
        let report = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false)
            .await
            .unwrap();
        assert_eq!(report["status"], "flat_verified");
        assert_eq!(report["verification"], "rest");
        assert_eq!(api.state.lock().iocs, usize::from(position != 0.0));
        assert_eq!(api.state.lock().cancel_all_calls, 1);
        assert!(!cfg.journal_path.exists());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn flatten_once_cold_start_does_not_hide_conflicts_or_incomplete_reads() {
    let dir = temp_dir("once_conflict");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(START);
    for (cold, snap) in [
        (false, PrivateDrainSnapshot::default()),
        (
            true,
            PrivateDrainSnapshot {
                stream_lost_events: 1,
                ..Default::default()
            },
        ),
        (
            true,
            PrivateDrainSnapshot {
                position: Some(-0.02),
                ..Default::default()
            },
        ),
        (
            true,
            PrivateDrainSnapshot {
                ws_ready: false,
                ..late_fill()
            },
        ),
        (
            true,
            PrivateDrainSnapshot {
                active_orders: vec![QueueActiveOrder {
                    coi: 9,
                    order_index: 8,
                    remaining_qty: 0.02,
                }],
                ..Default::default()
            },
        ),
    ] {
        let api = MockVenueApi::new(50.0, (690.00, 690.20));
        api.state.lock().ws_cold = cold;
        api.state.lock().drain_after_reads = Some(((2, 3), snap));
        let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
        assert!(api.state.lock().drain_after_reads.is_none());
        assert!(result.is_err());
    }
    for orders_fail in [false, true] {
        let api = MockVenueApi::new(50.0, (690.00, 690.20));
        api.state.lock().ws_cold = true;
        if orders_fail {
            api.state.lock().order_counts =
                VecDeque::from([Ok(0), Err(anyhow::anyhow!("missing count"))]);
        } else {
            api.state.lock().positions =
                VecDeque::from([Ok(0.0), Ok(0.0), Err(anyhow::anyhow!("missing position"))]);
        }
        assert!(
            super::super::live::flatten_once_with_api(&cfg, &api, &clock, false)
                .await
                .is_err()
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn missing_rest_time_refuses_ws_canary_before_any_session_or_order() {
    let dir = temp_dir("missing_time");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    let check = |time| super::super::preflight::verify_account_time(&cfg, Some(time), START);
    assert!(check(START + cfg.max_venue_clock_skew_ms).is_ok());
    assert!(check(START + cfg.max_venue_clock_skew_ms + 1).is_err());
    api.state.lock().missing_account_time = true;
    let error = run_session(&cfg, &api, START, VecDeque::new(), 1)
        .await
        .expect_err("missing REST transaction_time");
    assert!(error.to_string().contains("transaction_time"));
    assert_eq!(api.state.lock().places, 0);
    assert_eq!(api.state.lock().cancel_all_calls, 0);
    let log = std::fs::read_to_string(&cfg.journal_path).unwrap();
    assert!(!log.contains("session_start"));
    let _ = std::fs::remove_dir_all(dir);
}

async fn shutdown_replica(reads: Vec<Result<f64>>, ok: bool) -> (usize, Duration) {
    let dir = temp_dir("shutdown_replica");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.0, 690.2));
    {
        let mut st = api.state.lock();
        st.position = 0.04;
        st.positions = VecDeque::from([Ok(0.0), Ok(0.04)]);
        st.positions.extend(reads);
        st.ioc_fill = true;
    }
    let start = tokio::time::Instant::now();
    let result = one_tick_shutdown(&cfg, &api).await;
    let st = api.state.lock();
    assert_eq!(st.iocs, 1, "never duplicate the filled IOC");
    assert_eq!(result.is_ok(), ok);
    assert_eq!(
        ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok(),
        ok
    );
    let _ = std::fs::remove_dir_all(dir);
    (st.position_reads, start.elapsed())
}

#[tokio::test(start_paused = true)]
async fn shutdown_converges_after_lagging_position_watermark() {
    let lag = || Err(crate::exchanges::lighter::position::PositionBehindWatermark.into());
    let (reads, elapsed) = shutdown_replica(vec![lag(), lag(), Ok(0.0)], true).await;
    assert_eq!(reads, 6);
    assert_eq!(elapsed, Duration::from_millis(500));
}

#[tokio::test(start_paused = true)]
async fn shutdown_converges_without_resending_against_old_nonzero_position() {
    let (_, elapsed) = shutdown_replica(vec![Ok(0.04), Ok(0.0)], true).await;
    assert_eq!(elapsed, Duration::from_millis(250));
}

#[tokio::test(start_paused = true)]
async fn shutdown_persistent_lag_or_other_error_fails_closed() {
    let (reads, elapsed) = shutdown_replica((0..20).map(|_| Ok(0.04)).collect(), false).await;
    assert!(reads <= 11);
    assert_eq!(elapsed, Duration::from_secs(2));
    let (reads, elapsed) = shutdown_replica(vec![Err(anyhow::anyhow!("unavailable"))], false).await;
    assert_eq!((reads, elapsed), (3, Duration::ZERO));
}

#[tokio::test(start_paused = true)]
async fn shutdown_rechecks_young_missing_order_with_fresh_authoritative_count() {
    for (active, gap, stalled, ioc) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        let clean = !(active || gap || stalled);
        let dir = temp_dir("young_missing");
        let cfg = sample_config(&dir);
        let api = MockVenueApi::new(50.0, (690.0, 690.2));
        let start = tokio::time::Instant::now();
        let mut clock = ManualClock::new(START);
        clock.1 = (!stalled).then_some(start);
        {
            let mut st = api.state.lock();
            if ioc {
                st.position = 0.04;
                st.positions = VecDeque::from([Ok(0.0), Ok(0.04)]);
                st.lose_ioc_receipt = Some(clock.clone());
            } else {
                st.missing_cancel_receipt =
                    Some((api.next_coi.load(Ordering::SeqCst), clock.clone()));
            }
            st.lookup_delay_ms = 591;
            st.order_counts = VecDeque::from([Ok(0), Ok(0), Ok(0), Ok(usize::from(active))]);
            if gap {
                st.drain_after_reads = Some((
                    (4, 2),
                    PrivateDrainSnapshot {
                        ws_ready: true,
                        stream_lost_events: 1,
                        ..Default::default()
                    },
                ));
            }
        }
        let mut ticks = ScriptedTicks {
            clock: clock.clone(),
            steps: VecDeque::from([(1100, 690.0, 690.2, None)]),
        };
        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let result = run_canary_live_with_api(
            &cfg,
            &api,
            &mut ticks,
            &mut journal,
            ShutdownLatch::new(),
            Some(1),
            &clock,
            false,
        )
        .await;
        assert_eq!(start.elapsed(), Duration::from_millis(3409));
        assert_eq!(api.state.lock().order_reads, 4 + usize::from(ioc));
        assert_eq!(api.state.lock().iocs, usize::from(ioc));
        assert_eq!(result.is_ok(), clean);
        if clean {
            assert_eq!(result.unwrap()["final_pos_qty"], 0.0);
        }
        assert_eq!(journal.unresolved_count(), usize::from(!clean));
        assert_eq!(
            ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok(),
            clean
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_terminal_without_ws_distinguishes_rounding_from_one_lot_remaining() {
    for (receipt, expected_iocs) in [(0.0401, 1), (0.0400, 2)] {
        let dir = temp_dir("receipt_only");
        let cfg = sample_config(&dir);
        let api = MockVenueApi::new(50.0, (690.0, 690.2));
        {
            let mut st = api.state.lock();
            st.position = 0.0401;
            st.first_ioc_receipt = Some(receipt);
            st.positions = VecDeque::from([Ok(0.0), Ok(0.0401)]);
            if expected_iocs == 1 {
                st.positions.push_back(Ok(0.0401));
            }
        }
        let start = tokio::time::Instant::now();
        let result = one_tick_shutdown(&cfg, &api).await;
        assert_eq!(api.state.lock().iocs, expected_iocs);
        assert_eq!(result.unwrap()["final_pos_qty"], 0.0);
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(if expected_iocs == 1 { 250 } else { 0 })
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_final_position_must_also_cover_the_fill() {
    let lag = Err(crate::exchanges::lighter::position::PositionBehindWatermark.into());
    let (reads, elapsed) = shutdown_replica(vec![Ok(0.0), lag, Ok(0.0)], true).await;
    assert_eq!((reads, elapsed), (5, Duration::from_millis(250)));
}

#[tokio::test(start_paused = true)]
async fn flatten_once_converges_without_duplicate_ioc_on_lagging_rest_replica() {
    let dir = temp_dir("once_lagging_rest");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(START);
    let api = MockVenueApi::new(50.0, (690.0, 690.2));
    {
        let mut st = api.state.lock();
        st.position = 0.04;
        st.ioc_fill = true;
        st.positions = VecDeque::from([
            Ok(0.04),
            Ok(0.04),
            Err(crate::exchanges::lighter::position::PositionBehindWatermark.into()),
            Ok(0.04),
            Ok(0.0),
        ]);
    }
    let report = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false)
        .await
        .expect("flatten_once must converge when REST position lags behind IOC fill");
    assert_eq!(report["status"], "flat_verified");
    assert_eq!(api.state.lock().iocs, 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn flatten_once_tolerates_evicted_accepted_ioc_when_verified_flat() {
    let dir = temp_dir("once_evicted_ioc");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(START);
    let api = MockVenueApi::new(50.0, (690.0, 690.2));
    {
        let mut st = api.state.lock();
        st.position = 0.04;
        st.ioc_fill = true;
        st.lose_ioc_receipt = Some(clock.clone());
    }
    let report = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false)
        .await
        .expect("flatten_once must tolerate NotFoundOnVenue for accepted IOC when flat");
    assert_eq!(report["status"], "flat_verified");
    assert_eq!(api.state.lock().iocs, 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(start_paused = true)]
async fn flatten_once_full_receipt_waits_for_rest_without_fresh_ws_position() {
    use crate::exchanges::lighter::position::PositionBehindWatermark;

    let dir = temp_dir("once_receipt_only");
    let cfg = sample_config(&dir);
    for cold in [false, true] {
        // Use the production 600 ms delay. The read budget after that is 2 s.
        for (behind, repeats, converge_ms) in [
            (false, 0, Some(0)),
            (false, 2, Some(500)),
            (true, 1, Some(250)),
            (false, 12, None),
            (true, 12, None),
        ] {
            let api = MockVenueApi::new(50.0, (690.0, 690.2));
            {
                let mut st = api.state.lock();
                st.ws_cold = cold;
                st.position = 0.04;
                // Full terminal receipt, no WS fill or independent WS position.
                st.first_ioc_receipt = Some(0.04);
                st.positions = VecDeque::from([Ok(0.04), Ok(0.04)]);
                st.positions.extend((0..repeats).map(|_| {
                    if behind {
                        Err(PositionBehindWatermark.into())
                    } else {
                        Ok(0.04)
                    }
                }));
            }
            let start = tokio::time::Instant::now();
            let clock = ManualClock::new(START);
            let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, true).await;
            let st = api.state.lock();
            assert_eq!(st.iocs, 1, "cold={cold} behind={behind} repeats={repeats}");
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(600 + converge_ms.unwrap_or(2000))
            );
            if converge_ms.is_some() {
                let report = result.unwrap();
                assert_eq!(
                    report["verification"],
                    if cold { "rest" } else { "rest_and_ws" }
                );
                assert_eq!(report["after_pos"], 0.0);
                assert_eq!(st.position_reads, 4 + repeats);
            } else {
                assert!(result.unwrap_err().is::<tokio::time::error::Elapsed>());
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(start_paused = true)]
async fn shutdown_before_first_ioc_retries_only_proven_replica_lag() {
    use crate::exchanges::lighter::position::PositionBehindWatermark;
    for (lag, expected_ms) in [(2, 500), (20, 2_000), (0, 0)] {
        let dir = temp_dir("before_ioc");
        let cfg = sample_config(&dir);
        let api = MockVenueApi::new(50.0, (690.0, 690.2));
        {
            let mut st = api.state.lock();
            st.position = 0.02;
            st.positions.push_back(Ok(0.0));
            st.drain_after_reads = Some(((2, 1), late_fill()));
            if lag == 0 {
                st.positions.push_back(Err(anyhow::anyhow!("unavailable")));
            } else {
                st.positions
                    .extend((0..lag).map(|_| Err(PositionBehindWatermark.into())));
            }
        }
        let start = tokio::time::Instant::now();
        let result = one_tick_shutdown(&cfg, &api).await;
        assert!(api.state.lock().drain_after_reads.is_none());
        assert_eq!(result.is_ok(), lag == 2, "{result:?}");
        assert_eq!(api.state.lock().iocs, usize::from(lag == 2));
        assert_eq!(start.elapsed(), Duration::from_millis(expected_ms));
        assert_eq!(
            ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok(),
            lag == 2
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_full_receipt_then_maker_requires_independent_residual_evidence() {
    for mode in [
        "complete",
        "before",
        "receipt_only",
        "gap",
        "missing_time",
        "old_rest",
        "wrong_ws",
        "foreign_maker",
        "expired_ws",
        "final",
    ] {
        for stale_zero in [true, false] {
            verify_late_fill(mode, stale_zero).await;
        }
    }
}

async fn verify_late_fill(mode: &str, stale_zero: bool) {
    let clean = matches!(mode, "complete" | "before") && !stale_zero;
    let dir = temp_dir("maker_after_receipt");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.0, 690.2));
    {
        let mut st = api.state.lock();
        // The mock's fallback cache must also return the old zero in stale cases.
        st.position = if stale_zero { 0.04 } else { 0.06 };
        st.positions = VecDeque::from([Ok(0.0), Ok(0.04)]);
        if clean {
            st.positions.extend([Ok(0.0), Ok(0.04)]);
        } else if mode == "old_rest" && !stale_zero {
            st.positions.extend((0..20).map(|_| Ok(0.04)));
        }
        st.first_ioc_receipt = Some(0.04);
        let mut snap = late_fill();
        let maker = &mut snap.new_fills[0];
        let first = api.next_coi.load(Ordering::SeqCst);
        maker.coi = Some(if mode == "foreign_maker" { 9 } else { first });
        if mode != "receipt_only" {
            let ioc = QueueFillEvent {
                trade_id: 43,
                coi: None,
                side: QuoteSide::Ask,
                size: 0.04,
                ..maker.clone()
            };
            snap.new_fills.push(ioc);
        }
        snap.position = Some(if mode == "wrong_ws" { 0.04 } else { 0.02 });
        snap.position_tx_time = (mode != "missing_time").then_some(START + 1100);
        snap.stream_lost_events = usize::from(mode == "gap");
        let mut proof = snap.clone();
        proof.new_fills.clear();
        proof.stream_lost_events = 0;
        if mode == "expired_ws" || mode == "final" {
            proof.position = None;
        }
        let mut before = PrivateDrainSnapshot {
            ws_ready: true,
            ..Default::default()
        };
        let mut final_drain = before.clone();
        if mode == "before" {
            before.new_fills.push(snap.new_fills.remove(0));
        } else if mode == "final" {
            final_drain.new_fills.push(snap.new_fills.remove(0));
        }
        st.ioc_drains = VecDeque::from([before, snap, proof, final_drain]);
    }
    let result = one_tick_shutdown(&cfg, &api).await;
    assert_eq!(
        result.is_ok(),
        clean,
        "{mode} stale={stale_zero} {result:?}"
    );
    assert_eq!(api.state.lock().iocs, 1 + usize::from(clean));
    assert_eq!(
        ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok(),
        clean
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[path = "tests_receipt.rs"]
mod receipt;
