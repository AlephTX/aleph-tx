//! Milestone 35 offline regression tests:
//! - Pillar 35A: Standalone risk-cap patch verifier & read-only dry-run clamping preview CLI
//!   (`cross_venue basis-portfolio-verify-risk-caps`), `--expected-patch-sha256`,
//!   `--verify-dossier` + `--verify-spec-inputs` end-to-end provenance binding, forged
//!   `spec_inputs_reverified=true` rejection without `--verify-spec-inputs`, latest-window vs
//!   `--use-conservative-envelope` dry-run clamping preview (verifying zero disk mutation!),
//!   bijection rejection on extra/missing manifest symbols, symlink/sealed-holdout rejection,
//!   and Markdown review rendering (`live_authorized: false`).
//! - Pillar 35B: Pure-Rust chronological alpha-decay, equal-length early/late half split, exact
//!   OLS trend slope & t-stat, losing-streak & ending-underwater audit (`basis_replay_stability.rs`),
//!   `require_positive_late_half` / `max_consecutive_losing_windows` / `max_trailing_losing_windows`
//!   promotion gates, and dossier `verify_dossier_digest` / `verify_dossier_matches_stress_spec`
//!   tamper & policy-weakening detection.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use super::*;
use crate::strategy::basis_replay::dossier::{
    run_portfolio_dossier_cli_args, verify_dossier_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::risk_export::{
    VerifiedRiskCapPatch, compute_canonical_patch_sha256, run_portfolio_export_risk_caps_cli_args,
};
use crate::strategy::basis_replay::risk_verify::run_portfolio_verify_risk_caps_cli_args;
use crate::strategy::basis_replay::stability::compute_arm_stability_audit;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};

#[test]
fn m35_b_chronological_alpha_decay_half_split_ols_slope_and_losing_streak_gates() {
    // Classic decaying strategy: CumEq = +30, strong early half (+35), collapsing late half (-5),
    // 2 trailing losing windows, ending underwater $6!
    let decay_eqs = [15.0, 12.0, 8.0, 1.0, -3.0, -3.0];
    let stable_eqs = [5.0, 6.0, 5.5, 6.5, 7.0, 7.5];
    let windows: Vec<_> = (0..6)
        .map(|i| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[
                    (
                        "decaying_arm",
                        vec![
                            ("NVDA", "el", decay_eqs[i] * 0.5, 10_000.0),
                            ("MU", "el", decay_eqs[i] * 0.5, 10_000.0),
                        ],
                    ),
                    (
                        "stable_arm",
                        vec![
                            ("NVDA", "el", stable_eqs[i] * 0.5, 10_000.0),
                            ("MU", "el", stable_eqs[i] * 0.5, 10_000.0),
                        ],
                    ),
                ],
            )
        })
        .collect();
    let wf = build_wf(windows);

    let decay_st = compute_arm_stability_audit(&wf.windows, 0).unwrap();
    assert_eq!(decay_st.window_count, 6);
    assert_eq!(decay_st.half_window_count, 3);
    assert!((decay_st.early_half_equity_usd - 35.0).abs() < 1e-12);
    assert!((decay_st.late_half_equity_usd - (-5.0)).abs() < 1e-12);
    assert!(decay_st.late_to_early_mean_ratio.unwrap() < 0.0);
    assert!(decay_st.ols_window_slope_usd.unwrap() < -3.5);
    assert!(decay_st.ols_slope_t_stat.unwrap() < -5.0);
    assert_eq!(decay_st.max_consecutive_losing_windows, 2);
    assert_eq!(decay_st.trailing_losing_windows, 2);
    assert!((decay_st.ending_underwater_usd - 6.0).abs() < 1e-12);

    let stable_st = compute_arm_stability_audit(&wf.windows, 1).unwrap();
    assert!((stable_st.early_half_equity_usd - 16.5).abs() < 1e-12);
    assert!((stable_st.late_half_equity_usd - 21.0).abs() < 1e-12);
    assert!(stable_st.late_to_early_mean_ratio.unwrap() > 1.2);
    assert!(stable_st.ols_window_slope_usd.unwrap() > 0.4);
    assert_eq!(stable_st.max_consecutive_losing_windows, 0);
    assert_eq!(stable_st.trailing_losing_windows, 0);
    assert!(stable_st.ending_underwater_usd.abs() < 1e-12);

    // OOB arm_idx fails closed cleanly.
    assert!(compute_arm_stability_audit(&wf.windows, 99).is_err());

    // Without stability gates, decaying_arm can pass loose statistical thresholds -> RETAIN.
    let loose_pol = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_stitched_drawdown_usd: 50.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 35,
        ..WalkForwardPromotionPolicy::default()
    };
    let loose_audit = evaluate_walkforward_promotion(&wf, Some(2), &loose_pol).unwrap();
    assert_eq!(loose_audit.arms[0].verdict, PromotionVerdict::Retain);
    assert_eq!(loose_audit.arms[1].verdict, PromotionVerdict::Retain);

    // Enabling require_positive_late_half + max_trailing_losing_windows=1 holds decaying_arm
    // while keeping stable_arm RETAIN!
    let strict_pol = WalkForwardPromotionPolicy {
        require_positive_late_half: true,
        max_consecutive_losing_windows: Some(1),
        max_trailing_losing_windows: Some(1),
        ..loose_pol
    };
    let strict_audit = evaluate_walkforward_promotion(&wf, Some(2), &strict_pol).unwrap();
    assert_eq!(strict_audit.arms[0].verdict, PromotionVerdict::Hold);
    assert!(
        strict_audit.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("late_half_non_positive("))
    );
    assert!(
        strict_audit.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("consecutive_losing_windows_exceeded("))
    );
    assert!(
        strict_audit.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("trailing_losing_windows_exceeded("))
    );
    assert_eq!(strict_audit.arms[1].verdict, PromotionVerdict::Retain);
    let md = strict_audit.summary_markdown();
    assert!(md.contains("## Chronological Stability & Alpha-Decay Audit"));
    assert!(md.contains("TrailLose"));

    // Contradictory policy (max_trailing > max_consecutive) fails validation!
    let bad_pol = WalkForwardPromotionPolicy {
        max_consecutive_losing_windows: Some(1),
        max_trailing_losing_windows: Some(2),
        ..loose_pol
    };
    assert!(bad_pol.validate().is_err());

    // Overrides resolve --require-positive-late-half & --max-trailing-losing-windows cleanly.
    let resolved = WalkForwardPromotionOverrides {
        require_positive_late_half: true,
        max_trailing_losing_windows: Some(1),
        ..WalkForwardPromotionOverrides::default()
    }
    .resolve(None)
    .unwrap()
    .unwrap();
    assert!(resolved.require_positive_late_half);
    assert_eq!(resolved.max_trailing_losing_windows, Some(1));
}

