use super::*;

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
    // Tick 3: first cancel fails -> reverted to Resting.
    steps.push_back((50, 690.00, 690.20, None));
    // Tick 4: retry cancel succeeds!
    steps.push_back((50, 690.00, 690.20, None));
    // Tick 5: verify both resting orders were cleared after retry!
    steps.push_back((
        50,
        690.00,
        690.20,
        Some(Box::new(move || {
            assert_eq!(
                api_assert.state.lock().orders.len(),
                0,
                "failed cancel must revert to Resting and retry on next tick"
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
