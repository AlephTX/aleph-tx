//! Milestone 35 Round 2 adversarial regression tests locking all Orbit Carbon High R10 findings:
//! - `[P1-1]` Scale-aware centered OLS residuals prevent bogus `1e11` t-stats and 1-ULP
//!   `None`/`Some` flips on high-scale collinear series (`$5,000` / `$10,000` +1 ULP).
//! - `[P1-2]` `preview_risk_cap_patch_on_manifest_file` and `--markdown-out` reject symlinked
//!   nested configs, symlinked ancestor dirs resolving into sealed holdouts (`W42`), and symlinked
//!   output paths.
//! - `[P1-3]` Dry-run preview enforces tighten-only `portfolio_cap_usd = min(pre, patch)`,
//!   accounts for `max_order_usd` in `clip_reduction_pct`, and renders effective `EffMaxNtl` /
//!   `EffClip` matching `NtlRed(%)` / `ClipRed(%)` in `summary_markdown()`.
//! - `[P2-1]` `summary_markdown()` sanitizes `|`, backticks, and control/newline characters so
//!   forged identifiers cannot inject fake Markdown table rows.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_export::{
    ConservativeSymbolRiskCap, RISK_CAP_PATCH_SCHEMA_VERSION, VerifiedRiskCapPatch,
    compute_canonical_patch_sha256,
};
use crate::strategy::basis_replay::risk_verify::{
    RiskCapPatchVerificationReport, preview_risk_cap_patch_on_manifest_file,
    run_portfolio_verify_risk_caps_cli_args,
};
use crate::strategy::basis_replay::stability::compute_arm_stability_audit;
use crate::strategy::basis_replay::walkforward::WalkForwardCalibrationMode;
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapRequest, BasisSymbolInput, allocate_basis_portfolio_caps,
};
use std::fs;
use std::path::PathBuf;

fn mk_signed_patch(total_cap_usd: f64, cohort_label: &str) -> VerifiedRiskCapPatch {
    let req = BasisPortfolioCapRequest {
        total_cap_usd,
        min_symbol_cap_usd: 40.0,
        max_symbol_cap_usd: 180.0,
        clip_fraction: 0.5,
        stress_rho_floor: 0.70,
        symbols: vec![
            BasisSymbolInput {
                symbol: "MU".to_owned(),
                sigma_bps: 10.0,
            },
            BasisSymbolInput {
                symbol: "NVDA".to_owned(),
                sigma_bps: 20.0,
            },
        ],
        corr: vec![vec![1.0, 0.2], vec![0.2, 1.0]],
    };
    let plan = allocate_basis_portfolio_caps(&req).unwrap();
    let mut caps: Vec<ConservativeSymbolRiskCap> = plan
        .allocations
        .iter()
        .map(|a| ConservativeSymbolRiskCap {
            symbol: a.symbol.clone(),
            windows_present: 5,
            min_max_notional_usd: a.max_notional_usd,
            max_max_notional_usd: a.max_notional_usd,
            latest_max_notional_usd: Some(a.max_notional_usd),
            min_clip_usd: a.clip_usd,
            latest_clip_usd: Some(a.clip_usd),
            max_sigma_bps: a.sigma_bps,
            latest_sigma_bps: Some(a.sigma_bps),
            notional_cap_dispersion_ratio: 1.0,
        })
        .collect();
    caps.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    let alloc_sum: f64 = caps.iter().map(|c| c.min_max_notional_usd).sum();
    let patch = VerifiedRiskCapPatch {
        schema_version: RISK_CAP_PATCH_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        promotion_status: "RETAIN_VERIFIED".to_owned(),
        source_cohort_label: cohort_label.to_owned(),
        evaluated_target_arm: "m27_risk_cap".to_owned(),
        verified_calibrated_arm: Some("m27_risk_cap".to_owned()),
        joint_verdict: PromotionVerdict::Retain,
        effective_trials_count: 10,
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        source_dossier_sha256: "a".repeat(64),
        source_inputs_bundle_sha256: "b".repeat(64),
        spec_inputs_reverified: false,
        window_count: 5,
        latest_window_label: "W38".to_owned(),
        latest_calibration_start_ms: 1_000,
        latest_calibration_end_ms: 2_000,
        latest_window_cap_request: req,
        latest_window_cap_plan: plan,
        conservative_total_cap_usd: total_cap_usd,
        conservative_allocated_total_usd: alloc_sum.min(total_cap_usd),
        symbols_consistent_across_all_windows: true,
        conservative_symbol_caps: caps,
        patch_sha256: String::new(),
    };
    // Stabilize JSON float representation before signing so on-disk JSON verifies cleanly.
    let mut patch: VerifiedRiskCapPatch =
        serde_json::from_str(&serde_json::to_string(&patch).unwrap()).unwrap();
    patch.patch_sha256 = compute_canonical_patch_sha256(&patch).unwrap();
    patch
}

