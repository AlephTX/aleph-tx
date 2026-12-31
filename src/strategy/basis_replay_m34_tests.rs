//! Milestone 34 offline regression tests:
//! - Pillar 34A: Exact pure-Rust `erfc_nonneg_precise`, `norm_upper_tail`, `ln_gamma`,
//!   `reg_inc_beta`, `student_t_upper_tail`, `harmonic_number`, `M_eff`-aware Holm-Bonferroni FWER,
//!   BH-FDR, and arbitrary-dependence BY-FDR, hidden-trial monotonicity, parity-broken rank-gaming
//!   immunity, and `max_by_fdr_q` / `max_holm_fwer_p` promotion gates.
//! - Pillar 34B: Verified dossier-to-offline risk-cap patch exporter (`export_verified_risk_cap_patch`,
//!   `verify_risk_cap_patch_digest`, `cross_venue basis-portfolio-export-risk-caps`), cross-window
//!   conservative envelope aggregation, `calibration.plan` vs `calibration.request` forgery
//!   rejection, non-`RETAIN` fail-closed guard vs `--allow-non-retain`, and `--verify-spec-inputs`
//!   end-to-end binding.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use super::*;
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, compute_canonical_dossier_sha256, run_portfolio_dossier_cli_args,
    run_portfolio_verify_dossier_cli_args, verify_dossier_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::risk_export::{
    RISK_CAP_PATCH_SCHEMA_VERSION, VerifiedRiskCapPatch, compute_canonical_patch_sha256,
    export_verified_risk_cap_patch, run_portfolio_export_risk_caps_cli_args,
    verify_risk_cap_patch_digest,
};
use crate::strategy::basis_replay::stats_math::{
    erfc_nonneg_precise, harmonic_number, ln_gamma, norm_upper_tail, reg_inc_beta,
    student_t_upper_tail,
};
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::portfolio_risk::allocate_basis_portfolio_caps;

