//! Milestone 21 dual-kernel (`Legacy` + `SameKernel`) regression tests:
//! - Pillar 21A: opt-in imminent-settlement adverse-funding proactive exit dodges discrete
//!   adverse funding settlement outflows, overrides `HoldForCarry`, and preempts open siblings
//!   from acting as Priority-2 ladder-add competitors in multi-symbol portfolio replays.
//! - Pillar 21B: `EdgePerQuotaAllocator` (both with and without `venue_risk_caps`) shares full
//!   `sibling_lease_and_oracle_ok` and `sym_last_declined_books` (`!is_entry_persistence_armed()`)
//!   parity with `ReplayFlatRankingMode`, eliminating delayed-oracle and dropped-lease phantom
//!   starvation while preserving legitimate `session_bands` persistence reservations.

use super::*;
use crate::strategy::basis_core::{
    BasisSessionBandParams, BasisSessionBandsConfig, FundingClockSample, FundingSettlementConfig,
    ImminentFundingExitConfig,
};
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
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
    oracle: Option<&str>,
    primary_lease_ok: bool,
    funding_clock: Option<FundingClockSample>,
    leg_settlements: [Vec<LegSettledFunding>; 2],
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: oracle.map(dec),
        regime: SessionRegime::OffHours,
        primary_lease_ok,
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
        primary_maker_fee_bps: None,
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
fn m21_p21a_dual_kernel_replay_imminent_exit_dodges_adverse_funding_and_preempts_sibling() {
    let t0 = 1_798_470_000_000_u64;
    let settle_ms = t0 + 10_000;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 15_000,
        drain_end_ms: t0 + 16_000,
    };

    // Staggered :00 settlement where Primary settles +25 bp (Long Primary pays -$0.25 on $100).
    let fc_far = Some(FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 25.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(25.0),
        hedge_daily_carry_bps: Some(250.0), // positive long-horizon carry -> HoldForCarry active!
        carry_rates_synchronous: false,
    });
    let primary_settle = LegSettledFunding {
        at_ms: settle_ms,
        rate: dec("0.0025"), // +25 bp
        oracle_price: dec("100.00"),
        settlement_currency: "USDC".into(),
        pricing_basis: "settled_oracle".into(),
        witness: None,
    };

    let frames = vec![
        // t0: warmup
        mk_frame(
            t0,
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            Some("100.00"),
            true,
            None,
            Default::default(),
        ),
        // t0+1000..1100: open Long Primary (+0.9) at +20 bp entry edge (9s before settle,
        // outside 5s horizon) with subsequent frames for Leg-1 & Leg-2 fill settlement.
        mk_frame(
            t0 + 1_000,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            Some("100.10"),
            true,
            fc_far,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_050,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            Some("100.10"),
            true,
            fc_far,
            Default::default(),
        ),
        mk_frame(
            t0 + 1_100,
            ("99.98", "10"),
            ("100.00", "10"),
            ("100.20", "10"),
            ("100.22", "10"),
            Some("100.10"),
            true,
            fc_far,
            Default::default(),
        ),
        // t0+7000..7100 (3s before settle, inside 5s horizon): close edge = -6 bp (below 0 bp
        // exit_bp, above -15 bp floor / -23 bp target). Enabled engine unwinds proactively and
        // settles both exit legs before settle_ms, dodging the -$0.225 funding print!
        mk_frame(
            t0 + 7_000,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("99.97"),
            true,
            fc_far,
            Default::default(),
        ),
        mk_frame(
            t0 + 7_050,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("99.97"),
            true,
            fc_far,
            Default::default(),
        ),
        mk_frame(
            t0 + 7_100,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("99.97"),
            true,
            fc_far,
            Default::default(),
        ),
        // t0+10000: settlement timestamp — disabled engine is still open and pays -$0.225 funding!
        mk_frame(
            settle_ms,
            ("99.94", "10"),
            ("99.96", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("99.97"),
            true,
            None,
            [vec![primary_settle], Vec::new()],
        ),
        // t0+12000..12100: normal convergence exit (+5 bp) for disabled engine.
        mk_frame(
            t0 + 12_000,
            ("100.05", "10"),
            ("100.07", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("100.02"),
            true,
            None,
            Default::default(),
        ),
        mk_frame(
            t0 + 12_050,
            ("100.05", "10"),
            ("100.07", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("100.02"),
            true,
            None,
            Default::default(),
        ),
        mk_frame(
            t0 + 12_100,
            ("100.05", "10"),
            ("100.07", "10"),
            ("99.98", "10"),
            ("100.00", "10"),
            Some("100.02"),
            true,
            None,
            Default::default(),
        ),
    ];

    let carry_hold_ext = Some(Track02ExtensionsConfig {
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 5.0,
            convergence_complete_bps: 1.0,
            adverse_carry_flatten_bps_per_day: -1000.0,
            max_hold_hours: 24.0,
            hold_until_convergence_complete: true,
        }),
        ..Default::default()
    });
    let mut cfg_off = base_cfg(window);
    cfg_off.track02_extensions = carry_hold_ext;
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

    // 1. Dual-kernel pre-settlement timing parity (frames through settle_ms):
    //    disabled config remains open through settle_ms; enabled config overrides HoldForCarry
    //    and unwinds proactively at t0+7000 before settlement!
    let pre_settle_frames = &frames[..8];
    for (label, rep_off, rep_on) in [
        (
            "legacy",
            run_continuous_basis_replay(&cfg_off, pre_settle_frames).unwrap(),
            run_continuous_basis_replay(&cfg_on, pre_settle_frames).unwrap(),
        ),
        (
            "same_kernel",
            run_same_kernel_basis_replay(&cfg_off, pre_settle_frames).unwrap(),
            run_same_kernel_basis_replay(&cfg_on, pre_settle_frames).unwrap(),
        ),
    ] {
        assert_eq!(rep_off.entries_filled, 1, "{label}: off must enter");
        assert_eq!(rep_on.entries_filled, 1, "{label}: on must enter");
        assert_eq!(
            rep_off.exits_filled, 0,
            "{label}: disabled config must stay open into settle_ms"
        );
        assert!(
            rep_off.terminal_inv_primary > 0.0,
            "{label}: disabled config must still hold primary inventory at settle_ms"
        );
        assert_eq!(
            rep_on.exits_filled, 1,
            "{label}: enabled imminent_exit must proactively unwind before settle_ms (overriding HoldForCarry)"
        );
        assert_eq!(
            rep_on.terminal_inv_primary, 0.0,
            "{label}: enabled imminent_exit must be flat by settle_ms"
        );
    }

    // 2. Full-horizon SameKernel realized funding attribution & net equity gain:
    let sk_off = run_same_kernel_basis_replay(&cfg_off, &frames).unwrap();
    let sk_on = run_same_kernel_basis_replay(&cfg_on, &frames).unwrap();
    let fund_off = sk_off
        .funding_attribution
        .as_ref()
        .map_or(0.0, |a| a.realized_funding_net_usd);
    let fund_on = sk_on
        .funding_attribution
        .as_ref()
        .map_or(0.0, |a| a.realized_funding_net_usd);
    assert!(
        fund_off < -0.20,
        "same_kernel: disabled config must sit through -25bp settlement, got {fund_off}"
    );
    assert!(
        fund_on.abs() < 1e-9,
        "same_kernel: enabled imminent_exit must dodge settlement completely, got {fund_on}"
    );
    assert_eq!(sk_off.exits_filled, 1);
    assert_eq!(sk_on.exits_filled, 1);
    let total_on = sk_on.terminal_net_equity_delta_usd + fund_on;
    let total_off = sk_off.terminal_net_equity_delta_usd + fund_off;
    assert!(
        total_on > total_off + 0.10,
        "same_kernel: proactive exit total PnL incl. funding must beat sitting through -25bp funding ({total_on} vs {total_off})"
    );

    // Verify Priority-1 sibling preemption in score_visible_replay_competitor_with_state:
    // an open sibling with room to ladder-add that qualifies for imminent exit returns None!
    let mut cfg_lad = cfg_on.clone();
    cfg_lad.core.max_notional_usd = 300.0;
    cfg_lad.core.max_total_notional_usd = 300.0;
    let p_book = book(t0 + 7_000, ("99.94", "10"), ("99.96", "10"));
    let h_book = book(t0 + 7_000, ("99.98", "10"), ("100.00", "10"));
    let comp_state = same_kernel_portfolio::ReplayCompetitorState {
        inv_primary: dec("1.0"),
        dust_qty: dec("0.05"),
        entry_open_ms: Some(t0 + 1_000),
        brake_scale: 1.0,
        regime: SessionRegime::OffHours,
        passive_primary_leg1: false,
    };
    let score = same_kernel_portfolio::score_visible_replay_competitor_with_state(
        &cfg_lad,
        t0 + 7_000,
        &p_book,
        &h_book,
        200.0,
        Some(100.0),
        comp_state,
        None,
        fc_far,
        FundingCarryRankingConfig::default(),
        false,
        false,
    );
    assert!(
        score.is_none(),
        "open sibling qualifying for imminent-funding Priority-1 exit must not compete as ladder-add"
    );
}

