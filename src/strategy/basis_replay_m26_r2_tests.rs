//! Milestone 26 Round 2 regression tests closing Orbit Carbon High Round 1 findings:
//! - `[P1-3]` Replay dirty-batch 2-leg refresh preserves qualifying 2-incumbent plans when an
//!   earlier open slot in the same batch reduces inventory (`batch_inv_reduced == true`).
//! - `[P1-4]` Replay delayed 2-incumbent rotation with `cooldown_ms == 0` AND asynchronous leg
//!   delays (`t_a = 30ms < t_b = 50ms`) keeps `active_challenger` & `cap_A` alive until `t_b`
//!   settles and converts Challenger C (`2 / 2 / 0`) with exact `Legacy` == `SameKernel` parity.
//! - `[P2-1]` Dangling leaf symlink on `--json-out` / `--markdown-out` pointing to a sealed
//!   holdout directory (`W42`) fails closed without creating the sealed target file.

use super::super::m25::{mk_spec, seq_cfg};
use super::super::*;
use crate::strategy::basis_replay::ablation::run_portfolio_ablation_cli_args;
use crate::strategy::basis_rotation::CapRotationConfig;

#[test]
fn m26_r2_p1_3_dirty_batch_preserves_two_incumbent_plan_and_p1_4_zero_cooldown_async_delayed_pair()
{
    // [P1-3]: Slot 0 (open, $50) exits naturally at T=8_000 (setting `batch_inv_reduced = true`)
    // BEFORE Slots 1 & 2 (open, $100 each) are stepped; Slot 3 (flat challenger, needs $180)
    // is planned as a 2-leg pair `(1, 2) -> 3` at batch start (cap $510 gross = $255 one-side;
    // $5 free + $200 = $205 >= $180), and AFTER Slot 0 exits naturally ($55 free), single Slot 1
    // still only unlocks $155 < $180 so dirty refresh MUST preserve `(1, 2) -> 3` in BOTH kernels!
    {
        let win = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 30_000,
            drain_end_ms: 35_000,
        };
        let mut cfg_nat = seq_cfg(win, 50.0, 100.0, 10.0, 0, 0);
        cfg_nat.core.exit_bp = 2.0; // exits naturally at +5 bp at T=8_000!
        let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
        cfg_a.core.exit_bp = 4.0;
        let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
        cfg_b.core.exit_bp = 4.0;
        let mut cfg_c = seq_cfg(win, 180.0, 220.0, 175.0, 0, 0);
        cfg_c.core.exit_bp = 2.0;
        cfg_c.constraints.primary_step_size = dec("0.1");
        cfg_c.constraints.hedge_step_size = dec("0.1");
        cfg_c.constraints.primary_min_order_size = dec("1.8");
        cfg_c.constraints.hedge_min_order_size = dec("1.8");
        cfg_c.constraints.primary_min_order_notional_usd = 175.0;
        cfg_c.constraints.hedge_min_order_notional_usd = 175.0;

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(510.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 10_000,
                force_ioc: true,
                max_incumbents_per_rotation: 2,
                ..Default::default()
            },
            entries: vec![
                mk_spec("SYM_NAT"),
                mk_spec("SYM_A"),
                mk_spec("SYM_B"),
                mk_spec("SYM_C"),
            ],
            ..Default::default()
        };

        let f_nat = vec![
            mk_frame(
                1_000,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
            // Natural exit at +5 bp (`100.05 / 100.00 - 1 = +5 bp >= 2.0 bp`) at T=8_000!
            mk_frame(
                8_000,
                ("100.05", "5.0"),
                ("100.07", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
            mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
        ];
        let f_inc = vec![
            mk_frame(
                1_000,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
            mk_frame(
                8_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
            mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
        ];
        let f_c = vec![
            mk_frame(
                1_000,
                ("99.99", "5.0"),
                ("100.01", "5.0"),
                ("99.99", "5.0"),
                ("100.01", "5.0"),
            ),
            mk_frame(
                8_000,
                ("99.74", "5.0"),
                ("99.76", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
            mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ),
        ];

        let cfgs = [cfg_nat, cfg_a, cfg_b, cfg_c];
        let streams = vec![f_nat, f_inc.clone(), f_inc, f_c];
        let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest, &cfgs, streams,
        )
        .unwrap();

        for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(
                rep.symbols[0].report.exits_filled, 1,
                "{label}: NAT exits naturally"
            );
            assert_eq!(
                rep.total_cap_rotation_exits_emitted, 2,
                "{label}: dirty refresh must preserve 2-leg rotation (A, B) -> C"
            );
            assert_eq!(
                rep.symbols[3].report.entries_filled, 1,
                "{label}: C must convert"
            );
            let attr = rep.rotation_attribution.as_ref().expect("attribution");
            assert!(attr.conservation_invariants_hold(), "{label}");
            assert_eq!(attr.total_rotations, 2, "{label}");
            assert_eq!(attr.total_challengers_filled, 2, "{label}");
            assert_eq!(attr.total_priority_windows_expired, 0, "{label}");
            assert!((attr.total_captured_challenger_notional_usd - 180.0).abs() < 3.0);
        }
        assert_eq!(leg.rotation_attribution, sk.rotation_attribution);
    }

    // [P1-4]: Delayed 2-incumbent rotation with `cooldown_ms == 0` AND asynchronous leg delays
    // (`SYM_A` delay=30ms, `SYM_B` delay=50ms, `SYM_C` delay=20ms):
    // T=8_000 dispatches A & B; T=8_030 A settles while B is still in-flight (C steps blocked);
    // T=8_050 B settles and C dispatches delayed entry; T=8_070..8_090 C fills -> 2/2/0 parity!
    {
        let win = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 30_000,
            drain_end_ms: 35_000,
        };
        let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, 30, 0);
        cfg_a.core.exit_bp = 4.0;
        let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, 50, 0);
        cfg_b.core.exit_bp = 4.0;
        let mut cfg_c = seq_cfg(win, 150.0, 200.0, 140.0, 20, 0);
        cfg_c.core.exit_bp = 2.0;
        cfg_c.constraints.primary_step_size = dec("0.1");
        cfg_c.constraints.hedge_step_size = dec("0.1");
        cfg_c.constraints.primary_min_order_size = dec("1.5");
        cfg_c.constraints.hedge_min_order_size = dec("1.5");
        cfg_c.constraints.primary_min_order_notional_usd = 140.0;
        cfg_c.constraints.hedge_min_order_notional_usd = 140.0;

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(410.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 0,
                force_ioc: true,
                max_incumbents_per_rotation: 2,
                ..Default::default()
            },
            entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
            ..Default::default()
        };

        let mut fa = Vec::new();
        let mut fb = Vec::new();
        let mut fc = Vec::new();
        for &t in &[1_000_u64, 1_030, 1_050, 1_060, 1_100] {
            fa.push(mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fc.push(mk_frame(
                t,
                ("99.99", "5.0"),
                ("100.01", "5.0"),
                ("99.99", "5.0"),
                ("100.01", "5.0"),
            ));
        }
        // T=8_000..8_160 covers async settlement: A at 8_030/8_060, B at 8_050/8_100, C at 8_100..8_140.
        for &t in &[8_000_u64, 8_030, 8_050, 8_060, 8_100, 8_120, 8_140, 8_160] {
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
            fc.push(mk_frame(
                t,
                ("99.74", "5.0"),
                ("99.76", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }
        for v in [&mut fa, &mut fb, &mut fc] {
            v.push(mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }

        let cfgs = [cfg_a, cfg_b, cfg_c];
        let streams = vec![fa, fb, fc];
        let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest, &cfgs, streams,
        )
        .unwrap();

        for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(rep.total_cap_rotation_exits_emitted, 2, "{label}");
            assert_eq!(rep.symbols[2].report.entries_filled, 1, "{label}");
            let attr = rep
                .rotation_attribution
                .as_ref()
                .expect("async 0-cooldown attribution");
            assert!(attr.conservation_invariants_hold(), "{label}");
            assert_eq!(attr.total_rotations, 2, "{label}");
            assert_eq!(
                attr.total_challengers_filled, 2,
                "{label}: both async legs must convert under cooldown_ms == 0"
            );
            assert_eq!(attr.total_priority_windows_expired, 0, "{label}");
            assert!((attr.total_captured_challenger_notional_usd - 150.0).abs() < 2.0);
        }
        assert_eq!(leg.rotation_attribution, sk.rotation_attribution);
    }
}

#[cfg(unix)]
#[test]
fn m26_r2_p2_1_ablation_cli_rejects_dangling_leaf_symlink_into_sealed_holdout() {
    let root = std::env::temp_dir().join(format!(
        "alephtx_m26_r2_p2_1_dangling_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let clean_dir = root.join("unsealed_out");
    let sealed_dir = root.join("W42");
    std::fs::create_dir_all(&clean_dir).unwrap();
    std::fs::create_dir_all(&sealed_dir).unwrap();

    // Minimal valid unsealed manifest on disk (won't even be opened because guard rejects first).
    let manifest_path = clean_dir.join("manifest.json");
    std::fs::write(&manifest_path, r#"{"entries":[]}"#).unwrap();

    let sealed_target = sealed_dir.join("leaked.json");
    assert!(!sealed_target.exists());
    let dangling_leaf = clean_dir.join("clean_out.json");
    std::os::unix::fs::symlink(&sealed_target, &dangling_leaf).unwrap();
    assert!(!dangling_leaf.exists(), "must be a dangling leaf symlink");

    let err = run_portfolio_ablation_cli_args(&[
        "--cohort".into(),
        "W34-W40_clean".into(),
        "--json-out".into(),
        dangling_leaf.to_string_lossy().into_owned(),
        manifest_path.to_string_lossy().into_owned(),
    ])
    .expect_err("dangling leaf symlink pointing into W42 MUST fail closed");
    assert!(
        err.to_string().contains("W42") || err.to_string().contains("symlink"),
        "unexpected error: {err}"
    );
    assert!(
        !sealed_target.exists(),
        "dangling symlink target in sealed W42 must NEVER be created"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn m26_r3_replay_second_leg_revalidation_enforces_pair_release_hurdle() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 30_000,
        drain_end_ms: 35_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    cfg_b.core.exit_bp = 4.0;
    let mut cfg_c = seq_cfg(win, 150.0, 200.0, 140.0, 0, 0);
    cfg_c.core.exit_bp = 2.0;
    cfg_c.constraints.primary_step_size = dec("0.1");
    cfg_c.constraints.hedge_step_size = dec("0.1");
    cfg_c.constraints.primary_min_order_size = dec("1.5");
    cfg_c.constraints.hedge_min_order_size = dec("1.5");
    cfg_c.constraints.primary_min_order_notional_usd = 140.0;
    cfg_c.constraints.hedge_min_order_notional_usd = 140.0;

    let configs = vec![cfg_a, cfg_b, cfg_c];
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(400.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 10.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 30_000,
            force_ioc: true,
            max_incumbents_per_rotation: 2,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut sessions: Vec<ReplaySession<'_>> = configs
        .iter()
        .enumerate()
        .map(|(i, c)| ReplaySession::new(c, None, i).unwrap())
        .collect();

    // Open balanced $100 positions on A (slot 0) and B (slot 1) at t = 2_000.
    let open_frame = mk_frame(
        2_000,
        ("99.78", "10"),
        ("99.80", "10"),
        ("99.98", "10"),
        ("100.00", "10"),
    );
    for s in &mut sessions[..2] {
        use crate::strategy::basis_replay::portfolio::PortfolioKernel;
        s.advance(&open_frame, &|_| PortfolioEntryGateDecision::Allow)
            .unwrap();
        assert!(
            s.current_gross_notional_usd() > 190.0,
            "incumbent must be open"
        );
    }

    let t_rot = 8_000;
    let b_inc_p = book(t_rot, ("100.00", "10"), ("100.02", "10"));
    let b_inc_h = book(t_rot, ("99.98", "10"), ("100.00", "10"));
    let b_c_strong_p = book(t_rot, ("99.74", "10"), ("99.76", "10"));
    let b_c_strong_h = book(t_rot, ("99.98", "10"), ("100.00", "10"));
    let b_c_weak_p = book(t_rot, ("99.74", "10"), ("99.76", "10"));
    let b_c_weak_h = book(t_rot, ("99.88", "10"), ("99.90", "10"));

    let reentry = [0_u64; 3];
    let off_hours = [false; 3];
    let imrs = [0.10; 3];
    let regimes = [Some(SessionRegime::UsRth); 3];
    let declined = [None; 3];
    let fx = [None; 3];
    let funding = [None; 3];
    let lease = [true; 3];
    let oracle = [None; 3];

    let obs_strong = vec![
        Some((b_inc_p.clone(), b_inc_h.clone())),
        Some((b_inc_p.clone(), b_inc_h.clone())),
        Some((b_c_strong_p, b_c_strong_h)),
    ];
    let gross_full = vec![
        sessions[0].current_gross_notional_usd(),
        sessions[1].current_gross_notional_usd(),
        0.0,
    ];
    let inp_plan = rotation::ReplayRotationInputs {
        manifest: &manifest,
        configs: &configs,
        batch_ms: t_rot,
        last_rotation_ms: None,
        sym_rotation_reentry_until_ms: &reentry,
        sym_reserved_gross: &gross_full,
        sym_off_hours: &off_hours,
        sym_imrs: &imrs,
        sym_last_regime: &regimes,
        observed_books: &obs_strong,
        sym_last_declined_books: &declined,
        observed_fx: &fx,
        observed_funding_clock: &funding,
        observed_primary_lease_ok: &lease,
        observed_reference_oracle_px: &oracle,
        vc_view: None,
        total_capital_usd: 10_000.0,
        revalidate_canceling_slot: None,
    };
    let mut plan = rotation::select_replay_cap_rotation_plan(inp_plan, &sessions, &[0, 1])
        .expect("must select 2-incumbent plan at 22 bp challenger edge");
    assert_eq!(plan.legs.len(), 2);
    assert!(plan.release_hurdle.is_some());

    // A 0.2 release on each leg moves gross inventory by 0.4. It does not
    // satisfy a 0.4 single-side tranche. Neither can a one-sided fill.
    {
        use crate::strategy::basis_replay::portfolio::PortfolioKernel;
        let mut split = plan.clone();
        let first = split
            .legs
            .iter_mut()
            .find(|d| d.incumbent_slot_idx == 0)
            .unwrap();
        first.max_close_qty = Some(dec("0.4"));
        let mut legacy = ReplaySession::new(&configs[0], None, 0).unwrap();
        let mut same = same_kernel::SameKernelSession::open(&configs[0], None, 0).unwrap();
        for (p, h, expected) in [
            ("0.8", "-0.8", false),
            ("0.6", "-0.8", false),
            ("0.6", "-0.6", true),
            ("-0.6", "0.6", false),
        ] {
            legacy.runner.inv_primary = dec(p);
            legacy.runner.inv_hedge = dec(h);
            same.inv_primary = dec(p);
            same.inv_hedge = dec(h);
            assert_eq!(
                rotation::continue_split(Some(split.clone()), 0, Some(Decimal::ONE), &legacy)
                    .is_some(),
                expected
            );
            assert_eq!(
                rotation::continue_split(Some(split.clone()), 0, Some(Decimal::ONE), &same)
                    .is_some(),
                expected
            );
        }
    }

    // Simulate Leg 1 (slot 0) already executed & freed its $200 gross notional.
    plan.remove_incumbent(0);
    plan.first_leg_fired = true;
    let gross_after_a = vec![0.0, sessions[1].current_gross_notional_usd(), 0.0];

    // (1) Unchanged strong edge (~22 bp) -> Leg 2 MUST stay active with unchanged target.
    let orig_target_b = plan.leg_for_slot(1).unwrap().target_exit_bp;
    let mut plan_keep = Some(plan.clone());
    let inp_keep = rotation::ReplayRotationInputs {
        manifest: &manifest,
        configs: &configs,
        batch_ms: t_rot,
        last_rotation_ms: None,
        sym_rotation_reentry_until_ms: &reentry,
        sym_reserved_gross: &gross_after_a,
        sym_off_hours: &off_hours,
        sym_imrs: &imrs,
        sym_last_regime: &regimes,
        observed_books: &obs_strong,
        sym_last_declined_books: &declined,
        observed_fx: &fx,
        observed_funding_clock: &funding,
        observed_primary_lease_ok: &lease,
        observed_reference_oracle_px: &oracle,
        vc_view: None,
        total_capital_usd: 10_000.0,
        revalidate_canceling_slot: None,
    };
    rotation::revalidate_symbol_rotation_plan(
        1,
        &[1],
        false,
        false,
        inp_keep,
        &mut sessions,
        &[],
        &mut plan_keep,
    );
    assert!(
        plan_keep.is_some(),
        "unchanged 22 bp challenger edge must keep Leg 2 active"
    );

    // (2) Sub-surplus micro-tick (~21 bp vs 22 bp initial) with in-flight Leg 1 (`None`) ->
    // Leg 2 stays active AND its `target_exit_bp` is strictly tightened!
    let obs_micro = vec![
        Some((b_inc_p.clone(), b_inc_h.clone())),
        Some((b_inc_p.clone(), b_inc_h.clone())),
        Some((
            book(t_rot, ("99.74", "10"), ("99.76", "10")),
            book(t_rot, ("99.97", "10"), ("99.99", "10")),
        )),
    ];
    let mut plan_tighten = Some(plan.clone());
    let inp_micro = rotation::ReplayRotationInputs {
        manifest: &manifest,
        configs: &configs,
        batch_ms: t_rot,
        last_rotation_ms: None,
        sym_rotation_reentry_until_ms: &reentry,
        sym_reserved_gross: &gross_after_a,
        sym_off_hours: &off_hours,
        sym_imrs: &imrs,
        sym_last_regime: &regimes,
        observed_books: &obs_micro,
        sym_last_declined_books: &declined,
        observed_fx: &fx,
        observed_funding_clock: &funding,
        observed_primary_lease_ok: &lease,
        observed_reference_oracle_px: &oracle,
        vc_view: None,
        total_capital_usd: 10_000.0,
        revalidate_canceling_slot: None,
    };
    rotation::revalidate_symbol_rotation_plan(
        1,
        &[1],
        false,
        false,
        inp_micro,
        &mut sessions,
        &[],
        &mut plan_tighten,
    );
    let tightened_target_b = plan_tighten
        .as_ref()
        .and_then(|p| p.leg_for_slot(1))
        .expect("sub-surplus micro-tick MUST keep Leg 2 active")
        .target_exit_bp;
    assert!(
        tightened_target_b > orig_target_b,
        "sub-surplus micro-tick must strictly tighten target_exit_bp: {tightened_target_b} vs {orig_target_b}"
    );

    // (3) Decayed still-actionable edge (~12 bp, joint gain ~5 bp < 10 bp hurdle) -> Leg 2 MUST abort!
    let obs_weak = vec![
        Some((b_inc_p.clone(), b_inc_h.clone())),
        Some((b_inc_p, b_inc_h)),
        Some((b_c_weak_p, b_c_weak_h)),
    ];
    let mut plan_abort = Some(plan);
    let inp_abort = rotation::ReplayRotationInputs {
        manifest: &manifest,
        configs: &configs,
        batch_ms: t_rot,
        last_rotation_ms: None,
        sym_rotation_reentry_until_ms: &reentry,
        sym_reserved_gross: &gross_after_a,
        sym_off_hours: &off_hours,
        sym_imrs: &imrs,
        sym_last_regime: &regimes,
        observed_books: &obs_weak,
        sym_last_declined_books: &declined,
        observed_fx: &fx,
        observed_funding_clock: &funding,
        observed_primary_lease_ok: &lease,
        observed_reference_oracle_px: &oracle,
        vc_view: None,
        total_capital_usd: 10_000.0,
        revalidate_canceling_slot: None,
    };
    rotation::revalidate_symbol_rotation_plan(
        1,
        &[1],
        false,
        false,
        inp_abort,
        &mut sessions,
        &[],
        &mut plan_abort,
    );
    assert!(
        plan_abort.is_none(),
        "weakened ~12 bp challenger edge must fail PairReleaseHurdle and abort Leg 2 in Replay"
    );
}

#[test]
fn m26_r4_shared_venue_dynamic_equity_fee_deduction_delay0_and_delay50_both_convert() {
    // Carbon R3 P1-1 Counterexample 1: shared binding venue cap with `dynamic_venue_equity: true`
    // and non-zero taker fees where `post_cap` directly caps challenger notional (`downsizing=true`):
    // Leg 1's own realized taker fee shrinks effective venue equity by a few cents at `delay = 0`,
    // reducing `post_cap` slightly below initial `chal_ntl_usd` on unchanged quotes. Both `delay=0`
    // and `delay=50` across BOTH Legacy and SameKernel MUST execute Leg 2 and convert C (`2/2/0`).
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 30_000,
        drain_end_ms: 35_000,
    };
    for delay_ms in [0_u64, 50_u64] {
        let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, delay_ms, 0);
        let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, delay_ms, 0);
        let mut cfg_c = seq_cfg(win, 210.0, 250.0, 140.0, delay_ms, 0);
        cfg_a.core.exit_bp = 4.0;
        cfg_b.core.exit_bp = 4.0;
        cfg_c.core.exit_bp = 2.0;
        for c in [&mut cfg_a, &mut cfg_b, &mut cfg_c] {
            c.primary_taker_fee_bps = 2.0;
            c.hedge_taker_fee_bps = 2.0;
            c.core.primary_entry_fee_bps = 2.0;
            c.core.primary_exit_fee_bps = 2.0;
            c.core.hedge_entry_fee_bps = 2.0;
            c.core.hedge_exit_fee_bps = 2.0;
        }
        cfg_c.constraints.primary_step_size = dec("0.1");
        cfg_c.constraints.hedge_step_size = dec("0.1");
        cfg_c.constraints.primary_min_order_size = dec("1.4");
        cfg_c.constraints.hedge_min_order_size = dec("1.4");
        cfg_c.constraints.primary_min_order_notional_usd = 140.0;
        cfg_c.constraints.hedge_min_order_notional_usd = 140.0;

        let mut venues = std::collections::BTreeMap::new();
        venues.insert(
            "entropy".to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 1_000.0,
                max_leverage: 0.20, // $200 binding cap directly capping $210 challenger to ~$200
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
        venues.insert(
            "lighter".to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 10_000.0,
                max_leverage: 10.0,
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(2_000.0),
            allow_remaining_headroom_downsizing: true,
            venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
                dynamic_venue_equity: true,
                fail_closed_unknown_venue: true,
                venues,
            }),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -15.0,
                cooldown_ms: 30_000,
                force_ioc: true,
                allow_partial_tranche: true,
                allow_downsized_challenger: true,
                max_incumbents_per_rotation: 2,
                ..Default::default()
            },
            entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
            ..Default::default()
        };
        let mut fa = Vec::new();
        let mut fb = Vec::new();
        let mut fc = Vec::new();
        for &t in &[2_000_u64, 2_050, 2_100] {
            for v in [&mut fa, &mut fb] {
                v.push(mk_frame(
                    t,
                    ("99.66", "10"),
                    ("99.68", "10"),
                    ("99.98", "10"),
                    ("100.00", "10"),
                ));
            }
            fc.push(mk_frame(
                t,
                ("99.99", "10"),
                ("100.01", "10"),
                ("99.99", "10"),
                ("100.01", "10"),
            ));
        }
        for &t in &[8_000_u64, 8_050, 8_100, 8_150, 8_200, 8_300] {
            for v in [&mut fa, &mut fb] {
                v.push(mk_frame(
                    t,
                    ("100.00", "10"),
                    ("100.02", "10"),
                    ("99.98", "10"),
                    ("100.00", "10"),
                ));
            }
            fc.push(mk_frame(
                t,
                ("99.58", "10"),
                ("99.60", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
            ));
        }
        for v in [&mut fa, &mut fb, &mut fc] {
            v.push(mk_frame(
                31_000,
                ("100.00", "10"),
                ("100.02", "10"),
                ("99.98", "10"),
                ("100.00", "10"),
            ));
        }
        let cfgs = [cfg_a, cfg_b, cfg_c];
        let streams = vec![fa, fb, fc];
        let leg = run_portfolio_basis_replay(&manifest, &cfgs, streams.clone()).unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest, &cfgs, streams,
        )
        .unwrap();
        for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(
                rep.symbols[0].report.entries_filled, 1,
                "delay={delay_ms} {label}: A must open"
            );
            assert_eq!(
                rep.symbols[1].report.entries_filled, 1,
                "delay={delay_ms} {label}: B must open"
            );
            assert_eq!(
                rep.symbols[2].report.entries_filled, 1,
                "delay={delay_ms} {label}: challenger C must convert without false Leg-2 abort"
            );
            let attr = rep.rotation_attribution.as_ref().unwrap();
            assert!(
                attr.conservation_invariants_hold(),
                "delay={delay_ms} {label}"
            );
            assert_eq!(
                attr.total_rotations, 2,
                "delay={delay_ms} {label}: exits_emitted={} attr={attr:?}",
                rep.total_cap_rotation_exits_emitted
            );
            assert_eq!(attr.total_challengers_filled, 2, "delay={delay_ms} {label}");
            assert_eq!(
                attr.total_priority_windows_expired, 0,
                "delay={delay_ms} {label}"
            );
        }
        assert_eq!(leg.rotation_attribution, sk.rotation_attribution);
    }
}