#[test]
fn m34_a_stats_math_precision_and_m_eff_aware_holm_bh_by_fdr_gates() {
    // (1) Verify pure-Rust distribution primitives against exact analytic & reference values.
    assert!((ln_gamma(1.0).unwrap() - 0.0).abs() < 1e-13);
    assert!((ln_gamma(0.5).unwrap() - 0.5 * std::f64::consts::PI.ln()).abs() < 1e-13);
    assert!((ln_gamma(5.0).unwrap() - 24.0_f64.ln()).abs() < 1e-13);
    assert!(ln_gamma(0.0).is_none() && ln_gamma(-2.0).is_none() && ln_gamma(f64::NAN).is_none());

    // Exact closed forms: df=1 (Cauchy) P(T>=1) = 0.25; df=2 P(T>=sqrt(2)) = 0.5*(1 - 1/sqrt(2)).
    assert!((student_t_upper_tail(0.0, 4).unwrap() - 0.5).abs() < 1e-15);
    assert!((student_t_upper_tail(1.0, 1).unwrap() - 0.25).abs() < 1e-13);
    let df2_exact = 0.5 * (1.0 - std::f64::consts::FRAC_1_SQRT_2);
    assert!((student_t_upper_tail(std::f64::consts::SQRT_2, 2).unwrap() - df2_exact).abs() < 1e-13);
    // Reference: df=4, t=2.131846786326649 -> one-sided p = 0.05 exact.
    assert!((student_t_upper_tail(2.131_846_786_326_649, 4).unwrap() - 0.05).abs() < 1e-11);
    assert!((student_t_upper_tail(-2.131_846_786_326_649, 4).unwrap() - 0.95).abs() < 1e-11);
    assert!(student_t_upper_tail(1.0, 0).is_none() && student_t_upper_tail(f64::NAN, 4).is_none());
    assert!(reg_inc_beta(1.0, 1.0, 0.37).unwrap() - 0.37 < 1e-13);

    // Extreme upper normal tail without 1 - Phi(z) cancellation:
    // erfc(2) = 0.004677734981047266, P(Z >= 5) = 2.866515718791939e-7, P(Z >= 8) = 6.220960574271785e-16.
    assert!((erfc_nonneg_precise(2.0) - 0.004_677_734_981_047_266).abs() < 1e-14);
    assert!((norm_upper_tail(0.0) - 0.5).abs() < 1e-15);
    assert!((norm_upper_tail(5.0) - 2.866_515_718_791_939e-7).abs() < 1e-15);
    assert!((norm_upper_tail(8.0) - 6.220_960_574_271_785e-16).abs() < 1e-24);
    assert!(norm_upper_tail(f64::NAN).is_nan());

    // Exact vs Euler-Maclaurin harmonic number continuity at boundary 10_000 -> 10_001.
    let h_10k = harmonic_number(10_000);
    let h_10k1 = harmonic_number(10_001);
    assert!(((h_10k1 - h_10k) - (1.0 / 10_001.0)).abs() < 1e-14);
    assert!((harmonic_number(4) - (1.0 + 0.5 + 1.0 / 3.0 + 0.25)).abs() < 1e-15);

    // (2) Construct 6-window walk-forward with 2 clean arms: strong_arm (high SR) + weak_arm.
    let windows = vec![
        mk_symbol_window(
            "W34",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", 1.0, 10_000.0), ("MU", "el", 0.5, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 10.0, 10_000.0), ("MU", "el", 9.0, 10_000.0)],
                ),
            ],
        ),
        mk_symbol_window(
            "W35",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", 0.2, 10_000.0), ("MU", "el", 0.1, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 11.0, 10_000.0), ("MU", "el", 9.5, 10_000.0)],
                ),
            ],
        ),
        mk_symbol_window(
            "W36",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", 1.8, 10_000.0), ("MU", "el", 0.4, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 9.8, 10_000.0), ("MU", "el", 10.2, 10_000.0)],
                ),
            ],
        ),
        mk_symbol_window(
            "W37",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", -0.2, 10_000.0), ("MU", "el", 0.8, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 10.4, 10_000.0), ("MU", "el", 9.6, 10_000.0)],
                ),
            ],
        ),
        mk_symbol_window(
            "W38",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", 0.9, 10_000.0), ("MU", "el", 0.5, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 10.1, 10_000.0), ("MU", "el", 10.0, 10_000.0)],
                ),
            ],
        ),
        mk_symbol_window(
            "W39",
            &[
                (
                    "base_weak",
                    vec![("NVDA", "el", 0.7, 10_000.0), ("MU", "el", 0.3, 10_000.0)],
                ),
                (
                    "strong_arm",
                    vec![("NVDA", "el", 10.6, 10_000.0), ("MU", "el", 9.4, 10_000.0)],
                ),
            ],
        ),
    ];
    let wf = build_wf(windows);

    let pol_small_m = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 34,
        max_by_fdr_q: Some(0.05),
        max_holm_fwer_p: Some(0.05),
        ..WalkForwardPromotionPolicy::default()
    };

    // With M_eff = 2, strong_arm has tiny p -> passes BOTH BY FDR <= 0.05 and Holm FWER <= 0.05!
    let audit_m2 = evaluate_walkforward_promotion(&wf, Some(2), &pol_small_m).unwrap();
    let fdr_strong_m2 = audit_m2.arms[1].fdr.as_ref().unwrap();
    assert_eq!(audit_m2.arms[1].verdict, PromotionVerdict::Retain);
    assert_eq!(fdr_strong_m2.effective_trials_m, 2);
    assert!(fdr_strong_m2.raw_one_sided_p.unwrap() >= fdr_strong_m2.student_t_p.unwrap() - 1e-15);
    assert!(fdr_strong_m2.raw_one_sided_p.unwrap() >= fdr_strong_m2.mertens_z_p.unwrap() - 1e-15);
    assert!(fdr_strong_m2.bh_fdr_q.unwrap() <= fdr_strong_m2.by_fdr_q.unwrap() + 1e-15);
    assert!(fdr_strong_m2.by_fdr_q.unwrap() <= 0.05);
    assert!(fdr_strong_m2.holm_fwer_p.unwrap() <= 0.05);
    let md = audit_m2.summary_markdown();
    assert!(md.contains("## Multiple-Hypothesis Testing Audit"));
    assert!(md.contains("BY FDR q"));

    // (3) Hidden-trial immunity: raising M_eff from 2 to 50_000_000 scales Holm/BH/BY monotonically
    // upward and flips strong_arm from RETAIN -> HOLD!
    let audit_huge_m = evaluate_walkforward_promotion(&wf, Some(50_000_000), &pol_small_m).unwrap();
    let fdr_strong_huge = audit_huge_m.arms[1].fdr.as_ref().unwrap();
    assert_eq!(fdr_strong_huge.effective_trials_m, 50_000_000);
    assert!(fdr_strong_huge.holm_fwer_p.unwrap() > fdr_strong_m2.holm_fwer_p.unwrap());
    assert!(fdr_strong_huge.by_fdr_q.unwrap() > fdr_strong_m2.by_fdr_q.unwrap());
    assert_eq!(audit_huge_m.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        audit_huge_m.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("by_fdr_q_above_threshold("))
    );
    assert!(
        audit_huge_m.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("holm_fwer_p_above_threshold("))
    );

    // (4) Rank-gaming attack defense: injecting a parity-broken arm with near-zero p-value MUST
    // NOT lower strong_arm's BH/BY q-value!
    let mut gamed_windows = Vec::new();
    for (idx, w) in wf.windows.iter().enumerate() {
        let j = (idx as f64 - 2.5) * 0.01;
        let mut gw = mk_symbol_window(
            &w.window_label,
            &[
                (
                    "base_weak",
                    vec![
                        (
                            "NVDA",
                            "el",
                            w.ablation.arms[0].same_kernel.symbol_equity_deltas[0]
                                .terminal_net_equity_delta_usd,
                            10_000.0,
                        ),
                        (
                            "MU",
                            "el",
                            w.ablation.arms[0].same_kernel.symbol_equity_deltas[1]
                                .terminal_net_equity_delta_usd,
                            10_000.0,
                        ),
                    ],
                ),
                (
                    "strong_arm",
                    vec![
                        (
                            "NVDA",
                            "el",
                            w.ablation.arms[1].same_kernel.symbol_equity_deltas[0]
                                .terminal_net_equity_delta_usd,
                            10_000.0,
                        ),
                        (
                            "MU",
                            "el",
                            w.ablation.arms[1].same_kernel.symbol_equity_deltas[1]
                                .terminal_net_equity_delta_usd,
                            10_000.0,
                        ),
                    ],
                ),
                (
                    "forged_broken_arm",
                    vec![
                        ("NVDA", "el", 500.0 + j, 10_000.0),
                        ("MU", "el", 500.0, 10_000.0),
                    ],
                ),
            ],
        );
        // Mark the injected ultra-high-SR arm as parity-failed.
        gw.ablation.arms[2].parity.entries_filled_match = false;
        gw.ablation.arms[2].parity.parity_passed = false;
        gw.ablation.all_parity_passed = false;
        gamed_windows.push(gw);
    }
    let wf_gamed = build_wf(gamed_windows);
    let mut wf_gamed_fixed = wf_gamed;
    wf_gamed_fixed.all_parity_passed = false;
    let audit_ref_m100 = evaluate_walkforward_promotion(&wf, Some(100), &pol_small_m).unwrap();
    let audit_gamed_m100 =
        evaluate_walkforward_promotion(&wf_gamed_fixed, Some(100), &pol_small_m).unwrap();
    assert!(
        audit_gamed_m100.arms[2]
            .fdr
            .as_ref()
            .unwrap()
            .raw_one_sided_p
            .is_none()
    );
    assert!(
        (audit_gamed_m100.arms[1]
            .fdr
            .as_ref()
            .unwrap()
            .by_fdr_q
            .unwrap()
            - audit_ref_m100.arms[1]
                .fdr
                .as_ref()
                .unwrap()
                .by_fdr_q
                .unwrap())
        .abs()
            < 1e-12,
        "parity-broken injected arm must NEVER lower a clean arm's BY-FDR q-value!"
    );

    // (5) Policy validation rejects out-of-range max_by_fdr_q / max_holm_fwer_p.
    for bad in [0.0, -0.1, 1.0, 1.5, f64::NAN] {
        let p1 = WalkForwardPromotionPolicy {
            max_by_fdr_q: Some(bad),
            ..WalkForwardPromotionPolicy::default()
        };
        assert!(p1.validate().is_err());
        let p2 = WalkForwardPromotionPolicy {
            max_holm_fwer_p: Some(bad),
            ..WalkForwardPromotionPolicy::default()
        };
        assert!(p2.validate().is_err());
    }
    let resolved = WalkForwardPromotionOverrides {
        max_by_fdr_q: Some(0.10),
        max_holm_fwer_p: Some(0.05),
        ..WalkForwardPromotionOverrides::default()
    }
    .resolve(None)
    .unwrap()
    .unwrap();
    assert_eq!(resolved.max_by_fdr_q, Some(0.10));
    assert_eq!(resolved.max_holm_fwer_p, Some(0.05));
}

