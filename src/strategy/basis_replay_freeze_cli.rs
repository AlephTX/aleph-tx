//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-freeze-spec`
//! (`Milestone 40B`). Supports freezing an unsealed draft `WalkForwardStressSpec` into a fresh
//! empty `--out-dir` and standalone cryptographic verification via `--verify-receipt <RECEIPT>`.

use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::dossier::validate_optional_sha256_hex;
use super::super::io::{
    MAX_ARTIFACT_JSON_BYTES, check_regular_non_symlink_input, load_regular_json_file,
    take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag,
};
use super::super::lint::{
    DEFAULT_LINT_COHORT_LABEL, StressSpecLintPolicy, StressSpecLintReport, lint_stress_spec_file,
    normalized_lint_report_for_live_compare, verify_spec_lint_digest,
};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::stress::WalkForwardStressSpec;
use super::super::walkforward::WalkForwardCalibrationMode;
use super::super::*;
use super::{
    FROZEN_LINT_FILENAME, FROZEN_SPEC_FILENAME, FrozenPreregistrationReceipt,
    freeze_stress_spec_to_dir, verify_frozen_prereg_receipt_digest,
};
use std::collections::HashSet;

const FREEZE_SPEC_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-freeze-spec (--out-dir <DIR> <STRESS_SPEC> | --verify-receipt <RECEIPT_JSON> [--verify-frozen-dir <DIR>] [--expected-receipt-sha256 <HEX64>]) [--cohort <LABEL>] [--evaluator-binary <PATH>] [--min-trials <U64>] [--strict] [--require-ready] [--markdown-out <PATH>]";

#[derive(Debug, Clone)]
struct FreezeSpecCliArgs {
    cohort: Option<String>,
    out_dir: Option<PathBuf>,
    spec: Option<PathBuf>,
    verify_receipt: Option<PathBuf>,
    verify_frozen_dir: Option<PathBuf>,
    expected_receipt_sha256: Option<String>,
    evaluator_binary: Option<PathBuf>,
    min_trials: Option<u64>,
    strict: bool,
    require_ready: bool,
    markdown_out: Option<PathBuf>,
}

fn parse_freeze_spec_cli_args(args: &[String]) -> Result<FreezeSpecCliArgs> {
    let mut cohort: Option<String> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut spec: Option<PathBuf> = None;
    let mut verify_receipt: Option<PathBuf> = None;
    let mut verify_frozen_dir: Option<PathBuf> = None;
    let mut expected_receipt_sha256: Option<String> = None;
    let mut evaluator_binary: Option<PathBuf> = None;
    let mut min_trials: Option<u64> = None;
    let mut strict = false;
    let mut require_ready = false;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        if take_opt_string_flag(
            &mut cohort,
            "--cohort",
            "a value",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
            true,
        )? || take_opt_path_flag(
            &mut out_dir,
            "--out-dir",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut verify_receipt,
            "--verify-receipt",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut verify_frozen_dir,
            "--verify-frozen-dir",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut expected_receipt_sha256,
            "--expected-receipt-sha256",
            "a value",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
            true,
        )? || take_opt_path_flag(
            &mut evaluator_binary,
            "--evaluator-binary",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut min_trials,
            "--min-trials",
            "u64",
            args,
            &mut idx,
            FREEZE_SPEC_CLI_USAGE,
        )? {
            continue;
        }
        let arg = args[idx].as_str();
        if arg == "--strict" {
            strict = true;
            idx += 1;
        } else if arg == "--require-ready" {
            require_ready = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-freeze-spec flag '{arg}'; {FREEZE_SPEC_CLI_USAGE}"
            );
        } else {
            ensure!(
                spec.is_none(),
                "unexpected extra positional argument '{arg}'; {FREEZE_SPEC_CLI_USAGE}"
            );
            spec = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    if verify_receipt.is_some() {
        ensure!(
            out_dir.is_none() && spec.is_none(),
            "--verify-receipt cannot be combined with --out-dir or <STRESS_SPEC>; {FREEZE_SPEC_CLI_USAGE}"
        );
    } else {
        ensure!(
            out_dir.is_some() && spec.is_some(),
            "freezing requires both --out-dir <DIR> and <STRESS_SPEC>; {FREEZE_SPEC_CLI_USAGE}"
        );
        ensure!(
            verify_frozen_dir.is_none() && expected_receipt_sha256.is_none(),
            "--verify-frozen-dir and --expected-receipt-sha256 require --verify-receipt"
        );
    }
    validate_optional_sha256_hex(
        "--expected-receipt-sha256",
        expected_receipt_sha256.as_deref(),
    )?;
    Ok(FreezeSpecCliArgs {
        cohort,
        out_dir,
        spec,
        verify_receipt,
        verify_frozen_dir,
        expected_receipt_sha256,
        evaluator_binary,
        min_trials,
        strict,
        require_ready,
        markdown_out,
    })
}

