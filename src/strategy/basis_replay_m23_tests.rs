//! Milestone 23 dual-kernel (`Legacy` + `SameKernel`) regression tests covering:
//! - Pillar 23A: opt-in partial-tranche incumbent ladder rotation (`allow_partial_tranche`)
//!   across 0ms and 50ms delayed execution, preserving remaining open clips while unlocking the
//!   challenger and clearing `active_rotation_challenger` cleanly via `!has_in_flight_exit()`.
//! - Pillar 23B: opt-in resting passive exit preemption (`preempt_resting_passive_exit`) in
//!   `SameKernel` across `cancel_delay_ms = 0` and `cancel_delay_ms = 50`, declined-IOC
//!   no-cooldown-lockout recovery, `total_cap_rotation_passive_preempts` telemetry surfacing, and
//!   backward-compatible JSON deserialization.

use super::*;
use crate::strategy::basis_core::FundingSettlementConfig;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::track02_allocator::Track02ExtensionsConfig;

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
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn sym_cfg(
    window: ReplayWindowSpec,
    clip_usd: f64,
    max_notional_usd: f64,
    order_delay_ms: u64,
    cancel_delay_ms: u64,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 2.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd,
            max_order_usd: max_notional_usd * 1.1,
            max_total_notional_usd: max_notional_usd,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 10.0,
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
        window,
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        execution_latency: ReplayExecutionLatencyConfig {
            primary_order_delay_ms: order_delay_ms,
            hedge_order_delay_ms: order_delay_ms,
            cancel_delay_ms,
            enforce_roundtrip_fee_gate: false,
            enable_book_depletion: false,
            ..Default::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn sym_spec(symbol: &str) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: symbol.into(),
        venue_pair: "entropy_x_lighter".into(),
        config_path: PathBuf::from(format!("{symbol}.toml")),
        tape_path: PathBuf::from(format!("{symbol}.ndjson")),
        max_notional_usd_override: None,
        clip_usd_override: None,
        base_imr_fraction: Some(0.20),
        off_hours_imr_multiplier: None,
    }
}

