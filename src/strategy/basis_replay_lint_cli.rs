//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-lint-spec`
//! (`Milestone 40A`). Supports zero-replay spec preflight linting (`<STRESS_SPEC>`) and
//! standalone tamper-evident lint-report verification (`--verify-lint <LINT_JSON>`).

use super::super::ablation::guard::{validate_unsealed_identifier, write_artifact_file};
use super::super::dossier::{MAX_DOSSIER_JSON_BYTES, validate_optional_sha256_hex};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{
    DEFAULT_LINT_COHORT_LABEL, StressSpecLintPolicy, StressSpecLintReport,
    check_regular_non_symlink_input, lint_stress_spec_file, verify_spec_lint_digest,
};

const LINT_SPEC_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-lint-spec [--cohort <LABEL>] [--strict] [--require-all-sha256-pins] [--require-evaluator-sha256] [--verify-evaluator-binary <PATH>] [--min-trials <U64>] [--min-windows <USIZE>] [--require-attack5-coverage] [--require-promotion-gates] [--require-elasticity-gates] [--expected-spec-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--verify-lint <LINT_JSON>] [--expected-lint-sha256 <HEX64>] [--require-ready] [--json-out <PATH>] [--markdown-out <PATH>] [<STRESS_SPEC>]";

#[derive(Debug, Clone)]
struct LintSpecCliArgs {
    cohort: Option<String>,
    spec: Option<PathBuf>,
    verify_lint: Option<PathBuf>,
    verify_evaluator_binary: Option<PathBuf>,
    strict: bool,
    policy: StressSpecLintPolicy,
    expected_spec_sha256: Option<String>,
    expected_inputs_sha256: Option<String>,
    expected_lint_sha256: Option<String>,
    require_ready: bool,
    json_out: Option<PathBuf>,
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
            .with_context(|| format!("{flag} requires a path; {LINT_SPEC_CLI_USAGE}"))?;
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
            .with_context(|| format!("{flag} requires a value; {LINT_SPEC_CLI_USAGE}"))?;
        *slot = Some(raw.clone());
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

fn parse_lint_spec_cli_args(args: &[String]) -> Result<LintSpecCliArgs> {
    let mut cohort: Option<String> = None;
    let mut spec: Option<PathBuf> = None;
    let mut verify_lint: Option<PathBuf> = None;
    let mut verify_evaluator_binary: Option<PathBuf> = None;
    let mut strict = false;
    let mut policy = StressSpecLintPolicy::default();
    let mut expected_spec_sha256: Option<String> = None;
    let mut expected_inputs_sha256: Option<String> = None;
    let mut expected_lint_sha256: Option<String> = None;
    let mut require_ready = false;
    let mut json_out: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        if take_string_arg(args, &mut idx, "--cohort", &mut cohort)?
            || take_path_arg(args, &mut idx, "--verify-lint", &mut verify_lint)?
            || take_path_arg(
                args,
                &mut idx,
                "--verify-evaluator-binary",
                &mut verify_evaluator_binary,
            )?
            || take_string_arg(
                args,
                &mut idx,
                "--expected-spec-sha256",
                &mut expected_spec_sha256,
            )?
            || take_string_arg(
                args,
                &mut idx,
                "--expected-inputs-sha256",
                &mut expected_inputs_sha256,
            )?
            || take_string_arg(
                args,
                &mut idx,
                "--expected-lint-sha256",
                &mut expected_lint_sha256,
            )?
            || take_path_arg(args, &mut idx, "--json-out", &mut json_out)?
            || take_path_arg(args, &mut idx, "--markdown-out", &mut markdown_out)?
        {
            continue;
        }
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--min-trials=") {
            ensure!(policy.min_trials.is_none(), "duplicate --min-trials flag");
            policy.min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--min-trials" {
            ensure!(policy.min_trials.is_none(), "duplicate --min-trials flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--min-trials requires u64; {LINT_SPEC_CLI_USAGE}"))?;
            policy.min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--min-windows=") {
            ensure!(policy.min_windows.is_none(), "duplicate --min-windows flag");
            policy.min_windows = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --min-windows '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--min-windows" {
            ensure!(policy.min_windows.is_none(), "duplicate --min-windows flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--min-windows requires usize; {LINT_SPEC_CLI_USAGE}"))?;
            policy.min_windows = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --min-windows '{raw}'"))?,
            );
            idx += 2;
        } else if arg == "--strict" {
            strict = true;
            idx += 1;
        } else if arg == "--require-all-sha256-pins" {
            policy.require_all_sha256_pins = true;
            idx += 1;
        } else if arg == "--require-evaluator-sha256" {
            policy.require_evaluator_sha256 = true;
            idx += 1;
        } else if arg == "--require-attack5-coverage" {
            policy.require_attack5_coverage = true;
            idx += 1;
        } else if arg == "--require-promotion-gates" {
            policy.require_promotion_gates = true;
            idx += 1;
        } else if arg == "--require-elasticity-gates" {
            policy.require_elasticity_gates = true;
            idx += 1;
        } else if arg == "--require-ready" {
            require_ready = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown basis-portfolio-lint-spec flag '{arg}'; {LINT_SPEC_CLI_USAGE}");
        } else {
            ensure!(
                spec.is_none(),
                "unexpected extra positional argument '{arg}'; {LINT_SPEC_CLI_USAGE}"
            );
            spec = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    ensure!(
        spec.is_some() || verify_lint.is_some(),
        "must provide <STRESS_SPEC> or --verify-lint <LINT_JSON>; {LINT_SPEC_CLI_USAGE}"
    );
    if strict {
        policy = policy.tighten_with(StressSpecLintPolicy::institutional_strict())?;
    } else {
        policy.validate()?;
    }
    validate_optional_sha256_hex("--expected-spec-sha256", expected_spec_sha256.as_deref())?;
    validate_optional_sha256_hex(
        "--expected-inputs-sha256",
        expected_inputs_sha256.as_deref(),
    )?;
    validate_optional_sha256_hex("--expected-lint-sha256", expected_lint_sha256.as_deref())?;

    Ok(LintSpecCliArgs {
        cohort,
        spec,
        verify_lint,
        verify_evaluator_binary,
        strict,
        policy,
        expected_spec_sha256,
        expected_inputs_sha256,
        expected_lint_sha256,
        require_ready,
        json_out,
        markdown_out,
    })
}

