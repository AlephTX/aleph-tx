//! Milestone 40 end-to-end & adversarial tests:
//! - Pillar 40A: Pure-Rust offline zero-replay preregistration & institutional stress-spec linter
//!   CLI (`cross_venue basis-portfolio-lint-spec`), exact `inputs_bundle_sha256` parity with
//!   `basis-portfolio-dossier`, `--strict` institutional gates, `--verify-evaluator-binary`,
//!   `--verify-lint` live re-binding, symlink/sealed/overlap/prior-leak/empty-tape rejection, and
//!   forged re-signed `StressSpecLintReport` rejection.
//! - Pillar 40B: Pure-Rust offline deterministic bottom-up preregistration spec freezer CLI
//!   (`cross_venue basis-portfolio-freeze-spec`), `PriorWindow` DAG manifest/config deduplication,
//!   portable relative tape references, zero source mutation, non-loosening `--min-trials`,
//!   `--require-ready` zero-side-effect preflight, end-to-end frozen spec -> dossier parity, and
//!   forged re-signed `FrozenPreregistrationReceipt` rejection.

use super::m25::seq_cfg;
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args,
};
use crate::strategy::basis_replay::elasticity::StressElasticityPolicy;
use crate::strategy::basis_replay::freeze::{
    FROZEN_LINT_FILENAME, FROZEN_PREREG_SCHEMA_VERSION, FROZEN_RECEIPT_FILENAME,
    FROZEN_SPEC_FILENAME, FrozenPreregistrationReceipt, compute_canonical_frozen_prereg_sha256,
    run_portfolio_freeze_spec_cli_args, verify_frozen_prereg_receipt_digest,
};
use crate::strategy::basis_replay::lint::{
    STRESS_SPEC_LINT_SCHEMA_VERSION, StressSpecLintPolicy, StressSpecLintReport,
    compute_canonical_spec_lint_sha256, lint_stress_spec_file, run_portfolio_lint_spec_cli_args,
    verify_spec_lint_digest,
};
use crate::strategy::basis_replay::promotion::WalkForwardPromotionPolicy;
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{
    WalkForwardStressScenario, WalkForwardStressSpec, default_attack5_scenarios,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn sha256_file_hex(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    let digest = Sha256::digest(&bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn mk_perp_line(now_ms: u64, basis_bps: f64, sym: &str) -> String {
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
}

fn write_tape(path: &Path, base_ms: u64, eval_start: u64, eval_end: u64, sym: &str) {
    let base_bps = [0.0, 2.0, -2.0, 2.5, -1.8, 2.2, -1.5, 2.4];
    let mut lines: Vec<String> = base_bps
        .iter()
        .enumerate()
        .map(|(step, &bp)| mk_perp_line(base_ms + 500 + (step as u64) * 60_000, bp, sym))
        .collect();
    lines.push(mk_perp_line(eval_start + 10_000, -22.0, sym));
    lines.push(mk_perp_line(eval_start + 50_000, 0.0, sym));
    lines.push(mk_perp_line(eval_end + 1_000, 0.0, sym));
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

fn institutional_promo_policy() -> WalkForwardPromotionPolicy {
    WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_total_orphans: 0,
        min_dsr_prob: 0.95,
        max_pbo: Some(0.50),
        max_top_window_share: Some(0.45),
        max_top_symbol_share: Some(0.55),
        max_by_fdr_q: Some(0.10),
        ..WalkForwardPromotionPolicy::default()
    }
}

fn institutional_elast_policy() -> StressElasticityPolicy {
    StressElasticityPolicy {
        min_stress_equity_retention: Some(0.50),
        max_stress_drawdown_amplification: Some(2.50),
    }
}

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

/// Build an unpinned `n_windows`-window draft `WalkForwardStressSpec` fixture in `dir`
/// (`WarmupSelf` or `PriorWindow` with shared DAG calibration manifests).
fn build_draft_spec_fixture(
    dir: &Path,
    n_windows: usize,
    mode: WalkForwardCalibrationMode,
    institutional: bool,
) -> (PathBuf, PathBuf) {
    let tapes_dir = dir.join("tapes");
    let cfg_dir = dir.join("draft_configs");
    let man_dir = dir.join("draft_manifests");
    fs::create_dir_all(&tapes_dir).unwrap();
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&man_dir).unwrap();

    let mut manifest_paths = Vec::new();
    // Create an extra W33 prior manifest when in PriorWindow mode so W34 has a strictly earlier
    // calibration window, while W35.. reuse W34.. as a true DAG!
    let total_manifests = if mode == WalkForwardCalibrationMode::PriorWindow {
        n_windows + 1
    } else {
        n_windows
    };
    for idx in 0..total_manifests {
        let base_ms = (idx as u64 + 1) * 2_000_000;
        let eval_start = base_ms + 600_000;
        let eval_end = base_ms + 750_000;
        let drain_end = base_ms + 780_000;
        let win = ReplayWindowSpec {
            warmup_start_ms: base_ms,
            eval_start_ms: eval_start,
            eval_end_ms: eval_end,
            drain_end_ms: drain_end,
        };
        let cfg = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
        let cfg_p = cfg_dir.join(format!("nvda_{idx}.json"));
        fs::write(&cfg_p, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        let tape_p = tapes_dir.join(format!("nvda_{idx}.ndjson"));
        write_tape(&tape_p, base_ms, eval_start, eval_end, "NVDA");

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(500.0),
            min_m_cum_trials: if idx == 0 { Some(25) } else { None },
            entries: vec![PortfolioSymbolSpec {
                symbol: "NVDA".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from(format!("../draft_configs/nvda_{idx}.json")),
                tape_path: PathBuf::from(format!("../tapes/nvda_{idx}.ndjson")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let m_p = man_dir.join(format!("w_m{idx}.json"));
        fs::write(&m_p, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        manifest_paths.push(m_p);
    }

    let mut windows = Vec::with_capacity(n_windows);
    for w_idx in 0..n_windows {
        let w_num = 34 + w_idx;
        let (eval_rel, cal_rel) = match mode {
            WalkForwardCalibrationMode::WarmupSelf => (
                PathBuf::from(format!("draft_manifests/w_m{w_idx}.json")),
                None,
            ),
            WalkForwardCalibrationMode::PriorWindow => (
                PathBuf::from(format!("draft_manifests/w_m{}.json", w_idx + 1)),
                Some(PathBuf::from(format!("draft_manifests/w_m{w_idx}.json"))),
            ),
        };
        windows.push(WalkForwardWindowSpec {
            window_label: format!("W{w_num}"),
            manifest_path: eval_rel,
            manifest_sha256: None,
            calibration_manifest_path: cal_rel,
            calibration_manifest_sha256: None,
        });
    }

    let spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: None,
            calibration_mode: mode,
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
            promotion_policy: if institutional {
                Some(institutional_promo_policy())
            } else {
                None
            },
            windows,
        },
        target_arm: None,
        scenarios: if institutional {
            default_attack5_scenarios()
        } else {
            vec![WalkForwardStressScenario::default()]
        },
        elasticity_policy: if institutional {
            Some(institutional_elast_policy())
        } else {
            None
        },
    };
    let spec_path = dir.join("draft_stress_spec.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    let fake_bin = dir.join("fake_cross_venue_bin");
    fs::write(&fake_bin, b"ELF_FAKE_CROSS_VENUE_BINARY_M40").unwrap();
    (spec_path, fake_bin)
}

#[test]
fn m40_a_zero_replay_lint_spec_cli_strict_policies_dossier_parity_and_forgery_guards() {
    let dir = std::env::temp_dir().join(format!("m40_a_lint_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // (1) Build a 2-window draft spec and prove zero-replay lint's `inputs_bundle_sha256` matches
    // `basis-portfolio-dossier` BIT-FOR-BIT!
    let (spec_path, fake_bin) =
        build_draft_spec_fixture(&dir, 2, WalkForwardCalibrationMode::WarmupSelf, false);
    let lint_json_path = dir.join("lint_out.json");
    let lint_md_path = dir.join("lint_out.md");

    let lint_val = run_portfolio_lint_spec_cli_args(&[
        "--cohort".into(),
        "M40_A_2W".into(),
        "--json-out".into(),
        lint_json_path.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        lint_md_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("default lint must succeed");
    let lint_rep: StressSpecLintReport = serde_json::from_value(lint_val).unwrap();
    assert_eq!(lint_rep.schema_version, STRESS_SPEC_LINT_SCHEMA_VERSION);
    assert!(!lint_rep.live_authorized);
    assert!(lint_rep.requires_explicit_operator_review);
    assert!(lint_rep.ready_for_replay_execution);
    assert_eq!(lint_rep.window_count, 2);
    assert_eq!(lint_rep.pin_slot_count, 6); // 2 * (1 manifest + 1 config + 1 tape)
    assert_eq!(lint_rep.pinned_slot_count, 0);
    assert_eq!(lint_rep.unpinned_slot_count, 6);
    assert_eq!(lint_rep.effective_min_m_cum_trials, Some(25));
    verify_spec_lint_digest(&lint_rep).unwrap();
    let md = fs::read_to_string(&lint_md_path).unwrap();
    assert!(md.contains("AlephTX Offline Stress-Spec Preregistration Lint"));

    let dossier_val = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "M40_A_2W".into(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("dossier replay must succeed");
    let dossier: WalkForwardPromotionDossier = serde_json::from_value(dossier_val).unwrap();
    assert_eq!(
        lint_rep.inputs_bundle_sha256, dossier.inputs_bundle_sha256,
        "zero-replay lint inputs_bundle_sha256 MUST match basis-portfolio-dossier bit-for-bit"
    );
    assert_eq!(lint_rep.input_digests, dossier.input_digests);

    // (2) --verify-lint roundtrip succeeds with live spec, rejects wrong expected SHA & weaker policy.
    let ver_val = run_portfolio_lint_spec_cli_args(&[
        "--verify-lint".into(),
        lint_json_path.to_string_lossy().into_owned(),
        "--expected-lint-sha256".into(),
        lint_rep.spec_lint_sha256.clone(),
        "--expected-spec-sha256".into(),
        lint_rep.spec_sha256.clone(),
        "--expected-inputs-sha256".into(),
        lint_rep.inputs_bundle_sha256.clone(),
        "--require-ready".into(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("--verify-lint must pass on valid lint report + live spec");
    assert_eq!(ver_val["spec_lint_sha256"], lint_rep.spec_lint_sha256);

    let err_weaker = run_portfolio_lint_spec_cli_args(&[
        "--verify-lint".into(),
        lint_json_path.to_string_lossy().into_owned(),
        "--strict".into(),
    ])
    .unwrap_err();
    assert!(err_weaker.to_string().contains("weaker than requested"));

    // (3) --strict on unpinned 2-window draft populates EVERY institutional blocking reason and
    // fails closed under --require-ready.
    let strict_val = run_portfolio_lint_spec_cli_args(&[
        "--cohort".into(),
        "M40_A_2W".into(),
        "--strict".into(),
        "--min-trials".into(),
        "50".into(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .expect("--strict without --require-ready emits diagnostic report");
    let strict_rep: StressSpecLintReport = serde_json::from_value(strict_val).unwrap();
    assert!(!strict_rep.ready_for_replay_execution);
    for needle in [
        "unpinned_sha256_inputs(6)",
        "missing_top_level_evaluator_sha256",
        "insufficient_min_m_cum_trials",
        "insufficient_windows(2<5)",
        "attack5_missing_fee_only_scenario",
        "attack5_missing_latency_only_scenario",
        "attack5_missing_combined_scenario",
        "promotion_policy_not_explicitly_configured",
        "elasticity_policy_not_explicitly_configured",
    ] {
        assert!(
            strict_rep
                .blocking_reasons
                .iter()
                .any(|r| r.contains(needle)),
            "expected blocking reason '{needle}', got {:?}",
            strict_rep.blocking_reasons
        );
    }
    assert!(
        run_portfolio_lint_spec_cli_args(&[
            "--strict".into(),
            "--require-ready".into(),
            spec_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    // (4) --verify-evaluator-binary rejects missing/wrong SHA and passes on exact binary SHA.
    assert!(
        lint_stress_spec_file(
            "M40_A_2W",
            &spec_path,
            StressSpecLintPolicy::default(),
            Some(&fake_bin),
        )
        .is_err()
    );
    let mut spec_with_eval: WalkForwardStressSpec =
        serde_json::from_str(&fs::read_to_string(&spec_path).unwrap()).unwrap();
    let bin_sha = sha256_file_hex(&fake_bin);
    spec_with_eval.evaluator_sha256 = Some(bin_sha.clone());
    // Conflicting walkforward.evaluator_sha256 MUST fail closed!
    spec_with_eval.walkforward.evaluator_sha256 = Some("0".repeat(64));
    let conflict_spec = dir.join("conflict_eval.json");
    fs::write(
        &conflict_spec,
        serde_json::to_string_pretty(&spec_with_eval).unwrap(),
    )
    .unwrap();
    assert!(
        lint_stress_spec_file(
            "M40_A_2W",
            &conflict_spec,
            StressSpecLintPolicy::default(),
            None,
        )
        .unwrap_err()
        .to_string()
        .contains("conflicting evaluator_sha256")
    );
    // Matching evaluator_sha256 passes binary verification!
    spec_with_eval.walkforward.evaluator_sha256 = Some(bin_sha.clone());
    fs::write(
        &conflict_spec,
        serde_json::to_string_pretty(&spec_with_eval).unwrap(),
    )
    .unwrap();
    let bin_ok = lint_stress_spec_file(
        "M40_A_2W",
        &conflict_spec,
        StressSpecLintPolicy::default(),
        Some(&fake_bin),
    )
    .expect("matching evaluator binary must pass");
    assert!(bin_ok.evaluator_binary_verified);
    assert_eq!(
        bin_ok.verified_evaluator_binary_sha256.as_deref(),
        Some(bin_sha.as_str())
    );

    // (5) Empty 0-byte tape, sealed cohort W41, and overlapping windows MUST fail closed.
    let empty_tape = dir.join("tapes/nvda_1.ndjson");
    let orig_tape_bytes = fs::read(&empty_tape).unwrap();
    fs::write(&empty_tape, b"").unwrap();
    assert!(
        lint_stress_spec_file(
            "M40_A_2W",
            &spec_path,
            StressSpecLintPolicy::default(),
            None
        )
        .unwrap_err()
        .to_string()
        .contains("empty (0 bytes)")
    );
    fs::write(&empty_tape, orig_tape_bytes).unwrap();

    assert!(
        lint_stress_spec_file(
            "W41_LEAK",
            &spec_path,
            StressSpecLintPolicy::default(),
            None
        )
        .unwrap_err()
        .to_string()
        .contains("sealed holdout")
    );

    // Overlapping window check (W35 references W34's manifest so eval_start_ms < prev drain_end_ms).
    let mut overlap_spec: WalkForwardStressSpec =
        serde_json::from_str(&fs::read_to_string(&spec_path).unwrap()).unwrap();
    overlap_spec.walkforward.windows[1].manifest_path =
        overlap_spec.walkforward.windows[0].manifest_path.clone();
    let overlap_path = dir.join("overlap.json");
    fs::write(
        &overlap_path,
        serde_json::to_string_pretty(&overlap_spec).unwrap(),
    )
    .unwrap();
    assert!(
        lint_stress_spec_file(
            "M40_A_2W",
            &overlap_path,
            StressSpecLintPolicy::default(),
            None
        )
        .unwrap_err()
        .to_string()
        .contains("overlaps previous window")
    );

    // Symlinked spec fails closed (Unix).
    #[cfg(unix)]
    {
        let link_spec = dir.join("spec_link.json");
        std::os::unix::fs::symlink(&spec_path, &link_spec).unwrap();
        assert!(
            lint_stress_spec_file(
                "M40_A_2W",
                &link_spec,
                StressSpecLintPolicy::default(),
                None
            )
            .unwrap_err()
            .to_string()
            .contains("symlink")
        );
    }

    // (6) Forged re-signed StressSpecLintReport mutations MUST all fail `verify_spec_lint_digest`.
    let mut live_forged = strict_rep.clone();
    live_forged.live_authorized = true;
    assert!(verify_spec_lint_digest(&resign_lint(live_forged)).is_err());

    let mut stripped_blockers = strict_rep.clone();
    stripped_blockers.blocking_reasons.clear();
    stripped_blockers.ready_for_replay_execution = true;
    assert!(verify_spec_lint_digest(&resign_lint(stripped_blockers)).is_err());

    let mut forged_eval_flag = lint_rep.clone();
    forged_eval_flag.evaluator_binary_verified = true;
    assert!(verify_spec_lint_digest(&resign_lint(forged_eval_flag)).is_err());

    let mut forged_trials = lint_rep.clone();
    forged_trials.top_level_min_m_cum_trials = Some(100);
    forged_trials.effective_min_m_cum_trials = Some(50);
    assert!(verify_spec_lint_digest(&resign_lint(forged_trials)).is_err());

    let mut forged_digest_role = lint_rep.clone();
    forged_digest_role.input_digests[1].role = "symbol_config".to_owned();
    forged_digest_role.inputs_bundle_sha256 =
        crate::strategy::basis_replay::dossier::compute_inputs_bundle_sha256(
            &forged_digest_role.input_digests,
        );
    assert!(verify_spec_lint_digest(&resign_lint(forged_digest_role)).is_err());

    // Unknown JSON field smuggling fails serde(deny_unknown_fields).
    let mut raw_obj = serde_json::to_value(&lint_rep).unwrap();
    raw_obj
        .as_object_mut()
        .unwrap()
        .insert("smuggled".to_owned(), serde_json::json!(true));
    assert!(serde_json::from_value::<StressSpecLintReport>(raw_obj).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn m40_b_freeze_spec_cli_dag_dedup_strict_self_lint_dossier_roundtrip_and_adversarial_guards() {
    let dir = std::env::temp_dir().join(format!("m40_b_freeze_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // (1) Build a 5-window institutional PriorWindow draft spec (true DAG: W35..W38 reuse
    // W34..W37 eval manifests as calibration manifests -> 6 unique manifests for 10 manifest slots!).
    let (draft_spec, fake_bin) =
        build_draft_spec_fixture(&dir, 5, WalkForwardCalibrationMode::PriorWindow, true);
    let draft_sha_before = sha256_file_hex(&draft_spec);
    let bin_sha = sha256_file_hex(&fake_bin);
    let frozen_dir = dir.join("frozen_5w");
    let freeze_md = dir.join("freeze_5w.md");

    // Attempting to loosen existing manifest min_m_cum_trials (25) with --min-trials 10 fails closed!
    let err_loosen = run_portfolio_freeze_spec_cli_args(&[
        "--out-dir".into(),
        frozen_dir.to_string_lossy().into_owned(),
        "--cohort".into(),
        "M40_B_5W".into(),
        "--min-trials".into(),
        "10".into(),
        draft_spec.to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert!(err_loosen.to_string().contains("cannot loosen"));
    assert!(
        !frozen_dir.exists(),
        "failed preflight must leave out_dir untouched"
    );

    // Run full --strict --require-ready freeze with --evaluator-binary and --min-trials 500!
    let freeze_val = run_portfolio_freeze_spec_cli_args(&[
        "--out-dir".into(),
        frozen_dir.to_string_lossy().into_owned(),
        "--cohort".into(),
        "M40_B_5W".into(),
        "--evaluator-binary".into(),
        fake_bin.to_string_lossy().into_owned(),
        "--min-trials".into(),
        "500".into(),
        "--strict".into(),
        "--require-ready".into(),
        "--markdown-out".into(),
        freeze_md.to_string_lossy().into_owned(),
        draft_spec.to_string_lossy().into_owned(),
    ])
    .expect("institutional 5-window PriorWindow freeze must succeed");

    let receipt: FrozenPreregistrationReceipt = serde_json::from_value(freeze_val).unwrap();
    assert_eq!(receipt.schema_version, FROZEN_PREREG_SCHEMA_VERSION);
    assert!(!receipt.live_authorized);
    assert!(receipt.requires_explicit_operator_review);
    assert!(receipt.ready_for_replay_execution);
    assert!(receipt.blocking_reasons.is_empty());
    assert_eq!(receipt.source_spec_sha256, draft_sha_before);
    assert_eq!(
        sha256_file_hex(&draft_spec),
        draft_sha_before,
        "draft spec on disk must NEVER be mutated in place"
    );
    assert_eq!(
        receipt.declared_evaluator_sha256.as_deref(),
        Some(bin_sha.as_str())
    );
    assert_eq!(receipt.effective_min_m_cum_trials, Some(500));
    assert_eq!(receipt.lint_report.unpinned_slot_count, 0);
    // 5 PriorWindow windows share 6 unique manifests across 10 window+calibration slots!
    assert_eq!(receipt.unique_frozen_manifest_count, 6);
    assert_eq!(receipt.unique_frozen_config_count, 6);
    assert_eq!(receipt.unique_pinned_tape_count, 6);
    assert_eq!(receipt.total_pinned_slots, 30); // 10 manifests + 10 configs + 10 tapes
    verify_frozen_prereg_receipt_digest(&receipt).unwrap();

    assert!(frozen_dir.join(FROZEN_SPEC_FILENAME).is_file());
    assert!(frozen_dir.join(FROZEN_LINT_FILENAME).is_file());
    assert!(frozen_dir.join(FROZEN_RECEIPT_FILENAME).is_file());
    assert!(
        fs::read_to_string(&freeze_md)
            .unwrap()
            .contains("AlephTX Offline Frozen Preregistration Bundle")
    );

    // Independent --strict lint + --verify-evaluator-binary on the frozen spec MUST PASS!
    let relint_val = run_portfolio_lint_spec_cli_args(&[
        "--cohort".into(),
        "M40_B_5W".into(),
        "--strict".into(),
        "--min-trials".into(),
        "500".into(),
        "--verify-evaluator-binary".into(),
        fake_bin.to_string_lossy().into_owned(),
        "--expected-spec-sha256".into(),
        receipt.frozen_spec_sha256.clone(),
        "--expected-inputs-sha256".into(),
        receipt.frozen_inputs_bundle_sha256.clone(),
        "--require-ready".into(),
        frozen_dir
            .join(FROZEN_SPEC_FILENAME)
            .to_string_lossy()
            .into_owned(),
    ])
    .expect("independent --strict lint on frozen spec must pass");
    assert_eq!(relint_val["spec_lint_sha256"], receipt.lint_sha256);

    // Independent --verify-receipt + --verify-frozen-dir + --evaluator-binary MUST PASS!
    let ver_rec_val = run_portfolio_freeze_spec_cli_args(&[
        "--verify-receipt".into(),
        frozen_dir
            .join(FROZEN_RECEIPT_FILENAME)
            .to_string_lossy()
            .into_owned(),
        "--verify-frozen-dir".into(),
        frozen_dir.to_string_lossy().into_owned(),
        "--evaluator-binary".into(),
        fake_bin.to_string_lossy().into_owned(),
        "--expected-receipt-sha256".into(),
        receipt.receipt_sha256.clone(),
        "--min-trials".into(),
        "500".into(),
        "--strict".into(),
        "--require-ready".into(),
    ])
    .expect("--verify-receipt + --verify-frozen-dir must pass");
    assert_eq!(ver_rec_val["receipt_sha256"], receipt.receipt_sha256);

    // Refusing non-empty --out-dir!
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--out-dir".into(),
            frozen_dir.to_string_lossy().into_owned(),
            draft_spec.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string()
        .contains("non-empty out_dir")
    );

    // (2) Real end-to-end frozen spec -> `basis-portfolio-dossier` execution on a 2-window
    // PriorWindow frozen bundle proves portable relative paths + exact `inputs_bundle_sha256`!
    let sub2 = dir.join("sub2");
    fs::create_dir_all(&sub2).unwrap();
    let (draft_2w, fake_bin_2w) =
        build_draft_spec_fixture(&sub2, 2, WalkForwardCalibrationMode::PriorWindow, false);
    // --strict --require-ready fails BEFORE creating out_dir when draft lacks Attack-5/5 windows!
    let untouched_dir = sub2.join("should_not_exist");
    assert!(
        run_portfolio_freeze_spec_cli_args(&[
            "--out-dir".into(),
            untouched_dir.to_string_lossy().into_owned(),
            "--strict".into(),
            "--require-ready".into(),
            draft_2w.to_string_lossy().into_owned(),
        ])
        .is_err()
    );
    assert!(
        !untouched_dir.exists(),
        "--require-ready failure must not create out_dir"
    );

    let frozen_2w_dir = sub2.join("frozen_2w");
    let rec2_val = run_portfolio_freeze_spec_cli_args(&[
        "--out-dir".into(),
        frozen_2w_dir.to_string_lossy().into_owned(),
        "--cohort".into(),
        "M40_B_2W".into(),
        "--evaluator-binary".into(),
        fake_bin_2w.to_string_lossy().into_owned(),
        "--min-trials".into(),
        "40".into(),
        "--require-ready".into(),
        draft_2w.to_string_lossy().into_owned(),
    ])
    .expect("2-window freeze must succeed");
    let rec2: FrozenPreregistrationReceipt = serde_json::from_value(rec2_val).unwrap();

    let dossier_val = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "M40_B_2W".into(),
        frozen_2w_dir
            .join(FROZEN_SPEC_FILENAME)
            .to_string_lossy()
            .into_owned(),
    ])
    .expect("basis-portfolio-dossier must execute directly on frozen stress_spec.frozen.json");
    let dossier: WalkForwardPromotionDossier = serde_json::from_value(dossier_val).unwrap();
    assert_eq!(
        dossier.inputs_bundle_sha256, rec2.frozen_inputs_bundle_sha256,
        "frozen spec dossier inputs_bundle_sha256 MUST equal freeze receipt bit-for-bit"
    );

    // (3) Post-freeze tamper on a frozen config MUST cause --verify-frozen-dir to fail closed!
    let cfg0 = fs::read_dir(frozen_dir.join("configs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(&cfg0, format!("{}\n", fs::read_to_string(&cfg0).unwrap())).unwrap();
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

    // (4) Forged re-signed FrozenPreregistrationReceipt mutations MUST fail verification!
    let mut forged_live = receipt.clone();
    forged_live.live_authorized = true;
    assert!(verify_frozen_prereg_receipt_digest(&resign_freeze(forged_live)).is_err());

    let mut forged_count = receipt.clone();
    forged_count.unique_frozen_manifest_count = 99;
    assert!(verify_frozen_prereg_receipt_digest(&resign_freeze(forged_count)).is_err());

    let mut forged_spec_sha = receipt.clone();
    forged_spec_sha.frozen_spec_sha256 = "f".repeat(64);
    assert!(verify_frozen_prereg_receipt_digest(&resign_freeze(forged_spec_sha)).is_err());

    let _ = fs::remove_dir_all(&dir);
}
