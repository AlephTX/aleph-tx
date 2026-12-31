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