/// Execute `cross_venue basis-portfolio-lint-spec [...]` (`Milestone 40A`).
pub fn run_portfolio_lint_spec_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_lint_spec_cli_args(args)?;
    if let Some(js) = &parsed.json_out {
        validate_canonical_output_path("json_out", js)?;
    }
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let report = if let Some(lint_path) = &parsed.verify_lint {
        let _ = check_regular_non_symlink_input(
            lint_path,
            "verify_lint",
            Some(MAX_DOSSIER_JSON_BYTES),
        )?;
        let raw = fs::read_to_string(lint_path)
            .with_context(|| format!("read lint report '{}'", lint_path.display()))?;
        let loaded: StressSpecLintReport = serde_json::from_str(&raw)
            .with_context(|| format!("parse StressSpecLintReport '{}'", lint_path.display()))?;
        verify_spec_lint_digest(&loaded)?;
        if let Some(cohort) = &parsed.cohort {
            validate_unsealed_identifier("cohort_label", cohort)?;
            ensure!(
                loaded.cohort_label == cohort.trim(),
                "--verify-lint cohort '{}' does not match requested --cohort '{}'",
                loaded.cohort_label,
                cohort.trim()
            );
        }
        let has_cli_policy = parsed.strict
            || parsed.policy.require_all_sha256_pins
            || parsed.policy.require_evaluator_sha256
            || parsed.policy.min_trials.is_some()
            || parsed.policy.min_windows.is_some()
            || parsed.policy.require_attack5_coverage
            || parsed.policy.require_promotion_gates
            || parsed.policy.require_elasticity_gates;
        if has_cli_policy {
            let tightened = loaded.policy.tighten_with(parsed.policy)?;
            ensure!(
                loaded.policy == tightened,
                "--verify-lint report policy is weaker than requested CLI lint policy"
            );
        }
        if let Some(spec_path) = &parsed.spec {
            let fresh = lint_stress_spec_file(
                &loaded.cohort_label,
                spec_path,
                loaded.policy,
                parsed.verify_evaluator_binary.as_deref(),
            )?;
            ensure!(
                fresh.spec_sha256 == loaded.spec_sha256
                    && fresh.inputs_bundle_sha256 == loaded.inputs_bundle_sha256
                    && fresh.input_digests == loaded.input_digests
                    && fresh.window_summaries == loaded.window_summaries
                    && fresh.declared_evaluator_sha256 == loaded.declared_evaluator_sha256
                    && fresh.promotion_summary == loaded.promotion_summary
                    && fresh.elasticity_summary == loaded.elasticity_summary
                    && fresh.blocking_reasons == loaded.blocking_reasons
                    && fresh.ready_for_replay_execution == loaded.ready_for_replay_execution,
                "--verify-lint report does not match live stress spec '{}'",
                spec_path.display()
            );
        } else if parsed.verify_evaluator_binary.is_some() {
            anyhow::bail!(
                "--verify-evaluator-binary with --verify-lint also requires <STRESS_SPEC>"
            );
        }
        loaded
    } else {
        let spec_path = parsed.spec.as_deref().context("missing STRESS_SPEC")?;
        let cohort_label = parsed
            .cohort
            .as_deref()
            .unwrap_or(DEFAULT_LINT_COHORT_LABEL);
        lint_stress_spec_file(
            cohort_label,
            spec_path,
            parsed.policy,
            parsed.verify_evaluator_binary.as_deref(),
        )?
    };

    if let Some(exp) = &parsed.expected_lint_sha256 {
        let norm = exp.trim().to_ascii_lowercase();
        ensure!(
            report.spec_lint_sha256 == norm,
            "spec_lint_sha256 mismatch: expected={norm} actual={}",
            report.spec_lint_sha256
        );
    }
    if let Some(exp) = &parsed.expected_spec_sha256 {
        let norm = exp.trim().to_ascii_lowercase();
        ensure!(
            report.spec_sha256 == norm,
            "spec_sha256 mismatch: expected={norm} actual={}",
            report.spec_sha256
        );
    }
    if let Some(exp) = &parsed.expected_inputs_sha256 {
        let norm = exp.trim().to_ascii_lowercase();
        ensure!(
            report.inputs_bundle_sha256 == norm,
            "inputs_bundle_sha256 mismatch: expected={norm} actual={}",
            report.inputs_bundle_sha256
        );
    }
    if parsed.require_ready {
        ensure!(
            report.ready_for_replay_execution,
            "basis-portfolio-lint-spec --require-ready failed for cohort '{}': {:?}",
            report.cohort_label,
            report.blocking_reasons
        );
    }

    let out_json = serde_json::to_value(&report)?;
    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&report)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &report.summary_markdown(), "markdown_out")?;
    }
    Ok(out_json)
}
