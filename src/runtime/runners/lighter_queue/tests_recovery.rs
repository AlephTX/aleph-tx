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

async fn disturbed_shutdown(reads: (usize, usize), snap: PrivateDrainSnapshot) {
    let dir = temp_dir("shutdown_disturbed");
    let cfg = sample_config(&dir);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    let fills = snap.new_fills.len();
    api.state.lock().drain_after_reads = Some((reads, snap));
    let result = run_session(
        &cfg,
        &api,
        START,
        VecDeque::from([(1_100, 690.00, 690.20, None)]),
        1,
    )
    .await;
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