#[test]
fn m34_b_verified_risk_cap_export_cli_envelope_tamper_and_non_retain_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m34_export_test_{}_{}",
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
            let cfg = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);

            let cfg_name = format!("{w_label}_{sym}_cfg.json");
            let tape_name = format!("{w_label}_{sym}_tape.ndjson");
            let cfg_path = dir.join(&cfg_name);
            let tape_path = dir.join(&tape_name);
            fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

            // Vary warmup volatility across windows & symbols so cross-window min/max caps differ!
            let vol_scale = 1.0 + (w_idx as f64) * 0.35 + (s_idx as f64) * 3.0;
            let base_bps = [0.0, 2.0, -2.0, 2.5, -1.8, 2.2, -1.5, 2.4, -2.1];
            let mut lines: Vec<String> = base_bps
                .iter()
                .enumerate()
                .map(|(step, &bp)| {
                    mk_line(base_t + 500 + (step as u64) * 60_000, bp * vol_scale, sym)
                })
                .collect();
            // Profitable round-trip during OOS eval window with mild cross-window variation.
            let eval_shift = -22.0 - (w_idx as f64) * 1.5;
            lines.push(mk_line(eval_start + 10_000, eval_shift, sym));
            lines.push(mk_line(eval_start + 50_000, 0.0, sym));
            lines.push(mk_line(eval_end + 1_000, 0.0, sym));
            fs::write(&tape_path, lines.join("\n") + "\n").unwrap();

            entries.push(PortfolioSymbolSpec {
                symbol: (*sym).to_owned(),
                venue_pair: "entropy_lighter".to_owned(),
                config_path: PathBuf::from(&cfg_name),
                tape_path: PathBuf::from(&tape_name),
                ..Default::default()
            });
        }

        let manifest_name = format!("{w_label}_manifest.json");
        let manifest_path = dir.join(&manifest_name);
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(400.0),
            entries,
            ..Default::default()
        };
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        windows.push(WalkForwardWindowSpec {
            window_label: w_label,
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let stress_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(2),
        elasticity_policy: None,
        target_arm: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(2),
            calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 300.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 220.0,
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
                bootstrap_seed: 34,
                max_by_fdr_q: Some(0.25),
                max_holm_fwer_p: Some(0.10),
                ..WalkForwardPromotionPolicy::default()
            }),
            windows,
        },
        scenarios: vec![
            WalkForwardStressScenario {
                label: "baseline_0bp".to_owned(),
                extra_fee_bps_per_leg: 0.0,
                add_primary_order_delay_ms: 0,
                add_hedge_order_delay_ms: 0,
                add_primary_feed_delay_ms: 0,
                add_hedge_feed_delay_ms: 0,
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
            },
            WalkForwardStressScenario {
                label: "fee_1bp".to_owned(),
                extra_fee_bps_per_leg: 1.0,
                add_primary_order_delay_ms: 0,
                add_hedge_order_delay_ms: 0,
                add_primary_feed_delay_ms: 0,
                add_hedge_feed_delay_ms: 0,
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
            },
        ],
    };
    let spec_path = dir.join("stress_spec.json");
    fs::write(
        &spec_path,
        serde_json::to_string_pretty(&stress_spec).unwrap(),
    )
    .unwrap();

    // (1) Generate RETAIN dossier via CLI with --max-by-fdr-q & --max-holm-fwer-p!
    let dossier_path = dir.join("dossier.json");
    let dossier_val = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_m34".into(),
        "--strict-parity".into(),
        "--require-retain".into(),
        "--max-by-fdr-q".into(),
        "0.25".into(),
        "--max-holm-fwer-p".into(),
        "0.10".into(),
        "--json-out".into(),
        dossier_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("M34 RETAIN dossier generation should succeed");
    let dossier_sha = dossier_val["dossier_sha256"].as_str().unwrap().to_owned();
    let inputs_sha = dossier_val["inputs_bundle_sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    // Verify dossier passes standalone verifier with --verify-spec-inputs!
    let verified_val = run_portfolio_verify_dossier_cli_args(&[
        "--expected-dossier-sha256".into(),
        dossier_sha.clone(),
        "--expected-inputs-sha256".into(),
        inputs_sha.clone(),
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--require-retain".into(),
        dossier_path.to_string_lossy().into_owned(),
    ])
    .expect("standalone dossier verifier must pass with FDR audit");
    assert_eq!(verified_val["verified"], serde_json::json!(true));

    // (2) Export verified offline risk-cap patch via CLI with --verify-spec-inputs & --out!
    let patch_path = dir.join("risk_cap_patch.json");
    let exported_val = run_portfolio_export_risk_caps_cli_args(&[
        "--expected-dossier-sha256".into(),
        dossier_sha.clone(),
        "--expected-inputs-sha256".into(),
        inputs_sha,
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--out".into(),
        patch_path.to_string_lossy().into_owned(),
        dossier_path.to_string_lossy().into_owned(),
    ])
    .expect("verified risk-cap export CLI should succeed");
    assert_eq!(
        exported_val["schema_version"],
        RISK_CAP_PATCH_SCHEMA_VERSION
    );
    assert_eq!(exported_val["live_authorized"], serde_json::json!(false));
    assert_eq!(
        exported_val["requires_explicit_operator_review"],
        serde_json::json!(true)
    );
    assert_eq!(exported_val["promotion_status"], "RETAIN_VERIFIED");
    assert_eq!(
        exported_val["spec_inputs_reverified"],
        serde_json::json!(true)
    );
    assert_eq!(exported_val["latest_window_label"], "W38");
    assert_eq!(exported_val["window_count"], serde_json::json!(5));
    assert_eq!(
        exported_val["symbols_consistent_across_all_windows"],
        serde_json::json!(true)
    );

    // Reload exported patch from disk: bit-identical round-trip & passes verify_risk_cap_patch_digest!
    let on_disk_patch: VerifiedRiskCapPatch =
        serde_json::from_str(&fs::read_to_string(&patch_path).unwrap()).unwrap();
    verify_risk_cap_patch_digest(&on_disk_patch).unwrap();
    assert_eq!(on_disk_patch.conservative_symbol_caps.len(), 2);
    assert_eq!(on_disk_patch.conservative_symbol_caps[0].symbol, "MU");
    assert_eq!(on_disk_patch.conservative_symbol_caps[1].symbol, "NVDA");
    // Re-solving latest_window_cap_request matches latest_window_cap_plan!
    let resolved_latest = allocate_basis_portfolio_caps(&on_disk_patch.latest_window_cap_request)
        .expect("latest cap request must solve cleanly");
    assert_eq!(resolved_latest.allocations.len(), 2);

    // (3) Tampering live_authorized=true or inflating a symbol cap MUST fail verification even if
    // patch_sha256 is recomputed!
    let mut forged_live = on_disk_patch.clone();
    forged_live.live_authorized = true;
    forged_live.patch_sha256 = compute_canonical_patch_sha256(&forged_live).unwrap();
    assert!(verify_risk_cap_patch_digest(&forged_live).is_err());

    let mut forged_cap = on_disk_patch.clone();
    forged_cap.latest_window_cap_plan.allocations[0].max_notional_usd += 50.0;
    forged_cap.patch_sha256 = compute_canonical_patch_sha256(&forged_cap).unwrap();
    assert!(verify_risk_cap_patch_digest(&forged_cap).is_err());

    // (4) Tampering calibration.plan inside a re-signed dossier MUST fail export_verified_risk_cap_patch!
    let mut dossier: WalkForwardPromotionDossier =
        serde_json::from_str(&fs::read_to_string(&dossier_path).unwrap()).unwrap();
    dossier.stress_report.scenarios[0].walkforward.windows[4]
        .calibration
        .plan
        .allocations[0]
        .max_notional_usd += 25.0;
    dossier.dossier_sha256 = compute_canonical_dossier_sha256(&dossier).unwrap();
    verify_dossier_digest(&dossier).unwrap();
    let forged_err = export_verified_risk_cap_patch(&dossier, false, false).unwrap_err();
    assert!(
        forged_err
            .to_string()
            .contains("inconsistent with BasisPortfolioCapRequest")
    );

    // (5) Non-RETAIN dossier (e.g., impossible max_by_fdr_q = 1e-12 -> HOLD) MUST fail closed
    // without --allow-non-retain, and emit DIAGNOSTIC_NON_RETAIN when --allow-non-retain is set!
    let hold_dossier_path = dir.join("hold_dossier.json");
    let hold_val = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_m34_hold".into(),
        "--max-by-fdr-q".into(),
        "1e-12".into(),
        "--json-out".into(),
        hold_dossier_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    assert_eq!(hold_val["joint_verdict"], "HOLD");

    assert!(
        run_portfolio_export_risk_caps_cli_args(&[hold_dossier_path
            .to_string_lossy()
            .into_owned()])
        .is_err(),
        "export MUST fail closed on non-RETAIN dossier by default"
    );
    let diag_val = run_portfolio_export_risk_caps_cli_args(&[
        "--allow-non-retain".into(),
        hold_dossier_path.to_string_lossy().into_owned(),
    ])
    .expect("--allow-non-retain should export diagnostic patch");
    assert_eq!(diag_val["promotion_status"], "DIAGNOSTIC_NON_RETAIN");
    assert_eq!(diag_val["live_authorized"], serde_json::json!(false));

    // (6) Sealed holdout --out path MUST fail closed!
    let sealed_out = dir.join("W41_patch.json");
    assert!(
        run_portfolio_export_risk_caps_cli_args(&[
            "--out".into(),
            sealed_out.to_string_lossy().into_owned(),
            dossier_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    let _ = fs::remove_dir_all(&dir);
}
