//! Milestone 40 Round 2 regression tests closing all Carbon R9 findings:
//! - `[P1-1]` Full normalized live-vs-saved `StressSpecLintReport` equality in `--verify-lint`
//!   and `--verify-receipt --verify-frozen-dir`, plus `frozen_dir/lint_report.json` verification,
//!   strict `manifests/` + `configs/` containment, relative tape path enforcement, and unique
//!   frozen asset count verification.
//! - `[P1-2]` Blank/untrimmed identifier rejection in CLIs and verifiers, `PriorWindow`
//!   `prior_entry` symbol extraction & equality, `!baseline_is_zero_stress` shock positivity,
//!   default-policy match when `!explicitly_configured`, identical `sha256 -> byte_len`, and
//!   shared manifest `sha256` metadata/children consistency.
//! - `[P1-3]` Pre-guarding manifest `config_path`/`tape_path` BEFORE `load_manifest_and_configs`
//!   opens configs (rejecting unsealed-named symlinks pointing to sealed dirs), safe 32-char stem
//!   truncation on valid `..._w410.json` filenames, and propagation of `min_m_cum_trials` and
//!   `evaluator_sha256` onto `frozen_spec.walkforward`.

use super::m25::seq_cfg;
use crate::strategy::basis_replay::dossier::compute_inputs_bundle_sha256;
use crate::strategy::basis_replay::freeze::{
    FROZEN_LINT_FILENAME, FROZEN_RECEIPT_FILENAME, FROZEN_SPEC_FILENAME,
    FrozenPreregistrationReceipt, compute_canonical_frozen_prereg_sha256,
    run_portfolio_freeze_spec_cli_args,
};
use crate::strategy::basis_replay::lint::{
    StressSpecLintPolicy, StressSpecLintReport, compute_canonical_spec_lint_sha256,
    lint_stress_spec_file, run_portfolio_lint_spec_cli_args, verify_spec_lint_digest,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::{Path, PathBuf};

fn resign_lint(mut rep: StressSpecLintReport) -> StressSpecLintReport {
    rep.spec_lint_sha256.clear();
    let mut stabilized: StressSpecLintReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.spec_lint_sha256 = compute_canonical_spec_lint_sha256(&stabilized).unwrap();
    stabilized
}

fn resign_freeze(mut rec: FrozenPreregistrationReceipt) -> FrozenPreregistrationReceipt {
    rec.receipt_sha256.clear();
    let mut stabilized: FrozenPreregistrationReceipt =
        serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
    stabilized.receipt_sha256 = compute_canonical_frozen_prereg_sha256(&stabilized).unwrap();
    stabilized
}

fn write_min_perp_tape(path: &Path, base_ms: u64) {
    let line = serde_json::json!({
        "now_ms": base_ms,
        "reference": { "price": "100", "timestamp_ms": base_ms, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": "io:NVDA", "timestamp_ms": base_ms, "tradable": true,
                    "bids": [{ "price": "99.995", "contracts": "20" }],
                    "asks": [{ "price": "100.005", "contracts": "20" }],
                    "available_notional": "2000"
                },
                "oracle": { "price": "100", "timestamp_ms": base_ms, "mode": "live_external" }
            },
            {
                "book": {
                    "market": "NVDA", "timestamp_ms": base_ms, "tradable": true,
                    "bids": [{ "price": "99.995", "contracts": "20" }],
                    "asks": [{ "price": "100.005", "contracts": "20" }],
                    "available_notional": "2000"
                },
                "oracle": { "price": "100", "timestamp_ms": base_ms, "mode": "live_external" }
            }
        ]
    })
    .to_string();
    fs::write(path, format!("{line}\n")).unwrap();
}

