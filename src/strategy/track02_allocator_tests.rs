use super::*;

#[test]
fn edge_per_quota_allocator_applies_off_hours_1_5x_imr_and_ranks_fairly() {
    let alloc = EdgePerQuotaAllocator::new(EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        off_hours_imr_multiplier: 1.5,
        max_single_symbol_quota_share: 0.60,
    });
    let cands = vec![
        PairOpportunity {
            symbol: "NVDA".into(),
            net_expected_edge_bps: 6.0,
            requested_notional_usd: 1_000.0,
            base_imr_fraction: 0.20,
            is_off_hours: true, // effective IMR = 0.30, edge/IMR = 20.0
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
            min_executable_notional_usd: 0.0,
        },
        PairOpportunity {
            symbol: "BTC".into(),
            net_expected_edge_bps: 5.0,
            requested_notional_usd: 1_000.0,
            base_imr_fraction: 0.20,
            is_off_hours: false, // effective IMR = 0.20, edge/IMR = 25.0 (wins first!)
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
            min_executable_notional_usd: 0.0,
        },
    ];
    let res = alloc.allocate(&cands, 400.0);
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].symbol, "BTC");
    assert!((res[0].effective_imr_fraction - 0.20).abs() < 1e-9);
    assert!((res[0].margin_required_usd - 200.0).abs() < 1e-6);
    assert_eq!(res[1].symbol, "NVDA");
    assert!((res[1].effective_imr_fraction - 0.30).abs() < 1e-9);
    let total_margin: f64 = res.iter().map(|r| r.margin_required_usd).sum();
    assert!((total_margin - 400.0).abs() < 1e-6);
}

#[test]
fn edge_per_quota_allocator_shares_symbol_cap_across_opportunities() {
    let first = PairOpportunity {
        symbol: "NVDA".into(),
        net_expected_edge_bps: 8.0,
        requested_notional_usd: 150.0,
        base_imr_fraction: 0.20,
        is_off_hours: false,
        actionable: true,
        expected_api_weight: 1.0,
        existing_symbol_margin_usd: 0.0,
        min_executable_notional_usd: 0.0,
    };
    let second = PairOpportunity {
        net_expected_edge_bps: 7.0,
        requested_notional_usd: 1_000.0,
        ..first.clone()
    };
    let third = PairOpportunity {
        net_expected_edge_bps: 6.0,
        ..second.clone()
    };
    let other_symbol = PairOpportunity {
        symbol: "AAPL".into(),
        net_expected_edge_bps: 5.0,
        ..second.clone()
    };
    let result =
        EdgePerQuotaAllocator::default().allocate(&[first, second, third, other_symbol], 100.0);

    assert_eq!(result.len(), 3);
    assert_eq!(result[0].symbol, "NVDA");
    assert_eq!(result[1].symbol, "NVDA");
    assert_eq!(result[2].symbol, "AAPL");
    assert!((result[0].margin_required_usd - 30.0).abs() < 1e-9);
    assert!((result[1].margin_required_usd - 15.0).abs() < 1e-9);
    assert!((result[2].margin_required_usd - 45.0).abs() < 1e-9);
}

#[test]
fn edge_per_quota_allocator_reserves_combined_imr_above_full_notional() {
    let pair = PairOpportunity {
        symbol: "NVDA".into(),
        net_expected_edge_bps: 8.0,
        requested_notional_usd: 100.0,
        base_imr_fraction: 0.80,
        is_off_hours: true,
        actionable: true,
        expected_api_weight: 1.0,
        existing_symbol_margin_usd: 0.0,
        min_executable_notional_usd: 0.0,
    };
    let result = EdgePerQuotaAllocator::default().allocate(&[pair], 100.0);

    assert_eq!(result.len(), 1);
    assert!((result[0].effective_imr_fraction - 1.20).abs() < 1e-9);
    assert!((result[0].allocated_notional_usd - 37.50).abs() < 1e-9);
    assert!((result[0].margin_required_usd - 45.0).abs() < 1e-9);
}

#[test]
fn l2_depth_clip_sizer_respects_slippage_and_fraction() {
    let sizer = L2DepthClipSizer::new(L2DepthClipConfig {
        max_slippage_bps: 5.0,
        depth_utilization_fraction: 0.25,
        hard_max_clip_usd: 5_000.0,
    });
    let asks = [
        DepthLevel {
            price: 100.00,
            base_size: 20.0, // $2,000 (0 bps)
        },
        DepthLevel {
            price: 100.04,
            base_size: 20.0, // $2,000.8 (4 bps <= 5 bps)
        },
        DepthLevel {
            price: 100.50,
            base_size: 1_000.0, // 50 bps (> 5 bps -> ignored)
        },
    ];
    // Eligible depth = $4,000.80, 25% cap = $1,000.20
    let capped = sizer.cap_clip_notional(3_000.0, &asks);
    assert!((capped - 1_000.20).abs() < 1e-6);
}

