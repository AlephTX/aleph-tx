//! Milestone 21 R2 dual-kernel & same-kernel passive replay regression tests closing
//! Carbon High Round 1 `[P1-1]` (resting passive & `leg1_early_passive_exit_bp` preemption
//! before `next_settlement_ms`) and `[P1-2]` (`HoldForCarry` not overridden below
//! `min_net_savings_bps`).

use super::*;
use crate::strategy::basis_core::{
    FundingClockSample, FundingSettlementConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::funding::LegSettledFunding;
use crate::strategy::track02_allocator::{FundingCarryExitConfig, Track02ExtensionsConfig};

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn book(now_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: dec(bid.0),
        bid_sz: dec(bid.1),
        ask_px: dec(ask.0),
        ask_sz: dec(ask.1),
        bids: vec![(dec(bid.0), dec(bid.1))],
        asks: vec![(dec(ask.0), dec(ask.1))],
    }
}

#[allow(clippy::too_many_arguments)]
fn mk_frame(
    now_ms: u64,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
    funding_clock: Option<FundingClockSample>,
    leg_settlements: [Vec<LegSettledFunding>; 2],
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: None,
        regime: SessionRegime::OffHours,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements,
        fx_quote: None,
    }
}

fn base_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 100.0,
            max_order_usd: 100.0,
            max_total_notional_usd: 100.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 5.0,
            max_oracle_divergence_bps: 50.0,
            require_reference_oracle_for_entry: false,
            residual_policy: Default::default(),
            adl_delta_breaker: Default::default(),
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints {
            primary_step_size: dec("0.1"),
            primary_min_order_size: dec("0.1"),
            primary_min_order_notional_usd: 10.0,
            hedge_step_size: dec("0.1"),
            hedge_min_order_size: dec("0.1"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        },
        primary_taker_fee_bps: 0.0,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: Some(0.0),
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.50,
        tape_session_regime: SessionRegime::OffHours,
        use_dynamic_session_regime: false,
        window,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            drain_flatten_positions: false,
            ..Default::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

#[test]
fn m21_r2_p1_2_hold_for_carry_not_overridden_below_min_net_savings_dual_kernel() {
    // Reproduces Carbon High R1 [P1-2] Counterexample 2 verbatim:
    // funding_exit_weight = 0.0, exit_bp = 0.0, HoldForCarry active (+225 bps/day),
    // adverse_bps = 6.0 bp, min_net_savings_bps = 8.0 bp => target_bp = +2.0 bp.
    // At +0.5 bp close edge (< +2.0 bp), HoldForCarry MUST NOT be overridden!
    let t0 = 1_798_470_000_000_u64;
    let settle_ms = t0 + 10_000;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 15_000,
        drain_end_ms: t0 + 16_000,
    };
    let fc = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 6.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(25.0),
        hedge_daily_carry_bps: Some(250.0), // +225 bps/day => HoldForCarry active
        carry_rates_synchronous: false,
    });
    let frames = vec![
        mk_frame(
            t0,
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            None,
            Default::default(),
        ),
        // t0+1000..1100: open Long Primary outside 5s horizon.
        mk_frame(
            t0 + 1_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_050,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_100,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        // t0+7000..7100 (inside 5s horizon): close edge = +0.5 bp (above 0.0 bp exit_bp,
        // strictly BELOW +2.0 bp target_bp!). HoldForCarry MUST keep holding!
        mk_frame(
            t0 + 7_000,
            ("100.005", "10"),
            ("100.025", "10"),
            ("99.980", "10"),
            ("100.000", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 7_050,
            ("100.005", "10"),
            ("100.025", "10"),
            ("99.980", "10"),
            ("100.000", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 7_100,
            ("100.005", "10"),
            ("100.025", "10"),
            ("99.980", "10"),
            ("100.000", "10"),
            fc,
            Default::default(),
        ),
    ];

    let mut cfg = base_cfg(window);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 5.0,
            convergence_complete_bps: 1.0,
            adverse_carry_flatten_bps_per_day: -1000.0,
            max_hold_hours: 24.0,
            hold_until_convergence_complete: true,
        }),
        ..Default::default()
    });
    cfg.core.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 2_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 5_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 8.0, // target_bp = 0.0 - 6.0 + 8.0 = +2.0 bp
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };

    for (label, rep) in [
        (
            "legacy",
            run_continuous_basis_replay(&cfg, &frames).unwrap(),
        ),
        (
            "same_kernel",
            run_same_kernel_basis_replay(&cfg, &frames).unwrap(),
        ),
    ] {
        assert_eq!(rep.entries_filled, 1, "{label}: must enter");
        assert_eq!(
            rep.exits_filled, 0,
            "{label}: +0.5 bp < +2.0 bp target_bp must NOT override HoldForCarry"
        );
        assert!(
            rep.track02_carry_holds >= 1,
            "{label}: expected HoldForCarry to remain active"
        );
    }
}