fn build_2w_prior_fixture(dir: &Path, cfg_stem_prefix: &str) -> (PathBuf, PathBuf) {
    let tapes_dir = dir.join("tapes");
    let cfg_dir = dir.join("draft_configs");
    let man_dir = dir.join("draft_manifests");
    fs::create_dir_all(&tapes_dir).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&man_dir).unwrap();

    for idx in 0..3_usize {
        let base_ms = (idx as u64 + 1) * 2_000_000;
        let win = ReplayWindowSpec {
            warmup_start_ms: base_ms,
            eval_start_ms: base_ms + 600_000,
            eval_end_ms: base_ms + 750_000,
            drain_end_ms: base_ms + 780_000,
        };
        let cfg = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
        let cfg_name = format!("{cfg_stem_prefix}{idx}.json");
        fs::write(
            cfg_dir.join(&cfg_name),
            serde_json::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();
        write_min_perp_tape(&tapes_dir.join(format!("nvda_{idx}.ndjson")), base_ms);
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(500.0),
            min_m_cum_trials: Some(40),
            entries: vec![PortfolioSymbolSpec {
                symbol: "NVDA".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from(format!("../draft_configs/{cfg_name}")),
                tape_path: PathBuf::from(format!("../tapes/nvda_{idx}.ndjson")),
                ..Default::default()
            }],
            ..Default::default()
        };
        fs::write(
            man_dir.join(format!("m_{idx}.json")),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    let spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: None,
            calibration_mode: WalkForwardCalibrationMode::PriorWindow,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 400.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 250.0,
                clip_fraction: 0.5,
                stress_rho_floor: 0.7,
                bucket_ms: 60_000,
                min_samples: 4,
                min_sigma_bps: 0.10,
                calibration_end_ms: None,
            },
            ablate_risk_cap_plan: true,
            include_pair_rotation: false,
            promotion_policy: None,
            windows: vec![
                WalkForwardWindowSpec {
                    window_label: "W34".to_owned(),
                    manifest_path: PathBuf::from("draft_manifests/m_1.json"),
                    manifest_sha256: None,
                    calibration_manifest_path: Some(PathBuf::from("draft_manifests/m_0.json")),
                    calibration_manifest_sha256: None,
                },
                WalkForwardWindowSpec {
                    window_label: "W35".to_owned(),
                    manifest_path: PathBuf::from("draft_manifests/m_2.json"),
                    manifest_sha256: None,
                    calibration_manifest_path: Some(PathBuf::from("draft_manifests/m_1.json")),
                    calibration_manifest_sha256: None,
                },
            ],
        },
        target_arm: None,
        scenarios: vec![WalkForwardStressScenario::default()],
        elasticity_policy: None,
    };
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    let fake_bin = dir.join("fake_eval_bin");
    fs::write(&fake_bin, b"FAKE_EVAL_BIN_M40_R2").unwrap();
    (spec_path, fake_bin)
}

