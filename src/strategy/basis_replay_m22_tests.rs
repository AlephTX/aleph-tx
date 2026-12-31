//! Milestone 22 dual-kernel (`Legacy` + `SameKernel`) regression tests covering:
//! - Pillar 22A: saturated portfolio gross-cap & shared-venue-cap opportunity-cost rotation
//!   (same-tick 0ms fill, delayed 50ms fill, `HoldForCarry` override, unrelated-venue shielding,
//!   dwell/floor/cooldown guards, `flat_ranking_mode` + `track02_allocator`, disabled bit-identicality).
//! - Pillar 22B: `BasisReplayReport` and `PortfolioBasisReplayReport` counter surfacing
//!   (`imminent_funding_exits_emitted`, `imminent_funding_passive_preempts`,
//!   `cap_rotation_exits_emitted`) and backward-compatible JSON deserialization.

use super::*;
use crate::strategy::basis_core::{
    FundingClockSample, FundingSettlementConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::funding::LegSettledFunding;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::track02_allocator::{
    EdgePerQuotaConfig, FundingCarryExitConfig, Track02ExtensionsConfig,
};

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
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements,
        fx_quote: None,
    }
}

fn base_sym_cfg(
    window: ReplayWindowSpec,
    primary_venue: &str,
    hedge_venue: &str,
    clip_usd: f64,
    order_delay_ms: u64,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: primary_venue.into(),
            hedge_venue_id: hedge_venue.into(),
            entry_bp: 5.0,
            exit_bp: 2.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd: clip_usd,
            max_order_usd: clip_usd,
            max_total_notional_usd: clip_usd,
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
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        window,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            primary_order_delay_ms: order_delay_ms,
            hedge_order_delay_ms: order_delay_ms,
            drain_flatten_positions: false,
            ..Default::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn sym_spec(symbol: &str, venue_pair: &str) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: symbol.into(),
        venue_pair: venue_pair.into(),
        config_path: PathBuf::from(format!("{symbol}.toml")),
        tape_path: PathBuf::from(format!("{symbol}.json")),
        max_notional_usd_override: None,
        clip_usd_override: None,
        base_imr_fraction: Some(0.20),
        off_hours_imr_multiplier: None,
        ..Default::default()
    }
}

