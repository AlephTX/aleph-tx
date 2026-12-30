//! Milestone 19 Pillar 19B dual-kernel `research-replay` regression tests:
//! - Sibling pre-settlement adverse-funding blackout parity (`EdgePerQuotaAllocator` never lets
//!   a blacked-out sibling phantom-starve an active positive-carry peer).
//! - Opt-in `FundingCarryRankingConfig` (`net_edge_bp + carry_adj_bp`) across both legacy
//!   `ReplaySession` and `SameKernelSession`, including non-double-counting imminent settlement,
//!   `min_carry_adjusted_edge_bps`, expired sibling funding clock protection, and validation.

use super::*;
use crate::strategy::basis_core::{FundingClockSample, FundingSettlementConfig};
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, funding_carry_adjustment_bps,
};
use crate::strategy::kalman_basis::SessionRegime;
use std::collections::BTreeMap;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn book(now_ms: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    let (b, a, s) = (dec(bid), dec(ask), dec(sz));
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: s,
        ask_px: a,
        ask_sz: s,
        bids: vec![(b, s)],
        asks: vec![(a, s)],
    }
}

fn frame(
    now_ms: u64,
    p_bid: &str,
    p_ask: &str,
    h_bid: &str,
    h_ask: &str,
    fc: Option<FundingClockSample>,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask, "10"),
        hedge: book(now_ms, h_bid, h_ask, "10"),
        primary_lease_ok: true,
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        funding_clock: fc,
        adl_shock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn mk_cfg(
    start_ms: u64,
    end_ms: u64,
    funding_settlement: FundingSettlementConfig,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".to_owned(),
            hedge_venue_id: "lighter".to_owned(),
            entry_bp: 5.0,
            exit_bp: 2.0,
            max_entry_bp: 500.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 200.0,
            max_order_usd: 100.0,
            max_total_notional_usd: 200.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 600_000,
            max_primary_book_age_ms: 10_000,
            max_hedge_book_age_ms: 10_000,
            max_venue_clock_skew_ms: 10_000,
            slippage_bps: 10.0,
            max_oracle_divergence_bps: 500.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement,
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 1.0,
            primary_exit_fee_bps: 1.0,
            hedge_entry_fee_bps: 1.0,
            hedge_exit_fee_bps: 1.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints {
            primary_step_size: dec("0.01"),
            hedge_step_size: dec("0.01"),
            primary_min_order_size: dec("0.01"),
            hedge_min_order_size: dec("0.01"),
            primary_min_order_notional_usd: 10.0,
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        },
        window: ReplayWindowSpec {
            warmup_start_ms: start_ms,
            eval_start_ms: start_ms,
            eval_end_ms: end_ms,
            drain_end_ms: end_ms,
        },
        initial_capital_usd: 500.0,
        daily_loss_limit_pct: 0.50,
        primary_taker_fee_bps: 1.0,
        hedge_taker_fee_bps: 1.0,
        primary_maker_fee_bps: None,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            drain_flatten_positions: false,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        cross_stablecoin_fx: None,
    }
}

fn sym_spec(sym: &str, venue_pair: &str) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: sym.to_owned(),
        venue_pair: venue_pair.to_owned(),
        base_imr_fraction: Some(0.20),
        ..Default::default()
    }
}

fn run_both_kernels(
    manifest: &PortfolioReplayManifest,
    cfgs: &[BasisReplayConfig],
    tapes: &[Vec<BasisReplayFrame>],
) -> (PortfolioBasisReplayReport, PortfolioBasisReplayReport) {
    let leg = run_portfolio_basis_replay(manifest, cfgs, tapes.to_vec()).expect("legacy");
    let sk = run_same_kernel_portfolio_basis_replay(manifest, cfgs, tapes.to_vec()).expect("sk");
    (leg, sk)
}

