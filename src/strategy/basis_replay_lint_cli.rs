//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-lint-spec`
//! (`Milestone 40A`). Supports zero-replay spec preflight linting (`<STRESS_SPEC>`) and
//! standalone tamper-evident lint-report verification (`--verify-lint <LINT_JSON>`).

use super::super::ablation::guard::{validate_unsealed_identifier, write_artifact_file};
use super::super::dossier::validate_optional_sha256_hex;
use super::super::io::{
    load_regular_json_file, take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag,
    write_pretty_json_artifact,
};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::verify::normalized_lint_report_for_live_compare;
use super::{
    DEFAULT_LINT_COHORT_LABEL, StressSpecLintPolicy, StressSpecLintReport, lint_stress_spec_file,
    verify_spec_lint_digest,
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
        if take_opt_string_flag(
            &mut cohort,
            "--cohort",
            "a value",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
            true,
        )? || take_opt_path_flag(
            &mut verify_lint,
            "--verify-lint",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut verify_evaluator_binary,
            "--verify-evaluator-binary",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut expected_spec_sha256,
            "--expected-spec-sha256",
            "a value",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
            true,
        )? || take_opt_string_flag(
            &mut expected_inputs_sha256,
            "--expected-inputs-sha256",
            "a value",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
            true,
        )? || take_opt_string_flag(
            &mut expected_lint_sha256,
            "--expected-lint-sha256",
            "a value",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
            true,
        )? || take_opt_path_flag(
            &mut json_out,
            "--json-out",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_trials,
            "--min-trials",
            "u64",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_windows,
            "--min-windows",
            "usize",
            args,
            &mut idx,
            LINT_SPEC_CLI_USAGE,
        )? {
            continue;
        }
        let arg = args[idx].as_str();
        if arg == "--strict" {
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
        let loaded: StressSpecLintReport = load_regular_json_file(lint_path, "verify_lint")?;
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
                normalized_lint_report_for_live_compare(&fresh)
                    == normalized_lint_report_for_live_compare(&loaded),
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
        write_pretty_json_artifact(js_path, &report, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &report.summary_markdown(), "markdown_out")?;
    }
    Ok(out_json)
}
