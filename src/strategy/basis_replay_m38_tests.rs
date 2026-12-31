//! Milestone 38 end-to-end & adversarial tests:
//! - Pillar 38A: Pure-Rust causal volatility / activity regime-stratification audit & gates
//!   (`basis_replay_regime.rs`), including strict Quiet < Active tie partitioning, overflow-safe
//!   midpoint, degenerate zero-dispersion fail-closed, scale-safe Pearson correlation on constant
//!   high-magnitude and subnormal series, and `#[serde(deny_unknown_fields)]` invariant checks.
//! - Pillar 38B: Tamper-evident hash-chained multi-cohort promotion ledger CLI
//!   (`cross_venue basis-portfolio-audit-ledger`), covering cross-cohort window overlap &
//!   duplicate window label detection, non-decreasing trial accounting, duplicate dossier / input
//!   bundle replay rejection, forged re-signed ledger rejection, and canonical symlink sealed-dir
//!   guards.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args,
};
use crate::strategy::basis_replay::ledger::{
    PROMOTION_LEDGER_SCHEMA_VERSION, PromotionLedgerReport, compute_canonical_ledger_sha256,
    run_portfolio_audit_ledger_cli_args, verify_promotion_ledger_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::regime::{
    ArmRegimeAudit, RegimeStratificationBasis, compute_arm_regime_audit,
    validate_regime_audit_invariants,
};
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, SymbolRiskCalibrationStats,
};
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::PathBuf;

fn resign_ledger(mut rep: PromotionLedgerReport) -> PromotionLedgerReport {
    rep.ledger_sha256.clear();
    let mut stabilized: PromotionLedgerReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.ledger_sha256 = compute_canonical_ledger_sha256(&stabilized).unwrap();
    stabilized
}

fn attach_causal_sigma(
    win: &mut crate::strategy::basis_replay::walkforward::WalkForwardWindowReport,
    sigma_bps: f64,
) {
    win.calibration.per_symbol_stats = vec![SymbolRiskCalibrationStats {
        symbol: "NVDA".to_owned(),
        warmup_start_ms: 1_000,
        valid_frames: 100,
        skipped_invalid_frames: 0,
        skipped_fx_frames: 0,
        populated_buckets: 10,
        diff_samples: 9,
        raw_sigma_bps: sigma_bps,
        effective_sigma_bps: sigma_bps,
        sigma_floored: false,
    }];
}