#[test]
fn m35_r2_p1_1_centered_ols_scale_relative_sse_floor_immune_to_1ulp_collinear_blowup() {
    // Carbon High exact counterexamples: $5,000 and $10,000 collinear series + 1 ULP shift.
    for base in [5_000.0_f64, 10_000.0_f64] {
        let mut raw_eqs = [
            base,
            base + 0.1,
            base + 0.2,
            base + 0.3,
            base + 0.4,
            base + 0.5,
        ];
        let mk = |eqs: &[f64; 6]| {
            let wins: Vec<_> = eqs
                .iter()
                .enumerate()
                .map(|(i, &e)| {
                    mk_symbol_window(
                        &format!("W{}", 34 + i),
                        &[("collinear", vec![("NVDA", "el", e, 100_000.0)])],
                    )
                })
                .collect();
            build_wf(wins)
        };
        let st_raw = compute_arm_stability_audit(&mk(&raw_eqs).windows, 0).unwrap();
        assert!(
            st_raw.ols_slope_t_stat.is_none(),
            "exact collinear series at scale {base} must yield None t-stat, got {:?}",
            st_raw.ols_slope_t_stat
        );
        raw_eqs[0] = f64::from_bits(raw_eqs[0].to_bits() + 1);
        let st_1ulp = compute_arm_stability_audit(&mk(&raw_eqs).windows, 0).unwrap();
        assert!(
            st_1ulp.ols_slope_t_stat.is_none(),
            "+1 ULP perturbed collinear series at scale {base} must stay None, got {:?}",
            st_1ulp.ols_slope_t_stat
        );
    }
}