#[test]
fn m21_r2_p1_1_same_kernel_resting_passive_and_early_passive_exit_preempted_before_settlement() {
    // Reproduces Carbon High R1 [P1-1] Counterexample 2 verbatim in SameKernel:
    // Part A: With constant +25 bp Primary funding, horizon_ms = 5_000, and
    // leg1_passive_exit_wait_ms = 10_000 + leg1_early_passive_exit_bp = Some(-1.0):
    // At t = settle_ms - 6_000 (1s outside horizon), an early passive Post-Only exit is posted
    // with rest_until_ms = settle_ms + 4_000. When t = settle_ms - 4_500 enters horizon_ms and
    // close edge is -6.0 bp (>= -15 bp floor), SameKernel MUST preempt-cancel the resting passive
    // exit and unwind via IOC BEFORE settle_ms, realizing 0.0 funding outflow!
    let t0 = 1_798_470_000_000_u64;
    let settle_ms = t0 + 15_000;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 25_000,
        drain_end_ms: t0 + 26_000,
    };
    let fc = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 25.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(600.0),
        hedge_daily_carry_bps: Some(0.0),
        carry_rates_synchronous: false,
    });
    let primary_settle = LegSettledFunding {
        at_ms: settle_ms,
        rate: dec("0.0025"),
        oracle_price: dec("100.00"),
        settlement_currency: "USDC".into(),
        pricing_basis: "settled_oracle".into(),
        witness: None,
    };

    let frames = vec![
        mk_frame(
            t0,
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            None,
            Default::default(),
        ),
        // t0+1000..1100: open Long Primary (+0.9) outside horizon (14s before settle_ms).
        mk_frame(
            t0 + 1_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_050,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_100,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        // settle_ms - 6_000 (t0+9000, 1s OUTSIDE 5s horizon): crossing close edge = -2 bp (< 0),
        // passive ask sell @ 100.00 vs hedge ask 100.00 = 0.0 bp >= early_bp (-1.0) -> posts
        // resting Post-Only Leg-1 exit with rest_until_ms = settle_ms + 4_000!
        mk_frame(
            settle_ms - 6_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 5_500,
            ("99.98", "10"),
            ("100.00", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        // settle_ms - 4_500 (INSIDE 5s horizon): spread shifts to -6.0 bp (>= -15 bp floor).
        // Enabled imminent_exit preempt-cancels the resting Post-Only sell here; next tick
        // observes cancel & immediately unwinds via IOC before settle_ms!
        mk_frame(
            settle_ms - 4_500,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 4_000,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 3_500,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 3_000,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        // settle_ms: disabled config is STILL resting past settle_ms and pays -$0.225 funding!
        mk_frame(
            settle_ms,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            None,
            [vec![primary_settle], Vec::new()],
        ),
    ];

    let mut cfg_off = base_cfg(window);
    cfg_off.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_exit_wait_ms: 10_000,
        leg1_early_passive_exit_bp: Some(-1.0),
        ..Default::default()
    });
    cfg_off.core.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 2_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig::default(),
    };
    let mut cfg_on = cfg_off.clone();
    cfg_on.core.funding_settlement.imminent_exit = ImminentFundingExitConfig {
        enabled: true,
        horizon_ms: 5_000,
        min_adverse_funding_bps: 5.0,
        min_net_savings_bps: 2.0,
        exit_edge_floor_bps: -15.0,
        force_ioc: true,
    };

    let rep_off = run_same_kernel_basis_replay(&cfg_off, &frames).unwrap();
    let rep_on = run_same_kernel_basis_replay(&cfg_on, &frames).unwrap();
    let fund_off = rep_off
        .funding_attribution
        .as_ref()
        .map_or(0.0, |a| a.realized_funding_net_usd);
    let fund_on = rep_on
        .funding_attribution
        .as_ref()
        .map_or(0.0, |a| a.realized_funding_net_usd);
    assert!(
        fund_off < -0.20,
        "disabled config must stay resting through settle_ms and pay funding, got {fund_off}"
    );
    assert!(
        fund_on.abs() < 1e-9,
        "enabled imminent_exit must preempt resting passive exit and dodge settle_ms, got {fund_on}"
    );
    assert_eq!(rep_on.exits_filled, 1);
    assert_eq!(rep_on.terminal_inv_primary, 0.0);
    assert!(
        rep_on
            .passive_leg1
            .as_ref()
            .is_some_and(|p| p.posted >= 1 && p.drain_cancels >= 1),
        "expected posted early passive exit to be preempt-canceled via drain_cancels: {:?}",
        rep_on.passive_leg1
    );

    // Part B: Suppression of leg1_early_passive_exit_bp when ALREADY inside horizon_ms with
    // adverse funding active and wide crossing spread (-20 bp < -15 bp floor): MUST NOT post
    // a new resting early passive exit while force_ioc imminent funding is active!
    let frames_suppress = vec![
        mk_frame(
            t0,
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            None,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_050,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_100,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            fc,
            Default::default(),
        ),
        // Inside 5s horizon: crossing close edge = -20 bp (< -15 bp floor), while passive primary
        // ask 100.00 vs hedge ask 100.00 would clear early_bp (-1.0). Must be suppressed!
        mk_frame(
            settle_ms - 4_000,
            ("99.80", "10"),
            ("100.00", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 3_500,
            ("99.80", "10"),
            ("100.00", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc,
            Default::default(),
        ),
    ];
    let rep_sup = run_same_kernel_basis_replay(&cfg_on, &frames_suppress).unwrap();
    assert_eq!(rep_sup.entries_filled, 1);
    assert_eq!(
        rep_sup.passive_leg1.as_ref().map_or(0, |p| p.posted),
        0,
        "early passive exit must be suppressed while imminent adverse funding force_ioc is active"
    );
}