/// Execute `cross_venue basis-portfolio-freeze-spec [...]` (`Milestone 40B`).
pub fn run_portfolio_freeze_spec_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_freeze_spec_cli_args(args)?;
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let receipt = if let Some(receipt_path) = &parsed.verify_receipt {
        let loaded: FrozenPreregistrationReceipt =
            load_regular_json_file(receipt_path, "verify_receipt")?;
        verify_frozen_prereg_receipt_digest(&loaded)?;
        if let Some(exp) = &parsed.expected_receipt_sha256 {
            let norm = exp.trim().to_ascii_lowercase();
            ensure!(
                loaded.receipt_sha256 == norm,
                "freeze receipt_sha256 mismatch: expected={norm} actual={}",
                loaded.receipt_sha256
            );
        }
        if let Some(cohort) = &parsed.cohort {
            validate_unsealed_identifier("cohort_label", cohort)?;
            ensure!(
                loaded.cohort_label == cohort.trim(),
                "--verify-receipt cohort '{}' does not match requested --cohort '{}'",
                loaded.cohort_label,
                cohort.trim()
            );
        }
        if let Some(min_req) = parsed.min_trials {
            ensure!(
                loaded
                    .effective_min_m_cum_trials
                    .is_some_and(|m| m >= min_req),
                "--verify-receipt effective_min_m_cum_trials ({:?}) < requested --min-trials ({min_req})",
                loaded.effective_min_m_cum_trials
            );
        }
        if parsed.strict {
            let strict_pol = loaded
                .lint_report
                .policy
                .tighten_with(StressSpecLintPolicy::institutional_strict())?;
            ensure!(
                loaded.lint_report.policy == strict_pol,
                "--verify-receipt embedded lint policy is weaker than --strict"
            );
        }
        if let Some(frozen_dir) = &parsed.verify_frozen_dir {
            validate_unsealed_path("verify_frozen_dir", frozen_dir)?;
            let dir_meta = fs::symlink_metadata(frozen_dir)
                .with_context(|| format!("stat verify_frozen_dir '{}'", frozen_dir.display()))?;
            ensure!(
                !dir_meta.file_type().is_symlink(),
                "refusing symlinked verify_frozen_dir '{}'",
                frozen_dir.display()
            );
            ensure!(
                dir_meta.file_type().is_dir(),
                "verify_frozen_dir '{}' is not a directory",
                frozen_dir.display()
            );
            let frozen_dir_canon = fs::canonicalize(frozen_dir).with_context(|| {
                format!("canonicalize verify_frozen_dir '{}'", frozen_dir.display())
            })?;
            validate_unsealed_path("verify_frozen_dir_canonical", &frozen_dir_canon)?;
            let frozen_spec_path = frozen_dir.join(FROZEN_SPEC_FILENAME);
            let fresh_lint = lint_stress_spec_file(
                &loaded.cohort_label,
                &frozen_spec_path,
                loaded.lint_report.policy,
                parsed.evaluator_binary.as_deref(),
            )?;
            ensure!(
                fresh_lint.unpinned_slot_count == 0
                    && normalized_lint_report_for_live_compare(&fresh_lint)
                        == normalized_lint_report_for_live_compare(&loaded.lint_report),
                "--verify-frozen-dir '{}' does not match verified freeze receipt",
                frozen_dir.display()
            );
            verify_frozen_dir_bundle_containment(&frozen_dir_canon, &frozen_spec_path, &loaded)?;
        } else if parsed.evaluator_binary.is_some() {
            anyhow::bail!(
                "--evaluator-binary with --verify-receipt also requires --verify-frozen-dir"
            );
        }
        if parsed.require_ready {
            ensure!(
                loaded.ready_for_replay_execution,
                "--verify-receipt --require-ready failed for cohort '{}': {:?}",
                loaded.cohort_label,
                loaded.blocking_reasons
            );
        }
        loaded
    } else {
        let out_dir = parsed.out_dir.as_deref().context("missing --out-dir")?;
        let spec_path = parsed.spec.as_deref().context("missing STRESS_SPEC")?;
        let cohort_label = parsed
            .cohort
            .as_deref()
            .unwrap_or(DEFAULT_LINT_COHORT_LABEL);
        let mut policy = if parsed.strict {
            StressSpecLintPolicy::institutional_strict()
        } else {
            StressSpecLintPolicy::default()
        };
        if let Some(m) = parsed.min_trials {
            policy.min_trials = Some(policy.min_trials.map_or(m, |c| c.max(m)));
        }
        if parsed.evaluator_binary.is_some() {
            policy.require_evaluator_sha256 = true;
        }
        freeze_stress_spec_to_dir(
            cohort_label,
            spec_path,
            out_dir,
            policy,
            parsed.evaluator_binary.as_deref(),
            parsed.min_trials,
            parsed.require_ready,
        )?
    };

    let out_json = serde_json::to_value(&receipt)?;
    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &receipt.summary_markdown(), "markdown_out")?;
    }
    Ok(out_json)
}