#[test]
fn m38_a_regime_stratification_causal_sigma_ties_extreme_scales_and_gates() {
    // 1. Causal sigma stratification across 6 windows:
    //    Quiet (sigma 1.0, 1.5, 2.0) vs Active (sigma 5.0, 6.0, 8.0)
    //    - balanced_arm: earns +10 in quiet and +12 in active -> dom_share = 12/22 = 0.5455 (PASS)
    //    - spike_only_arm: earns -2 in quiet and +40 in active -> dom_share = 1.0 (HOLD both gates!)
    let sigmas = [1.0, 1.5, 2.0, 5.0, 6.0, 8.0];
    let bal_eqs = [3.0, 3.5, 3.5, 4.0, 4.0, 4.0];
    let spk_eqs = [-1.0, -0.5, -0.5, 12.0, 13.0, 15.0];
    let mut wins = Vec::new();
    for i in 0..6 {
        let mut w = mk_symbol_window(
            &format!("W{}", 34 + i),
            &[
                ("balanced", vec![("NVDA", "el", bal_eqs[i], 10_000.0)]),
                ("spike_only", vec![("NVDA", "el", spk_eqs[i], 10_000.0)]),
            ],
        );
        attach_causal_sigma(&mut w, sigmas[i]);
        wins.push(w);
    }
    let wf = build_wf(wins);
    let bal_reg = compute_arm_regime_audit(&wf.windows, 0, &wf.arms[0]).unwrap();
    assert_eq!(
        bal_reg.regime_basis,
        RegimeStratificationBasis::CausalSigmaBps
    );
    assert!(bal_reg.regime_stratified);
    assert_eq!(bal_reg.quiet_window_count, 3);
    assert_eq!(bal_reg.active_window_count, 3);
    assert!((bal_reg.quiet_cum_equity_usd - 10.0).abs() < 1e-9);
    assert!((bal_reg.active_cum_equity_usd - 12.0).abs() < 1e-9);
    assert!((bal_reg.regime_dominance_share.unwrap() - (12.0 / 22.0)).abs() < 1e-9);
    validate_regime_audit_invariants(&bal_reg, 6).unwrap();

    let spk_reg = compute_arm_regime_audit(&wf.windows, 1, &wf.arms[1]).unwrap();
    assert!((spk_reg.quiet_cum_equity_usd + 2.0).abs() < 1e-9);
    assert!((spk_reg.active_cum_equity_usd - 40.0).abs() < 1e-9);
    assert!((spk_reg.regime_dominance_share.unwrap() - 1.0).abs() < 1e-9);
    assert!(spk_reg.equity_regime_pearson.unwrap() > 0.90);
    validate_regime_audit_invariants(&spk_reg, 6).unwrap();

    let promo = evaluate_walkforward_promotion(
        &wf,
        Some(4),
        &WalkForwardPromotionPolicy {
            min_windows: 5,
            min_breakeven_extra_bps: 0.0,
            min_dsr_prob: 0.50,
            min_prob_beat_baseline: 0.50,
            bootstrap_samples: 100,
            require_both_regimes_positive: true,
            max_regime_dominance_share: Some(0.75),
            ..WalkForwardPromotionPolicy::default()
        },
    )
    .unwrap();
    assert!(
        !promo.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.contains("regime")),
        "balanced arm should pass regime gates: {:?}",
        promo.arms[0].hold_reasons
    );
    assert!(
        promo.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("non_positive_regime_equity")),
        "spike_only arm must fail require_both_regimes_positive: {:?}",
        promo.arms[1].hold_reasons
    );
    assert!(
        promo.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("regime_dominance_above_cap")),
        "spike_only arm must fail max_regime_dominance_share: {:?}",
        promo.arms[1].hold_reasons
    );
    assert!(
        promo
            .summary_markdown()
            .contains("Causal Regime Stratification Audit")
    );

    // 2. Tied-median partition ([1.0, 5.0, 5.0, 5.0]) must cleanly split 1 quiet vs 3 active with
    //    strict separation quiet_metric_max < active_metric_min!
    let mut tied_wins = Vec::new();
    for (i, &sg) in [1.0, 5.0, 5.0, 5.0].iter().enumerate() {
        let mut w = mk_symbol_window(
            &format!("W{}", 34 + i),
            &[("tied", vec![("NVDA", "el", 5.0, 10_000.0)])],
        );
        attach_causal_sigma(&mut w, sg);
        tied_wins.push(w);
    }
    let wf_tied = build_wf(tied_wins);
    let tied_reg = compute_arm_regime_audit(&wf_tied.windows, 0, &wf_tied.arms[0]).unwrap();
    assert!(tied_reg.regime_stratified);
    assert_eq!(tied_reg.quiet_window_count, 1);
    assert_eq!(tied_reg.active_window_count, 3);
    assert!(tied_reg.quiet_metric_max < tied_reg.active_metric_min);
    // Constant equity [5.0, 5.0, 5.0, 5.0] must yield Pearson == None (no 1-ULP noise correlation).
    assert!(tied_reg.equity_regime_pearson.is_none());
    validate_regime_audit_invariants(&tied_reg, 4).unwrap();

    // 3. Zero-dispersion regime metric ([100.0, 100.0, 100.0, 100.0]) -> unstratified -> fail-closed
    //    when regime gates are active!
    let mut flat_wins = Vec::new();
    for i in 0..5 {
        let mut w = mk_symbol_window(
            &format!("W{}", 34 + i),
            &[("flat", vec![("NVDA", "el", 5.0 + (i as f64), 10_000.0)])],
        );
        attach_causal_sigma(&mut w, 100.0);
        flat_wins.push(w);
    }
    let wf_flat = build_wf(flat_wins);
    let flat_reg = compute_arm_regime_audit(&wf_flat.windows, 0, &wf_flat.arms[0]).unwrap();
    assert!(!flat_reg.regime_stratified);
    validate_regime_audit_invariants(&flat_reg, 5).unwrap();
    let promo_flat = evaluate_walkforward_promotion(
        &wf_flat,
        Some(2),
        &WalkForwardPromotionPolicy {
            min_windows: 5,
            min_breakeven_extra_bps: 0.0,
            min_dsr_prob: 0.50,
            bootstrap_samples: 100,
            require_both_regimes_positive: true,
            ..WalkForwardPromotionPolicy::default()
        },
    )
    .unwrap();
    assert!(
        promo_flat.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r == "regime_stratification_unavailable")
    );

    // 4. Extreme-scale overflow-safe midpoint ([1e308, 1.5e308]) and subnormal dominance safety!
    let mut huge_wins = Vec::new();
    for (i, &sg) in [1.0e308, 1.5e308].iter().enumerate() {
        let mut w = mk_symbol_window(
            &format!("W{}", 34 + i),
            &[("huge", vec![("NVDA", "el", 1.0e-300, 10_000.0)])],
        );
        attach_causal_sigma(&mut w, sg);
        huge_wins.push(w);
    }
    let wf_huge = build_wf(huge_wins);
    let huge_reg = compute_arm_regime_audit(&wf_huge.windows, 0, &wf_huge.arms[0]).unwrap();
    assert!(huge_reg.regime_stratified);
    assert!((huge_reg.regime_dominance_share.unwrap() - 0.5).abs() < 1e-12);
    validate_regime_audit_invariants(&huge_reg, 2).unwrap();

    // 5. Policy validation & CLI override parsing + deny_unknown_fields on ArmRegimeAudit.
    for bad in [0.5, 1.0, 1.2, f64::NAN] {
        let pol = WalkForwardPromotionPolicy {
            max_regime_dominance_share: Some(bad),
            ..WalkForwardPromotionPolicy::default()
        };
        assert!(pol.validate().is_err());
    }
    let mut ov = WalkForwardPromotionOverrides::default();
    let cli_args = vec![
        "--require-both-regimes-positive".to_owned(),
        "--max-regime-dominance-share=0.80".to_owned(),
    ];
    let mut idx = 0;
    while idx < cli_args.len() {
        assert!(ov.try_parse_cli_arg(&cli_args, &mut idx, "usage").unwrap());
    }
    let resolved = ov.resolve(None).unwrap().unwrap();
    assert!(resolved.require_both_regimes_positive);
    assert_eq!(resolved.max_regime_dominance_share, Some(0.80));

    let mut smuggled = serde_json::to_value(&bal_reg).unwrap();
    smuggled["extra"] = serde_json::json!(1);
    assert!(serde_json::from_value::<ArmRegimeAudit>(smuggled).is_err());
}

