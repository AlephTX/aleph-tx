//! Milestone 41 R2 regression tests closing Carbon Round 11 findings (`[P1-1]`, `[P1-2]`, `[P2-1]`):
//! - `[P1-1]`: Cached borrowed replay in `run_ablation_matrix_from_loaded_manifest_with_cache`
//!   must NOT re-apply `PortfolioSymbolSpec::apply_overrides`, preserving risk-cap allocations,
//!   ablation overrides, and Attack-5 stress shocks identically to the `> 256 MiB` streaming path.
//! - `[P1-2]`: Sparse `LegSideDepletion` (`sync_and_remaining` and `sync_only`) must clear
//!   ghost depletion when a later duplicate price band evaluates to `consumed == 0` under both
//!   `LegacyExactMatch` and `CausalDeltaPessimistic`.
//! - `[P2-1]`: `preload_window_frames_if_bounded` enforces self-contained `lstat` non-symlink,
//!   regular-file, and canonicalized unsealed-holdout (`W22`/`W28`/`W41–W46`) guards.

use super::m41::{TestTempDir, write_window_fixture};
use crate::strategy::basis_replay::ablation::{
    AblationArmSpec, ParityTolerance, preload_window_frames_if_bounded,
    run_ablation_matrix_from_loaded_manifest_with_cache,
};
use crate::strategy::basis_replay::depletion::LegBookDepletion;
use crate::strategy::basis_replay::{BookDepletionMode, NormalizedLegBook, ReplayFlatRankingMode};
use rust_decimal::Decimal;
use std::fs;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

#[test]
fn m41_r2_p1_2_sparse_depletion_clears_ghost_band_across_differing_duplicate_prices() {
    // 1. Exact Carbon R11 counterexample: [(99.7, 5)] fill 5 -> [(99.8, 1), (99.7, 5), (99.7, 1)]
    //    -> [(99.7, 3), (99.7, 5)] must leave 8 (LegacyExactMatch) / 6 (CausalDeltaPessimistic).
    for mode in [
        BookDepletionMode::LegacyExactMatch,
        BookDepletionMode::CausalDeltaPessimistic,
    ] {
        for use_sync_only in [false, true] {
            let mut dep = LegBookDepletion::with_mode(mode);
            let tick1 = NormalizedLegBook {
                source_ms: 1_000,
                receipt_ms: 1_000,
                bid_px: dec("99.7"),
                bid_sz: dec("5"),
                ask_px: dec("100.1"),
                ask_sz: dec("10"),
                bids: vec![(dec("99.7"), dec("5"))],
                asks: vec![(dec("100.1"), dec("10"))],
            };
            dep.record_fill(&tick1, false, dec("5"));
            assert!(!dep.is_clean());

            let tick2 = NormalizedLegBook {
                source_ms: 2_000,
                receipt_ms: 2_000,
                bid_px: dec("99.8"),
                bid_sz: dec("1"),
                ask_px: dec("100.1"),
                ask_sz: dec("10"),
                bids: vec![
                    (dec("99.8"), dec("1")),
                    (dec("99.7"), dec("5")),
                    (dec("99.7"), dec("1")),
                ],
                asks: vec![(dec("100.1"), dec("10"))],
            };
            if use_sync_only {
                dep.sync_only(&tick2);
            } else {
                let _ = dep.sync_book(&tick2);
            }
            if mode == BookDepletionMode::LegacyExactMatch {
                assert!(
                    dep.is_clean(),
                    "second duplicate (99.7, 1) must clear 99.7 band in LegacyExactMatch"
                );
            }

            let tick3 = NormalizedLegBook {
                source_ms: 3_000,
                receipt_ms: 3_000,
                bid_px: dec("99.7"),
                bid_sz: dec("3"),
                ask_px: dec("100.1"),
                ask_sz: dec("10"),
                bids: vec![(dec("99.7"), dec("3")), (dec("99.7"), dec("5"))],
                asks: vec![(dec("100.1"), dec("10"))],
            };
            let mat = dep.materialized_book(&tick3, false);
            let total_bid_sz: Decimal = mat.bids.iter().map(|&(_, s)| s).sum();
            let expected_bid_sz = match mode {
                BookDepletionMode::LegacyExactMatch => dec("8"),
                BookDepletionMode::CausalDeltaPessimistic => dec("6"),
            };
            assert_eq!(
                total_bid_sz, expected_bid_sz,
                "mode={mode:?} use_sync_only={use_sync_only}: bids={:?}",
                mat.bids
            );
        }
    }

    // 2. CausalDeltaPessimistic drop >= prev_consumed clears the duplicate band to clean (`is_clean()`).
    for use_sync_only in [false, true] {
        let mut dep = LegBookDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);
        let t1 = NormalizedLegBook {
            source_ms: 1_000,
            receipt_ms: 1_000,
            bid_px: dec("99.7"),
            bid_sz: dec("10"),
            ask_px: dec("100.1"),
            ask_sz: dec("10"),
            bids: vec![(dec("99.7"), dec("10"))],
            asks: vec![(dec("100.1"), dec("10"))],
        };
        dep.record_fill(&t1, false, dec("4"));
        let t2 = NormalizedLegBook {
            source_ms: 2_000,
            receipt_ms: 2_000,
            bid_px: dec("99.7"),
            bid_sz: dec("10"),
            ask_px: dec("100.1"),
            ask_sz: dec("10"),
            bids: vec![(dec("99.7"), dec("10")), (dec("99.7"), dec("5"))],
            asks: vec![(dec("100.1"), dec("10"))],
        };
        if use_sync_only {
            dep.sync_only(&t2);
        } else {
            let _ = dep.sync_book(&t2);
        }
        assert!(
            dep.is_clean(),
            "CausalDeltaPessimistic drop=5 >= consumed=4 on second duplicate must clear band"
        );
        let t3 = NormalizedLegBook {
            source_ms: 3_000,
            receipt_ms: 3_000,
            bid_px: dec("99.7"),
            bid_sz: dec("10"),
            ask_px: dec("100.1"),
            ask_sz: dec("10"),
            bids: vec![(dec("99.7"), dec("10"))],
            asks: vec![(dec("100.1"), dec("10"))],
        };
        assert_eq!(dep.materialized_book(&t3, false).bid_sz, dec("10"));
    }
}