#[test]
fn hybrid_hedge_planner_and_funding_carry_exit_cover_all_regimes() {
    let planner = HybridHedgePlanner::default();
    let calm = planner.plan(1.0, 6.0, 50, 1_000);
    assert!((calm.passive_post_only_base + calm.urgent_ioc_base - 1.0).abs() < 1e-9);
    assert!(calm.passive_post_only_base >= 0.70);

    let expired = planner.plan(4.0, 2.0, 1_000, 1_000);
    assert_eq!(expired.passive_post_only_base, 0.0);
    assert_eq!(expired.urgent_ioc_base, 4.0);

    let cfg = FundingCarryExitConfig::default();
    assert_eq!(
        FundingCarryExitDecision::evaluate(cfg, 4.0, 0.1, 10.0),
        FundingCarryExitDecision::HoldForCarry
    );
    assert_eq!(
        FundingCarryExitDecision::evaluate(cfg, 0.5, 0.2, 10.0),
        FundingCarryExitDecision::PassiveUnwind
    );
    assert_eq!(
        FundingCarryExitDecision::evaluate(cfg, -5.0, 3.0, 2.0),
        FundingCarryExitDecision::UrgentFlatten
    );
    assert_eq!(
        FundingCarryExitDecision::evaluate(cfg, 3.0, 1.0, 72.0),
        FundingCarryExitDecision::PassiveUnwind
    );
    // Legacy default holds when convergence is incomplete and carry is below min_carry.
    assert_eq!(
        FundingCarryExitDecision::evaluate(cfg, 0.0, 2.0, 1.0),
        FundingCarryExitDecision::HoldForCarry
    );
    // Decoupled mode allows BasisCore exits to unwind when carry is below min_carry.
    let decoupled = FundingCarryExitConfig {
        hold_until_convergence_complete: false,
        ..cfg
    };
    assert_eq!(
        FundingCarryExitDecision::evaluate(decoupled, 0.0, 2.0, 1.0),
        FundingCarryExitDecision::PassiveUnwind
    );
    assert_eq!(
        FundingCarryExitDecision::evaluate(decoupled, 3.0, 2.0, 1.0),
        FundingCarryExitDecision::HoldForCarry
    );
}

#[test]
fn carry_exit_hourly_period_converts_to_daily_hold_and_flatten() {
    let ext_1h = Track02ExtensionsConfig {
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 5.0,
            convergence_complete_bps: 0.4,
            adverse_carry_flatten_bps_per_day: -3.0,
            max_hold_hours: 72.0,
            hold_until_convergence_complete: false,
        }),
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    };
    // +0.25 bps/hr * 24 = +6.0 bps/day >= 5.0 -> HoldForCarry
    assert_eq!(
        evaluate_track02_carry_exit(&ext_1h, BpsPerPeriod(0.25), 0.1, 3_600_000),
        Some(FundingCarryExitDecision::HoldForCarry)
    );
    // -0.20 bps/hr * 24 = -4.8 bps/day <= -3.0 -> UrgentFlatten
    assert_eq!(
        evaluate_track02_carry_exit(&ext_1h, BpsPerPeriod(-0.20), 0.1, 3_600_000),
        Some(FundingCarryExitDecision::UrgentFlatten)
    );
    // 8h settlement (28_800_000 ms => 3 periods/day): +0.25 bps/8h = +0.75 bps/day -> PassiveUnwind;
    // +2.0 bps/8h = +6.0 bps/day -> HoldForCarry.
    let ext_8h = Track02ExtensionsConfig {
        funding_period_ms: Some(28_800_000),
        ..ext_1h
    };
    assert_eq!(
        evaluate_track02_carry_exit(&ext_8h, BpsPerPeriod(0.25), 0.1, 3_600_000),
        Some(FundingCarryExitDecision::PassiveUnwind)
    );
    assert_eq!(
        evaluate_track02_carry_exit(&ext_8h, BpsPerPeriod(2.0), 0.1, 3_600_000),
        Some(FundingCarryExitDecision::HoldForCarry)
    );
}

#[test]
fn passive_leg1_cancel_threshold_distinguishes_entry_normal_exit_and_early_exit() {
    use crate::strategy::sequential_basis::EntropyLighterConfig;
    let mut cfg = EntropyLighterConfig {
        exit_bp: 0.0,
        entropy_entry_fee_bps: 1.5,
        entropy_maker_fee_bps: Some(0.0),
        entropy_exit_fee_bps: 1.5,
        lighter_entry_fee_bps: 0.0,
        lighter_exit_fee_bps: 0.0,
        track02_extensions: Some(Track02ExtensionsConfig {
            leg1_passive_wait_ms: 0,
            leg1_passive_exit_wait_ms: 2_500,
            leg1_passive_cancel_edge_floor_bps: Some(5.0),
            ..Track02ExtensionsConfig::default()
        }),
        ..EntropyLighterConfig::default()
    };
    // Entry compares raw net edge after roundtrip taker entry (1.5) + passive exit (0.0) against +5.0.
    assert_eq!(
        cfg.passive_leg1_cancel_threshold_and_fees(true),
        Some((5.0, 1.5))
    );
    // Normal passive exit compares raw exit edge (0 fees) against exit_bp - floor (-5.0), so
    // an edge of 0.0 bps does NOT cancel on tick 1.
    let (exit_thresh, exit_fees) = cfg.passive_leg1_cancel_threshold_and_fees(false).unwrap();
    assert_eq!((exit_thresh, exit_fees), (-5.0, 0.0));
    assert!(0.0 >= exit_thresh);

    // Early passive exit uses early_ref_bp - floor and charges maker + lighter_exit fees.
    cfg.lighter_exit_fee_bps = 0.25;
    cfg.track02_extensions
        .as_mut()
        .unwrap()
        .leg1_early_passive_exit_bp = Some(1.0);
    assert_eq!(
        cfg.passive_leg1_cancel_threshold_and_fees(false),
        Some((-4.0, 0.25))
    );
}
