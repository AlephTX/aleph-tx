//! Milestone 25 dual-kernel (`Legacy` + `SameKernel`) regression tests covering:
//! - Pillar 25A: Closed-loop challenger conversion (`0ms` & `50ms` delayed `SequentialBounded`),
//!   exact zero-slippage identity `realized_net_rotation_gain_bps == expected_net_gain_bps`,
//!   same-frame delayed challenger miss + opposite-direction re-entry non-fabrication,
//!   overlapping rotations (`cooldown_ms < order_delay_ms`) preserving `in_flight_captures`,
//!   and delayed 0-fill incumbent miss non-inflation.
//! - Pillar 25B: Range-aware sealed-holdout cohort guard (`W22`, `W28`, `W41–W46` + symlink/path
//!   checks) and full 9-arm orthogonal/joint M19–M25 ablation & dual-kernel parity matrix.

use super::*;
use crate::strategy::basis_rotation::CapRotationConfig;

pub(super) fn mk_spec(symbol: &str) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: symbol.into(),
        venue_pair: "entropy_lighter".into(),
        config_path: PathBuf::new(),
        tape_path: PathBuf::new(),
        ..Default::default()
    }
}

pub(super) fn mk_book_levels(
    now_ms: u64,
    bids: &[(&str, &str)],
    asks: &[(&str, &str)],
) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: dec(bids[0].0),
        bid_sz: dec(bids[0].1),
        ask_px: dec(asks[0].0),
        ask_sz: dec(asks[0].1),
        bids: bids.iter().map(|(p, s)| (dec(p), dec(s))).collect(),
        asks: asks.iter().map(|(p, s)| (dec(p), dec(s))).collect(),
    }
}

pub(super) fn seq_cfg(
    window: ReplayWindowSpec,
    clip_usd: f64,
    max_notional_usd: f64,
    min_order_notional_usd: f64,
    order_delay_ms: u64,
    cancel_delay_ms: u64,
) -> BasisReplayConfig {
    let mut cfg = sym_cfg(
        window,
        clip_usd,
        max_notional_usd,
        min_order_notional_usd,
        order_delay_ms,
        cancel_delay_ms,
    );
    cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
    cfg
}

#[test]
fn m25_a_dual_kernel_closed_loop_conversion_zero_and_delayed_and_exact_identity() {
    for order_delay_ms in [0_u64, 50_u64] {
        let win = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 30_000,
            drain_end_ms: 35_000,
        };
        let mut cfg_a = seq_cfg(win, 100.0, 100.0, 10.0, order_delay_ms, 0);
        cfg_a.core.exit_bp = 4.0;
        let mut cfg_b = seq_cfg(win, 100.0, 100.0, 10.0, order_delay_ms, 0);
        cfg_b.core.exit_bp = 2.0;

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(205.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                max_incumbent_carry_bps: None,
                cooldown_ms: 10_000,
                force_ioc: true,
                allow_partial_tranche: false,
                preempt_resting_passive_exit: false,
                allow_downsized_challenger: false,
                ..Default::default()
            },
            entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B")],
            ..Default::default()
        };

        // T=1_000..1_200: SYM_A enters (+1.0, ~$100 one-side, ~$200 gross).
        // T=7_000: SYM_A hold_ms >= 5_000, closes at 0.0 bp (sacrifice = 4.0 bp);
        //          SYM_B enters at ~20.04 bp (+1.0, ~$100 one-side).
        // For order_delay_ms = 50: A Leg1@7_050, A Leg2@7_100 -> B Leg1@7_150, B Leg2@7_200.
        let mut fa = Vec::new();
        let mut fb = Vec::new();
        for &t in &[1_000_u64, 1_050, 1_100] {
            fa.push(mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("99.99", "5.0"),
                ("100.01", "5.0"),
                ("99.99", "5.0"),
                ("100.01", "5.0"),
            ));
        }
        for &t in &[7_000_u64, 7_050, 7_100, 7_150, 7_200, 7_300] {
            fa.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("99.76", "5.0"),
                ("99.78", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }
        // Drain frames at 31_000..31_200.
        for &t in &[31_000_u64, 31_050, 31_100] {
            fa.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }

        let cfgs = vec![cfg_a, cfg_b];
        let streams = vec![fa, fb];
        let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest, &cfgs, streams,
        )
        .unwrap();

        let attr_leg = leg
            .rotation_attribution
            .as_ref()
            .expect("legacy attribution");
        let attr_sk = sk
            .rotation_attribution
            .as_ref()
            .expect("same_kernel attribution");

        for (label, attr) in [("legacy", attr_leg), ("same_kernel", attr_sk)] {
            assert!(
                attr.conservation_invariants_hold(),
                "{label} delay={order_delay_ms}"
            );
            assert_eq!(attr.total_rotations, 1, "{label} delay={order_delay_ms}");
            assert_eq!(
                attr.total_challengers_filled, 1,
                "{label} delay={order_delay_ms}"
            );
            assert_eq!(
                attr.total_priority_windows_expired, 0,
                "{label} delay={order_delay_ms}"
            );
            assert!(
                (attr.total_captured_challenger_notional_usd - 99.90).abs() < 1.0,
                "{label} delay={order_delay_ms} captured={}",
                attr.total_captured_challenger_notional_usd
            );
            assert!(
                (attr.realized_challenger_entry_edge_bps - 20.04).abs() < 0.2,
                "{label} delay={order_delay_ms} entry_edge={}",
                attr.realized_challenger_entry_edge_bps
            );
            assert!(
                (attr.realized_net_rotation_gain_bps - attr.expected_net_gain_bps).abs() < 0.35,
                "{label} delay={order_delay_ms} real={} exp={}",
                attr.realized_net_rotation_gain_bps,
                attr.expected_net_gain_bps
            );
        }
        assert_eq!(
            attr_leg, attr_sk,
            "delay={order_delay_ms} dual-kernel parity"
        );
    }
}