#[test]
fn m35_r2_p1_2_p1_3_and_p2_1_preview_clamping_symlink_sealed_and_markdown_sanitization() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m35_r2_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

    let patch = mk_signed_patch(240.0, "W34-W38_r2");
    let patch_path = dir.join("patch.json");
    fs::write(&patch_path, serde_json::to_string_pretty(&patch).unwrap()).unwrap();

    // [P1-3] Multi-tranche max_total_notional_usd = 300 > max_notional_usd = 100,
    //        max_order_usd = 120 > clip_usd = 40, and manifest portfolio cap = $150 < patch $240!
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 3_000,
        drain_end_ms: 4_000,
    };
    let mut cfg_nvda = seq_cfg(win, 40.0, 100.0, 10.0, 0, 0);
    cfg_nvda.core.max_total_notional_usd = 300.0;
    cfg_nvda.core.max_order_usd = 120.0;
    let cfg_mu = seq_cfg(win, 40.0, 100.0, 10.0, 0, 0);

    let nvda_cfg_path = dir.join("nvda_cfg.json");
    let mu_cfg_path = dir.join("mu_cfg.json");
    fs::write(
        &nvda_cfg_path,
        serde_json::to_string_pretty(&cfg_nvda).unwrap(),
    )
    .unwrap();
    fs::write(&mu_cfg_path, serde_json::to_string_pretty(&cfg_mu).unwrap()).unwrap();
    fs::write(dir.join("nvda.ndjson"), "").unwrap();
    fs::write(dir.join("mu.ndjson"), "").unwrap();

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(150.0),
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "NVDA".to_owned(),
                venue_pair: "entropy_lighter".to_owned(),
                config_path: PathBuf::from("nvda_cfg.json"),
                tape_path: PathBuf::from("nvda.ndjson"),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "MU".to_owned(),
                venue_pair: "entropy_lighter".to_owned(),
                config_path: PathBuf::from("mu_cfg.json"),
                tape_path: PathBuf::from("mu.ndjson"),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let manifest_path = dir.join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let prev = preview_risk_cap_patch_on_manifest_file(&patch, &manifest_path, false).unwrap();
    // Tighten-only portfolio cap MUST stay 150.0 (never relax to 240.0)!
    assert_eq!(prev.pre_portfolio_max_gross_notional_usd, Some(150.0));
    assert!((prev.patch_portfolio_cap_usd - 240.0).abs() < 1e-9);
    assert!((prev.portfolio_cap_usd - 150.0).abs() < 1e-9);

    let nvda_diff = prev
        .per_symbol_diffs
        .iter()
        .find(|d| d.symbol == "NVDA")
        .unwrap();
    // NVDA max_total_notional_usd clamped 300 -> 80 (73.3% reduction) and max_order_usd clamped
    // 120 -> 40 (66.7% reduction), NOT 0%!
    assert!(nvda_diff.notional_reduction_pct > 50.0);
    assert!(nvda_diff.clip_reduction_pct > 50.0);

    // [P1-2] Symlinked nested config pointing to sealed W42 file MUST fail closed!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_secret");
        fs::create_dir_all(&sealed_dir).unwrap();
        let sealed_cfg = sealed_dir.join("nvda_cfg.json");
        fs::write(
            &sealed_cfg,
            serde_json::to_string_pretty(&cfg_nvda).unwrap(),
        )
        .unwrap();
        let link_cfg = dir.join("w38_link_cfg.json");
        std::os::unix::fs::symlink(&sealed_cfg, &link_cfg).unwrap();

        let sym_manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(500.0),
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "NVDA".to_owned(),
                    venue_pair: "entropy_lighter".to_owned(),
                    config_path: PathBuf::from("w38_link_cfg.json"),
                    tape_path: PathBuf::from("nvda.ndjson"),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "MU".to_owned(),
                    venue_pair: "entropy_lighter".to_owned(),
                    config_path: PathBuf::from("mu_cfg.json"),
                    tape_path: PathBuf::from("mu.ndjson"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let sym_mp = dir.join("sym_manifest.json");
        fs::write(
            &sym_mp,
            serde_json::to_string_pretty(&sym_manifest).unwrap(),
        )
        .unwrap();
        let sym_err = preview_risk_cap_patch_on_manifest_file(&patch, &sym_mp, false)
            .unwrap_err()
            .to_string();
        assert!(
            sym_err.contains("symlink") || sym_err.contains("sealed"),
            "unexpected error for symlinked nested config: {sym_err}"
        );

        // Symlinked ancestor dir for --markdown-out pointing into sealed W42 dir MUST fail closed!
        let link_out_dir = dir.join("out_link");
        std::os::unix::fs::symlink(&sealed_dir, &link_out_dir).unwrap();
        let escaped_md = link_out_dir.join("review.md");
        let out_err = run_portfolio_verify_risk_caps_cli_args(&[
            "--markdown-out".into(),
            escaped_md.to_string_lossy().into_owned(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            out_err.contains("symlink") || out_err.contains("sealed"),
            "unexpected error for symlinked --markdown-out dir: {out_err}"
        );
    }

    // [P2-1] Forged Markdown table-row / control-character injection MUST be neutralized!
    let injected_patch = mk_signed_patch(240.0, "W34_38` |\n| Live Authorized | `true");
    let inj_path = dir.join("inj_patch.json");
    fs::write(
        &inj_path,
        serde_json::to_string_pretty(&injected_patch).unwrap(),
    )
    .unwrap();
    let inj_md = dir.join("inj_review.md");
    let out_val = run_portfolio_verify_risk_caps_cli_args(&[
        "--preview-manifest".into(),
        manifest_path.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        inj_md.to_string_lossy().into_owned(),
        inj_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let rep: RiskCapPatchVerificationReport = serde_json::from_value(out_val).unwrap();
    let md = fs::read_to_string(&inj_md).unwrap();
    assert_eq!(md, rep.summary_markdown());
    assert!(!md.contains("\n| Live Authorized | `true`"));
    assert!(md.contains("PortfolioCap: `150.00` -> `150.00`"));
    // Effective NVDA pre->post notional (300.00) & clip (120.00) rendered consistently!
    assert!(md.contains("300.00 ->"));
    assert!(md.contains("120.00 ->"));

    // Also confirm stability::summary_markdown sanitizes arm.name containing `|`, `\n`, and `` ` ``!
    let bad_wins: Vec<_> = (0..5)
        .map(|i| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "evil`|\n|fake",
                    vec![("NVDA", "el", 5.0 + i as f64, 10_000.0)],
                )],
            )
        })
        .collect();
    let promo = evaluate_walkforward_promotion(
        &build_wf(bad_wins),
        Some(5),
        &WalkForwardPromotionPolicy {
            bootstrap_samples: 100,
            ..WalkForwardPromotionPolicy::default()
        },
    )
    .unwrap();
    let stab_md = promo.summary_markdown();
    assert!(!stab_md.contains("\n|fake"));
    assert!(stab_md.contains("evil____fake"));

    let _ = fs::remove_dir_all(&dir);
}