#[test]
fn m38_b_multi_cohort_promotion_ledger_cli_overlaps_trials_chain_and_forgery_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m38_b_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

    let mk_line = |now_ms: u64, basis_bps: f64, sym: &str| {
        let p_mid = 100.0 * (1.0 + basis_bps / 10_000.0);
        let pb = format!("{:.6}", p_mid - 0.005);
        let pa = format!("{:.6}", p_mid + 0.005);
        serde_json::json!({
            "now_ms": now_ms,
            "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
            "equity_session": null,
            "legs": [
                {
                    "book": {
                        "market": format!("io:{sym}"),
                        "timestamp_ms": now_ms,
                        "tradable": true,
                        "bids": [{ "price": pb, "contracts": "20" }],
                        "asks": [{ "price": pa, "contracts": "20" }],
                        "available_notional": "2000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                },
                {
                    "book": {
                        "market": sym,
                        "timestamp_ms": now_ms,
                        "tradable": true,
                        "bids": [{ "price": "99.995", "contracts": "20" }],
                        "asks": [{ "price": "100.005", "contracts": "20" }],
                        "available_notional": "2000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                }
            ]
        })
        .to_string()
    };

    // Build 10 non-overlapping synthetic windows W34..W40 + W47..W49 (strictly unsealed!).
    let labels = [
        "W34", "W35", "W36", "W37", "W38", "W47", "W48", "W49", "W50", "W51",
    ];
    let mut all_windows = Vec::new();
    for (w_idx, &w_label) in labels.iter().enumerate() {
        let base_t = ((w_idx as u64) + 1) * 2_000_000;
        let eval_start = base_t + 600_000;
        let eval_end = base_t + 750_000;
        let drain_end = base_t + 780_000;
        let mut entries = Vec::new();
        for (s_idx, sym) in ["NVDA", "MU"].iter().enumerate() {
            let win = ReplayWindowSpec {
                warmup_start_ms: base_t,
                eval_start_ms: eval_start,
                eval_end_ms: eval_end,
                drain_end_ms: drain_end,
            };
            let cfg = seq_cfg(win, 125.0, 250.0, 10.0, 0, 0);
            let cfg_name = format!("{w_label}_{sym}_cfg.json");
            let tape_name = format!("{w_label}_{sym}_tape.ndjson");
            fs::write(
                dir.join(&cfg_name),
                serde_json::to_string_pretty(&cfg).unwrap(),
            )
            .unwrap();
            let vol_scale = 1.0 + (w_idx as f64) * 0.4 + (s_idx as f64) * 2.5;
            let base_bps = [0.0, 2.0, -2.0, 2.5, -1.8, 2.2, -1.5, 2.4, -2.1];
            let mut lines: Vec<String> = base_bps
                .iter()
                .enumerate()
                .map(|(step, &bp)| {
                    mk_line(base_t + 500 + (step as u64) * 60_000, bp * vol_scale, sym)
                })
                .collect();
            lines.push(mk_line(eval_start + 10_000, -22.0 - (w_idx as f64), sym));
            lines.push(mk_line(eval_start + 50_000, 0.0, sym));
            lines.push(mk_line(eval_end + 1_000, 0.0, sym));
            fs::write(dir.join(&tape_name), lines.join("\n") + "\n").unwrap();
            entries.push(PortfolioSymbolSpec {
                symbol: (*sym).to_owned(),
                venue_pair: "entropy_lighter".to_owned(),
                config_path: PathBuf::from(&cfg_name),
                tape_path: PathBuf::from(&tape_name),
                ..Default::default()
            });
        }
        let manifest_name = format!("{w_label}_manifest.json");
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(500.0),
            entries,
            ..Default::default()
        };
        fs::write(
            dir.join(&manifest_name),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        all_windows.push(WalkForwardWindowSpec {
            window_label: w_label.to_owned(),
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let mk_dossier = |cohort: &str, range: std::ops::Range<usize>, trials: u64, out_name: &str| {
        let spec = WalkForwardStressSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(trials),
            elasticity_policy: None,
            target_arm: Some("baseline_fifo".to_owned()),
            walkforward: WalkForwardSpec {
                evaluator_sha256: None,
                min_m_cum_trials: Some(trials),
                calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
                calibration: BasisPortfolioRiskCalibrationConfig {
                    total_cap_usd: 220.0,
                    min_symbol_cap_usd: 50.0,
                    max_symbol_cap_usd: 160.0,
                    clip_fraction: 0.5,
                    stress_rho_floor: 0.70,
                    bucket_ms: 60_000,
                    min_samples: 4,
                    min_sigma_bps: 0.10,
                    calibration_end_ms: None,
                },
                ablate_risk_cap_plan: true,
                include_pair_rotation: false,
                promotion_policy: Some(WalkForwardPromotionPolicy {
                    min_windows: 5,
                    min_breakeven_extra_bps: 0.25,
                    min_dsr_prob: 0.50,
                    bootstrap_samples: 100,
                    bootstrap_block_len: 1,
                    bootstrap_seed: 38,
                    require_both_regimes_positive: true,
                    max_regime_dominance_share: Some(0.95),
                    ..WalkForwardPromotionPolicy::default()
                }),
                windows: all_windows[range].to_vec(),
            },
            scenarios: vec![
                WalkForwardStressScenario {
                    label: "baseline_0bp".to_owned(),
                    min_survival_equity_usd: 0.0,
                    max_survival_orphans: 0,
                    ..WalkForwardStressScenario::default()
                },
                WalkForwardStressScenario {
                    label: "cost_0.25bp".to_owned(),
                    extra_fee_bps_per_leg: 0.25,
                    min_survival_equity_usd: 0.0,
                    max_survival_orphans: 0,
                    ..WalkForwardStressScenario::default()
                },
            ],
        };
        let sp = dir.join(format!("{out_name}_spec.json"));
        let dp = dir.join(format!("{out_name}_dossier.json"));
        fs::write(&sp, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
        let val = run_portfolio_dossier_cli_args(&[
            "--cohort".into(),
            cohort.into(),
            "--json-out".into(),
            dp.to_string_lossy().into_owned(),
            sp.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let dossier: WalkForwardPromotionDossier = serde_json::from_value(val).unwrap();
        (dp, dossier)
    };

    // Cohort A: W34..W38 (trials=10); Cohort B: W47..W51 (trials=20, disjoint);
    // Cohort B_overlap: W38..W50 (overlaps W38!); Cohort B_amnesia: W47..W51 (trials=5 < 10!).
    let (dp_a, d_a) = mk_dossier("cohort_A", 0..5, 10, "a");
    let (dp_b, d_b) = mk_dossier("cohort_B", 5..10, 20, "b");
    let (dp_ov, _) = mk_dossier("cohort_OV", 4..9, 20, "ov");
    let (dp_am, _) = mk_dossier("cohort_AM", 5..10, 5, "am");

    // 1. Clean disjoint two-cohort ledger passes all governance gates & verifies round-trip!
    let out_json = dir.join("ledger.json");
    let out_md = dir.join("ledger.md");
    let val = run_portfolio_audit_ledger_cli_args(&[
        "--min-cohorts=2".into(),
        "--min-retain-cohorts=2".into(),
        "--min-retain-rate=1.0".into(),
        "--forbid-overlapping-windows".into(),
        "--require-non-decreasing-trials".into(),
        "--require-all-stress-survived".into(),
        "--max-total-orphans=0".into(),
        "--min-aggregate-equity-usd=0.01".into(),
        "--require-target-arm=baseline_fifo".into(),
        "--expected-dossier-sha256".into(),
        d_a.dossier_sha256.clone(),
        "--expected-dossier-sha256".into(),
        d_b.dossier_sha256.clone(),
        "--json-out".into(),
        out_json.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        out_md.to_string_lossy().into_owned(),
        dp_a.to_string_lossy().into_owned(),
        dp_b.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let rep: PromotionLedgerReport = serde_json::from_value(val).unwrap();
    assert_eq!(rep.schema_version, PROMOTION_LEDGER_SCHEMA_VERSION);
    assert!(!rep.live_authorized);
    assert!(rep.all_gates_passed);
    assert_eq!(rep.cohort_count, 2);
    assert_eq!(rep.retain_cohort_count, 2);
    assert_eq!(rep.entries[0].joint_verdict, PromotionVerdict::Retain);
    assert_eq!(rep.entries[1].joint_verdict, PromotionVerdict::Retain);
    assert_eq!(rep.overlapping_window_pairs, 0);
    assert_eq!(rep.duplicate_window_labels, 0);
    assert!(rep.non_decreasing_trials);
    let reloaded: PromotionLedgerReport =
        serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
    verify_promotion_ledger_digest(&reloaded).unwrap();
    assert_eq!(fs::read_to_string(&out_md).unwrap(), rep.summary_markdown());

    // 2. Overlapping cohort (W38 shared!) MUST fail --forbid-overlapping-windows!
    let err_ov = run_portfolio_audit_ledger_cli_args(&[
        "--forbid-overlapping-windows".into(),
        dp_a.to_string_lossy().into_owned(),
        dp_ov.to_string_lossy().into_owned(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_ov.contains("overlapping_or_duplicate_windows"),
        "expected overlapping_or_duplicate_windows, got: {err_ov}"
    );

    // 3. Trial-budget amnesia (10 -> 5) AND reverse-chronological evasion ([cohort_AM, cohort_A])
    //    MUST both fail --require-non-decreasing-trials!
    let err_am = run_portfolio_audit_ledger_cli_args(&[
        "--require-non-decreasing-trials".into(),
        dp_a.to_string_lossy().into_owned(),
        dp_am.to_string_lossy().into_owned(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_am.contains("trial_budget_regressed_across_cohorts"),
        "expected trial_budget_regressed_across_cohorts, got: {err_am}"
    );
    let err_rev = run_portfolio_audit_ledger_cli_args(&[
        "--require-non-decreasing-trials".into(),
        dp_am.to_string_lossy().into_owned(),
        dp_a.to_string_lossy().into_owned(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_rev.contains("trial_budget_regressed_across_cohorts"),
        "reverse-chronological cohort order must fail --require-non-decreasing-trials, got: {err_rev}"
    );

    // 4. Duplicate replayed dossier MUST fail unconditionally!
    assert!(
        run_portfolio_audit_ledger_cli_args(&[
            dp_a.to_string_lossy().into_owned(),
            dp_a.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    // 5. Re-signed forged ledger payloads & unknown JSON field smuggling MUST fail closed!
    let mut smuggled = serde_json::to_value(&reloaded).unwrap();
    smuggled["entries"][0]["extra_field"] = serde_json::json!(true);
    assert!(serde_json::from_value::<PromotionLedgerReport>(smuggled).is_err());

    let mut bad_chain = reloaded.clone();
    bad_chain.entries[1].chain_sha256 = "f".repeat(64);
    assert!(verify_promotion_ledger_digest(&resign_ledger(bad_chain)).is_err());

    let mut bad_joint = reloaded;
    bad_joint.entries[0].stress_survived_all = false;
    assert!(verify_promotion_ledger_digest(&resign_ledger(bad_joint)).is_err());

    // 6. Symlinked ancestor directory into sealed W42 fails on --json-out!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_sealed");
        fs::create_dir_all(&sealed_dir).unwrap();
        let link_dir = dir.join("safe_link");
        std::os::unix::fs::symlink(&sealed_dir, &link_dir).unwrap();
        assert!(
            run_portfolio_audit_ledger_cli_args(&[
                "--json-out".into(),
                link_dir.join("ledger.json").to_string_lossy().into_owned(),
                dp_a.to_string_lossy().into_owned(),
            ])
            .is_err()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
