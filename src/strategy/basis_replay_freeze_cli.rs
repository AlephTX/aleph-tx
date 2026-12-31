//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-freeze-spec`
//! (`Milestone 40B`). Supports freezing an unsealed draft `WalkForwardStressSpec` into a fresh
//! empty `--out-dir` and standalone cryptographic verification via `--verify-receipt <RECEIPT>`.

use super::super::ablation::guard::{validate_unsealed_path, write_artifact_file};
use super::super::dossier::{MAX_DOSSIER_JSON_BYTES, validate_optional_sha256_hex};
use super::super::lint::{
    DEFAULT_LINT_COHORT_LABEL, StressSpecLintPolicy, check_regular_non_symlink_input,
    lint_stress_spec_file,
};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{
    FROZEN_SPEC_FILENAME, FrozenPreregistrationReceipt, freeze_stress_spec_to_dir,
    verify_frozen_prereg_receipt_digest,
};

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

fn take_path_arg(
    args: &[String],
    idx: &mut usize,
    flag: &str,
    slot: &mut Option<PathBuf>,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a path; {FREEZE_SPEC_CLI_USAGE}"))?;
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

fn take_string_arg(
    args: &[String],
    idx: &mut usize,
    flag: &str,
    slot: &mut Option<String>,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        *slot = Some(raw.to_owned());
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a value; {FREEZE_SPEC_CLI_USAGE}"))?;
        *slot = Some(raw.clone());
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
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
        if take_string_arg(args, &mut idx, "--cohort", &mut cohort)?
            || take_path_arg(args, &mut idx, "--out-dir", &mut out_dir)?
            || take_path_arg(args, &mut idx, "--verify-receipt", &mut verify_receipt)?
            || take_path_arg(
                args,
                &mut idx,
                "--verify-frozen-dir",
                &mut verify_frozen_dir,
            )?
            || take_string_arg(
                args,
                &mut idx,
                "--expected-receipt-sha256",
                &mut expected_receipt_sha256,
            )?
            || take_path_arg(args, &mut idx, "--evaluator-binary", &mut evaluator_binary)?
            || take_path_arg(args, &mut idx, "--markdown-out", &mut markdown_out)?
        {
            continue;
        }
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--min-trials=") {
            ensure!(min_trials.is_none(), "duplicate --min-trials flag");
            min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--min-trials" {
            ensure!(min_trials.is_none(), "duplicate --min-trials flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--min-trials requires u64; {FREEZE_SPEC_CLI_USAGE}"))?;
            min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 2;
        } else if arg == "--strict" {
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
        let _ = check_regular_non_symlink_input(
            receipt_path,
            "verify_receipt",
            Some(MAX_DOSSIER_JSON_BYTES),
        )?;
        let raw = fs::read_to_string(receipt_path)
            .with_context(|| format!("read freeze receipt '{}'", receipt_path.display()))?;
        let loaded: FrozenPreregistrationReceipt =
            serde_json::from_str(&raw).with_context(|| {
                format!(
                    "parse FrozenPreregistrationReceipt '{}'",
                    receipt_path.display()
                )
            })?;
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
                fresh_lint.spec_sha256 == loaded.frozen_spec_sha256
                    && fresh_lint.inputs_bundle_sha256 == loaded.frozen_inputs_bundle_sha256
                    && fresh_lint.input_digests == loaded.lint_report.input_digests
                    && fresh_lint.declared_evaluator_sha256 == loaded.declared_evaluator_sha256
                    && fresh_lint.unpinned_slot_count == 0
                    && fresh_lint.ready_for_replay_execution == loaded.ready_for_replay_execution
                    && fresh_lint.blocking_reasons == loaded.blocking_reasons,
                "--verify-frozen-dir '{}' does not match verified freeze receipt",
                frozen_dir.display()
            );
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
