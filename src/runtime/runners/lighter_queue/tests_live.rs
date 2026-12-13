use super::*;

// None injects a failed final read. Startup and the first shutdown reads return zero.
async fn check_shutdown_evidence(
    orders: Option<usize>,
    position: Option<f64>,
    missing_order: bool,
    expect_clean: bool,
) {
    use anyhow::Context;

    let dir = temp_dir("shutdown_evidence");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    {
        let mut st = api.state.lock();
        st.order_counts = VecDeque::from([Ok(0), Ok(0), orders.context("order read failed")]);
        st.positions = VecDeque::from([Ok(0.0), Ok(0.0), position.context("position read failed")]);
        if missing_order {
            let first = api.next_coi.load(Ordering::SeqCst);
            st.missing_cancel_receipt = Some((first, clock.clone()));
        }
    }
    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps: VecDeque::from([(1_100, 690.00, 690.20, None)]),
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open journal");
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
    let log = std::fs::read_to_string(&cfg.journal_path).expect("read journal");
    let telemetry = std::fs::read_to_string(cfg.telemetry_path.expect("telemetry configured"))
        .expect("read telemetry");
    let summary: serde_json::Value =
        serde_json::from_str(telemetry.lines().last().expect("session summary"))
            .expect("parse session summary");
    let restart = ExecutionJournal::check_clean_restart(&cfg.journal_path).is_ok();
    let pending = journal.unresolved_count();
    let st = api.state.lock();
    assert!(st.places > 0);
    assert!(st.missing_cancel_receipt.is_none());
    assert_eq!((st.order_reads, st.position_reads), (3, 3));
    assert_eq!(summary["event"], "session_summary");

    let status = &summary["data"]["status"];
    let clean = log.matches("\"event\":\"clean_shutdown\"").count();
    let unverified = log.matches("\"event\":\"shutdown_unverified\"").count();
    let local = log
        .matches("\"event\":\"intent_cancelled_locally\"")
        .count();
    assert_eq!(
        result.is_ok(),
        expect_clean,
        "{status} restart={restart} clean={clean} unverified={unverified} local={local} pending={pending}"
    );
    assert_eq!(restart, expect_clean);
    assert_eq!(clean, usize::from(expect_clean));
    assert_eq!(unverified, usize::from(!expect_clean));
    assert_eq!(
        status,
        if expect_clean {
            "clean_shutdown"
        } else {
            "shutdown_unverified"
        }
    );
    // Order evidence can resolve the missing order independently of the position read.
    let allow_local = missing_order && orders == Some(0);
    assert_eq!(local, usize::from(allow_local));
    assert_eq!(pending, usize::from(missing_order && !allow_local));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shutdown_rejects_failed_final_order_count() {
    check_shutdown_evidence(None, Some(0.0), false, false).await;
}

#[tokio::test]
async fn shutdown_rejects_failed_final_position() {
    check_shutdown_evidence(Some(0), None, false, false).await;
}

#[tokio::test]
async fn shutdown_rejects_both_final_reads_failing() {
    check_shutdown_evidence(None, None, false, false).await;
}

#[tokio::test]
async fn shutdown_missing_order_requires_final_drain_evidence() {
    check_shutdown_evidence(Some(0), Some(0.0), true, true).await;
    check_shutdown_evidence(Some(1), Some(0.0), true, false).await;
    check_shutdown_evidence(None, Some(0.0), true, false).await;
}

#[tokio::test]
async fn shutdown_verified_drain_can_resolve_order_even_if_position_read_fails() {
    check_shutdown_evidence(Some(0), None, true, false).await;
}

#[tokio::test]
async fn shutdown_checks_final_values_after_earlier_zeroes() {
    check_shutdown_evidence(Some(0), Some(0.0), false, true).await;
    check_shutdown_evidence(Some(1), Some(0.0), false, false).await;
    check_shutdown_evidence(Some(0), Some(0.01), false, false).await;
    check_shutdown_evidence(Some(0), Some(f64::NAN), false, false).await;
}

#[tokio::test]
async fn mock_live_loop_places_fills_flattens_and_writes_clean_shutdown() {
    let dir = temp_dir("mock_live");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    let api_fill = std::sync::Arc::clone(&api);
    let clock_fill = clock.clone();

    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((10, 690.00, 690.20, None));
    steps.push_back((20, 690.00, 690.20, None));
    // Fill resting bid on tick 3 so shutdown must flatten residual via reduce-only IOC!
    steps.push_back((
        50,
        690.00,
        690.20,
        Some(Box::new(move || {
            let _ = api_fill.simulate_passive_fill(QuoteSide::Bid, clock_fill.now_unix_ms());
        })),
    ));
    steps.push_back((1_100, 690.00, 690.20, None));

    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let latch = ShutdownLatch::new();

    let report = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks,
        &mut journal,
        latch,
        Some(1),
        &clock,
        false,
    )
    .await
    .expect("live loop must verify clean shutdown");

    assert_eq!(report["status"], "clean_shutdown");
    assert_eq!(report["final_pos_qty"], 0.0);
    assert!(api.state.lock().places >= 1);
    assert!(api.state.lock().iocs >= 1, "expected shutdown flatten IOC");

    // Verify journal allows clean restart after clean shutdown!
    let restart = ExecutionJournal::check_clean_restart(&cfg.journal_path)
        .expect("clean restart after clean shutdown");
    assert_eq!(restart.next_session_epoch, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dirty_shutdown_writes_unverified_and_blocks_restart() {
    let dir = temp_dir("dirty_shutdown");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    api.state.lock().fail_flatten = true;
    let api_fill = std::sync::Arc::clone(&api);
    let clock_fill = clock.clone();

    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((10, 690.00, 690.20, None));
    steps.push_back((
        20,
        690.00,
        690.20,
        Some(Box::new(move || {
            let _ = api_fill.simulate_passive_fill(QuoteSide::Bid, clock_fill.now_unix_ms());
        })),
    ));
    steps.push_back((1_200, 690.00, 690.20, None));

    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let latch = ShutdownLatch::new();

    let err = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks,
        &mut journal,
        latch,
        Some(1),
        &clock,
        false,
    )
    .await
    .expect_err("unflattened shutdown must fail closed");
    assert!(format!("{err:#}").contains("shutdown unverified"));

    // Next startup MUST fail closed until operator reconciles.
    assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn alo_reject_triggers_cooldown_and_entry_blocked_pulls_opening_quotes_only() {
    let dir = temp_dir("alo_and_entry_block");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    api.state.lock().reject_next_as_alo = true;

    let api_block = std::sync::Arc::clone(&api);
    let api_check = std::sync::Arc::clone(&api);
    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    // Tick 1: first placement rejected as PostOnly ALO reject.
    steps.push_back((10, 690.00, 690.20, None));
    // Tick 2: allow second placement (after cooldown) to rest on both sides.
    steps.push_back((700, 690.00, 690.20, None));
    // Tick 3: trip WS entry_blocked -> opening resting orders must be cancelled!
    steps.push_back((
        50,
        690.00,
        690.20,
        Some(Box::new(move || {
            let st = api_block.state.lock();
            assert!(
                st.orders.values().all(|o| !o.reduce_only),
                "resting orders while flat must be opening (reduce_only=false)"
            );
            drop(st);
            api_block.state.lock().entry_blocked = true;
        })),
    ));
    // Tick 4: drain_private observes entry_blocked = true and Step 5 cancels both resting opening quotes.
    steps.push_back((50, 690.00, 690.20, None));
    // Tick 5: verify all resting opening quotes were pulled!
    steps.push_back((
        50,
        690.00,
        690.20,
        Some(Box::new(move || {
            assert_eq!(
                api_check.state.lock().orders.len(),
                0,
                "entry_blocked must pull all resting opening orders"
            );
        })),
    ));
    steps.push_back((1_100, 690.00, 690.20, None));

    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let latch = ShutdownLatch::new();

    let report = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks,
        &mut journal,
        latch,
        Some(1),
        &clock,
        false,
    )
    .await
    .expect("clean shutdown after ALO reject and entry_blocked");

    assert_eq!(report["status"], "clean_shutdown");
    assert!(
        report["counters"]["alo_rejects"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 ALO reject recorded"
    );
    assert!(
        api.state.lock().cancels >= 1,
        "expected cancel on entry_blocked"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_loss_breaker_halts_flattens_and_verifies_clean_shutdown() {
    let dir = temp_dir("session_loss");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    cfg.arm.strategy.max_session_loss_usd = 0.50;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    let api_fill = std::sync::Arc::clone(&api);
    let clock_fill = clock.clone();

    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((10, 690.00, 690.20, None));
    // Fill long bid ~0.0434 @ ~690.01
    steps.push_back((
        20,
        690.00,
        690.20,
        Some(Box::new(move || {
            let _ = api_fill.simulate_passive_fill(QuoteSide::Bid, clock_fill.now_unix_ms());
        })),
    ));
    // Crash price by $20 (-$0.87 unrealized loss > $0.50 session loss breaker!)
    steps.push_back((50, 670.00, 670.20, None));
    steps.push_back((50, 670.00, 670.20, None));

    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let latch = ShutdownLatch::new();

    let report = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks,
        &mut journal,
        latch,
        Some(60),
        &clock,
        false,
    )
    .await
    .expect("session loss halt must flatten and verify clean shutdown");

    assert_eq!(report["status"], "clean_shutdown");
    assert_eq!(report["exit_reason"], "session_loss_breaker");
    assert_eq!(report["final_pos_qty"], 0.0);
    assert!(api.state.lock().iocs >= 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn non_standard_account_type_refuses_live_startup_and_failed_cancel_retries() {
    let dir = temp_dir("tier_and_cancel_retry");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);

    // 1. Non-Standard account_type (Some(1) = Premium) MUST fail closed before SessionStart!
    let bad_api = MockVenueApi::new(50.0, (690.00, 690.20));
    bad_api.state.lock().account_type = Some(1);
    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps: VecDeque::new(),
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let err = run_canary_live_with_api(
        &cfg,
        &bad_api,
        &mut ticks,
        &mut journal,
        ShutdownLatch::new(),
        Some(1),
        &clock,
        false,
    )
    .await
    .expect_err("non-Standard account_type must refuse startup");
    assert!(format!("{err:#}").contains("account_type 0 required"));
    assert_eq!(bad_api.state.lock().cancel_all_calls, 0);

    // 2. Transient CancelOutcome::Failed reverts CancelPending -> Resting so next tick retries!
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    let api_trip = std::sync::Arc::clone(&api);
    let api_assert = std::sync::Arc::clone(&api);
    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((10, 690.00, 690.20, None));
    steps.push_back((
        20,
        690.00,
        690.20,
        Some(Box::new(move || {
            let mut st = api_trip.state.lock();
            st.fail_next_cancel = true;
            st.entry_blocked = true;
        })),
    ));
    // Tick 3: first cancel fails -> reverted with 250ms backoff.
    steps.push_back((50, 690.00, 690.20, None));
    // Tick 4: 50ms later (inside 250ms backoff) -> still backed off; Tick 5 after 300ms -> retry succeeds!
    steps.push_back((300, 690.00, 690.20, None));
    // Tick 6: verify both resting orders were cleared after retry!
    steps.push_back((
        50,
        690.00,
        690.20,
        Some(Box::new(move || {
            assert_eq!(
                api_assert.state.lock().orders.len(),
                0,
                "failed cancel must revert to active and retry once backoff elapses"
            );
        })),
    ));
    steps.push_back((1_100, 690.00, 690.20, None));

    let mut ticks2 = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let report = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks2,
        &mut journal,
        ShutdownLatch::new(),
        Some(1),
        &clock,
        false,
    )
    .await
    .expect("clean shutdown after cancel retry");
    assert_eq!(report["status"], "clean_shutdown");
    assert!(api.state.lock().cancels >= 3, "expected retry cancel");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multi_fill_maker_journals_cumulative_qty_and_uncertain_shutdown_ioc_fails_closed() {
    let dir = temp_dir("multi_fill_and_uncertain_ioc");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;
    let clock = ManualClock::new(1_800_000_000_000);
    let api = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    let api_fill = std::sync::Arc::clone(&api);
    let clock_fill = clock.clone();

    // 1. Multi-fill maker order (0.0300 @ 690.01 + 0.0134 @ 690.05 = 0.0434) must journal full 0.0434!
    let mut steps: VecDeque<ScriptedStep> = VecDeque::new();
    steps.push_back((10, 690.00, 690.20, None));
    steps.push_back((
        20,
        690.00,
        690.20,
        Some(Box::new(move || {
            let _ = api_fill.simulate_partial_fills(
                QuoteSide::Bid,
                &[(0.0300, 690.01), (0.0134, 690.05)],
                clock_fill.now_unix_ms(),
            );
        })),
    ));
    steps.push_back((50, 690.00, 690.20, None));
    // Move REST BBO far away from stale SHM to prove shutdown flatten refreshes price band to REST BBO!
    let api_bbo = std::sync::Arc::clone(&api);
    steps.push_back((
        1_100,
        690.00,
        690.20,
        Some(Box::new(move || {
            api_bbo.state.lock().bbo = (680.00, 680.20);
        })),
    ));

    let mut ticks = ScriptedTicks {
        clock: clock.clone(),
        steps,
    };
    let mut journal =
        ExecutionJournal::open_and_check_restart(&cfg.journal_path).expect("open clean journal");
    let report = run_canary_live_with_api(
        &cfg,
        api.as_ref(),
        &mut ticks,
        &mut journal,
        ShutdownLatch::new(),
        Some(1),
        &clock,
        false,
    )
    .await
    .expect("clean shutdown with multi-fill and REST flatten");
    assert_eq!(report["status"], "clean_shutdown");
    assert_eq!(
        api.state.lock().last_ref_band_mid,
        Some(680.10),
        "shutdown flatten must refresh reference_price_band from fresh REST BBO"
    );
    let journal_raw = std::fs::read_to_string(&cfg.journal_path).expect("read journal");
    assert!(
        journal_raw.contains("\"filled_qty\":\"0.04340000\""),
        "multi-fill IntentTerminal must record cumulative 0.04340000, got:\n{journal_raw}"
    );

    // 2. Uncertain shutdown flatten IOC must NOT close locally and must fail closed as ShutdownUnverified!
    let dir2 = temp_dir("uncertain_shutdown_ioc");
    let mut cfg2 = sample_config(&dir2);
    cfg2.dry_run = false;
    cfg2.live_enabled = true;
    let clock2 = ManualClock::new(1_800_000_000_000);
    let api2 = std::sync::Arc::new(MockVenueApi::new(50.0, (690.00, 690.20)));
    api2.state.lock().uncertain_flatten_ioc = true;
    let api2_fill = std::sync::Arc::clone(&api2);
    let clock2_fill = clock2.clone();
    let mut steps2: VecDeque<ScriptedStep> = VecDeque::new();
    steps2.push_back((10, 690.00, 690.20, None));
    steps2.push_back((
        20,
        690.00,
        690.20,
        Some(Box::new(move || {
            let _ = api2_fill.simulate_passive_fill(QuoteSide::Bid, clock2_fill.now_unix_ms());
        })),
    ));
    steps2.push_back((1_100, 690.00, 690.20, None));
    let mut ticks2 = ScriptedTicks {
        clock: clock2.clone(),
        steps: steps2,
    };
    let mut journal2 =
        ExecutionJournal::open_and_check_restart(&cfg2.journal_path).expect("open clean journal2");
    let err = run_canary_live_with_api(
        &cfg2,
        api2.as_ref(),
        &mut ticks2,
        &mut journal2,
        ShutdownLatch::new(),
        Some(1),
        &clock2,
        false,
    )
    .await
    .expect_err("uncertain shutdown IOC must remain unresolved and fail closed");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("unresolved_journal=") && !msg.contains("unresolved_journal=0"),
        "expected unresolved_journal > 0, got: {msg}"
    );
    assert!(ExecutionJournal::check_clean_restart(&cfg2.journal_path).is_err());
    assert_eq!(
        api2.state.lock().iocs,
        1,
        "uncertain IOC must retain its reservation"
    );

    // 3. Startup worst-case IM check refuses launch when available_balance drops too low!
    let dir3 = temp_dir("low_im_startup");
    let mut cfg3 = sample_config(&dir3);
    cfg3.dry_run = false;
    cfg3.live_enabled = true;
    let low_api = MockVenueApi::new(50.0, (690.00, 690.20));
    low_api.state.lock().available_balance_usd = 20.0; // cap $17 < worst_case_im $30!
    let mut ticks3 = ScriptedTicks {
        clock: ManualClock::new(1_800_000_000_000),
        steps: VecDeque::new(),
    };
    let mut journal3 =
        ExecutionJournal::open_and_check_restart(&cfg3.journal_path).expect("open clean journal3");
    let im_err = run_canary_live_with_api(
        &cfg3,
        &low_api,
        &mut ticks3,
        &mut journal3,
        ShutdownLatch::new(),
        Some(1),
        &ManualClock::new(1_800_000_000_000),
        false,
    )
    .await
    .expect_err("insufficient available_balance must fail closed at startup");
    assert!(format!("{im_err:#}").contains("worst-case IM"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
    let _ = std::fs::remove_dir_all(&dir3);
}

const RESIDUAL_T0: u64 = 1_800_000_000_000;

fn residual_oms(cfg: &LighterQueueMmConfig) -> LighterQueueOms {
    LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .unwrap()
}

fn residual_tick(oms: &mut LighterQueueOms, dt: u64, mid: f64, half: f64) -> Vec<OmsCommand> {
    let now = RESIDUAL_T0 + dt;
    let poll = TargetBookPoll::Valid(VenueBookUpdate {
        bids: vec![(mid - half, 2.0)],
        asks: vec![(mid + half, 2.0)],
        received_at_ms: now,
        source_ms: Some(now),
    });
    oms.evaluate_tick(poll, now, false, 0.0, false, false)
}

fn assert_residual_ioc(cmds: &[OmsCommand], expected: QuoteSide, size: f64) {
    assert!(
        matches!(cmds, [OmsCommand::PlaceReduceOnlyIoc {
        side, qty, reason: "sub_min_residual_timeout", ..
    }] if *side == expected && (*qty-size).abs() < 1e-9),
        "{cmds:?}"
    );
}

#[test]
fn sub_min_residual_timeout_cancels_resting_close_side_then_emits_ioc() {
    let dir = temp_dir("sub_min_resting_cancel");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 5_000;
    let mut oms = residual_oms(&cfg);
    let t = RESIDUAL_T0;
    let ask_px = residual_tick(&mut oms, 0, 690.10, 0.10)
        .iter()
        .find_map(|cmd| match cmd {
            OmsCommand::PlaceAlo {
                side: QuoteSide::Ask,
                price,
                ..
            } => Some(*price),
            _ => None,
        })
        .expect("initial Ask ALO");
    oms.record_place_pending(QuoteSide::Ask, 600_001, ask_px, 0.04, false, false, t)
        .unwrap();
    oms.on_order_resting(600_001, Some(9_001));
    let fill = oms.on_fill(600_002, None, QuoteSide::Bid, 690.00, 0.0122, 0.0, t + 10);
    assert!(fill.applied);
    let cmds = residual_tick(&mut oms, 5_020, 690.10, 0.10);
    assert!(
        matches!(
            cmds.as_slice(),
            [OmsCommand::CancelOrder {
                coi: 600_001,
                order_index: Some(9_001),
                side: QuoteSide::Ask,
                reason: "sub_min_residual_timeout",
            }]
        ),
        "{cmds:?}"
    );
    oms.record_cancel_pending(600_001, t + 5_025);
    assert!(residual_tick(&mut oms, 5_030, 690.10, 0.10).is_empty());
    assert!(
        oms.on_order_terminal(600_001, "canceled", t + 5_040)
            .is_some()
    );
    assert_residual_ioc(
        &residual_tick(&mut oms, 5_050, 690.10, 0.10),
        QuoteSide::Ask,
        0.0122,
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn check_straddling_min_quote(entry: QuoteSide, mid: f64, half: f64) {
    let dir = temp_dir("sub_min_straddle");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 5_000;
    cfg.arm.min_base_amount = 0.02;
    cfg.arm.min_quote_amount = 10.0;
    let mut oms = residual_oms(&cfg);
    residual_tick(&mut oms, 0, mid, half);
    let fill = oms.on_fill(600_101, None, entry, mid, 0.02, 0.0, RESIDUAL_T0 + 10);
    assert!(fill.applied);
    let before = residual_tick(&mut oms, 1_000, mid, half);
    assert!(
        !before
            .iter()
            .any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc { .. }))
    );
    assert_residual_ioc(
        &residual_tick(&mut oms, 5_020, mid, half),
        entry.opposite(),
        0.02,
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sub_min_residual_timeout_suppresses_same_side_place_alo_straddling_min_quote() {
    check_straddling_min_quote(QuoteSide::Bid, 499.90, 0.20);
}

#[test]
fn sub_min_residual_timeout_escalates_short_residual_below_best_bid_min_quote() {
    check_straddling_min_quote(QuoteSide::Ask, 500.10, 0.40);
}

#[test]
fn sub_min_residual_timeout_does_not_emit_ioc_on_engine_halt() {
    let dir = temp_dir("sub_min_halt");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 5_000;
    cfg.arm.strategy.max_session_loss_usd = 0.05;
    let mut oms = residual_oms(&cfg);
    residual_tick(&mut oms, 0, 690.10, 0.10);
    let fill = oms.on_fill(
        600_201,
        None,
        QuoteSide::Bid,
        695.00,
        0.0122,
        0.0,
        RESIDUAL_T0 + 10,
    );
    assert!(fill.applied);
    let cmds = residual_tick(&mut oms, 5_020, 690.10, 0.10);
    assert!(cmds.iter().any(|c| matches!(
        c,
        OmsCommand::Halt {
            reason: "session_loss_breaker"
        }
    )));
    assert!(!cmds.iter().any(|c| matches!(
        c,
        OmsCommand::PlaceReduceOnlyIoc {
            reason: "sub_min_residual_timeout",
            ..
        } | OmsCommand::CancelOrder {
            reason: "sub_min_residual_timeout",
            ..
        }
    )));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sub_min_exit_waits_for_entry_terminal_and_never_reopens_while_pending() {
    let dir = temp_dir("sub_min_entry_barrier");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 100;
    let t = RESIDUAL_T0;
    let tick = |oms: &mut LighterQueueOms, dt| residual_tick(oms, dt, 690.1, 0.1);
    for entry in [QuoteSide::Bid, QuoteSide::Ask] {
        let mut oms = residual_oms(&cfg);
        tick(&mut oms, 0);
        let fill = oms.on_fill(900, None, entry, 690.10, 0.0122, 0.0, t + 10);
        assert!(fill.applied);
        let px = tick(&mut oms, 90)
            .iter()
            .find_map(|cmd| match cmd {
                OmsCommand::PlaceAlo { side, price, .. } if *side == entry => Some(*price),
                _ => None,
            })
            .expect("fresh opening quote before deadline");
        oms.record_place_pending(entry, 20, px, 0.04, false, false, t + 91)
            .unwrap();
        for dt in [110, 120] {
            let cmds = tick(&mut oms, dt);
            assert!(
                matches!(cmds.as_slice(), [OmsCommand::CancelOrder { coi: 20, .. }]),
                "{cmds:?}"
            );
            oms.on_order_resting(20, Some(30));
        }
        oms.record_cancel_pending(20, t + 121);
        assert!(tick(&mut oms, 122).is_empty());
        oms.on_order_terminal(20, "canceled", t + 123);
        oms.defer_ioc_retry(t + 130);
        assert!(tick(&mut oms, 129).is_empty());
        assert_residual_ioc(&tick(&mut oms, 130), entry.opposite(), 0.0122);
        oms.record_inflight_ioc(31, entry.opposite(), 0.0122, true, t + 130);
        assert!(tick(&mut oms, 140).is_empty());
    }
    let _ = std::fs::remove_dir_all(dir);
}