#[test]
fn m21_p21b_allocator_dual_kernel_delayed_oracle_persist_decline_and_session_band_parity() {
    let t0 = 1_798_470_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 10_000,
        drain_end_ms: t0 + 11_000,
    };

    let alloc_cfg = EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        max_single_symbol_quota_share: 1.0,
        off_hours_imr_multiplier: 1.0,
    };
    let build_manifest = |with_venue_caps: bool| {
        let mut caps = BTreeMap::new();
        caps.insert(
            "entropy".to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 1_000.0,
                max_leverage: 10.0,
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
        caps.insert(
            "lighter".to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 1_000.0,
                max_leverage: 10.0,
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
        PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(200.0), // exactly 1 symbol ($100/side)
            track02_allocator: Some(alloc_cfg),
            venue_risk_caps: with_venue_caps.then_some(ReplayPortfolioVenueCapsConfig {
                venues: caps,
                fail_closed_unknown_venue: true,
                dynamic_venue_equity: false,
            }),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "AAA".into(),
                    venue_pair: "entropy-lighter".into(),
                    base_imr_fraction: Some(0.20),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "BBB".into(),
                    venue_pair: "entropy-lighter".into(),
                    base_imr_fraction: Some(0.20),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    };

    let flat_f = |ts: u64| {
        mk_frame(
            ts,
            ("99.99", "10"),
            ("100.00", "10"),
            ("100.00", "10"),
            ("100.01", "10"),
            Some("100.00"),
            true,
            None,
            Default::default(),
        )
    };
    let entry_f = |ts: u64, h_bid: &str, h_ask: &str, oracle: Option<&str>, lease: bool| {
        mk_frame(
            ts,
            ("99.98", "10"),
            ("100.00", "10"),
            (h_bid, "10"),
            (h_ask, "10"),
            oracle,
            lease,
            None,
            Default::default(),
        )
    };
    let exit_f = |ts: u64| {
        mk_frame(
            ts,
            ("100.04", "10"),
            ("100.06", "10"),
            ("99.99", "10"),
            ("100.01", "10"),
            Some("100.02"),
            true,
            None,
            Default::default(),
        )
    };

    for with_vc in [false, true] {
        let manifest = build_manifest(with_vc);

        // Case 1: Delayed-feed (50ms) AAA has +30bp edge but diverged oracle (105.00 vs 100.00).
        // Allocator MUST NOT let AAA phantom-starve BBB (+15bp) when AAA's delayed book matures!
        let mut cfg_a_del = base_cfg(window);
        cfg_a_del.execution_latency.primary_feed_delay_ms = 50;
        let cfg_b = base_cfg(window);
        let frames_a_del = vec![
            flat_f(t0),
            entry_f(t0 + 1_000, "100.30", "100.32", Some("105.00"), true),
            entry_f(t0 + 1_200, "100.30", "100.32", Some("105.00"), true),
            exit_f(t0 + 5_000),
        ];
        let frames_b_del = vec![
            flat_f(t0),
            entry_f(t0 + 1_060, "100.15", "100.17", Some("100.05"), true),
            exit_f(t0 + 5_000),
        ];

        // Case 2: persist_ms=200 AAA has +30bp edge but primary_lease_ok=false (never arms).
        // sym_last_declined_books + sibling_lease_and_oracle_ok must let BBB enter cleanly!
        let mut cfg_a_lease = base_cfg(window);
        cfg_a_lease.core.persist_ms = 200;
        let frames_a_lease = vec![
            flat_f(t0),
            entry_f(t0 + 1_000, "100.30", "100.32", Some("100.05"), false),
            exit_f(t0 + 5_000),
        ];
        let frames_b_lease = vec![
            flat_f(t0),
            entry_f(t0 + 1_050, "100.15", "100.17", Some("100.05"), true),
            exit_f(t0 + 5_000),
        ];

        // Case 3: core.persist_ms=0 with session_bands.non_rth.persist_ms=Some(200) on AAA:
        // AAA arms at t0+1000 (`is_entry_persistence_armed()==true`), so BBB at t0+1050 MUST be
        // blocked by allocator reservation, and AAA completes persistence & enters at t0+1250!
        let mut cfg_a_band = base_cfg(window);
        cfg_a_band.core.session_bands = Some(BasisSessionBandsConfig {
            enabled: true,
            us_rth: BasisSessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 80.0,
                slippage_bps: 5.0,
                persist_ms: None,
            },
            non_rth: BasisSessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 80.0,
                slippage_bps: 5.0,
                persist_ms: Some(200),
            },
        });
        let frames_a_band = vec![
            flat_f(t0),
            entry_f(t0 + 1_000, "100.30", "100.32", Some("100.05"), true),
            entry_f(t0 + 1_250, "100.30", "100.32", Some("100.05"), true),
            exit_f(t0 + 5_000),
        ];
        let frames_b_band = vec![
            flat_f(t0),
            entry_f(t0 + 1_050, "100.15", "100.17", Some("100.05"), true),
            exit_f(t0 + 5_000),
        ];

        manifest.validate().expect("manifest valid");
        let run_both =
            |cfgs: &[BasisReplayConfig], f0: &[BasisReplayFrame], f1: &[BasisReplayFrame]| {
                let legacy =
                    run_portfolio_basis_replay(&manifest, cfgs, vec![f0.to_vec(), f1.to_vec()])
                        .expect("legacy portfolio replay");
                let same = run_same_kernel_portfolio_basis_replay(
                    &manifest,
                    cfgs,
                    vec![f0.to_vec(), f1.to_vec()],
                )
                .expect("same-kernel portfolio replay");
                [("legacy", legacy), ("same_kernel", same)]
            };

        for (engine, r_del) in run_both(
            &[cfg_a_del.clone(), cfg_b.clone()],
            &frames_a_del,
            &frames_b_del,
        ) {
            assert_eq!(
                r_del.symbols[0].report.entries_filled, 0,
                "vc={with_vc} {engine}: oracle-diverged AAA must not enter"
            );
            assert_eq!(
                r_del.symbols[1].report.entries_filled, 1,
                "vc={with_vc} {engine}: BBB must not be phantom-starved by delayed oracle-diverged AAA"
            );
            assert_eq!(r_del.track02_allocator_blocked_entries, 0);
        }

        for (engine, r_lease) in run_both(
            &[cfg_a_lease.clone(), cfg_b.clone()],
            &frames_a_lease,
            &frames_b_lease,
        ) {
            assert_eq!(
                r_lease.symbols[0].report.entries_filled, 0,
                "vc={with_vc} {engine}: unleased AAA must not enter"
            );
            assert_eq!(
                r_lease.symbols[1].report.entries_filled, 1,
                "vc={with_vc} {engine}: BBB must not be phantom-starved by persist_ms>0 unleased AAA"
            );
            assert_eq!(r_lease.track02_allocator_blocked_entries, 0);
        }

        for (engine, r_band) in run_both(
            &[cfg_a_band.clone(), cfg_b.clone()],
            &frames_a_band,
            &frames_b_band,
        ) {
            assert_eq!(
                r_band.symbols[0].report.entries_filled, 1,
                "vc={with_vc} {engine}: legitimately arming session_bands AAA must enter after persist_ms"
            );
            assert_eq!(
                r_band.symbols[1].report.entries_filled, 0,
                "vc={with_vc} {engine}: inferior BBB must remain blocked while AAA arms persistence"
            );
            assert!(r_band.track02_allocator_blocked_entries >= 1);
        }
    }
}