#[test]
fn m35_a_verify_risk_caps_cli_dossier_binding_dry_run_preview_and_adversarial_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m35_verify_caps_{}_{}",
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

    let mut windows = Vec::new();
    let mut last_manifest_path = PathBuf::new();
    let mut last_cfg_path = PathBuf::new();
    let mut last_cfg_orig = String::new();
    for w_idx in 0..5_u64 {
        let w_label = format!("W{}", 34 + w_idx);
        let base_t = (w_idx + 1) * 2_000_000;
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
            // Static caps intentionally higher ($250 / clip $125) than calibrated plan so
            // dry-run clamping preview exercises real tighten-only reductions!
            let cfg = seq_cfg(win, 125.0, 250.0, 10.0, 0, 0);
            let cfg_name = format!("{w_label}_{sym}_cfg.json");
            let tape_name = format!("{w_label}_{sym}_tape.ndjson");
            let cfg_str = serde_json::to_string_pretty(&cfg).unwrap();
            fs::write(dir.join(&cfg_name), &cfg_str).unwrap();
            if w_idx == 4 && s_idx == 0 {
                last_cfg_path = dir.join(&cfg_name);
                last_cfg_orig = cfg_str;
            }
            let vol_scale = 1.0 + (w_idx as f64) * 0.4 + (s_idx as f64) * 2.5;
            let base_bps = [0.0, 2.0, -2.0, 2.5, -1.8, 2.2, -1.5, 2.4, -2.1];
            let mut lines: Vec<String> = base_bps
                .iter()
                .enumerate()
                .map(|(step, &bp)| {
                    mk_line(base_t + 500 + (step as u64) * 60_000, bp * vol_scale, sym)
                })
                .collect();
            lines.push(mk_line(
                eval_start + 10_000,
                -22.0 - (w_idx as f64) * 1.5,
                sym,
            ));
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
        let mp = dir.join(&manifest_name);
        fs::write(&mp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        if w_idx == 4 {
            last_manifest_path = mp;
        }
        windows.push(WalkForwardWindowSpec {
            window_label: w_label,
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(2),
        elasticity_policy: None,
        target_arm: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(2),
            calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 240.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 180.0,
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
                min_prob_beat_baseline: 0.50,
                bootstrap_samples: 200,
                bootstrap_block_len: 1,
                bootstrap_seed: 35,
                require_positive_late_half: true,
                max_trailing_losing_windows: Some(0),
                ..WalkForwardPromotionPolicy::default()
            }),
            windows,
        },
        scenarios: vec![WalkForwardStressScenario {
            label: "baseline_0bp".to_owned(),
            extra_fee_bps_per_leg: 0.0,
            add_primary_order_delay_ms: 0,
            add_hedge_order_delay_ms: 0,
            add_primary_feed_delay_ms: 0,
            add_hedge_feed_delay_ms: 0,
            min_survival_equity_usd: 0.0,
            max_survival_orphans: 0,
        }],
    };
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

    // (1) Build RETAIN dossier (with M35B stability gates enabled!) and export verified patch.
    let dossier_path = dir.join("dossier.json");
    let _ = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_m35".into(),
        "--require-retain".into(),
        "--require-positive-late-half".into(),
        "--max-trailing-losing-windows".into(),
        "0".into(),
        "--json-out".into(),
        dossier_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let dossier: crate::strategy::basis_replay::dossier::WalkForwardPromotionDossier =
        serde_json::from_str(&fs::read_to_string(&dossier_path).unwrap()).unwrap();
    verify_dossier_digest(&dossier).unwrap();

    let patch_path = dir.join("patch.json");
    let exported = run_portfolio_export_risk_caps_cli_args(&[
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--out".into(),
        patch_path.to_string_lossy().into_owned(),
        dossier_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let patch_sha = exported["patch_sha256"].as_str().unwrap().to_owned();

    // (2) Verify patch end-to-end with --verify-dossier + --verify-spec-inputs + --preview-manifest
    //     (both latest_window_plan and --use-conservative-envelope) + --markdown-out!
    let md_path = dir.join("review.md");
    let ver_latest = run_portfolio_verify_risk_caps_cli_args(&[
        "--expected-patch-sha256".into(),
        patch_sha.clone(),
        "--verify-dossier".into(),
        dossier_path.to_string_lossy().into_owned(),
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--require-retain".into(),
        "--preview-manifest".into(),
        last_manifest_path.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        md_path.to_string_lossy().into_owned(),
        patch_path.to_string_lossy().into_owned(),
    ])
    .expect("full verify-risk-caps with latest_window_plan preview should succeed");
    assert_eq!(ver_latest["verified"], serde_json::json!(true));
    assert_eq!(ver_latest["live_authorized"], serde_json::json!(false));
    assert_eq!(ver_latest["dossier_reverified"], serde_json::json!(true));
    assert_eq!(
        ver_latest["spec_inputs_reverified"],
        serde_json::json!(true)
    );
    assert_eq!(
        ver_latest["dry_run_preview"]["mode"],
        serde_json::json!("latest_window_plan")
    );
    assert_eq!(
        ver_latest["dry_run_preview"]["live_applied"],
        serde_json::json!(false)
    );
    assert_eq!(
        ver_latest["dry_run_preview"]["per_symbol_diffs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        ver_latest["dry_run_preview"]["binding_summary"]["tightened_notional_symbols"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let md_text = fs::read_to_string(&md_path).unwrap();
    assert!(md_text.contains("Live Authorized | `false`"));
    assert!(md_text.contains("Read-Only Dry-Run Clamping Preview"));
    // Strictly read-only: on-disk config file MUST remain byte-identical!
    assert_eq!(fs::read_to_string(&last_cfg_path).unwrap(), last_cfg_orig);

    let ver_cons = run_portfolio_verify_risk_caps_cli_args(&[
        "--verify-dossier".into(),
        dossier_path.to_string_lossy().into_owned(),
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--preview-manifest".into(),
        last_manifest_path.to_string_lossy().into_owned(),
        "--use-conservative-envelope".into(),
        patch_path.to_string_lossy().into_owned(),
    ])
    .expect("conservative envelope dry-run preview should succeed");
    assert_eq!(
        ver_cons["dry_run_preview"]["mode"],
        serde_json::json!("conservative_envelope")
    );
    assert_eq!(
        ver_cons["dry_run_preview"]["live_applied"],
        serde_json::json!(false)
    );

    // (3) Adversarial guard: patch claims spec_inputs_reverified=true, so calling --verify-dossier
    // WITHOUT --verify-spec-inputs MUST fail closed!
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--verify-dossier".into(),
            dossier_path.to_string_lossy().into_owned(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string()
        .contains("pass --verify-spec-inputs")
    );

    // (4) CLI flag misuse: --verify-spec-inputs without --verify-dossier OR
    // --use-conservative-envelope without --preview-manifest MUST fail closed!
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--verify-spec-inputs".into(),
            spec_path.to_string_lossy().into_owned(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--use-conservative-envelope".into(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    // (5) Tampered patch_sha256 or wrong --expected-patch-sha256 MUST fail closed!
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--expected-patch-sha256".into(),
            "0".repeat(64),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );
    // (5a) Standalone tamper (inflating conservative_total_cap_usd above latest_window total_cap,
    // even if patch_sha256 is recomputed) MUST fail standalone verify-risk-caps!
    let mut forged_inflate: VerifiedRiskCapPatch =
        serde_json::from_str(&fs::read_to_string(&patch_path).unwrap()).unwrap();
    forged_inflate.conservative_total_cap_usd += 1.0;
    forged_inflate.patch_sha256 = compute_canonical_patch_sha256(&forged_inflate).unwrap();
    let forged_inflate_path = dir.join("forged_inflate_patch.json");
    fs::write(
        &forged_inflate_path,
        serde_json::to_string_pretty(&forged_inflate).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[forged_inflate_path
            .to_string_lossy()
            .into_owned()])
        .is_err()
    );

    // (5b) Subtle re-signed tamper (lowering conservative_total_cap_usd within standalone bounds)
    // MUST still fail when cross-bound against --verify-dossier + --verify-spec-inputs!
    let mut forged_subtle: VerifiedRiskCapPatch =
        serde_json::from_str(&fs::read_to_string(&patch_path).unwrap()).unwrap();
    forged_subtle.conservative_total_cap_usd -= 1.0;
    forged_subtle.patch_sha256 = compute_canonical_patch_sha256(&forged_subtle).unwrap();
    let forged_subtle_path = dir.join("forged_subtle_patch.json");
    fs::write(
        &forged_subtle_path,
        serde_json::to_string_pretty(&forged_subtle).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--verify-dossier".into(),
            dossier_path.to_string_lossy().into_owned(),
            "--verify-spec-inputs".into(),
            spec_path.to_string_lossy().into_owned(),
            forged_subtle_path.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string()
        .contains("diverges from patch deterministically rebuilt")
    );

    // (6) Preview manifest with unmatched symbol MUST fail bijection check!
    let extra_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(500.0),
        entries: vec![PortfolioSymbolSpec {
            symbol: "AAPL".to_owned(),
            venue_pair: "entropy_lighter".to_owned(),
            config_path: PathBuf::from("W38_NVDA_cfg.json"),
            tape_path: PathBuf::from("W38_NVDA_tape.ndjson"),
            ..Default::default()
        }],
        ..Default::default()
    };
    let bad_manifest_path = dir.join("aapl_manifest.json");
    fs::write(
        &bad_manifest_path,
        serde_json::to_string_pretty(&extra_manifest).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--preview-manifest".into(),
            bad_manifest_path.to_string_lossy().into_owned(),
            "--use-conservative-envelope".into(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    // (7) Symlinked patch_json & sealed holdout path MUST fail closed!
    #[cfg(unix)]
    {
        let link_patch = dir.join("link_patch.json");
        std::os::unix::fs::symlink(&patch_path, &link_patch).unwrap();
        assert!(
            run_portfolio_verify_risk_caps_cli_args(&[link_patch.to_string_lossy().into_owned()])
                .is_err()
        );
    }
    let sealed_md = dir.join("W42_review.md");
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&[
            "--markdown-out".into(),
            sealed_md.to_string_lossy().into_owned(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    let _ = fs::remove_dir_all(&dir);
}
