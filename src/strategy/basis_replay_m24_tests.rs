//! Milestone 24 dual-kernel (`Legacy` + `SameKernel`) regression tests covering:
//! - Pillar 24A: L2-feasible partial-tranche + downsized-challenger co-sizing
//!   (`allow_downsized_challenger`) with fail-closed `allow_remaining_headroom_downsizing = false`
//!   guard across 0ms and 50ms delayed execution.
//! - Pillar 24B: Structured `PortfolioBasisReplayReport.rotation_attribution` parity across
//!   `Legacy` & `SameKernel`, zero-fill delayed IOC miss non-inflation, and `SameKernel` delayed
//!   passive preempt attribution (persisting vs vanished challenger).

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
    min_order_notional_usd: f64,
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
            slippage_bps: 15.0,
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
            primary_min_order_notional_usd: min_order_notional_usd,
            hedge_step_size: dec("0.1"),
            hedge_min_order_size: dec("0.1"),
            hedge_min_order_notional_usd: min_order_notional_usd,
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
        ..Default::default()
    }
}

fn run_both_kernels(
    manifest: &PortfolioReplayManifest,
    cfgs: &[BasisReplayConfig],
    streams: &[Vec<BasisReplayFrame>],
) -> (PortfolioBasisReplayReport, PortfolioBasisReplayReport) {
    let legacy = run_portfolio_basis_replay(manifest, cfgs, streams.to_vec()).unwrap();
    let sk = run_same_kernel_portfolio_basis_replay(manifest, cfgs, streams.to_vec()).unwrap();
    (legacy, sk)
}

