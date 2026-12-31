//! Milestone 25B tests: sealed-holdout cohort guard (`W22`, `W28`, `W41–W46` + range & path
//! rejection) and deterministic 9-arm M19–M25 multi-feature ablation & dual-kernel parity matrix.

use super::super::*;
use super::{mk_book_levels, mk_spec, seq_cfg};
use crate::strategy::basis_core::FundingClockSample;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::ablation::{
    ParityTolerance, default_m19_m25_ablation_arms, run_ablation_matrix_from_frames,
    validate_unsealed_identifier, validate_unsealed_manifest,
};
use crate::strategy::basis_rotation::CapRotationConfig;

#[test]
fn m25_b_ablation_sealed_holdout_guard_rejects_all_sealed_windows_and_ranges() {
    for sealed in [
        "W22",
        "w28",
        "W41",
        "W42",
        "W43",
        "W44",
        "W45",
        "W46",
        "W41-W43",
        "w41..w46",
        "W40..=42",
        "W40..=W42",
        "W40_to_42",
        "W40-to-42",
        "W40 to 42",
        "W40~42",
        "W39-40-41",
        "W39,40,41",
        "W_41",
        "W-28",
        "week41",
        "week_28",
        "week-22",
        "week 43",
        "wk42",
        "wk_28",
        "wk-46",
        "W23-W31",
        "W40-W42",
        "W41toW43",
        "cohort_w28a",
        "/tmp/data/W43/tape.ndjson",
        "   ",
    ] {
        assert!(
            validate_unsealed_identifier("cohort_label", sealed).is_err(),
            "sealed token '{sealed}' MUST be rejected"
        );
    }

    for unsealed in [
        "W34-W40",
        "W23-W27_W29-W31",
        "W27,29",
        "cohort_w35",
        "synthetic_m25_w220",
        "/tmp/data/W39/tape.ndjson",
    ] {
        assert!(
            validate_unsealed_identifier("cohort_label", unsealed).is_ok(),
            "unsealed token '{unsealed}' MUST be accepted"
        );
    }

    // Reject sealed path hidden inside manifest entry tape_path even when cohort_label is clean.
    let mut m = PortfolioReplayManifest {
        entries: vec![PortfolioSymbolSpec {
            symbol: "NVDA".into(),
            venue_pair: "entropy_lighter".into(),
            config_path: PathBuf::from("configs/nvda.json"),
            tape_path: PathBuf::from("data/W42/nvda_tape.ndjson"),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(validate_unsealed_manifest("W34-W40", &m, None).is_err());
    m.entries[0].tape_path = PathBuf::from("data/W39/nvda_tape.ndjson");
    assert!(validate_unsealed_manifest("W34-W40", &m, None).is_ok());

    // Round 10 [P1-3]: Unmaterialized file under a symlinked directory pointing to sealed `W42`.
    #[cfg(unix)]
    {
        let root = std::env::temp_dir().join(format!(
            "alephtx_m25_r2_p1_3_symlink_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let sealed_dir = root.join("W42");
        std::fs::create_dir_all(&sealed_dir).unwrap();
        let alias = root.join("clean_alias");
        std::os::unix::fs::symlink(&sealed_dir, &alias).unwrap();
        let unmaterialized = alias.join("sub_not_yet_created").join("nvda.ndjson");
        assert!(!unmaterialized.exists());
        let sym_manifest = PortfolioReplayManifest {
            entries: vec![PortfolioSymbolSpec {
                symbol: "NVDA".into(),
                venue_pair: "entropy_lighter".into(),
                config_path: PathBuf::new(),
                tape_path: unmaterialized,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            validate_unsealed_manifest("W34-W40", &sym_manifest, None).is_err(),
            "unmaterialized path under symlinked sealed W42 directory MUST be rejected"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn m25_b_ablation_nine_arm_m19_m25_matrix_dual_kernel_parity_and_markdown() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 40_000,
        drain_end_ms: 45_000,
    };
    // Round 10 [P1-4]: Keep default `funding_settlement.enabled == false` on all base configs
    // so `AblationArmSpec::apply` proves it enables `funding_settlement` ONLY on M21A/joint arms
    // without polluting `baseline_fifo` or failing `cfg.validate()?`.
    let mut cfg_a = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    assert!(!cfg_a.core.funding_settlement.enabled);
    let mut cfg_b = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_b.core.exit_bp = 2.0;
    let mut cfg_c = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_c.core.exit_bp = 2.0;

    let mut spec_a = mk_spec("SYM_A");
    spec_a.base_imr_fraction = Some(0.20);
    let mut spec_b = mk_spec("SYM_B");
    spec_b.base_imr_fraction = Some(0.10);
    let mut spec_c = mk_spec("SYM_C");
    spec_c.base_imr_fraction = Some(0.25);

    let base_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(410.0),
        entries: vec![spec_a, spec_b, spec_c],
        ..Default::default()
    };

    // Multi-regime deterministic cohort:
    // 1. T=1_000..1_500: SYM_A enters 2 clips ($200 one-side = $400 gross, saturating cap $410).
    // 2. T=8_000: SYM_A has thin L2 (0.6 @ 100.00, 3.0 @ 99.85 -> 0.6 tranche clears -10bp floor,
    //    full 2.0 blows through -10bp floor), while SYM_B offers +24 bp and SYM_C offers +12 bp.
    //    - Full rotation (M22A) blocked by -15bp L2 floor;
    //    - CoSize (M24A) releases stub-safe partial tranche and SYM_B converts!
    // 3. T=20_000: Imminent adverse funding (+12 bp primary rate paid by longs settling at 25_000)
    //    triggers M21A imminent funding exit proactively ahead of settlement.
    let mut fa = Vec::new();
    let mut fb = Vec::new();
    let mut fc = Vec::new();

    for &t in &[1_000_u64, 1_500] {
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
        fc.push(mk_frame(
            t,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        ));
    }

    fa.push(BasisReplayFrame {
        now_ms: 8_000,
        primary: mk_book_levels(
            8_000,
            &[("100.00", "0.5"), ("99.78", "3.0")],
            &[("100.02", "5.0")],
        ),
        hedge: book(8_000, ("99.98", "5.0"), ("100.00", "5.0")),
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    });
    fb.push(mk_frame(
        8_000,
        ("99.74", "5.0"),
        ("99.76", "5.0"),
        ("100.00", "5.0"),
        ("100.02", "5.0"),
    ));
    fc.push(mk_frame(
        8_000,
        ("99.86", "5.0"),
        ("99.88", "5.0"),
        ("100.00", "5.0"),
        ("100.02", "5.0"),
    ));

    let adverse_fc = Some(FundingClockSample {
        next_settlement_ms: 25_000,
        primary_funding_bps_per_period: 12.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(12.0),
        hedge_daily_carry_bps: Some(0.0),
        carry_rates_synchronous: true,
    });
    for sym_vec in [&mut fa, &mut fb, &mut fc] {
        let mut f = mk_frame(
            20_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        );
        f.funding_clock = adverse_fc;
        sym_vec.push(f);
    }

    for sym_vec in [&mut fa, &mut fb, &mut fc] {
        sym_vec.push(mk_frame(
            41_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ));
    }

    let arms = default_m19_m25_ablation_arms(
        FundingCarryRankingConfig::default(),
        ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 60_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 1.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
        CapRotationConfig {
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
    );
    assert_eq!(arms.len(), 9);

    let report = run_ablation_matrix_from_frames(
        "W34-W40_synthetic_m25",
        &base_manifest,
        &[cfg_a, cfg_b, cfg_c],
        &[fa, fb, fc],
        &arms,
        ParityTolerance::default(),
    )
    .expect("9-arm ablation matrix must run cleanly");

    assert_eq!(report.arms.len(), 9);
    assert!(
        report.all_conservation_passed,
        "every arm must satisfy M25A conservation invariants"
    );
    assert!(
        report.all_parity_passed,
        "every arm must pass strict Legacy vs SameKernel parity: {:#?}",
        report
            .arms
            .iter()
            .map(|a| (&a.name, &a.parity))
            .collect::<Vec<_>>()
    );

    let by_name = |n: &str| {
        report
            .arms
            .iter()
            .find(|a| a.name == n)
            .expect("arm present")
    };
    assert_eq!(
        by_name("baseline_fifo").same_kernel.rotation_attribution,
        None
    );
    assert!(
        by_name("m21a_imminent_funding_exit")
            .same_kernel
            .total_imminent_funding_exits_emitted
            >= 1,
        "imminent funding arm must proactively exit ahead of adverse print"
    );
    assert_eq!(
        by_name("m22a_cap_rotation_full")
            .same_kernel
            .total_cap_rotation_exits_emitted,
        0
    );
    assert_eq!(
        by_name("m23a_cap_rotation_partial")
            .same_kernel
            .total_cap_rotation_exits_emitted,
        0
    );
    let cosize_attr = by_name("m24a_cap_rotation_cosize")
        .same_kernel
        .rotation_attribution
        .as_ref()
        .expect("M24A co-sizing arm must rotate & capture");
    assert_eq!(cosize_attr.total_rotations, 1);
    assert_eq!(cosize_attr.total_partial_tranches, 1);
    assert_eq!(cosize_attr.total_downsized_challengers, 1);
    assert_eq!(cosize_attr.total_challengers_filled, 1);
    assert_eq!(cosize_attr.total_priority_windows_expired, 0);
    assert!(cosize_attr.realized_net_rotation_gain_bps > 0.0);

    let json = serde_json::to_string(&report).expect("serialize matrix");
    let decoded: ablation::PortfolioAblationMatrixReport =
        serde_json::from_str(&json).expect("deserialize matrix");
    assert_eq!(decoded.cohort_label, report.cohort_label);
    assert_eq!(decoded.symbol_count, report.symbol_count);
    assert_eq!(decoded.all_parity_passed, report.all_parity_passed);
    assert_eq!(
        decoded.all_conservation_passed,
        report.all_conservation_passed
    );
    assert_eq!(decoded.arms.len(), report.arms.len());
    for (d, r) in decoded.arms.iter().zip(report.arms.iter()) {
        assert_eq!(d.name, r.name);
        assert_eq!(d.parity.parity_passed, r.parity.parity_passed);
        assert!(
            (d.same_kernel.portfolio_terminal_net_equity_delta_usd
                - r.same_kernel.portfolio_terminal_net_equity_delta_usd)
                .abs()
                < 1e-12
        );
    }
    let md = report.summary_markdown();
    for arm in &arms {
        assert!(md.contains(&arm.name), "markdown missing arm {}", arm.name);
    }
    assert!(md.contains("| PASS |"));
}