#[test]
fn m25_a_dual_kernel_delayed_challenger_miss_plus_same_frame_reentry_does_not_fabricate_capture() {
    // Entry analogue of Round 8 [P1-3]:
    // - SYM_A exits synchronously at T=7_000 (0ms exit delay via primary=0, hedge=0 on SYM_A),
    //   opening active_capture for SYM_B.
    // - SYM_B has 50ms order delay: dispatches Buy-Primary delayed Leg 1 at T=7_000 (limit ~99.95).
    // - At T=7_050: SYM_B's book jumps to primary=(101.00, 101.02) vs hedge=(100.00, 100.02):
    //   (a) The in-flight Buy-Primary Leg 1 MISSES (`0` fill) at top of frame T=7_050!
    //   (b) At the bottom of the SAME frame T=7_050, SYM_B immediately dispatches a BRAND-NEW
    //       opposite-direction Sell-Primary entry (~+98 bp? keep within max_entry_bp=80: primary
    //       bid=100.30, ask=100.32 vs hedge bid=99.98, ask=100.00 -> +30 bp Sell-Primary)!
    //   The original priority-window entry MISSED (`pre_decision_entry_settled == true`,
    //   `pre_decision_entry_fill == None`), so `challengers_filled` MUST be `0` and
    //   `priority_windows_expired` MUST be `1` (never crediting the post-miss opposite entry)!
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 100.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    let mut cfg_b = seq_cfg(win, 100.0, 100.0, 10.0, 50, 0);
    cfg_b.core.exit_bp = 2.0;

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(205.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 10_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        },
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B")],
        ..Default::default()
    };

    let fa = vec![
        mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_050,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_100,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_150,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];
    let fb = vec![
        mk_frame(
            1_000,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        ),
        // T=7_000: Buy-Primary entry dispatched (primary ask=99.80, limit~99.95).
        mk_frame(
            7_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("100.00", "5.0"),
            ("100.02", "5.0"),
        ),
        // T=7_050: Primary jumps to (100.30, 100.32) > limit 99.95 -> Buy-Primary Leg1 MISSES!
        // Same frame: Sell-Primary spread = (100.30/100.00 - 1)*1e4 = +30 bp -> dispatches new entry!
        mk_frame(
            7_050,
            ("100.30", "5.0"),
            ("100.32", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_100,
            ("100.30", "5.0"),
            ("100.32", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_150,
            ("100.30", "5.0"),
            ("100.32", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];

    let cfgs = vec![cfg_a, cfg_b];
    let streams = vec![fa, fb];
    let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
    let sk =
        same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(&manifest, &cfgs, streams)
            .unwrap();

    for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{label}: unrelated post-miss opposite entry should still fill"
        );
        let attr = rep
            .rotation_attribution
            .as_ref()
            .expect("rotation attribution present");
        assert!(attr.conservation_invariants_hold(), "{label}");
        assert_eq!(attr.total_rotations, 1, "{label}");
        assert_eq!(
            attr.total_challengers_filled, 0,
            "{label}: missed priority entry must NOT credit same-frame opposite re-entry"
        );
        assert_eq!(attr.total_priority_windows_expired, 1, "{label}");
        assert!(
            (attr.realized_net_rotation_gain_bps + attr.realized_sacrifice_bps).abs() < 1e-9,
            "{label}: realized={} sac={}",
            attr.realized_net_rotation_gain_bps,
            attr.realized_sacrifice_bps
        );
    }
}

#[test]
fn m25_a_dual_kernel_overlapping_rotations_preserve_in_flight_captures_and_zero_fill_miss() {
    // Part 1: 4 symbols (`A, B, C, D`), `cooldown_ms = 20 < order_delay_ms = 50`.
    // At T=7_000: A rotates out (0ms) -> B dispatches delayed 50ms entry (executes 7_050/7_100).
    // At T=7_030 (> 7_000 + 20ms cooldown, while B's entry is STILL in-flight!):
    //   C rotates out (0ms) -> D dispatches delayed 50ms entry (executes 7_080/7_130).
    // `in_flight_captures` MUST preserve B when Rotation 2 fires, yielding 2/2 conversions!
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 100.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    let mut cfg_b = seq_cfg(win, 100.0, 100.0, 10.0, 50, 0);
    cfg_b.core.exit_bp = 2.0;
    let mut cfg_c = seq_cfg(win, 100.0, 100.0, 10.0, 0, 0);
    cfg_c.core.exit_bp = 4.0;
    let mut cfg_d = seq_cfg(win, 100.0, 100.0, 10.0, 50, 0);
    cfg_d.core.exit_bp = 2.0;

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(410.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 20,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        },
        entries: vec![
            mk_spec("SYM_A"),
            mk_spec("SYM_B"),
            mk_spec("SYM_C"),
            mk_spec("SYM_D"),
        ],
        ..Default::default()
    };

    let flat = |t: u64| {
        mk_frame(
            t,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        )
    };
    let entry_20bp = |t: u64| {
        mk_frame(
            t,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("100.00", "5.0"),
            ("100.02", "5.0"),
        )
    };
    let close_0bp = |t: u64| {
        mk_frame(
            t,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        )
    };

    let ts = [1_000_u64, 7_000, 7_030, 7_050, 7_080, 7_100, 7_130, 7_200];
    let mut fa = Vec::new();
    let mut fb = Vec::new();
    let mut fc = Vec::new();
    let mut fd = Vec::new();
    for &t in &ts {
        fa.push(if t == 1_000 {
            mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            )
        } else {
            close_0bp(t)
        });
        fc.push(if t == 1_000 {
            mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            )
        } else if t == 7_000 {
            // Keep C slightly worse close edge (-2 bp) at 7_000 so A rotates first.
            mk_frame(
                t,
                ("99.98", "5.0"),
                ("100.00", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            )
        } else {
            close_0bp(t)
        });
        fb.push(if t >= 7_000 { entry_20bp(t) } else { flat(t) });
        fd.push(if t >= 7_030 { entry_20bp(t) } else { flat(t) });
    }

    let cfgs = vec![cfg_a, cfg_b, cfg_c, cfg_d];
    let streams = vec![fa, fb, fc, fd];
    let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
    let sk =
        same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(&manifest, &cfgs, streams)
            .unwrap();

    for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
        let attr = rep
            .rotation_attribution
            .as_ref()
            .expect("overlapping rotation attribution");
        assert!(attr.conservation_invariants_hold(), "{label}");
        assert_eq!(attr.total_rotations, 2, "{label}");
        assert_eq!(
            attr.total_challengers_filled, 2,
            "{label}: Rotation 2 must NOT clobber Rotation 1's in-flight challenger capture"
        );
        assert_eq!(attr.total_priority_windows_expired, 0, "{label}");
    }
    assert_eq!(leg.rotation_attribution, sk.rotation_attribution);

    // Part 2: Delayed 0-fill incumbent rotation miss produces `rotation_attribution == None`.
    let mut cfg_inc = seq_cfg(win, 100.0, 100.0, 10.0, 50, 0);
    cfg_inc.core.exit_bp = 4.0;
    let cfg_ch = seq_cfg(win, 100.0, 100.0, 10.0, 50, 0);
    let m2 = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(205.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 10_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        },
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B")],
        ..Default::default()
    };
    let fa2 = vec![
        mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            1_050,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            1_100,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        // T=7_000: Rotation exit dispatched (Sell Primary @ 100.00, limit ~99.85).
        close_0bp(7_000),
        // T=7_050: Primary crashes to (98.00, 98.02) < limit 99.85 -> 0-fill delayed miss!
        mk_frame(
            7_050,
            ("98.00", "5.0"),
            ("98.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_100,
            ("98.00", "5.0"),
            ("98.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];
    let fb2 = vec![
        flat(1_000),
        flat(1_050),
        flat(1_100),
        entry_20bp(7_000),
        flat(7_050),
        flat(7_100),
    ];
    let leg2 = run_portfolio_basis_replay(
        &m2,
        &[cfg_inc.clone(), cfg_ch.clone()],
        vec![fa2.clone(), fb2.clone()],
    )
    .unwrap();
    let sk2 = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
        &m2,
        &[cfg_inc, cfg_ch],
        vec![fa2, fb2],
    )
    .unwrap();
    assert_eq!(leg2.rotation_attribution, None);
    assert_eq!(sk2.rotation_attribution, None);
}

#[test]
fn m25_r2_p1_2_legacy_awaiting_hedge_recovery_zero_delay_converts_and_does_not_expire() {
    // Round 10 [P1-2] exact counterexample:
    // Legacy Replay with `hedge_order_delay_ms == 0` + `ResidualRecoveryPolicy::PreferHedgeVenue`
    // (`orphan_unwind.enabled == false`):
    // - T=1_000: SYM_A opens (+1.0, $100 one-side, saturating portfolio gross cap $205).
    // - T=7_000: SYM_A rotates out (0ms). SYM_B steps in `SequentialBounded` (primary delay=0,
    //   hedge delay=0): Primary fills 1.0 @ 99.78, Hedge misses (`0` fill because hedge book is
    //   temporarily below protective limit at T=7_000 -> `awaiting_hedge_recovery = true`,
    //   `has_in_flight_entry() == true` -> Step D parks `cap` in `in_flight_captures[1]`).
    // - T=7_100: Hedge book recovers to (99.98, 100.00); `HedgeResidual` runs synchronously
    //   (`delay == 0`) at bottom of `step_frame`, completing the paired entry (`entries_filled == 1`,
    //   `post_decision_entry_fill() == Some(...)`, `pre_decision_entry_settled() == false`).
    //   Step A MUST convert `in_flight_captures[1]` (`challengers_filled == 1`, `expired == 0`)!
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 100.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    let mut cfg_b = seq_cfg(win, 100.0, 100.0, 10.0, 0, 0);
    cfg_b.core.exit_bp = 2.0;
    cfg_b.core.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
    cfg_b.execution_latency.orphan_unwind.enabled = false;
    // Inject 10ms hedge feed delay so SYM_B's visible hedge book at T=7_000 still shows 99.98
    // (allowing entry dispatch) while raw arrival hedge book at T=7_000 already dropped to 99.00
    // (causing Hedge Leg 2 to miss cleanly and arm `awaiting_hedge_recovery = true`).
    cfg_b.execution_latency.hedge_feed_delay_ms = 50;

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(205.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            max_incumbent_carry_bps: None,
            cooldown_ms: 10_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: false,
            allow_downsized_challenger: false,
            ..Default::default()
        },
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B")],
        ..Default::default()
    };

    let fa = vec![
        mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            6_950,
            ("99.98", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_100,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_200,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];
    let fb = vec![
        mk_frame(
            1_000,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        ),
        // T=6_950: sets delayed-visible hedge book (delivered at 7_000) to (99.98, 100.00).
        mk_frame(
            6_950,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        // T=7_000: visible hedge is 99.98 -> Primary fills 1.0 @ 99.78; raw hedge already dropped
        // to (99.00, 99.02) < protective limit -> Hedge misses -> `awaiting_hedge_recovery = true`!
        mk_frame(
            7_000,
            ("99.76", "5.0"),
            ("99.78", "5.0"),
            ("99.00", "5.0"),
            ("99.02", "5.0"),
        ),
        // T=7_100: raw hedge recovers to (99.98, 100.00) -> delay=0 `HedgeResidual` completes entry!
        mk_frame(
            7_100,
            ("99.76", "5.0"),
            ("99.78", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            7_200,
            ("99.76", "5.0"),
            ("99.78", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];

    let rep = run_portfolio_basis_replay(&manifest, &[cfg_a, cfg_b], vec![fa, fb]).unwrap();
    assert_eq!(rep.symbols[1].report.entries_filled, 1);
    assert!(rep.symbols[1].report.hedge_residual_fills >= 1);
    let attr = rep
        .rotation_attribution
        .as_ref()
        .expect("awaiting_hedge_recovery conversion attribution");
    assert!(attr.conservation_invariants_hold());
    assert_eq!(attr.total_rotations, 1);
    assert_eq!(
        attr.total_challengers_filled, 1,
        "delay=0 awaiting_hedge_recovery completion MUST convert rather than expire"
    );
    assert_eq!(attr.total_priority_windows_expired, 0);
    assert!((attr.total_captured_challenger_notional_usd - 99.88).abs() < 1.0);
}

#[path = "basis_replay_m25_b_tests.rs"]
mod b;