#[test]
fn m24_p24a_dual_kernel_cosizing_and_attribution_parity() {
    let base = 1_767_220_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: base,
        eval_start_ms: base,
        eval_end_ms: base + 200_000,
        drain_end_ms: base + 205_000,
    };

    for (label, order_delay_ms, allow_downsized, manifest_downsizing, expect_rotate) in [
        ("ctrl_cosize_off", 0_u64, false, true, false),
        ("ctrl_manifest_downsize_off", 0_u64, true, false, false),
        ("cosize_0ms", 0_u64, true, true, true),
        ("cosize_50ms", 50_u64, true, true, true),
    ] {
        let cfgs = vec![
            sym_cfg(window, 100.0, 350.0, 10.0, order_delay_ms, 0),
            sym_cfg(window, 200.0, 300.0, 100.0, order_delay_ms, 0),
        ];
        let mut s_a = Vec::new();
        let mut s_b = Vec::new();
        // Build 3 clips on SYM_A (3.0 qty => ~$599.34 two-leg gross saturating $601 cap).
        for step in 0..3_u64 {
            let ts = base + step * 1_000;
            s_a.push(mk_frame(
                ts,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            s_b.push(mk_frame(
                ts,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
            if order_delay_ms > 0 {
                let ts_fill = ts + order_delay_ms;
                s_a.push(mk_frame(
                    ts_fill,
                    ("99.78", "20"),
                    ("99.80", "20"),
                    ("99.98", "20"),
                    ("100.00", "20"),
                ));
                s_b.push(mk_frame(
                    ts_fill,
                    ("99.99", "20"),
                    ("100.01", "20"),
                    ("99.99", "20"),
                    ("100.01", "20"),
                ));
                let ts_leg2 = ts_fill + order_delay_ms;
                s_a.push(mk_frame(
                    ts_leg2,
                    ("99.99", "20"),
                    ("100.01", "20"),
                    ("99.99", "20"),
                    ("100.01", "20"),
                ));
                s_b.push(mk_frame(
                    ts_leg2,
                    ("99.99", "20"),
                    ("100.01", "20"),
                    ("99.99", "20"),
                    ("100.01", "20"),
                ));
            }
        }
        // At t_rot: SYM_A has 1.2 qty @ 99.98 (-2 bp) + deeper L2 @ 99.74 (-11.6 bp across 2.0 qty < -10 floor).
        // SYM_B wants $200 (min $100) with +20 bp edge!
        let t_rot = base + 120_000;
        let mk_thin_a = |ts: u64| BasisReplayFrame {
            primary: NormalizedLegBook {
                source_ms: ts,
                receipt_ms: ts,
                bid_px: dec("99.98"),
                bid_sz: dec("1.2"),
                ask_px: dec("100.02"),
                ask_sz: dec("20"),
                bids: vec![(dec("99.98"), dec("1.2")), (dec("99.74"), dec("20"))],
                asks: vec![(dec("100.02"), dec("20"))],
            },
            ..mk_frame(
                ts,
                ("99.98", "1.2"),
                ("100.02", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            )
        };
        for dt in [0_u64, 50, 100, 150, 200, 250] {
            let ts = t_rot + dt;
            s_a.push(mk_thin_a(ts));
            s_b.push(mk_frame(
                ts,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
        }
        // End-of-eval flat/hold tick + drain.
        let t_end = base + 200_000;
        s_a.push(mk_frame(
            t_end,
            ("99.98", "20"),
            ("100.00", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));
        s_b.push(mk_frame(
            t_end,
            ("99.98", "20"),
            ("100.00", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(602.0),
            allow_remaining_headroom_downsizing: manifest_downsizing,
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 60_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 60_000,
                force_ioc: true,
                allow_partial_tranche: true,
                preempt_resting_passive_exit: false,
                allow_downsized_challenger: allow_downsized,
                ..Default::default()
            },
            entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B")],
            ..Default::default()
        };
        let (legacy, sk) = run_both_kernels(&manifest, &cfgs, &[s_a, s_b]);
        for (kname, rep) in [("legacy", &legacy), ("same_kernel", &sk)] {
            if !expect_rotate {
                assert_eq!(rep.total_cap_rotation_exits_emitted, 0, "{label}/{kname}");
                assert_eq!(rep.symbols[1].report.entries_filled, 0, "{label}/{kname}");
                assert!(rep.rotation_attribution.is_none(), "{label}/{kname}");
                let js = serde_json::to_string(rep).unwrap();
                assert!(
                    !js.contains("rotation_attribution"),
                    "{label}/{kname}: None rotation_attribution must be omitted"
                );
            } else {
                assert_eq!(rep.total_cap_rotation_exits_emitted, 1, "{label}/{kname}");
                assert!(
                    (rep.symbols[0].report.terminal_inv_primary - 1.8).abs() < 1e-6,
                    "{label}/{kname}: SYM_A must keep 1.8 remaining after 1.2 partial unwind, got {}",
                    rep.symbols[0].report.terminal_inv_primary
                );
                assert_eq!(rep.symbols[1].report.entries_filled, 1, "{label}/{kname}");
                assert_eq!(rep.total_portfolio_downsized_entries, 1, "{label}/{kname}");
                assert!(
                    rep.symbols[1].report.terminal_inv_primary >= 1.0
                        && rep.symbols[1].report.terminal_inv_primary <= 1.2 + 1e-6,
                    "{label}/{kname}: SYM_B must enter downsized clip in [1.0, 1.2], got {}",
                    rep.symbols[1].report.terminal_inv_primary
                );
                let attr = rep
                    .rotation_attribution
                    .as_ref()
                    .expect("rotation_attribution present");
                assert_eq!(attr.total_rotations, 1, "{label}/{kname}");
                assert_eq!(attr.total_partial_tranches, 1, "{label}/{kname}");
                assert_eq!(attr.total_downsized_challengers, 1, "{label}/{kname}");
                assert_eq!(attr.total_passive_preempts, 0, "{label}/{kname}");
                assert!(
                    (attr.total_rotated_notional_usd - 120.0).abs() < 2.0,
                    "{label}/{kname}: expected ~$120 rotated, got {}",
                    attr.total_rotated_notional_usd
                );
                assert!(
                    (attr.realized_sacrifice_bps - 4.0).abs() < 0.25,
                    "{label}/{kname}: expected ~4.0 bp sacrifice, got {}",
                    attr.realized_sacrifice_bps
                );
                assert_eq!(attr.pairs.len(), 1, "{label}/{kname}");
                assert_eq!(attr.pairs[0].incumbent_symbol, "SYM_A", "{label}/{kname}");
                assert_eq!(attr.pairs[0].challenger_symbol, "SYM_B", "{label}/{kname}");
            }
        }
        // Strict Legacy vs SameKernel attribution parity check.
        assert_eq!(
            legacy.rotation_attribution.is_some(),
            sk.rotation_attribution.is_some(),
            "{label}: kernel attribution presence parity"
        );
        if let (Some(la), Some(sa)) = (&legacy.rotation_attribution, &sk.rotation_attribution) {
            assert_eq!(la.total_rotations, sa.total_rotations, "{label}");
            assert_eq!(
                la.total_partial_tranches, sa.total_partial_tranches,
                "{label}"
            );
            assert_eq!(
                la.total_downsized_challengers, sa.total_downsized_challengers,
                "{label}"
            );
            assert!(
                (la.total_rotated_notional_usd - sa.total_rotated_notional_usd).abs() < 1e-3,
                "{label}: rotated notional mismatch {} vs {}",
                la.total_rotated_notional_usd,
                sa.total_rotated_notional_usd
            );
        }
    }
}

#[test]
fn m24_p24b_delayed_ioc_miss_zero_attribution_and_same_kernel_passive_preempt_attribution() {
    let base = 1_767_230_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: base,
        eval_start_ms: base,
        eval_end_ms: base + 200_000,
        drain_end_ms: base + 205_000,
    };

    // Part 1: Delayed IOC miss (`order_delay_ms = 50`) in BOTH kernels must NOT inflate
    // `rotation_attribution` with unexecuted notional!
    {
        let cfgs = vec![
            sym_cfg(window, 100.0, 150.0, 10.0, 50, 0),
            sym_cfg(window, 100.0, 150.0, 10.0, 50, 0),
        ];
        let s_a = vec![
            mk_frame(
                base,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                base + 50,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                base + 100,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            // T_rot = base + 120_000: triggers rotation IOC exit at bid 99.98 (limit ~99.83).
            mk_frame(
                base + 120_000,
                ("99.98", "20"),
                ("100.00", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            // T_rot + 50: both legs move past protective limits -> delayed IOC MISSES cleanly with 0 fill!
            mk_frame(
                base + 120_050,
                ("99.50", "20"),
                ("99.52", "20"),
                ("100.48", "20"),
                ("100.50", "20"),
            ),
            mk_frame(
                base + 120_100,
                ("99.50", "20"),
                ("99.52", "20"),
                ("100.48", "20"),
                ("100.50", "20"),
            ),
        ];
        let s_b = vec![
            mk_frame(
                base,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 50,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 100,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 120_000,
                ("99.75", "20"),
                ("99.77", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                base + 120_050,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 120_100,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
        ];
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(220.0),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 60_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 60_000,
                force_ioc: true,
                ..Default::default()
            },
            entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B")],
            ..Default::default()
        };
        let (legacy, sk) = run_both_kernels(&manifest, &cfgs, &[s_a, s_b]);
        for (kname, rep) in [("legacy", &legacy), ("same_kernel", &sk)] {
            assert_eq!(rep.total_cap_rotation_exits_emitted, 1, "{kname}");
            assert!(rep.total_delayed_order_misses >= 1, "{kname}");
            assert!(
                (rep.symbols[0].report.terminal_inv_primary - 1.0).abs() < 1e-6,
                "{kname}: missed rotation IOC must leave SYM_A open"
            );
            assert!(
                rep.rotation_attribution.is_none(),
                "{kname}: 0-fill missed rotation IOC must NOT record fake rotated notional: {:?}",
                rep.rotation_attribution
            );
        }
    }

    // Part 2: `SameKernel` delayed passive preemption (`cancel_delay_ms = 50`) attribution when
    // challenger persists (1 preempt + 1 rotation) vs vanishes before cancel settles (1 preempt + 0 rotations).
    for challenger_persists in [true, false] {
        let mut cfg_a = sym_cfg(window, 100.0, 150.0, 10.0, 0, 50);
        cfg_a.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        cfg_a.track02_extensions = Some(Track02ExtensionsConfig {
            leg1_passive_exit_wait_ms: 30_000,
            leg1_early_passive_exit_bp: Some(-2.0),
            ..Default::default()
        });
        let mut cfg_b = sym_cfg(window, 100.0, 150.0, 10.0, 0, 50);
        cfg_b.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        let cfgs = vec![cfg_a, cfg_b];

        let s_a = vec![
            mk_frame(
                base,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            // Rest passive exit at t = base + 4_000 (bid 99.99 / ask 100.01 vs H ask 100.00 -> -1 bp,
            // clears leg1_early_passive_exit_bp = -2.0 without triggering immediate IOC at exit_bp = 2.0!).
            mk_frame(
                base + 4_000,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            // Preempt at t = base + 7_000 (inside 30s wait window, past 5s dwell; cancel_delay=50 -> settles strictly > 7_050 at 7_060).
            mk_frame(
                base + 7_000,
                ("99.98", "20"),
                ("100.02", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                base + 7_060,
                ("99.98", "20"),
                ("100.02", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                base + 7_120,
                ("99.98", "20"),
                ("100.02", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
        ];
        let b_settle = if challenger_persists {
            mk_frame(
                base + 7_060,
                ("99.75", "20"),
                ("99.77", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            )
        } else {
            mk_frame(
                base + 7_060,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            )
        };
        let s_b = vec![
            mk_frame(
                base,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 4_000,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                base + 7_000,
                ("99.75", "20"),
                ("99.77", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            b_settle,
            mk_frame(
                base + 7_120,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
        ];
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(220.0),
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
        let rep = run_same_kernel_portfolio_basis_replay(&manifest, &cfgs, vec![s_a, s_b]).unwrap();
        let attr = rep
            .rotation_attribution
            .as_ref()
            .expect("passive preempt must appear in rotation_attribution");
        assert_eq!(attr.total_passive_preempts, 1);
        assert_eq!(attr.pairs.len(), 1);
        assert_eq!(attr.pairs[0].incumbent_symbol, "SYM_A");
        assert_eq!(attr.pairs[0].challenger_symbol, "SYM_B");
        assert_eq!(attr.pairs[0].passive_preempts, 1);
        if challenger_persists {
            assert_eq!(attr.total_rotations, 1);
            assert!((attr.total_rotated_notional_usd - 100.0).abs() < 2.0);
            assert!((attr.realized_sacrifice_bps - 4.0).abs() < 0.25);
        } else {
            assert_eq!(attr.total_rotations, 0);
            assert_eq!(attr.total_rotated_notional_usd, 0.0);
            assert_eq!(attr.realized_sacrifice_bps, 0.0);
        }
    }
}

#[path = "basis_replay_m24_r2_tests.rs"]
mod r2;

#[path = "basis_replay_m25_tests.rs"]
mod m25;

#[path = "basis_replay_m26_tests.rs"]
mod m26;

#[path = "basis_replay_m27_tests.rs"]
mod m27;

#[path = "basis_replay_m28_tests.rs"]
mod m28;

#[path = "basis_replay_m29_tests.rs"]
mod m29;

#[path = "basis_replay_m30_tests.rs"]
mod m30;

#[path = "basis_replay_m31_tests.rs"]
mod m31;

#[path = "basis_replay_m31_r2_tests.rs"]
mod m31_r2;

#[path = "basis_replay_m32_tests.rs"]
mod m32;

#[path = "basis_replay_m33_tests.rs"]
mod m33;

#[path = "basis_replay_m33_r2_tests.rs"]
mod m33_r2;

#[path = "basis_replay_m34_tests.rs"]
mod m34;

#[path = "basis_replay_m34_r2_tests.rs"]
mod m34_r2;

#[path = "basis_replay_m35_tests.rs"]
mod m35;

#[path = "basis_replay_m35_r2_tests.rs"]
mod m35_r2;
#[path = "basis_replay_m36_tests.rs"]
mod m36;
#[path = "basis_replay_m36_r2_tests.rs"]
mod m36_r2;
#[path = "basis_replay_m37_tests.rs"]
mod m37;
#[path = "basis_replay_m37_r2_tests.rs"]
mod m37_r2;
#[path = "basis_replay_m38_tests.rs"]
mod m38;
#[path = "basis_replay_m38_r2_tests.rs"]
mod m38_r2;
#[path = "basis_replay_m39_tests.rs"]
mod m39;
#[path = "basis_replay_m39_r2_tests.rs"]
mod m39_r2;
#[path = "basis_replay_m40_tests.rs"]
mod m40;
#[path = "basis_replay_m40_r2_tests.rs"]
mod m40_r2;
#[path = "basis_replay_m41_tests.rs"]
mod m41;
#[path = "basis_replay_m41_r2_tests.rs"]
mod m41_r2;
#[path = "basis_replay_m42_tests.rs"]
mod m42;
#[path = "basis_replay_m43_tests.rs"]
mod m43;
#[path = "basis_replay_m44_tests.rs"]
mod m44;
#[path = "basis_replay_m45_tests.rs"]
mod m45;