#[test]
fn m41_r2_p1_1_and_p2_1_cached_borrowed_preserves_overrides_and_preload_rejects_symlinks() {
    let tmp = TestTempDir::new("r2_p1_1_p2_1");
    let (_, mut m1, base_cfgs) = write_window_fixture(tmp.path(), "w1", 1_710_000_000_000, true);
    m1.portfolio_max_gross_notional_usd = Some(1_000.0);
    // Attach static per-symbol manifest overrides (`clip=180`, `max_notional=220`).
    for entry in &mut m1.entries {
        entry.clip_usd_override = Some(180.0);
        entry.max_notional_usd_override = Some(220.0);
    }
    // Mutate loaded configs (as WalkForward risk-cap calibration + Attack-5 stress shocks do):
    // tight clip=40 / max_notional=50 + 2 bps extra fee + 50 ms delay.
    let mut tightened_cfgs = base_cfgs.clone();
    for cfg in &mut tightened_cfgs {
        cfg.core.clip_usd = 40.0;
        cfg.core.max_notional_usd = 50.0;
        cfg.core.max_total_notional_usd = 50.0;
        cfg.primary_taker_fee_bps += 2.0;
        cfg.hedge_taker_fee_bps += 2.0;
        cfg.execution_latency.primary_order_delay_ms += 50;
    }
    // Control run with the static manifest overrides applied (`clip=180`, `max_notional=220`).
    let mut static_override_cfgs = base_cfgs;
    for (entry, cfg) in m1.entries.iter().zip(static_override_cfgs.iter_mut()) {
        entry.apply_overrides(cfg).unwrap();
    }

    let arms = vec![
        AblationArmSpec {
            name: "baseline_fifo".into(),
            ..Default::default()
        },
        AblationArmSpec {
            name: "m20b_flat_net_edge".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            ..Default::default()
        },
    ];
    let tol = ParityTolerance::default();

    let cached_rep = run_ablation_matrix_from_loaded_manifest_with_cache(
        "m41_r2_override_dev",
        &m1,
        Some(tmp.path()),
        &tightened_cfgs,
        &arms,
        tol,
        None,
        256 * 1024 * 1024,
    )
    .unwrap();
    let stream_rep = run_ablation_matrix_from_loaded_manifest_with_cache(
        "m41_r2_override_dev",
        &m1,
        Some(tmp.path()),
        &tightened_cfgs,
        &arms,
        tol,
        None,
        0,
    )
    .unwrap();
    let static_rep = run_ablation_matrix_from_loaded_manifest_with_cache(
        "m41_r2_override_dev",
        &m1,
        Some(tmp.path()),
        &static_override_cfgs,
        &arms,
        tol,
        None,
        256 * 1024 * 1024,
    )
    .unwrap();

    assert_eq!(
        cached_rep, stream_rep,
        "cached borrowed replay must match streaming fallback bit-for-bit without re-applying overrides"
    );
    assert_ne!(
        cached_rep, static_rep,
        "tightened/stressed configs must actually take effect and not be clobbered by manifest overrides"
    );
    assert!(
        cached_rep.arms[0].same_kernel.total_entries_filled > 0
            && static_rep.arms[0].same_kernel.total_entries_filled > 0,
        "both tightened and static-override controls must execute entries"
    );
    assert!(
        cached_rep.arms[0]
            .same_kernel
            .peak_portfolio_gross_notional_usd
            < static_rep.arms[0]
                .same_kernel
                .peak_portfolio_gross_notional_usd,
        "tightened max_notional=50 must yield strictly lower peak gross notional than static override 220 (tight={}, static={})",
        cached_rep.arms[0]
            .same_kernel
            .peak_portfolio_gross_notional_usd,
        static_rep.arms[0]
            .same_kernel
            .peak_portfolio_gross_notional_usd
    );

    // [P2-1] `preload_window_frames_if_bounded` must reject sealed paths and leaf symlinks directly.
    let sealed_dir = tmp.path().join("W41_holdout");
    fs::create_dir_all(&sealed_dir).unwrap();
    let sealed_tape = sealed_dir.join("AAA.ndjson");
    fs::copy(&m1.entries[0].tape_path, &sealed_tape).unwrap();

    let mut direct_sealed = m1.clone();
    direct_sealed.entries[0].tape_path = sealed_tape.clone();
    assert!(
        preload_window_frames_if_bounded(
            &direct_sealed,
            Some(tmp.path()),
            &tightened_cfgs,
            256 * 1024 * 1024
        )
        .is_err(),
        "preload_window_frames_if_bounded must reject direct sealed W41 tape path"
    );

    #[cfg(unix)]
    {
        let link_sealed = tmp.path().join("benign_alias_AAA.ndjson");
        std::os::unix::fs::symlink(&sealed_tape, &link_sealed).unwrap();
        let mut sym_sealed = m1.clone();
        sym_sealed.entries[0].tape_path = link_sealed;
        assert!(
            preload_window_frames_if_bounded(
                &sym_sealed,
                Some(tmp.path()),
                &tightened_cfgs,
                256 * 1024 * 1024
            )
            .is_err(),
            "preload_window_frames_if_bounded must reject leaf symlink pointing to sealed W41"
        );

        let link_unsealed = tmp.path().join("benign_link_unsealed.ndjson");
        std::os::unix::fs::symlink(&m1.entries[0].tape_path, &link_unsealed).unwrap();
        let mut sym_unsealed = m1.clone();
        sym_unsealed.entries[0].tape_path = link_unsealed;
        assert!(
            preload_window_frames_if_bounded(
                &sym_unsealed,
                Some(tmp.path()),
                &tightened_cfgs,
                256 * 1024 * 1024
            )
            .is_err(),
            "preload_window_frames_if_bounded must reject any leaf symlink tape"
        );
    }
}