#[test]
fn m19_p19b_replay_sibling_pre_settlement_blackout_never_phantom_starves_active_dual_kernel() {
    let t0 = 1_798_470_000_000_u64;
    let settle_ms = t0 + 60_000; // 60s before settlement (inside 120s blackout)
    let fs = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 120_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        ..Default::default()
    };
    let cfgs = vec![mk_cfg(t0, t0 + 30_000, fs), mk_cfg(t0, t0 + 30_000, fs)];

    // SYM_SIB has +26bp spread BUT -10bp adverse funding inside pre_settlement_blackout_ms -> BLACKED OUT!
    let fc_sib_blackout = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 12.0,
        hedge_funding_bps_per_period: 2.0,
        primary_daily_carry_bps: Some(288.0),
        hedge_daily_carry_bps: Some(48.0),
        carry_rates_synchronous: true,
    });
    // SYM_ACT has +14bp spread AND +2bp positive carry -> HEALTHY!
    let fc_act_ok = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 3.0,
        primary_daily_carry_bps: Some(24.0),
        hedge_daily_carry_bps: Some(72.0),
        carry_rates_synchronous: true,
    });

    // SYM_SIB publishes frame at t0 (observed by allocator, blacked out itself);
    // SYM_ACT publishes frame at t0+1_000 under tight $200 gross cap (=1 slot only!).
    let tapes = vec![
        vec![
            frame(t0, "99.98", "100.00", "100.30", "100.32", fc_sib_blackout),
            frame(
                t0 + 20_000,
                "100.00",
                "100.02",
                "100.00",
                "100.02",
                fc_sib_blackout,
            ),
        ],
        vec![
            frame(t0 + 1_000, "99.98", "100.00", "100.18", "100.20", fc_act_ok),
            frame(
                t0 + 20_000,
                "100.20",
                "100.22",
                "100.00",
                "100.02",
                fc_act_ok,
            ),
        ],
    ];

    let mut venues = BTreeMap::new();
    venues.insert(
        "entropy".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 500.0,
            max_leverage: 5.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 500.0,
            max_leverage: 5.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );

    for vc in [
        None,
        Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
    ] {
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(210.0), // room for 1 clip ($100 one-side = $200 gross)
            track02_allocator: Some(EdgePerQuotaConfig {
                min_net_edge_bps: 1.0,
                off_hours_imr_multiplier: 1.0,
                max_single_symbol_quota_share: 1.0,
            }),
            venue_risk_caps: vc,
            entries: vec![
                sym_spec("SYM_SIB", "entropy-lighter"),
                sym_spec("SYM_ACT", "entropy-lighter"),
            ],
            ..Default::default()
        };
        let (leg, sk) = run_both_kernels(&manifest, &cfgs, &tapes);
        for (name, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(
                rep.symbols[0].report.entries_filled, 0,
                "{name}: SYM_SIB blacked out"
            );
            assert_eq!(
                rep.symbols[1].report.entries_filled, 1,
                "{name}: blacked-out SYM_SIB MUST NOT phantom-starve healthy SYM_ACT"
            );
            assert_eq!(
                rep.track02_allocator_blocked_entries, 0,
                "{name}: zero allocator blocks"
            );
        }
        assert_eq!(leg.total_entries_filled, sk.total_entries_filled);
        assert_eq!(
            leg.track02_allocator_blocked_entries,
            sk.track02_allocator_blocked_entries
        );
    }
}