#[test]
fn m40_r2_p1_1_full_live_compare_lint_report_and_frozen_dir_containment_guards() {
    let dir = std::env::temp_dir().join(format!("m40_r2_p1_1_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (spec_path, fake_bin) = build_2w_prior_fixture(&dir, "nvda_");

    // (1) Forged summary fields on `--verify-lint <FORGED> <SPEC>` MUST fail closed!
    let lint_rep =
        lint_stress_spec_file("M40_R2", &spec_path, StressSpecLintPolicy::default(), None).unwrap();
    let mut forged_lint = lint_rep.clone();
    forged_lint.top_level_min_m_cum_trials = Some(50_000);
    forged_lint.effective_min_m_cum_trials = Some(50_000);
    forged_lint.scenario_count = 5;
    forged_lint.fee_only_scenario_count = 2;
    forged_lint.latency_only_scenario_count = 1;
    forged_lint.combined_scenario_count = 1;
    forged_lint.max_extra_fee_bps = 2.0;
    forged_lint.max_total_delay_ms = 500;
    forged_lint.target_arm = Some("spoofed_arm".to_owned());
    let forged_lint = resign_lint(forged_lint);
    verify_spec_lint_digest(&forged_lint).unwrap();
    let forged_lint_path = dir.join("forged_lint.json");
    fs::write(
        &forged_lint_path,
        serde_json::to_string_pretty(&forged_lint).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_lint_spec_cli_args(&[
            "--verify-lint".into(),
            forged_lint_path.to_string_lossy().into_owned(),
            "--require-ready".into(),
            spec_path.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string()
        .contains("does not match live stress spec")
    );

    // (2) Freeze cleanly and test forged trial floor bypass against `--verify-frozen-dir`.
    let frozen_dir = dir.join("frozen_out");
    let rec_val = run_portfolio_freeze_spec_cli_args(&[
        "--out-dir".into(),
        frozen_dir.to_string_lossy().into_owned(),
        "--cohort".into(),
        "M40_R2".into(),
        "--evaluator-binary".into(),
        fake_bin.to_string_lossy().into_owned(),
        "--min-trials".into(),
        "40".into(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let receipt: FrozenPreregistrationReceipt = serde_json::from_value(rec_val).unwrap();

    // Forged receipt claiming 100,000 trials MUST fail `--verify-frozen-dir`!
    let mut forged_rec = receipt.clone();
    forged_rec.effective_min_m_cum_trials = Some(100_000);
    forged_rec.lint_report.top_level_min_m_cum_trials = Some(100_000);
    forged_rec.lint_report.effective_min_m_cum_trials = Some(100_000);
    forged_rec.lint_report = resign_lint(forged_rec.lint_report);
    forged_rec.lint_sha256 = forged_rec.lint_report.spec_lint_sha256.clone();
    let forged_rec = resign_freeze(forged_rec);
    let forged_rec_path = dir.join("forged_receipt.json");
    fs::write(
        &forged_rec_path,
        serde_json::to_string_pretty(&forged_rec).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--verify-receipt".into(),
            forged_rec_path.to_string_lossy().into_owned(),
            "--verify-frozen-dir".into(),
            frozen_dir.to_string_lossy().into_owned(),
            "--min-trials".into(),
            "100000".into(),
        ])
        .unwrap_err()
        .to_string()
        .contains("does not match verified freeze receipt")
    );

    // (3) Deleting `frozen_dir/lint_report.json` MUST fail `--verify-frozen-dir`!
    let saved_lint_bytes = fs::read(frozen_dir.join(FROZEN_LINT_FILENAME)).unwrap();
    fs::remove_file(frozen_dir.join(FROZEN_LINT_FILENAME)).unwrap();
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--verify-receipt".into(),
            frozen_dir
                .join(FROZEN_RECEIPT_FILENAME)
                .to_string_lossy()
                .into_owned(),
            "--verify-frozen-dir".into(),
            frozen_dir.to_string_lossy().into_owned(),
        ])
        .is_err()
    );
    fs::write(frozen_dir.join(FROZEN_LINT_FILENAME), saved_lint_bytes).unwrap();

    // (4) Escaped frozen dir without `manifests/` & `configs/` (referencing external paths) MUST fail!
    let escaped_dir = dir.join("escaped_frozen");
    fs::create_dir_all(&escaped_dir).unwrap();
    let mut esc_spec: WalkForwardStressSpec =
        serde_json::from_str(&fs::read_to_string(frozen_dir.join(FROZEN_SPEC_FILENAME)).unwrap())
            .unwrap();
    for w in &mut esc_spec.walkforward.windows {
        w.manifest_path = PathBuf::from("../frozen_out").join(&w.manifest_path);
        if let Some(cp) = &mut w.calibration_manifest_path {
            *cp = PathBuf::from("../frozen_out").join(&*cp);
        }
    }
    let esc_spec_path = escaped_dir.join(FROZEN_SPEC_FILENAME);
    fs::write(
        &esc_spec_path,
        serde_json::to_string_pretty(&esc_spec).unwrap(),
    )
    .unwrap();
    let esc_lint = lint_stress_spec_file(
        "M40_R2",
        &esc_spec_path,
        receipt.lint_report.policy,
        Some(&fake_bin),
    )
    .unwrap();
    fs::write(
        escaped_dir.join(FROZEN_LINT_FILENAME),
        serde_json::to_string_pretty(&esc_lint).unwrap(),
    )
    .unwrap();
    let mut esc_rec = receipt.clone();
    esc_rec.frozen_spec_sha256 = esc_lint.spec_sha256.clone();
    esc_rec.frozen_inputs_bundle_sha256 = esc_lint.inputs_bundle_sha256.clone();
    esc_rec.lint_sha256 = esc_lint.spec_lint_sha256.clone();
    esc_rec.lint_report = esc_lint;
    let esc_rec = resign_freeze(esc_rec);
    let esc_rec_path = escaped_dir.join(FROZEN_RECEIPT_FILENAME);
    fs::write(
        &esc_rec_path,
        serde_json::to_string_pretty(&esc_rec).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--verify-receipt".into(),
            esc_rec_path.to_string_lossy().into_owned(),
            "--verify-frozen-dir".into(),
            escaped_dir.to_string_lossy().into_owned(),
        ])
        .is_err(),
        "frozen_dir missing manifests/configs or escaping manifests dir must fail closed"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn m40_r2_p1_2_blank_ids_prior_symbol_mismatch_and_forged_digest_contradictions_rejected() {
    let dir = std::env::temp_dir().join(format!("m40_r2_p1_2_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (spec_path, _) = build_2w_prior_fixture(&dir, "nvda_");

    // Blank `--cohort` rejected on BOTH CLIs.
    assert!(
        run_portfolio_lint_spec_cli_args(&[
            "--cohort".into(),
            "   ".into(),
            spec_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--cohort=".into(),
            "--out-dir".into(),
            dir.join("out").to_string_lossy().into_owned(),
            spec_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    let base_rep =
        lint_stress_spec_file("M40_R2", &spec_path, StressSpecLintPolicy::default(), None).unwrap();

    // (1) Untrimmed cohort_label / blank target_arm rejected.
    let mut untrimmed = base_rep.clone();
    untrimmed.cohort_label = " M40_R2 ".to_owned();
    assert!(verify_spec_lint_digest(&resign_lint(untrimmed)).is_err());

    let mut blank_arm = base_rep.clone();
    blank_arm.target_arm = Some("  ".to_owned());
    assert!(verify_spec_lint_digest(&resign_lint(blank_arm)).is_err());

    // (2) PriorWindow prior_entry symbol mismatch (`NVDA` config vs `ETH` tape) & empty symbol!
    let mut sym_mismatch = base_rep.clone();
    let prior_tape = sym_mismatch
        .input_digests
        .iter_mut()
        .find(|d| d.role == "calibration_symbol_tape")
        .unwrap();
    prior_tape.logical_ref = "window[W34].prior_entry[0:ETH].tape".to_owned();
    sym_mismatch.inputs_bundle_sha256 = compute_inputs_bundle_sha256(&sym_mismatch.input_digests);
    assert!(verify_spec_lint_digest(&resign_lint(sym_mismatch)).is_err());

    let mut empty_prior_sym = base_rep.clone();
    for d in &mut empty_prior_sym.input_digests {
        if d.logical_ref == "window[W34].prior_entry[0:NVDA].config" {
            d.logical_ref = "window[W34].prior_entry[0:].config".to_owned();
        } else if d.logical_ref == "window[W34].prior_entry[0:NVDA].tape" {
            d.logical_ref = "window[W34].prior_entry[0:].tape".to_owned();
        }
    }
    empty_prior_sym.inputs_bundle_sha256 =
        compute_inputs_bundle_sha256(&empty_prior_sym.input_digests);
    assert!(verify_spec_lint_digest(&resign_lint(empty_prior_sym)).is_err());

    // (3) baseline_is_zero_stress=false with zero fee AND zero delay rejected!
    let mut bad_zero_baseline = base_rep.clone();
    bad_zero_baseline.baseline_is_zero_stress = false;
    bad_zero_baseline.blocking_reasons = vec!["baseline_scenario_not_zero_stress".to_owned()];
    bad_zero_baseline.ready_for_replay_execution = false;
    assert!(verify_spec_lint_digest(&resign_lint(bad_zero_baseline)).is_err());

    // (4) explicitly_configured=false with custom min_dsr_prob rejected!
    let mut bad_default_promo = base_rep.clone();
    bad_default_promo.promotion_summary.min_dsr_prob = 0.51;
    assert!(verify_spec_lint_digest(&resign_lint(bad_default_promo)).is_err());

    // (5) Same input_digest sha256 claiming conflicting byte_len rejected!
    let mut bad_len = base_rep.clone();
    // W34.manifest and W35.calibration_manifest share m_1.json sha256!
    let w35_cal_idx = bad_len
        .input_digests
        .iter()
        .position(|d| d.logical_ref == "window[W35].calibration_manifest")
        .unwrap();
    bad_len.input_digests[w35_cal_idx].byte_len += 7;
    bad_len.inputs_bundle_sha256 = compute_inputs_bundle_sha256(&bad_len.input_digests);
    assert!(verify_spec_lint_digest(&resign_lint(bad_len)).is_err());

    // (6) Shared manifest sha256 with contradicting prior_drain_end_ms rejected!
    let mut bad_shared_shape = base_rep.clone();
    bad_shared_shape.window_summaries[1].prior_drain_end_ms = Some(
        bad_shared_shape.window_summaries[0]
            .drain_end_ms
            .saturating_sub(1_000),
    );
    assert!(verify_spec_lint_digest(&resign_lint(bad_shared_shape)).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn m40_r2_p1_3_preguard_config_symlink_w410_stem_truncation_and_walkforward_pin_propagation() {
    let dir = std::env::temp_dir().join(format!("m40_r2_p1_3_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // (1) Unsealed 33+ char stem `alpha_beta_gamma_delta_epsil_w410` (32-char prefix ends in
    // `w41`) MUST freeze cleanly without false-positive sealed-token failure, AND propagate both
    // `min_m_cum_trials` and `evaluator_sha256` onto `frozen_spec.walkforward`!
    let (spec_path, fake_bin) = build_2w_prior_fixture(&dir, "alpha_beta_gamma_delta_epsil_w41");
    // Notice `alpha_beta_gamma_delta_epsil_w41` + idx (0,1,2) -> `..._w410.json`, `..._w411.json`!
    let frozen_dir = dir.join("frozen_w410");
    let rec_val = run_portfolio_freeze_spec_cli_args(&[
        "--out-dir".into(),
        frozen_dir.to_string_lossy().into_owned(),
        "--cohort".into(),
        "M40_R2_STEM".into(),
        "--evaluator-binary".into(),
        fake_bin.to_string_lossy().into_owned(),
        "--min-trials".into(),
        "250".into(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("valid unsealed ..._w410.json stem must not false-fail on 32-char truncation");
    let receipt: FrozenPreregistrationReceipt = serde_json::from_value(rec_val).unwrap();
    let frozen_spec: WalkForwardStressSpec =
        serde_json::from_str(&fs::read_to_string(frozen_dir.join(FROZEN_SPEC_FILENAME)).unwrap())
            .unwrap();
    assert_eq!(frozen_spec.min_m_cum_trials, Some(250));
    assert_eq!(frozen_spec.walkforward.min_m_cum_trials, Some(250));
    assert_eq!(
        frozen_spec.evaluator_sha256,
        receipt.declared_evaluator_sha256
    );
    assert_eq!(
        frozen_spec.walkforward.evaluator_sha256,
        receipt.declared_evaluator_sha256
    );

    // (2) Unsealed-named symlinked config pointing into a sealed directory MUST be rejected
    // BEFORE `load_manifest_and_configs` reads/parses the file (even if target content is bogus)!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_sealed_target");
        fs::create_dir_all(&sealed_dir).unwrap();
        let sealed_cfg = sealed_dir.join("not_even_valid_json.json");
        fs::write(&sealed_cfg, b"{INVALID_JSON_MUST_NEVER_BE_PARSED").unwrap();
        let cfg_link = dir.join("draft_configs/alpha_beta_gamma_delta_epsil_w410.json");
        fs::remove_file(&cfg_link).unwrap();
        std::os::unix::fs::symlink(&sealed_cfg, &cfg_link).unwrap();
        let err = lint_stress_spec_file(
            "M40_R2_SYM",
            &spec_path,
            StressSpecLintPolicy::default(),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("sealed holdout") || err.contains("symlink"),
            "pre-guard must reject symlinked sealed config BEFORE JSON parse, got: {err}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