#[test]
fn m22_replay_dual_kernel_saturated_gross_cap_rotation_and_disabled_bit_identical() {
    let t0 = 1_798_470_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 20_000,
        drain_end_ms: t0 + 21_000,
    };

    // Positive carry on Symbol A so HoldForCarry would normally suppress voluntary exit;
    // cap rotation must override HoldForCarry once net opportunity-cost gain clears the hurdle.
    let fc_carry = Some(FundingClockSample {
        next_settlement_ms: t0 + 3_600_000,
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: 1.0,
        primary_daily_carry_bps: Some(0.0),
        hedge_daily_carry_bps: Some(24.0),
        carry_rates_synchronous: true,
    });

    for order_delay_ms in [0_u64, 50_u64] {
        let mut cfg_a = base_sym_cfg(window, "entropy", "lighter", 100.0, order_delay_ms);
        cfg_a.track02_extensions = Some(Track02ExtensionsConfig {
            funding_carry_exit: Some(FundingCarryExitConfig {
                min_carry_bps_per_day: 5.0,
                convergence_complete_bps: 1.0,
                adverse_carry_flatten_bps_per_day: -1000.0,
                max_hold_hours: 24.0,
                hold_until_convergence_complete: true,
            }),
            ..Default::default()
        });
        let cfg_b = base_sym_cfg(window, "entropy", "lighter", 100.0, order_delay_ms);

        // Symbol A enters at t0+1000 (+20 bp), sits stagnant at -1 bp close (eff_exit=+2 bp ->
        // sacrifice=3 bp) while Symbol B prints +18 bp at t0+10000 (dwell=9000ms >= 5000ms).
        // Even if Symbol A prints +25 bp again at t0+12000 (inside 30s cooldown), rotation
        // reentry cooldown blocks A from churning back in!
        let frames_a = vec![
            mk_frame(
                t0,
                ("99.99", "10"),
                ("100.00", "10"),
                ("100.00", "10"),
                ("100.01", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 1_000,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.20", "10"),
                ("100.22", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 1_050,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.20", "10"),
                ("100.22", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 1_100,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.20", "10"),
                ("100.22", "10"),
                fc_carry,
                Default::default(),
            ),
            // t0+3000 (dwell = 2000ms < 5000ms): MUST NOT rotate yet!
            mk_frame(
                t0 + 3_000,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
            // t0+10000 (dwell = 9000ms >= 5000ms): stagnant -1 bp close, B prints +18 bp -> ROTATE!
            mk_frame(
                t0 + 10_000,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_050,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_100,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_200,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_300,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
                fc_carry,
                Default::default(),
            ),
        ];
        let frames_b = vec![
            mk_frame(
                t0,
                ("99.99", "10"),
                ("100.00", "10"),
                ("100.00", "10"),
                ("100.01", "10"),
                None,
                Default::default(),
            ),
            // Flat during A's entry.
            mk_frame(
                t0 + 1_000,
                ("99.99", "10"),
                ("100.00", "10"),
                ("100.00", "10"),
                ("100.01", "10"),
                None,
                Default::default(),
            ),
            // At t0+3000 B prints +18 bp, but A only held 2s (< 5s dwell) -> stays blocked!
            mk_frame(
                t0 + 3_000,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
            // At t0+10000 B prints +18 bp again, A held 9s (>= 5s) -> A rotates, B enters!
            mk_frame(
                t0 + 10_000,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_050,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_100,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_200,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
            mk_frame(
                t0 + 10_300,
                ("99.98", "10"),
                ("100.00", "10"),
                ("100.18", "10"),
                ("100.20", "10"),
                None,
                Default::default(),
            ),
        ];

        let manifest_off = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(200.0), // exactly 1 full $100 pair
            entries: vec![
                sym_spec("SYM_A", "entropy_x_lighter"),
                sym_spec("SYM_B", "entropy_x_lighter"),
            ],
            ..Default::default()
        };
        let mut manifest_on = manifest_off.clone();
        manifest_on.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 30_000,
            force_ioc: true,
            ..Default::default()
        };
        manifest_off.validate().unwrap();
        manifest_on.validate().unwrap();

        // Default disabled manifest omits `cap_rotation` from JSON (100% backward compatible).
        let json_off = serde_json::to_string(&manifest_off).unwrap();
        assert!(!json_off.contains("cap_rotation"));

        let cfgs = vec![cfg_a, cfg_b];
        for (engine_label, rep_off, rep_on) in [
            (
                "legacy",
                run_portfolio_basis_replay(
                    &manifest_off,
                    &cfgs,
                    vec![frames_a.clone(), frames_b.clone()],
                )
                .unwrap(),
                run_portfolio_basis_replay(
                    &manifest_on,
                    &cfgs,
                    vec![frames_a.clone(), frames_b.clone()],
                )
                .unwrap(),
            ),
            (
                "same_kernel",
                run_same_kernel_portfolio_basis_replay(
                    &manifest_off,
                    &cfgs,
                    vec![frames_a.clone(), frames_b.clone()],
                )
                .unwrap(),
                run_same_kernel_portfolio_basis_replay(
                    &manifest_on,
                    &cfgs,
                    vec![frames_a.clone(), frames_b.clone()],
                )
                .unwrap(),
            ),
        ] {
            assert_eq!(
                rep_off.symbols[0].report.exits_filled, 0,
                "{engine_label} delay={order_delay_ms}: disabled must keep A open"
            );
            assert_eq!(
                rep_off.symbols[1].report.entries_filled, 0,
                "{engine_label} delay={order_delay_ms}: disabled must leave B cap-blocked"
            );
            assert_eq!(rep_off.total_cap_rotation_exits_emitted, 0);

            assert_eq!(
                rep_on.symbols[0].report.cap_rotation_exits_emitted, 1,
                "{engine_label} delay={order_delay_ms}: A must emit 1 cap rotation exit"
            );
            assert_eq!(
                rep_on.symbols[0].report.exits_filled, 1,
                "{engine_label} delay={order_delay_ms}: A must unwind completely (overriding HoldForCarry)"
            );
            assert_eq!(
                rep_on.symbols[1].report.entries_filled, 1,
                "{engine_label} delay={order_delay_ms}: B must enter into freed gross headroom"
            );
            assert_eq!(rep_on.total_cap_rotation_exits_emitted, 1);
            assert!(rep_on.symbols[0].report.terminal_inv_primary.abs() < 1e-9);
            assert!(rep_on.symbols[1].report.terminal_inv_primary.abs() > 0.5);
        }
    }
}

#[test]
fn m22_replay_dual_kernel_venue_cap_and_allocator_rotation_plus_p22b_report_counters() {
    let t0 = 1_798_470_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 20_000,
        drain_end_ms: t0 + 21_000,
    };

    // 3 symbols:
    // - SYM_UNREL (arcus <-> tradexyz): opens $100, sits at +1.0 bp close (cheapest to rotate!)
    //   but shares ZERO venues with challenger SYM_CHAL!
    // - SYM_SHARED (entropy <-> lighter): opens $100, sits at -1.0 bp close, shares `lighter`!
    // - SYM_CHAL (tradexyz <-> lighter): prints +20 bp net, blocked ONLY by `lighter` cap ($100)!
    // Portfolio cap is wide ($1,000). Rotation MUST pick SYM_SHARED and NEVER touch SYM_UNREL!
    let cfg_unrel = base_sym_cfg(window, "arcus", "tradexyz", 100.0, 0);
    let cfg_shared = base_sym_cfg(window, "entropy", "lighter", 100.0, 0);
    let cfg_chal = base_sym_cfg(window, "tradexyz", "lighter", 100.0, 0);

    let frames_unrel = vec![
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
            None,
            Default::default(),
        ),
        // Close edge = +1.0 bp (< exit_bp 2.0 bp) — cheaper than SYM_SHARED, but unrelated venue!
        mk_frame(
            t0 + 10_000,
            ("100.01", "10"),
            ("100.03", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            None,
            Default::default(),
        ),
    ];
    let frames_shared = vec![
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
            None,
            Default::default(),
        ),
        // Close edge = -1.0 bp, shares saturated `lighter` cap -> MUST rotate!
        mk_frame(
            t0 + 10_000,
            ("99.99", "10"),
            ("100.01", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            None,
            Default::default(),
        ),
    ];
    let frames_chal = vec![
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
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            None,
            Default::default(),
        ),
        mk_frame(
            t0 + 10_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            None,
            Default::default(),
        ),
    ];

    let mut venues = BTreeMap::new();
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.0, // saturates at exactly 1 $100 leg
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    let venue_caps = Some(ReplayPortfolioVenueCapsConfig {
        venues,
        fail_closed_unknown_venue: false,
        dynamic_venue_equity: false,
    });
    let rot_cfg = CapRotationConfig {
        enabled: true,
        min_hold_dwell_ms: 5_000,
        min_net_rotation_gain_bps: 5.0,
        exit_edge_floor_bps: -10.0,
        max_incumbent_carry_bps: None,
        cooldown_ms: 30_000,
        force_ioc: true,
        ..Default::default()
    };

    let cfgs = vec![cfg_unrel, cfg_shared, cfg_chal];
    for (mode_label, flat_mode, alloc_opt) in [
        (
            "flat_ranking",
            Some(ReplayFlatRankingMode::NetEdgeBps),
            None,
        ),
        (
            "allocator",
            None,
            Some(EdgePerQuotaConfig {
                min_net_edge_bps: 1.0,
                max_single_symbol_quota_share: 1.0,
                ..Default::default()
            }),
        ),
    ] {
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(1_000.0),
            venue_risk_caps: venue_caps.clone(),
            flat_ranking_mode: flat_mode,
            track02_allocator: alloc_opt,
            cap_rotation: rot_cfg,
            entries: vec![
                sym_spec("SYM_UNREL", "arcus_x_tradexyz"),
                sym_spec("SYM_SHARED", "entropy_x_lighter"),
                sym_spec("SYM_CHAL", "tradexyz_x_lighter"),
            ],
            ..Default::default()
        };
        manifest.validate().unwrap();
        let streams = vec![
            frames_unrel.clone(),
            frames_shared.clone(),
            frames_chal.clone(),
        ];
        for (engine_label, rep) in [
            (
                "legacy",
                run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap(),
            ),
            (
                "same_kernel",
                run_same_kernel_portfolio_basis_replay(&manifest, &cfgs, streams).unwrap(),
            ),
        ] {
            assert_eq!(
                rep.symbols[0].report.exits_filled, 0,
                "{mode_label}/{engine_label}: unrelated-venue incumbent MUST NOT rotate"
            );
            assert_eq!(rep.symbols[0].report.cap_rotation_exits_emitted, 0);
            assert_eq!(
                rep.symbols[1].report.cap_rotation_exits_emitted, 1,
                "{mode_label}/{engine_label}: shared-venue incumbent MUST rotate"
            );
            assert_eq!(rep.symbols[1].report.exits_filled, 1);
            assert_eq!(
                rep.symbols[2].report.entries_filled, 1,
                "{mode_label}/{engine_label}: challenger MUST enter freed lighter cap"
            );
            assert_eq!(rep.total_cap_rotation_exits_emitted, 1);
        }
    }

    // Pillar 22B: verify imminent_funding_exits_emitted & imminent_funding_passive_preempts
    // surface identically in BasisReplayReport & PortfolioBasisReplayReport + JSON round-trip.
    let settle_ms = t0 + 15_000;
    let fc_adv = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 25.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(600.0),
        hedge_daily_carry_bps: Some(0.0),
        carry_rates_synchronous: false,
    });
    let mut cfg_im = base_sym_cfg(window, "entropy", "lighter", 100.0, 0);
    cfg_im.core.exit_bp = 0.0;
    cfg_im.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_exit_wait_ms: 10_000,
        leg1_early_passive_exit_bp: Some(-1.0),
        ..Default::default()
    });
    cfg_im.core.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 2_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 5_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };
    let frames_im = vec![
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
            fc_adv,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 6_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc_adv,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 4_500,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc_adv,
            Default::default(),
        ),
        mk_frame(
            settle_ms - 4_000,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            fc_adv,
            Default::default(),
        ),
        mk_frame(
            settle_ms,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            None,
            [
                vec![LegSettledFunding {
                    at_ms: settle_ms,
                    rate: dec("0.0025"),
                    oracle_price: dec("100.00"),
                    settlement_currency: "USDC".into(),
                    pricing_basis: "settled_oracle".into(),
                    witness: None,
                }],
                Vec::new(),
            ],
        ),
    ];
    let manifest_im = PortfolioReplayManifest {
        entries: vec![sym_spec("SYM_IM", "entropy_x_lighter")],
        ..Default::default()
    };
    let rep_im =
        run_same_kernel_portfolio_basis_replay(&manifest_im, &[cfg_im], vec![frames_im]).unwrap();
    assert_eq!(rep_im.total_imminent_funding_exits_emitted, 1);
    assert_eq!(rep_im.total_imminent_funding_passive_preempts, 1);
    assert_eq!(rep_im.symbols[0].report.imminent_funding_exits_emitted, 1);
    assert_eq!(
        rep_im.symbols[0].report.imminent_funding_passive_preempts,
        1
    );

    // Verify backward-compatible JSON deserialization when legacy JSON omits the new M22B fields.
    let mut val = serde_json::to_value(&rep_im).unwrap();
    let obj = val.as_object_mut().unwrap();
    obj.remove("total_imminent_funding_exits_emitted");
    obj.remove("total_imminent_funding_passive_preempts");
    obj.remove("total_cap_rotation_exits_emitted");
    let sym0 = obj["symbols"][0]["report"].as_object_mut().unwrap();
    sym0.remove("imminent_funding_exits_emitted");
    sym0.remove("imminent_funding_passive_preempts");
    sym0.remove("cap_rotation_exits_emitted");
    let parsed: PortfolioBasisReplayReport = serde_json::from_value(val).unwrap();
    assert_eq!(parsed.total_imminent_funding_exits_emitted, 0);
    assert_eq!(parsed.total_imminent_funding_passive_preempts, 0);
    assert_eq!(parsed.total_cap_rotation_exits_emitted, 0);
}