#[test]
fn m19_p19b_replay_carry_adjusted_allocator_and_expired_clock_dual_kernel() {
    let t0 = 1_798_470_000_000_u64;
    let settle_ms = t0 + 300_000; // 5 min before 1h settlement (outside blackout, inside 10m imminent horizon!)
    let fs = FundingSettlementConfig::default(); // disabled so BasisCore itself allows both
    let cfgs = vec![mk_cfg(t0, t0 + 30_000, fs), mk_cfg(t0, t0 + 30_000, fs)];

    // SYM_ADV: +16bp net spread, -8bp imminent funding (1.5x adverse => -12bp => adj = +4bp!)
    let fc_adv = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 10.0,
        hedge_funding_bps_per_period: 2.0,
        primary_daily_carry_bps: Some(240.0),
        hedge_daily_carry_bps: Some(48.0),
        carry_rates_synchronous: true,
    });
    // SYM_POS: +12bp net spread, +5bp imminent funding => adj = +17bp!
    let fc_pos = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 6.0,
        primary_daily_carry_bps: Some(24.0),
        hedge_daily_carry_bps: Some(144.0),
        carry_rates_synchronous: true,
    });

    let mut venues = BTreeMap::new();
    for v in ["entropy", "lighter"] {
        venues.insert(
            v.to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 500.0,
                max_leverage: 5.0,
                max_margin_util: 0.90,
                default_imr_fraction: Some(0.20),
                off_hours_imr_multiplier: None,
            },
        );
    }
    let base_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 1.0,
        }),
        allow_remaining_headroom_downsizing: true,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![
            sym_spec("SYM_POS", "entropy-lighter"),
            sym_spec("SYM_ADV", "entropy-lighter"),
        ],
        ..Default::default()
    };

    // Exit frame at t0+20_000 gives +3bp exit edge (>= exit_bp=2.0) without opening a reverse entry (<9bp).
    let tapes_fair = vec![
        vec![
            frame(t0, "99.98", "100.00", "100.00", "100.02", fc_pos), // flat at t0
            frame(t0 + 1_000, "99.98", "100.00", "100.16", "100.18", fc_pos), // +12bp at t0+1000
            frame(t0 + 20_000, "100.05", "100.07", "100.00", "100.02", fc_pos),
        ],
        vec![
            frame(t0 + 500, "99.98", "100.00", "100.20", "100.22", fc_adv), // +16bp at t0+500 -> evaluates first!
            frame(t0 + 20_000, "100.05", "100.07", "100.00", "100.02", fc_adv),
        ],
    ];

    // Subcase A: Control (`enabled = false`): SYM_ADV (+16bp) enters at t0+500, blocking SYM_POS (+12bp) at t0+1000!
    let (ctrl_leg, ctrl_sk) = run_both_kernels(&base_manifest, &cfgs, &tapes_fair);
    for (name, rep) in [("legacy", &ctrl_leg), ("same_kernel", &ctrl_sk)] {
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{name}: control SYM_ADV fills"
        );
        assert_eq!(
            rep.symbols[0].report.entries_filled, 0,
            "{name}: control SYM_POS blocked"
        );
    }

    // Subcase B: Treatment (`enabled = true`, `min_carry_adjusted_edge_bps = Some(8.0)`):
    // SYM_ADV (+16 - 12 = +4bp < 8bp floor) is blocked at t0+500, freeing capital for SYM_POS (+12 + 5 = +17bp) at t0+1000!
    let carry_cfg = FundingCarryRankingConfig {
        enabled: true,
        expected_hold_hours: 1.0,
        carry_weight: 1.0,
        imminent_settlement_horizon_ms: 600_000,
        imminent_settlement_weight: 1.0,
        adverse_carry_penalty_multiplier: 1.5,
        max_abs_carry_adjust_bps: 25.0,
        min_carry_adjusted_edge_bps: Some(8.0),
    };
    let mut treat_manifest = base_manifest.clone();
    treat_manifest.funding_carry_ranking = carry_cfg;
    let (tr_leg, tr_sk) = run_both_kernels(&treat_manifest, &cfgs, &tapes_fair);
    for (name, rep) in [("legacy", &tr_leg), ("same_kernel", &tr_sk)] {
        assert_eq!(
            rep.symbols[1].report.entries_filled, 0,
            "{name}: adverse SYM_ADV (+4bp < 8bp) must be blocked"
        );
        assert_eq!(
            rep.symbols[0].report.entries_filled, 1,
            "{name}: positive-carry SYM_POS (+17bp) must capture the freed slot"
        );
        assert!(
            rep.track02_allocator_blocked_entries >= 1,
            "{name}: allocator recorded block"
        );
    }
    assert_eq!(tr_leg.total_entries_filled, tr_sk.total_entries_filled);
    assert_eq!(
        tr_leg.track02_allocator_blocked_entries,
        tr_sk.track02_allocator_blocked_entries
    );

    // Subcase C: Pure relative ranking flip (`min_carry_adjusted_edge_bps = None`, no floor):
    // Both symbols warm up at `t0` (`eval_start_ms = t0 + 1_000`), so at `t0 + 1_000` SYM_POS's
    // `+12bp` book + `fc_pos` are ALREADY causally visible when SYM_ADV evaluates!
    // - Control (`enabled = false`): SYM_ADV (+16bp) beats SYM_POS (+12bp) and fills!
    // - Treatment (`enabled = true`, no floor): SYM_ADV (+4bp) LOSES to SYM_POS (+17bp), gets
    //   blocked by allocator, and SYM_POS fills 1ms later at `t0 + 1_001`!
    let mut rel_cfgs = vec![mk_cfg(t0, t0 + 30_000, fs), mk_cfg(t0, t0 + 30_000, fs)];
    for c in &mut rel_cfgs {
        c.window.eval_start_ms = t0 + 1_000;
    }
    let tapes_rel = vec![
        vec![
            frame(t0, "99.98", "100.00", "100.16", "100.18", fc_pos), // warmup: populates visible book & fc_pos
            frame(t0 + 1_001, "99.98", "100.00", "100.16", "100.18", fc_pos),
            frame(t0 + 20_000, "100.05", "100.07", "100.00", "100.02", fc_pos),
        ],
        vec![
            frame(t0, "99.98", "100.00", "100.20", "100.22", fc_adv), // warmup
            frame(t0 + 1_000, "99.98", "100.00", "100.20", "100.22", fc_adv), // evaluates first vs visible SYM_POS!
            frame(t0 + 20_000, "100.05", "100.07", "100.00", "100.02", fc_adv),
        ],
    ];
    let (rel_ctrl_leg, rel_ctrl_sk) = run_both_kernels(&base_manifest, &rel_cfgs, &tapes_rel);
    for (name, rep) in [("legacy", &rel_ctrl_leg), ("same_kernel", &rel_ctrl_sk)] {
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{name}: control SYM_ADV wins"
        );
        assert_eq!(
            rep.symbols[0].report.entries_filled, 0,
            "{name}: control SYM_POS blocked"
        );
    }
    let mut rel_manifest = base_manifest.clone();
    rel_manifest.funding_carry_ranking = FundingCarryRankingConfig {
        min_carry_adjusted_edge_bps: None,
        ..carry_cfg
    };
    let (rel_leg, rel_sk) = run_both_kernels(&rel_manifest, &rel_cfgs, &tapes_rel);
    for (name, rep) in [("legacy", &rel_leg), ("same_kernel", &rel_sk)] {
        assert_eq!(
            rep.symbols[1].report.entries_filled, 0,
            "{name}: carry-adjusted SYM_ADV (+4bp) must yield to visible SYM_POS (+17bp)"
        );
        assert_eq!(
            rep.symbols[0].report.entries_filled, 1,
            "{name}: carry-adjusted SYM_POS (+17bp) must fill at t0+1001"
        );
        assert!(
            rep.track02_allocator_blocked_entries >= 1,
            "{name}: allocator blocked SYM_ADV"
        );
    }

    // Subcase D: Expired funding clock (`next_settlement_ms < now_ms`) safely returns 0.0 carry adjustment!
    assert_eq!(
        funding_carry_adjustment_bps(&carry_cfg, fc_adv, settle_ms + 1, true, 24.0),
        0.0
    );

    // Subcase E: Manifest validation rejects invalid FundingCarryRankingConfig:
    let mut bad = base_manifest.clone();
    bad.funding_carry_ranking = FundingCarryRankingConfig {
        adverse_carry_penalty_multiplier: 0.9,
        ..carry_cfg
    };
    assert!(bad.validate().is_err());

    // Subcase F (M19 R2 [P1-2] + [P1-3]): No-allocator carry floor enforcement + staggered :00/:30
    // counter-leg preservation in dual-kernel replay!
    let fc_staggered_toxic = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 0.0, // Hedge settles at :30, not :00!
        primary_daily_carry_bps: Some(24.0),
        hedge_daily_carry_bps: Some(-480.0), // -20bp/h adverse hedge carry!
        carry_rates_synchronous: false,
    });
    let staggered_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(500.0),
        track02_allocator: None,
        funding_carry_ranking: FundingCarryRankingConfig {
            enabled: true,
            expected_hold_hours: 1.0,
            carry_weight: 1.0,
            imminent_settlement_horizon_ms: 600_000,
            imminent_settlement_weight: 1.0,
            adverse_carry_penalty_multiplier: 1.0,
            max_abs_carry_adjust_bps: 30.0,
            min_carry_adjusted_edge_bps: Some(1.0),
        },
        entries: vec![sym_spec("SYM_STAG", "entropy-lighter")],
        ..Default::default()
    };
    let stag_cfgs = vec![mk_cfg(t0, t0 + 30_000, fs)];
    let stag_tapes = vec![vec![
        frame(
            t0,
            "99.98",
            "100.00",
            "100.20",
            "100.22",
            fc_staggered_toxic,
        ), // +16bp net - 21bp carry = -5bp < 1bp!
        frame(
            t0 + 20_000,
            "100.05",
            "100.07",
            "100.00",
            "100.02",
            fc_staggered_toxic,
        ),
    ]];
    let (st_leg, st_sk) = run_both_kernels(&staggered_manifest, &stag_cfgs, &stag_tapes);
    for (name, rep) in [("legacy", &st_leg), ("same_kernel", &st_sk)] {
        assert_eq!(
            rep.total_entries_filled, 0,
            "{name}: staggered -21bp carry must hard-block +16bp entry even without track02_allocator"
        );
        assert!(
            rep.total_portfolio_notional_blocked_entries >= 1,
            "{name}: blocked entry recorded"
        );
    }
}