#[test]
fn m23_p23a_dual_kernel_partial_tranche_ladder_rotation_0ms_and_50ms() {
    let t0 = 1_700_000_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 60_000,
        drain_end_ms: t0 + 65_000,
    };
    for order_delay_ms in [0_u64, 50] {
        // SYM_A: multi-clip incumbent ($100 clip, $300 max notional -> accumulates 3.0 units = $600 gross).
        // SYM_B: challenger ($100 clip) blocked under portfolio_max_gross_notional_usd = $600.
        // SYM_C: peer flat symbol that only becomes actionable later (verifies active_rotation_challenger
        // clears cleanly after SYM_B enters even though SYM_A remains open with 2.0 units!).
        let cfg_a = sym_cfg(window, 100.0, 300.0, order_delay_ms, 0);
        let cfg_b = sym_cfg(window, 100.0, 100.0, order_delay_ms, 0);
        let cfg_c = sym_cfg(window, 100.0, 100.0, order_delay_ms, 0);

        let mut fa = Vec::new();
        let mut fb = Vec::new();
        let mut fc = Vec::new();
        // Warmup
        fa.push(mk_frame(
            t0,
            ("99.99", "20"),
            ("100.00", "20"),
            ("100.00", "20"),
            ("100.01", "20"),
        ));
        fb.push(mk_frame(
            t0,
            ("99.99", "20"),
            ("100.00", "20"),
            ("100.00", "20"),
            ("100.01", "20"),
        ));
        fc.push(mk_frame(
            t0,
            ("99.99", "20"),
            ("100.00", "20"),
            ("100.00", "20"),
            ("100.01", "20"),
        ));

        // 3 entry clips on SYM_A (spaced 1s apart so 50ms delayed fills settle cleanly between clips).
        // Primary ask 99.80 vs Hedge bid 99.98 -> +18 bp entry, max price <= 100.00 -> exact 1.0 qty per $100 clip!
        for step_idx in 0..3_u64 {
            let ts = t0 + 1_000 + step_idx * 1_000;
            fa.push(mk_frame(
                ts,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            fb.push(mk_frame(
                ts,
                ("99.99", "20"),
                ("100.00", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
            fc.push(mk_frame(
                ts,
                ("99.99", "20"),
                ("100.00", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
            if order_delay_ms > 0 {
                for dt in [order_delay_ms, 2 * order_delay_ms] {
                    fa.push(mk_frame(
                        ts + dt,
                        ("99.78", "20"),
                        ("99.80", "20"),
                        ("99.98", "20"),
                        ("100.00", "20"),
                    ));
                    fb.push(mk_frame(
                        ts + dt,
                        ("99.99", "20"),
                        ("100.00", "20"),
                        ("99.99", "20"),
                        ("100.01", "20"),
                    ));
                    fc.push(mk_frame(
                        ts + dt,
                        ("99.99", "20"),
                        ("100.00", "20"),
                        ("99.99", "20"),
                        ("100.01", "20"),
                    ));
                }
            }
        }

        // At t_rot = t0 + 12_000 (dwell >= 5_000ms):
        // SYM_A close edge = -1.0 bp (< exit_bp 2.0 -> sacrifice = 3.0 bp).
        // SYM_B spikes +15.0 bp (full unwind dilution: 15/3 - 3 = 2 < 5 blocked; partial 1.0 tranche: 15 - 3 = 12 >= 5!).
        let t_rot = t0 + 12_000;
        for dt in [0_u64, 50, 100, 150, 200, 250] {
            fa.push(mk_frame(
                t_rot + dt,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            fb.push(mk_frame(
                t_rot + dt,
                ("99.81", "20"),
                ("99.83", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            fc.push(mk_frame(
                t_rot + dt,
                ("99.99", "20"),
                ("100.00", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
        }

        // Terminal idle frame in eval window so delayed fills complete cleanly.
        let t_end = t_rot + 2_000;
        for v in [&mut fa, &mut fb, &mut fc] {
            v.push(mk_frame(
                t_end,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
        }

        let base_manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(600.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B"), sym_spec("SYM_C")],
            ..Default::default()
        };
        let mut manifest_full = base_manifest.clone();
        manifest_full.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            allow_partial_tranche: false,
            ..Default::default()
        };
        let mut manifest_partial = manifest_full.clone();
        manifest_partial.cap_rotation.allow_partial_tranche = true;

        let cfgs = vec![cfg_a, cfg_b, cfg_c];
        let streams = vec![fa, fb, fc];
        for (engine_label, rep_full, rep_part) in [
            (
                "legacy",
                run_portfolio_basis_replay(&manifest_full, &cfgs, streams.clone()).unwrap(),
                run_portfolio_basis_replay(&manifest_partial, &cfgs, streams.clone()).unwrap(),
            ),
            (
                "same_kernel",
                run_same_kernel_portfolio_basis_replay(&manifest_full, &cfgs, streams.clone())
                    .unwrap(),
                run_same_kernel_portfolio_basis_replay(&manifest_partial, &cfgs, streams).unwrap(),
            ),
        ] {
            // Control (allow_partial_tranche = false): blocked by 1/3 scale dilution.
            assert_eq!(
                rep_full.total_cap_rotation_exits_emitted, 0,
                "{engine_label} delay={order_delay_ms}: full unwind must be blocked by 1/3 dilution"
            );
            assert_eq!(rep_full.symbols[1].report.entries_filled, 0);
            assert!((rep_full.symbols[0].report.terminal_inv_primary - 3.0).abs() < 1e-6);

            // Partial tranche (allow_partial_tranche = true): SYM_A unwinds ONLY 1.0 unit (keeping 2.0 open!)
            // and SYM_B enters 1.0 unit ($100) while respecting the $600 gross cap.
            assert_eq!(
                rep_part.total_cap_rotation_exits_emitted, 1,
                "{engine_label} delay={order_delay_ms}: partial tranche must emit 1 rotation exit"
            );
            assert_eq!(rep_part.symbols[0].report.exits_filled, 1);
            assert!(
                (rep_part.symbols[0].report.terminal_inv_primary - 2.0).abs() < 1e-6
                    && (rep_part.symbols[0].report.terminal_inv_hedge + 2.0).abs() < 1e-6,
                "{engine_label} delay={order_delay_ms}: SYM_A must keep 2.0 clips open, got p={} h={}",
                rep_part.symbols[0].report.terminal_inv_primary,
                rep_part.symbols[0].report.terminal_inv_hedge
            );
            assert_eq!(
                rep_part.symbols[1].report.entries_filled, 1,
                "{engine_label} delay={order_delay_ms}: SYM_B must enter freed $100 tranche"
            );
            assert!((rep_part.symbols[1].report.terminal_inv_primary - 1.0).abs() < 1e-6);
            assert!(
                rep_part.peak_portfolio_entry_reserved_gross_notional_usd <= 600.01,
                "{engine_label} delay={order_delay_ms}: entry-reserved gross cap violated: {}",
                rep_part.peak_portfolio_entry_reserved_gross_notional_usd
            );
        }
    }
}

#[test]
fn m23_p23b_same_kernel_resting_passive_exit_preemption_0ms_and_50ms_and_serde() {
    let t0 = 1_700_000_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0 + 1_000,
        eval_end_ms: t0 + 60_000,
        drain_end_ms: t0 + 65_000,
    };

    let mut sample_report: Option<PortfolioBasisReplayReport> = None;
    for cancel_delay_ms in [0_u64, 50] {
        let mut cfg_a = sym_cfg(window, 100.0, 100.0, 0, cancel_delay_ms);
        cfg_a.core.exit_bp = 2.0;
        cfg_a.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        cfg_a.track02_extensions = Some(Track02ExtensionsConfig {
            leg1_passive_exit_wait_ms: 15_000,
            leg1_early_passive_exit_bp: Some(-2.0),
            ..Default::default()
        });
        let cfg_b = sym_cfg(window, 100.0, 100.0, 0, cancel_delay_ms);

        // Timeline:
        // t0: warmup
        // t0 + 1_000: SYM_A enters +1.0 ($200 gross, saturating $200 portfolio cap)
        // t0 + 4_000: SYM_A crossing close edge = -1.0 bp (< exit_bp 2.0, >= early_passive -2.0) -> posts resting passive exit!
        // t0 + 7_000 (dwell = 6_000 >= 5_000): SYM_B spikes +20 bp -> CancelCause::CapRotation fires!
        // t0 + 7_020..t0 + 7_200: cancel settles (source_ms > effective_ms), latched override executes IOC exit, SYM_B enters!
        let mut fa = vec![
            mk_frame(
                t0,
                ("99.99", "20"),
                ("100.00", "20"),
                ("100.00", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                t0 + 1_000,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                t0 + 4_000,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
        ];
        let mut fb = vec![
            mk_frame(
                t0,
                ("99.99", "20"),
                ("100.00", "20"),
                ("100.00", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                t0 + 1_000,
                ("99.99", "20"),
                ("100.00", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                t0 + 4_000,
                ("99.99", "20"),
                ("100.00", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
        ];
        for dt in [0_u64, 20, 60, 120, 200] {
            let ts = t0 + 7_000 + dt;
            fa.push(mk_frame(
                ts,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            fb.push(mk_frame(
                ts,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
        }

        let manifest_off = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(200.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 30_000,
                force_ioc: true,
                preempt_resting_passive_exit: false,
                ..Default::default()
            },
            entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B")],
            ..Default::default()
        };
        let mut manifest_on = manifest_off.clone();
        manifest_on.cap_rotation.preempt_resting_passive_exit = true;

        let cfgs = vec![cfg_a, cfg_b];
        let rep_off = run_same_kernel_portfolio_basis_replay(
            &manifest_off,
            &cfgs,
            vec![fa.clone(), fb.clone()],
        )
        .unwrap();
        let rep_on =
            run_same_kernel_portfolio_basis_replay(&manifest_on, &cfgs, vec![fa, fb]).unwrap();

        assert_eq!(
            rep_off.total_cap_rotation_passive_preempts, 0,
            "cancel_delay={cancel_delay_ms}: disabled preempt must not preempt resting passive exit"
        );
        assert_eq!(rep_off.total_cap_rotation_exits_emitted, 0);
        assert_eq!(rep_off.symbols[1].report.entries_filled, 0);

        assert_eq!(
            rep_on.total_cap_rotation_passive_preempts, 1,
            "cancel_delay={cancel_delay_ms}: must record exactly 1 cap_rotation_passive_preempt"
        );
        assert_eq!(rep_on.symbols[0].report.cap_rotation_passive_preempts, 1);
        assert_eq!(
            rep_on.total_cap_rotation_exits_emitted, 1,
            "cancel_delay={cancel_delay_ms}: latched override must emit 1 IOC exit after cancel settles"
        );
        assert_eq!(rep_on.symbols[0].report.exits_filled, 1);
        assert_eq!(
            rep_on.symbols[1].report.entries_filled, 1,
            "cancel_delay={cancel_delay_ms}: challenger SYM_B must enter freed cap"
        );
        if sample_report.is_none() {
            sample_report = Some(rep_on);
        }
    }

    // Declined IOC after passive preempt (spread blows out right when cancel settles) must NOT
    // lock out cooldown_ms: a later recovery tick rotates cleanly within cooldown_ms!
    let mut cfg_a = sym_cfg(window, 100.0, 100.0, 0, 50);
    cfg_a.core.exit_bp = 2.0;
    cfg_a.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
    cfg_a.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_exit_wait_ms: 15_000,
        leg1_early_passive_exit_bp: Some(-2.0),
        ..Default::default()
    });
    let cfg_b = sym_cfg(window, 100.0, 100.0, 0, 50);
    let fa_abort = vec![
        mk_frame(
            t0,
            ("99.99", "20"),
            ("100.00", "20"),
            ("100.00", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            t0 + 1_000,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            t0 + 4_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        // t0 + 7_000: preempt cancel requested (effective_ms = 7_050).
        mk_frame(
            t0 + 7_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        // t0 + 7_060: cancel settles, BUT SYM_A spread blows out to -30 bp (< exit_edge_floor -10 bp) -> IOC declined!
        mk_frame(
            t0 + 7_060,
            ("99.70", "20"),
            ("99.72", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        // t0 + 8_000 (well inside 60_000ms cooldown!): SYM_A recovers to -1 bp -> MUST rotate cleanly!
        mk_frame(
            t0 + 8_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            t0 + 8_100,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
    ];
    let fb_abort: Vec<_> = [
        (t0, "99.99", "100.00", "100.00", "100.01"),
        (t0 + 1_000, "99.99", "100.00", "99.99", "100.01"),
        (t0 + 4_000, "99.99", "100.00", "99.99", "100.01"),
        (t0 + 7_000, "99.78", "99.80", "99.98", "100.00"),
        (t0 + 7_060, "99.78", "99.80", "99.98", "100.00"),
        (t0 + 8_000, "99.78", "99.80", "99.98", "100.00"),
        (t0 + 8_100, "99.78", "99.80", "99.98", "100.00"),
    ]
    .into_iter()
    .map(|(ts, pb, pa, hb, ha)| mk_frame(ts, (pb, "20"), (pa, "20"), (hb, "20"), (ha, "20")))
    .collect();
    let manifest_abort = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(200.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 60_000,
            force_ioc: true,
            preempt_resting_passive_exit: true,
            ..Default::default()
        },
        entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B")],
        ..Default::default()
    };
    let rep_abort = run_same_kernel_portfolio_basis_replay(
        &manifest_abort,
        &[cfg_a, cfg_b],
        vec![fa_abort, fb_abort],
    )
    .unwrap();
    assert_eq!(rep_abort.total_cap_rotation_passive_preempts, 1);
    assert_eq!(
        rep_abort.total_cap_rotation_exits_emitted, 1,
        "declined IOC after passive preempt must NOT arm cooldown_ms lockout"
    );
    assert_eq!(rep_abort.symbols[1].report.entries_filled, 1);

    // Backward-compatible JSON deserialization when legacy JSON omits cap_rotation_passive_preempts.
    let rep = sample_report.unwrap();
    let mut val = serde_json::to_value(&rep).unwrap();
    val.as_object_mut()
        .unwrap()
        .remove("total_cap_rotation_passive_preempts");
    val["symbols"][0]["report"]
        .as_object_mut()
        .unwrap()
        .remove("cap_rotation_passive_preempts");
    let parsed: PortfolioBasisReplayReport = serde_json::from_value(val).unwrap();
    assert_eq!(parsed.total_cap_rotation_passive_preempts, 0);
    assert_eq!(parsed.symbols[0].report.cap_rotation_passive_preempts, 0);
}