/// Verify that a frozen directory contains a valid, receipt-matching `lint_report.json` and that
/// every manifest and config in `stress_spec.frozen.json` resolves strictly inside
/// `frozen_dir/manifests/` and `frozen_dir/configs/` with relative tape paths and exact unique
/// asset counts matching the verified receipt (`P1-1`).
fn verify_frozen_dir_bundle_containment(
    frozen_dir_canon: &Path,
    frozen_spec_path: &Path,
    receipt: &FrozenPreregistrationReceipt,
) -> Result<()> {
    let lint_json_path = frozen_dir_canon.join(FROZEN_LINT_FILENAME);
    let disk_lint: StressSpecLintReport =
        load_regular_json_file(&lint_json_path, "frozen_dir_lint_report")?;
    verify_spec_lint_digest(&disk_lint)?;
    ensure!(
        disk_lint.spec_lint_sha256 == receipt.lint_sha256
            && normalized_lint_report_for_live_compare(&disk_lint)
                == normalized_lint_report_for_live_compare(&receipt.lint_report),
        "frozen_dir '{}' lint_report.json does not match verified freeze receipt",
        frozen_dir_canon.display()
    );

    let manifests_dir = frozen_dir_canon.join("manifests");
    let configs_dir = frozen_dir_canon.join("configs");
    for (label, subdir) in [
        ("frozen_manifests_dir", &manifests_dir),
        ("frozen_configs_dir", &configs_dir),
    ] {
        let meta = fs::symlink_metadata(subdir)
            .with_context(|| format!("stat {label} '{}'", subdir.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.file_type().is_dir(),
            "{label} '{}' must be a real non-symlink directory",
            subdir.display()
        );
    }
    let manifests_dir_canon = fs::canonicalize(&manifests_dir)?;
    let configs_dir_canon = fs::canonicalize(&configs_dir)?;

    let spec_raw = fs::read_to_string(frozen_spec_path)
        .with_context(|| format!("read frozen spec '{}'", frozen_spec_path.display()))?;
    let spec: WalkForwardStressSpec = serde_json::from_str(&spec_raw)
        .with_context(|| format!("parse frozen spec '{}'", frozen_spec_path.display()))?;

    let mut unique_manifests: HashSet<PathBuf> = HashSet::new();
    let mut unique_configs: HashSet<PathBuf> = HashSet::new();
    let mut unique_tapes: HashSet<PathBuf> = HashSet::new();

    let mut inspect_manifest = |raw_mp: &Path, label: &str| -> Result<()> {
        ensure!(
            !raw_mp.is_absolute(),
            "frozen spec {label} '{}' must be relative to frozen_dir",
            raw_mp.display()
        );
        let mp = resolve_manifest_path(Some(frozen_dir_canon), raw_mp);
        let m_canon = check_regular_non_symlink_input(&mp, label, Some(MAX_ARTIFACT_JSON_BYTES))?;
        ensure!(
            m_canon.starts_with(&manifests_dir_canon) && m_canon != manifests_dir_canon,
            "frozen spec {label} '{}' escapes frozen_dir/manifests",
            raw_mp.display()
        );
        if !unique_manifests.insert(m_canon.clone()) {
            return Ok(());
        }
        let m_raw = fs::read_to_string(&m_canon)
            .with_context(|| format!("read frozen manifest '{}'", m_canon.display()))?;
        let manifest: PortfolioReplayManifest = serde_json::from_str(&m_raw)
            .with_context(|| format!("parse frozen manifest '{}'", m_canon.display()))?;
        let m_dir = m_canon.parent();
        for (idx, entry) in manifest.entries.iter().enumerate() {
            ensure!(
                !entry.config_path.is_absolute(),
                "frozen manifest '{}' entry[{idx}] config_path must be relative",
                m_canon.display()
            );
            let cfg_p = resolve_manifest_path(m_dir, &entry.config_path);
            let cfg_canon = check_regular_non_symlink_input(
                &cfg_p,
                "frozen_entry_config",
                Some(MAX_ARTIFACT_JSON_BYTES),
            )?;
            ensure!(
                cfg_canon.starts_with(&configs_dir_canon) && cfg_canon != configs_dir_canon,
                "frozen manifest '{}' entry[{idx}] config_path escapes frozen_dir/configs",
                m_canon.display()
            );
            unique_configs.insert(cfg_canon);

            ensure!(
                !entry.tape_path.is_absolute(),
                "frozen manifest '{}' entry[{idx}] tape_path must be relative",
                m_canon.display()
            );
            let tape_p = resolve_manifest_path(m_dir, &entry.tape_path);
            let tape_canon = check_regular_non_symlink_input(&tape_p, "frozen_entry_tape", None)?;
            unique_tapes.insert(tape_canon);
        }
        Ok(())
    };

    for w in &spec.walkforward.windows {
        inspect_manifest(&w.manifest_path, "manifest_path")?;
        if spec.walkforward.calibration_mode == WalkForwardCalibrationMode::PriorWindow {
            let raw_cp = w
                .calibration_manifest_path
                .as_ref()
                .context("missing calibration_manifest_path in frozen spec")?;
            inspect_manifest(raw_cp, "calibration_manifest_path")?;
        }
    }

    ensure!(
        unique_manifests.len() == receipt.unique_frozen_manifest_count,
        "frozen_dir unique manifest count ({}) != receipt ({})",
        unique_manifests.len(),
        receipt.unique_frozen_manifest_count
    );
    ensure!(
        unique_configs.len() == receipt.unique_frozen_config_count,
        "frozen_dir unique config count ({}) != receipt ({})",
        unique_configs.len(),
        receipt.unique_frozen_config_count
    );
    ensure!(
        unique_tapes.len() == receipt.unique_pinned_tape_count,
        "frozen_dir unique tape count ({}) != receipt ({})",
        unique_tapes.len(),
        receipt.unique_pinned_tape_count
    );
    Ok(())
}
