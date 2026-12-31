//! Milestone 24 Round 2 dual-kernel regression tests closing Orbit Carbon High Round 8 `[P1-3]`:
//! - Back-to-back non-rotation exits queued on the same frame a delayed rotation settles must NOT
//!   merge into or inflate `rotation_attribution` (partial rotation stays ~$100, 0-fill rotation
//!   miss followed by same-frame drain flatten stays `None`).

use super::*;

#[test]
fn m24_r2_p1_3_dual_kernel_back_to_back_non_rotation_exit_does_not_inflate_attribution() {
    let base = 1_767_240_000_000_u64;
    let window = ReplayWindowSpec {
        warmup_start_ms: base,
        eval_start_ms: base,
        eval_end_ms: base + 200_000,
        drain_end_ms: base + 205_000,
    };

    // Case A (Round 8 P1-3): Delayed partial rotation (`1.0` of `3.0`, `order_delay_ms = 50`)
    // settles at T1 = t_rot + 50 while same-frame natural convergence (>= exit_bp 2.0) immediately
    // queues a non-rotation exit for remaining `2.0` (filling at T2 = t_rot + 100).
    // `rotation_attribution` MUST attribute ONLY ~$100 (1.0 clip), NEVER $300 (all 3 clips)!
    {
        let cfgs = vec![
            sym_cfg(window, 100.0, 350.0, 10.0, 50, 0),
            sym_cfg(window, 100.0, 150.0, 10.0, 50, 0),
        ];
        let mut s_a = Vec::new();
        let mut s_b = Vec::new();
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
            s_a.push(mk_frame(
                ts + 50,
                ("99.78", "20"),
                ("99.80", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ));
            s_b.push(mk_frame(
                ts + 50,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
            s_a.push(mk_frame(
                ts + 100,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
            s_b.push(mk_frame(
                ts + 100,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ));
        }
        let t_rot = base + 120_000;
        // T0: Partial rotation (1.0 of 3.0) queued at -2 bp.
        s_a.push(mk_frame(
            t_rot,
            ("99.98", "20"),
            ("100.02", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));
        s_b.push(mk_frame(
            t_rot,
            ("99.75", "20"),
            ("99.77", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));
        // T1 = t_rot + 50: delayed 1.0 rotation fills AND book jumps to +5 bp (natural exit for remaining 2.0!).
        s_a.push(mk_frame(
            t_rot + 50,
            ("100.05", "20"),
            ("100.07", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));
        s_b.push(mk_frame(
            t_rot + 50,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ));
        // T2 = t_rot + 100: natural 2.0 exit settles -> SYM_A completely flat!
        s_a.push(mk_frame(
            t_rot + 100,
            ("100.05", "20"),
            ("100.07", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ));
        s_b.push(mk_frame(
            t_rot + 100,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ));
        s_a.push(mk_frame(
            t_rot + 150,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ));
        s_b.push(mk_frame(
            t_rot + 150,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ));

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(602.0),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 60_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 60_000,
                force_ioc: true,
                allow_partial_tranche: true,
                ..Default::default()
            },
            entries: vec![sym_spec("SYM_A"), sym_spec("SYM_B")],
            ..Default::default()
        };
        let (legacy, sk) = run_both_kernels(&manifest, &cfgs, &[s_a, s_b]);
        for (kname, rep) in [("legacy", &legacy), ("same_kernel", &sk)] {
            assert_eq!(rep.total_cap_rotation_exits_emitted, 1, "{kname}");
            assert!(
                rep.symbols[0].report.terminal_inv_primary.abs() < 1e-6,
                "{kname}: SYM_A must be flat after back-to-back natural exit"
            );
            let attr = rep.rotation_attribution.as_ref().expect("attr present");
            assert_eq!(attr.total_rotations, 1, "{kname}");
            assert_eq!(attr.total_partial_tranches, 1, "{kname}");
            assert!(
                (attr.total_rotated_notional_usd - 100.0).abs() < 3.0,
                "{kname}: back-to-back natural exit must NOT inflate 1.0 partial rotation to $300; got {}",
                attr.total_rotated_notional_usd
            );
        }
    }

    // Case B (Round 8 P1-3): Delayed rotation IOC misses with 0 fill at T1 while same-frame
    // drain flatten queues a delayed non-rotation exit filling at T2 -> MUST attribute None!
    {
        let mut cfgs = vec![
            sym_cfg(window, 100.0, 150.0, 10.0, 50, 0),
            sym_cfg(window, 100.0, 150.0, 10.0, 50, 0),
        ];
        cfgs[0].execution_latency.drain_flatten_positions = true;
        let t_rot = window.eval_end_ms; // last eval tick -> t_rot + 50 is in_drain!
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
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            // T0 = eval_end_ms: delayed rotation IOC queued.
            mk_frame(
                t_rot,
                ("99.98", "20"),
                ("100.00", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            // T1 = eval_end_ms + 50 (in_drain!): rotation IOC MISSES (both legs past limits),
            // then drain_flatten_positions queues delayed flatten orders in same advance()!
            mk_frame(
                t_rot + 50,
                ("99.50", "20"),
                ("99.52", "20"),
                ("100.48", "20"),
                ("100.50", "20"),
            ),
            // T2 = eval_end_ms + 100: drain flatten fills to flat!
            mk_frame(
                t_rot + 100,
                ("99.50", "20"),
                ("99.52", "20"),
                ("100.48", "20"),
                ("100.50", "20"),
            ),
            mk_frame(
                t_rot + 150,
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
                t_rot,
                ("99.75", "20"),
                ("99.77", "20"),
                ("99.98", "20"),
                ("100.00", "20"),
            ),
            mk_frame(
                t_rot + 50,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                t_rot + 100,
                ("99.99", "20"),
                ("100.01", "20"),
                ("99.99", "20"),
                ("100.01", "20"),
            ),
            mk_frame(
                t_rot + 150,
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
            assert!(
                rep.symbols[0].report.terminal_inv_primary.abs() < 1e-6,
                "{kname}: drain flatten must close SYM_A"
            );
            assert!(
                rep.rotation_attribution.is_none(),
                "{kname}: 0-fill rotation miss followed by same-frame drain flatten must NOT fabricate rotation: {:?}",
                rep.rotation_attribution
            );
        }
    }
}
