use super::*;
use std::sync::Barrier;

fn temp_state_path(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "aleph_acct_guard_{tag}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let path = dir.join("shared_account.json");
    (dir, path)
}

#[test]
fn cross_runner_margin_reservation_enforces_absolute_and_utilization_caps_atomically() {
    let (dir, path) = temp_state_path("caps");
    let cfg = AccountGuardConfig {
        max_account_margin_usd: Some(500.0),
        max_margin_utilization_pct: Some(60.0),
        equity_ttl_ms: 10_000,
    };
    let runner_a = SharedAccountCoordinator::open(&path, "lighter_core:42", cfg).unwrap();
    let runner_b = SharedAccountCoordinator::open(&path, "lighter_core:42", cfg).unwrap();

    // Without equity snapshot, utilization-gated entry fails closed.
    let no_eq = runner_a
        .try_reserve_margin_entry("io:NVDA:110", 0.0, 100.0, 1_000)
        .unwrap();
    assert!(matches!(
        no_eq,
        AccountGuardDecision::BlockedStaleEquity { .. }
    ));

    assert!(
        runner_a
            .update_account_equity("io:NVDA:110", 1_000.0, 1_000)
            .unwrap()
    );
    // Stale equity update with earlier timestamp must be ignored.
    assert!(
        !runner_b
            .update_account_equity("io:TSLA:112", 5_000.0, 999)
            .unwrap()
    );

    // Runner A reserves 300 USD (30% of 1000, <= 500 cap).
    let res_a = runner_a
        .try_reserve_margin_entry("io:NVDA:110", 0.0, 300.0, 1_500)
        .unwrap();
    assert!(res_a.is_allowed());

    // Runner B tries to reserve 250 USD -> total 550 > 500 absolute cap -> BlockedMarginCap.
    let res_b_cap = runner_b
        .try_reserve_margin_entry("io:TSLA:112", 0.0, 250.0, 1_600)
        .unwrap();
    assert!(matches!(
        res_b_cap,
        AccountGuardDecision::BlockedMarginCap {
            cap_usd,
            ..
        } if (cap_usd - 500.0).abs() < 1e-9
    ));

    // Runner B reserves 200 USD -> total 500 <= 500 cap and 50% <= 60% -> Allowed.
    let res_b_ok = runner_b
        .try_reserve_margin_entry("io:TSLA:112", 0.0, 200.0, 1_700)
        .unwrap();
    assert!(res_b_ok.is_allowed());

    // Equity drops to 750 USD: 500/750 = 66.7% > 60% -> next entry fails utilization check.
    assert!(
        runner_a
            .update_account_equity("io:NVDA:110", 750.0, 2_000)
            .unwrap()
    );
    let res_util = runner_a
        .try_reserve_margin_entry("io:NVDA:110", 300.0, 0.0, 2_100)
        .unwrap();
    assert!(matches!(
        res_util,
        AccountGuardDecision::BlockedMarginUtilization { .. }
    ));

    // After equity TTL expires, entries fail closed.
    let res_stale = runner_a
        .try_reserve_margin_entry("io:NVDA:110", 0.0, 10.0, 12_001)
        .unwrap();
    assert!(matches!(
        res_stale,
        AccountGuardDecision::BlockedStaleEquity { .. }
    ));

    // Clock regression relative to equity timestamp also fails closed.
    let res_regress = runner_a
        .try_reserve_margin_entry("io:NVDA:110", 0.0, 10.0, 1_999)
        .unwrap();
    assert!(matches!(
        res_regress,
        AccountGuardDecision::BlockedStaleEquity { .. }
    ));

    // Reconciling Runner B down to 0 restores room for Runner A once equity is refreshed.
    runner_b
        .sync_slot_margin("io:TSLA:112", 0.0, 13_000)
        .unwrap();
    runner_a
        .update_account_equity("io:NVDA:110", 1_000.0, 13_000)
        .unwrap();
    assert!(
        runner_a
            .try_reserve_margin_entry("io:NVDA:110", 0.0, 450.0, 13_100)
            .unwrap()
            .is_allowed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adl_halt_broadcasts_across_runners_is_monotonic_and_never_blocks_defensive_intents() {
    let (dir, path) = temp_state_path("adl");
    let cfg = AccountGuardConfig {
        max_account_margin_usd: Some(1_000.0),
        max_margin_utilization_pct: None,
        equity_ttl_ms: 30_000,
    };
    let runner_a = SharedAccountCoordinator::open(&path, "hl:0x1111", cfg).unwrap();
    let runner_b = SharedAccountCoordinator::open(&path, "hl:0x1111", cfg).unwrap();

    // Runner A latches an explicit-clear ADL halt with 5s cooldown.
    let halt = runner_a
        .trigger_adl_halt("io:NVDA:110", "adl_indicator_rank_5", 5_000, true, 10_000)
        .unwrap();
    assert!(halt.requires_explicit_clear);
    assert_eq!(halt.cooldown_until_ms, 15_000);

    // A weaker cooldown-only trigger from Runner B cannot downgrade explicit-clear or shorten cooldown.
    let merged = runner_b
        .trigger_adl_halt("io:TSLA:112", "margin_warn", 1_000, false, 11_000)
        .unwrap();
    assert!(merged.requires_explicit_clear);
    assert_eq!(merged.cooldown_until_ms, 15_000);

    // Runner B is blocked from new RiskIncreasingEntry even AFTER cooldown expires (explicit clear needed).
    let blocked = runner_b
        .check_intent(
            "io:TSLA:112",
            ExecutionIntentKind::RiskIncreasingEntry,
            0.0,
            50.0,
            99_000,
        )
        .unwrap();
    assert!(matches!(
        blocked,
        AccountGuardDecision::BlockedAdlHalt {
            requires_explicit_clear: true,
            ..
        }
    ));

    // ALL defensive / risk-reducing intents remain strictly EXEMPT even while ADL halt is latched.
    for exempt_intent in [
        ExecutionIntentKind::ReduceOnlyExit,
        ExecutionIntentKind::EmergencyHedge,
        ExecutionIntentKind::Cancel,
        ExecutionIntentKind::CancelAll,
        ExecutionIntentKind::ScheduleCancel,
    ] {
        let dec = runner_b
            .check_intent("io:TSLA:112", exempt_intent, 0.0, 999_999.0, 99_000)
            .unwrap();
        assert_eq!(dec, AccountGuardDecision::AllowedExempt);
    }

    // Explicit clear unlocks entries again.
    assert!(runner_a.clear_adl_halt("io:NVDA:110").unwrap());
    assert!(
        runner_b
            .check_intent(
                "io:TSLA:112",
                ExecutionIntentKind::RiskIncreasingEntry,
                0.0,
                50.0,
                99_500,
            )
            .unwrap()
            .is_allowed()
    );

    // Cooldown-only halt blocks during cooldown & on clock regression, then releases after cooldown.
    runner_a
        .trigger_adl_halt(
            "io:NVDA:110",
            "transient_margin_spike",
            5_000,
            false,
            100_000,
        )
        .unwrap();
    assert!(
        !runner_b
            .check_intent(
                "io:TSLA:112",
                ExecutionIntentKind::RiskIncreasingEntry,
                0.0,
                10.0,
                99_999
            )
            .unwrap()
            .is_allowed()
    );
    assert!(
        !runner_b
            .check_intent(
                "io:TSLA:112",
                ExecutionIntentKind::RiskIncreasingEntry,
                0.0,
                10.0,
                104_999
            )
            .unwrap()
            .is_allowed()
    );
    assert!(
        runner_b
            .check_intent(
                "io:TSLA:112",
                ExecutionIntentKind::RiskIncreasingEntry,
                0.0,
                10.0,
                105_000
            )
            .unwrap()
            .is_allowed()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_account_mismatch_corrupt_state_and_serializes_concurrent_reservations() {
    let (dir, path) = temp_state_path("race");
    let cfg = AccountGuardConfig {
        max_account_margin_usd: Some(100.0),
        max_margin_utilization_pct: None,
        equity_ttl_ms: 30_000,
    };
    let c1 = SharedAccountCoordinator::open(&path, "acct_alpha", cfg).unwrap();

    // Opening the same ledger under a different account_id fails closed.
    assert!(SharedAccountCoordinator::open(&path, "acct_beta", cfg).is_err());

    // 4 concurrent slots each trying to reserve 60 USD against a 100 USD account cap:
    // strictly AT MOST ONE may succeed.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for i in 0..4 {
        let p = path.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let coord = SharedAccountCoordinator::open(&p, "acct_alpha", cfg).unwrap();
            b.wait();
            coord
                .try_reserve_margin_entry(&format!("slot_{i}"), 0.0, 60.0, 1_000)
                .unwrap()
                .is_allowed()
        }));
    }
    let allowed_count = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&ok| ok)
        .count();
    assert_eq!(allowed_count, 1, "exactly one racer may reserve 60/100 USD");

    // Corrupting the file makes risk-increasing entry fail closed while exempt cancels stay allowed.
    std::fs::write(&path, b"{not valid json").unwrap();
    assert!(
        c1.check_intent(
            "slot_0",
            ExecutionIntentKind::RiskIncreasingEntry,
            0.0,
            1.0,
            2_000
        )
        .is_err()
    );
    assert_eq!(
        c1.check_intent("slot_0", ExecutionIntentKind::CancelAll, 0.0, 1.0, 2_000)
            .unwrap(),
        AccountGuardDecision::AllowedExempt
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn foreign_pid_nonzero_slot_fails_closed_until_sync_and_rejects_symlinks_nonregular_oversize() {
    let (dir, path) = temp_state_path("pid_and_fs");
    let cfg = AccountGuardConfig {
        max_account_margin_usd: Some(500.0),
        max_margin_utilization_pct: None,
        equity_ttl_ms: 30_000,
    };
    let coord = SharedAccountCoordinator::open(&path, "lighter_core:99", cfg).unwrap();

    // Simulate a crashed prior runner PID (distinct from std::process::id()) holding 400 USD.
    let foreign_pid = std::process::id().wrapping_add(1).max(1);
    let mut state = coord.snapshot().unwrap();
    state.slots.insert(
        "io:NVDA:110".to_owned(),
        AccountMarginSlot {
            pid: foreign_pid,
            margin_used_usd: 400.0,
            updated_at_ms: 1_000,
        },
    );
    std::fs::write(&path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    // Unreconciled restart MUST NOT clobber foreign PID's 400 USD reservation.
    let blocked = coord
        .try_reserve_margin_entry("io:NVDA:110", 0.0, 400.0, 2_000)
        .unwrap();
    assert_eq!(
        blocked,
        AccountGuardDecision::BlockedUnreconciledSlot {
            slot_id: "io:NVDA:110".to_owned(),
            owner_pid: foreign_pid,
            retained_margin_usd: 400.0,
        }
    );
    // Foreign reservation must remain intact on disk.
    let after = coord.snapshot().unwrap();
    assert_eq!(after.slots["io:NVDA:110"].pid, foreign_pid);
    assert!((after.slots["io:NVDA:110"].margin_used_usd - 400.0).abs() < 1e-9);
    // Defensive intents remain exempt even on an unreconciled slot.
    assert_eq!(
        coord
            .check_intent(
                "io:NVDA:110",
                ExecutionIntentKind::ReduceOnlyExit,
                0.0,
                400.0,
                2_000
            )
            .unwrap(),
        AccountGuardDecision::AllowedExempt
    );

    // Explicit reconciliation via sync_slot_margin claims PID ownership and restores entry gating.
    coord.sync_slot_margin("io:NVDA:110", 150.0, 2_500).unwrap();
    assert!(
        coord
            .try_reserve_margin_entry("io:NVDA:110", 150.0, 200.0, 2_600)
            .unwrap()
            .is_allowed()
    );

    // Oversized state file (> 1 MiB) fails closed.
    std::fs::write(&path, vec![b' '; (MAX_ACCOUNT_STATE_BYTES as usize) + 64]).unwrap();
    assert!(coord.snapshot().is_err());

    // Symlinked state path and symlinked lock path fail closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_target = dir.join("real_target.json");
        std::fs::write(&real_target, b"{}").unwrap();

        let sym_state = dir.join("sym_state.json");
        symlink(&real_target, &sym_state).unwrap();
        assert!(SharedAccountCoordinator::open(&sym_state, "lighter_core:99", cfg).is_err());

        let sym_lock_base = dir.join("sym_lock_base.json");
        let sym_lock = dir.join("sym_lock_base.json.lock");
        symlink(&real_target, &sym_lock).unwrap();
        assert!(SharedAccountCoordinator::open(&sym_lock_base, "lighter_core:99", cfg).is_err());
    }

    // Non-regular directory in place of state file fails closed.
    let dir_state = dir.join("not_a_file.json");
    std::fs::create_dir(&dir_state).unwrap();
    assert!(SharedAccountCoordinator::open(&dir_state, "lighter_core:99", cfg).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
