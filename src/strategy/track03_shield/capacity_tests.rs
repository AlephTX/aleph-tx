use super::*;

#[test]
fn capacity_tracker_enforces_quota_cap_prestart_and_60s_peaks() {
    let cfg = Track03CapacityConfig {
        declared_start_ms: Some(10_000),
        block_entries_before_declared_start: true,
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 5,
            entry_soft_cap_pct: 80, // soft limit = 4
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        portfolio_max_gross_notional_usd: Some(400.0),
        reserve_cancel_headroom: false,
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    assert_eq!(
        t.admit_entry_order(9_999, 0.0, 200.0, 0, 0),
        Track03EntryAdmission::BlockedPreStart
    );
    t.record_fills_at(9_999, 1);
    assert_eq!(
        t.admit_entry_order(10_000, 250.0, 200.0, 0, 0),
        Track03EntryAdmission::BlockedPortfolioCap
    );
    assert_eq!(
        t.admit_entry_order(10_000, 100.0, 200.0, 0, 0),
        Track03EntryAdmission::Allowed
    );
    // Same-tick 5th order exceeds soft limit (4) under PerTransaction when pending_tick_events=4.
    assert_eq!(
        t.admit_entry_order(10_000, 100.0, 50.0, 4, 0),
        Track03EntryAdmission::BlockedQuota
    );
    t.record_tick_dispatches(10_000, 2, 2, 0);
    // Weight is now 4 == soft limit, so next risk-increasing entry is quota-blocked.
    assert_eq!(
        t.admit_entry_order(10_500, 100.0, 100.0, 0, 0),
        Track03EntryAdmission::BlockedQuota
    );
    // Advancing past 60s window expires prior weight cleanly.
    assert_eq!(
        t.admit_entry_order(70_000, 100.0, 100.0, 0, 0),
        Track03EntryAdmission::Allowed
    );
    t.observe_exposure(150.0, 350.0);
    let rep = t.snapshot(2.5, 500_000.0);
    assert_eq!(rep.peak_1m_order_events, 4);
    assert_eq!(rep.peak_1m_cancel_events, 2);
    assert_eq!(rep.peak_1m_place_events, 2);
    assert_eq!(rep.peak_1m_batch_requests, 1);
    assert_eq!(rep.peak_1m_budget_weight, 4);
    assert_eq!(rep.quota_blocked_entries, 2);
    assert_eq!(rep.portfolio_cap_blocked_entries, 1);
    assert_eq!(rep.fills_before_declared_start, 1);
    assert!((rep.maker_only_usd_per_m - (-5.0)).abs() < 1e-9);
    assert!(rep.qualified_maker_volume_usd.is_none());
    assert!((rep.unverified_maker_volume_usd - 500_000.0).abs() < 1e-9);
    assert_eq!(rep.budget_max_weight_per_window, Some(5));
    assert_eq!(rep.budget_overflow_dispatches, 0);
    assert_eq!(rep.quota_feasible, Some(true));
}

#[test]
fn exempt_cancel_weight_above_venue_limit_marks_quota_infeasible() {
    let cfg = Track03CapacityConfig {
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 5,
            entry_soft_cap_pct: 80,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    // Entries stop at the soft cap, but exempt cancels keep dispatching past the hard limit.
    t.record_tick_dispatches(1_000, 0, 4, 0);
    t.record_tick_dispatches(2_000, 0, 3, 0);
    t.record_tick_dispatches(3_000, 0, 1, 0);
    let rep = t.snapshot(0.0, 0.0);
    assert_eq!(rep.peak_1m_budget_weight, 8);
    assert_eq!(rep.budget_overflow_dispatches, 2);
    assert_eq!(rep.quota_feasible, Some(false));

    let unmetered = Track03CapacityTracker::new(None)
        .unwrap()
        .snapshot(0.0, 0.0);
    assert_eq!(unmetered.budget_max_weight_per_window, None);
    assert_eq!(unmetered.quota_feasible, None);
}

#[test]
fn overflow_uses_the_configured_window_independently_of_minute_telemetry() {
    let cfg = Track03CapacityConfig {
        order_budget: Some(OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        ..Track03CapacityConfig::default()
    };
    let mut tracker = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    tracker.record_tick_dispatches(1000, 0, 8, 0);
    tracker.record_tick_dispatches(11000, 0, 8, 0);
    let report = tracker.snapshot(0.0, 0.0);
    assert_eq!(report.peak_1m_budget_weight, 16);
    assert_eq!(report.quota_feasible, Some(true));
}

#[test]
fn reserve_cancel_headroom_counts_own_cancel_and_owed_exempt_tx() {
    let budget = OrderBudgetConfig {
        window_ms: 60_000,
        max_weight_per_window: 10,
        entry_soft_cap_pct: 80, // soft limit = 8
        ..OrderBudgetConfig::default()
    };
    let mk = |reserve: bool| Track03CapacityConfig {
        order_budget: Some(budget),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        reserve_cancel_headroom: reserve,
        ..Track03CapacityConfig::default()
    };
    let mut plain = Track03CapacityTracker::new(Some(&mk(false))).unwrap();
    let mut reserved = Track03CapacityTracker::new(Some(&mk(true))).unwrap();
    plain.record_tick_dispatches(1_000, 3, 0, 0);
    reserved.record_tick_dispatches(1_000, 3, 0, 0);
    // Window weight 3; 3 live resting orders + 1 open position owe 4 exempt tx.
    // Plain: 3 + 1 <= 8 admits. Reserved: 3 + 1 (place) + 1 (own cancel) + 4 owed = 9 > 8 blocks.
    assert_eq!(
        plain.admit_entry_order(1_100, 0.0, 100.0, 0, 4),
        Track03EntryAdmission::Allowed
    );
    assert_eq!(
        reserved.admit_entry_order(1_100, 0.0, 100.0, 0, 4),
        Track03EntryAdmission::BlockedQuota
    );
    // With 2 owed: 3 + 1 + 1 + 2 = 7 <= 8 admits.
    assert_eq!(
        reserved.admit_entry_order(1_100, 0.0, 100.0, 0, 2),
        Track03EntryAdmission::Allowed
    );
    // Settling every reserved tx keeps the rolling weight at the soft limit, inside the hard limit.
    reserved.record_tick_dispatches(1_200, 1, 0, 0);
    reserved.record_tick_dispatches(1_300, 0, 3, 1);
    let rep = reserved.snapshot(0.0, 0.0);
    assert_eq!(rep.peak_1m_budget_weight, 8);
    assert_eq!(rep.quota_feasible, Some(true));
}

#[test]
fn hard_429_cooldown_blocks_entries_and_cancels_until_expiry() {
    let cfg = Track03CapacityConfig {
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 5,
            entry_soft_cap_pct: 80,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        reserve_cancel_headroom: true,
        enforce_hard_429_cooldown_ms: Some(60_000),
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    t.record_tick_dispatches(1_000, 0, 4, 0);
    assert!(t.admit_cancel_or_exit(1_500));
    // Push rolling weight to 6 > 5 -> triggers 60s hard 429 cooldown at 2_000..62_000.
    t.record_tick_dispatches(2_000, 0, 2, 0);
    assert!(t.is_in_hard_429_cooldown(2_500));
    assert!(!t.admit_cancel_or_exit(2_500));
    assert_eq!(
        t.admit_entry_order(2_500, 0.0, 50.0, 0, 0),
        Track03EntryAdmission::BlockedQuota
    );
    // After 62_000ms, cooldown lifts and rolling window expires.
    assert!(!t.is_in_hard_429_cooldown(62_000));
    assert!(t.admit_cancel_or_exit(62_000));
    let rep = t.snapshot(0.0, 0.0);
    assert_eq!(rep.hard_429_triggers, 1);
    assert_eq!(rep.hard_429_blocked_entries, 1);
    assert_eq!(rep.hard_429_blocked_cancels, 1);
    assert_eq!(rep.quota_feasible, Some(false));
}

#[test]
fn net_beta_cap_validation_and_three_invariants() {
    for bad in [0.0, -50.0, f64::NAN, f64::INFINITY] {
        let bad_cfg = Track03CapacityConfig {
            portfolio_max_net_notional_usd: Some(bad),
            ..Track03CapacityConfig::default()
        };
        assert!(Track03CapacityTracker::new(Some(&bad_cfg)).is_err());
    }

    let cfg = Track03CapacityConfig {
        portfolio_max_net_notional_usd: Some(400.0),
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();

    // Invariant 1: pos = -$600 + reduce_only bid = $600 -> long_net_wc = $0.
    // Admits $400 opening bid, blocks $401 (prevents jumping to +$1,000 if both fill).
    let mut exp = Track03PortfolioExposure::default();
    exp.add_arm(-6.0, 100.0, 6.0, 0.0, 0.0, true);
    assert!((exp.long_net_wc_usd - 0.0).abs() < 1e-9);
    assert_eq!(
        t.admit_entry_order_with_net(
            1_000,
            exp.worst_case_usd,
            Some(exp.long_net_wc_usd),
            401.0,
            0,
            0,
        ),
        Track03EntryAdmission::BlockedPortfolioNetCap
    );
    assert_eq!(
        t.admit_entry_order_with_net(
            1_000,
            exp.worst_case_usd,
            Some(exp.long_net_wc_usd),
            400.0,
            0,
            0,
        ),
        Track03EntryAdmission::Allowed
    );
    // Invariant 3: intra-tick mutation blocks another arm on the same tick.
    exp.apply_resting_delta(QuoteSide::Bid, 400.0, false, 1.0);
    assert_eq!(
        t.admit_entry_order_with_net(
            1_000,
            exp.worst_case_usd,
            Some(exp.long_net_wc_usd),
            50.0,
            0,
            0,
        ),
        Track03EntryAdmission::BlockedPortfolioNetCap
    );
    // Invariant 2: net_cap_exceeded triggers Keep->Cancel on breach and rejects non-finite mids.
    assert!(!t.net_cap_exceeded(400.0));
    assert!(t.net_cap_exceeded(401.0));
    assert!(t.net_cap_exceeded(f64::INFINITY));
    assert_eq!(
        t.admit_entry_order_with_net(1_000, 0.0, Some(f64::INFINITY), 50.0, 0, 0),
        Track03EntryAdmission::BlockedPortfolioNetCap
    );
    // Reduce-only bypasses net cap even when reserve_cancel_headroom calls admit with None.
    assert_eq!(
        t.admit_entry_order_with_net(1_000, 0.0, None, 0.0, 0, 0),
        Track03EntryAdmission::Allowed
    );
    exp.apply_resting_delta(QuoteSide::Bid, 400.0, false, -1.0);
    t.record_step_exp(1_000, 1, 0, 0, 0, exp);
    let rep = t.snapshot(0.0, 0.0);
    assert_eq!(rep.portfolio_net_cap_usd, Some(400.0));
    assert_eq!(rep.portfolio_net_cap_blocked_entries, 3);
    assert!((rep.peak_portfolio_signed_net_abs_usd - 600.0).abs() < 1e-9);
}

#[test]
fn missing_or_non_finite_mid_fails_closed_for_gross_cap_without_nan_peak() {
    let cfg = Track03CapacityConfig {
        portfolio_max_gross_notional_usd: Some(500.0),
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    for bad_mid in [0.0, -10.0, f64::NAN, f64::INFINITY] {
        let mut exp = Track03PortfolioExposure::default();
        exp.add_arm(2.0, bad_mid, 0.0, 0.0, 0.0, false);
        assert!(exp.pos_gross_usd.is_infinite(), "bad_mid={bad_mid}");
        assert!(exp.worst_case_usd.is_infinite(), "bad_mid={bad_mid}");
        assert_eq!(
            t.admit_entry_order(1_000, exp.worst_case_usd, 50.0, 0, 0),
            Track03EntryAdmission::BlockedPortfolioCap
        );
    }
    assert_eq!(
        t.admit_entry_order(1_000, f64::NAN, 50.0, 0, 0),
        Track03EntryAdmission::BlockedPortfolioCap
    );
    assert_eq!(
        t.admit_entry_order(1_000, 100.0, f64::NAN, 0, 0),
        Track03EntryAdmission::BlockedPortfolioCap
    );
    let snap = t.snapshot(0.0, 0.0);
    assert!(snap.peak_admitted_entry_exposure_usd.is_finite());
    assert_eq!(snap.peak_admitted_entry_exposure_usd, 0.0);
}

#[test]
fn split_create_and_cancel_buckets_enforce_lighter_standard_40_40_limits() {
    let cfg = Track03CapacityConfig {
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 60,
            entry_soft_cap_pct: 100,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        reserve_cancel_headroom: true,
        max_creates_per_window: Some(40),
        max_cancels_per_window: Some(40),
        enforce_hard_429_cooldown_ms: Some(15_000),
        ..Track03CapacityConfig::default()
    };
    let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();

    // 6 creates + 42 cancels = 48 <= 60 pooled, yet cancels breach 40/60s L2CancelOrder cap!
    t.record_tick_dispatches(1_000, 6, 40, 0);
    let r0 = t.snapshot(0.0, 0.0);
    assert_eq!(r0.quota_feasible, Some(true));
    assert_eq!(r0.cancel_budget_overflow_dispatches, 0);
    // Cancel bucket is at 40/40 -> new opening entry (needing 1 future cancel) must be blocked!
    assert_eq!(
        t.admit_entry_order_split(1_000, 0.0, Some(0.0), 100.0, 0, 0, 0, 0, 0, false),
        Track03EntryAdmission::BlockedQuota
    );
    // Exempt cancel storm pushes cancels to 42/40 -> overflow + hard 429 cooldown!
    t.record_tick_dispatches(2_000, 0, 2, 0);
    let r1 = t.snapshot(0.0, 0.0);
    assert_eq!(r1.quota_feasible, Some(false));
    assert_eq!(r1.budget_overflow_dispatches, 1);
    assert_eq!(r1.cancel_budget_overflow_dispatches, 1);
    assert_eq!(r1.create_budget_overflow_dispatches, 0);
    assert_eq!(r1.hard_429_triggers, 1);
    assert!(t.is_in_hard_429_cooldown(16_999));
    assert!(!t.is_in_hard_429_cooldown(17_000));

    // Create bucket counts places + IOCs (`L2CreateOrder`): 38 places + 2 IOCs = 40/40.
    let mut t2 = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    t2.record_tick_dispatches(1_000, 38, 0, 1);
    // With 1 open position (owed_exits = 1) + 1 new entry -> needs 1 + (1 + 1) = 3 creates (39+3=42>40).
    assert_eq!(
        t2.admit_entry_order_split(1_000, 0.0, Some(0.0), 100.0, 0, 0, 0, 1, 0, false),
        Track03EntryAdmission::BlockedQuota
    );
    // Exempt IOC #2 pushes create_tx to 40/40 (still feasible), IOC #3 pushes to 41/40 (overflow).
    t2.record_tick_dispatches(2_000, 0, 0, 1);
    assert_eq!(t2.snapshot(0.0, 0.0).quota_feasible, Some(true));
    t2.record_tick_dispatches(3_000, 0, 0, 1);
    let r2 = t2.snapshot(0.0, 0.0);
    assert_eq!(r2.peak_1m_ioc_events, 3);
    assert_eq!(r2.peak_1m_create_tx_events, 41);
    assert_eq!(r2.create_budget_overflow_dispatches, 1);
    assert_eq!(r2.cancel_budget_overflow_dispatches, 0);
    assert_eq!(r2.quota_feasible, Some(false));

    // P1-2 regression: create_budget reserves future IOC exits for live unfilled opening quotes!
    // At 37/40 creates used, placing opening b0 (need=2 -> 39<=40) succeeds, then same-tick opening
    // a0 sees pending_creates=1 and owed_opening_resting=1 (b0's future exit) -> need=4 -> 41>40 BLOCKED!
    let mut t3 = Track03CapacityTracker::new(Some(&cfg)).unwrap();
    t3.record_tick_dispatches(1_000, 37, 0, 0);
    assert_eq!(
        t3.admit_entry_order_split(1_000, 0.0, Some(0.0), 100.0, 0, 0, 0, 0, 0, false),
        Track03EntryAdmission::Allowed
    );
    assert_eq!(
        t3.admit_entry_order_split(1_000, 100.0, Some(0.0), 100.0, 1, 0, 1, 0, 1, false),
        Track03EntryAdmission::BlockedQuota
    );
    t3.record_tick_dispatches(1_000, 1, 0, 0);
    // Next tick at 38/40 with 1 resting opening quote: second opening quote needs 1 + (0 + 1 + 1) = 3 -> 41>40 BLOCKED.
    assert_eq!(
        t3.admit_entry_order_split(2_000, 100.0, Some(0.0), 100.0, 0, 0, 1, 0, 1, false),
        Track03EntryAdmission::BlockedQuota
    );
    // Even if b0 fills and exits via exempt ReduceOnlyIoc -> 39/40 <= 40, strictly quota-feasible!
    t3.record_tick_dispatches(3_000, 0, 0, 1);
    let r3 = t3.snapshot(0.0, 0.0);
    assert_eq!(r3.quota_feasible, Some(true));
    assert_eq!(r3.create_budget_overflow_dispatches, 0);
}
