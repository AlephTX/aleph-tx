//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-walkforward`
//! (`Milestone 29A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`) across cohort labels, specs, manifests, and output artifact paths.

use super::super::ablation::ParityTolerance;
use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::*;
use super::run_walkforward_from_spec_file_with_options;

const WALKFORWARD_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-walkforward --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--evaluate-promotion] <WALKFORWARD_SPEC>";

#[derive(Debug, Clone)]
struct WalkForwardCliArgs {
    cohort: String,
    spec: PathBuf,
    markdown_out: Option<PathBuf>,
    json_out: Option<PathBuf>,
    strict_parity: bool,
    include_pair_rotation: bool,
    evaluate_promotion: bool,
}

fn parse_walkforward_cli_args(args: &[String]) -> Result<WalkForwardCliArgs> {
    let mut cohort: Option<String> = None;
    let mut spec: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut strict_parity = false;
    let mut include_pair_rotation = false;
    let mut evaluate_promotion = false;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--cohort=") {
            ensure!(cohort.is_none(), "duplicate --cohort flag");
            cohort = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--cohort" {
            ensure!(cohort.is_none(), "duplicate --cohort flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--cohort requires a label; {WALKFORWARD_CLI_USAGE}"))?;
            cohort = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--markdown-out=") {
            ensure!(markdown_out.is_none(), "duplicate --markdown-out flag");
            ensure!(
                !raw.trim().is_empty(),
                "--markdown-out path cannot be empty"
            );
            markdown_out = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--markdown-out" {
            ensure!(markdown_out.is_none(), "duplicate --markdown-out flag");
            let raw = args.get(idx + 1).with_context(|| {
                format!("--markdown-out requires a path; {WALKFORWARD_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--markdown-out path cannot be empty"
            );
            markdown_out = Some(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--json-out=") {
            ensure!(json_out.is_none(), "duplicate --json-out flag");
            ensure!(!raw.trim().is_empty(), "--json-out path cannot be empty");
            json_out = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--json-out" {
            ensure!(json_out.is_none(), "duplicate --json-out flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--json-out requires a path; {WALKFORWARD_CLI_USAGE}"))?;
            ensure!(!raw.trim().is_empty(), "--json-out path cannot be empty");
            json_out = Some(PathBuf::from(raw));
            idx += 2;
        } else if arg == "--strict-parity" {
            strict_parity = true;
            idx += 1;
        } else if arg == "--include-pair-rotation" {
            include_pair_rotation = true;
            idx += 1;
        } else if arg == "--evaluate-promotion" {
            evaluate_promotion = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-walkforward flag '{arg}'; {WALKFORWARD_CLI_USAGE}"
            );
        } else {
            ensure!(
                spec.is_none(),
                "unexpected extra positional argument '{arg}'; {WALKFORWARD_CLI_USAGE}"
            );
            spec = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let cohort = cohort.with_context(|| format!("missing --cohort; {WALKFORWARD_CLI_USAGE}"))?;
    let spec =
        spec.with_context(|| format!("missing WALKFORWARD_SPEC; {WALKFORWARD_CLI_USAGE}"))?;
    Ok(WalkForwardCliArgs {
        cohort,
        spec,
        markdown_out,
        json_out,
        strict_parity,
        include_pair_rotation,
        evaluate_promotion,
    })
}

/// Execute `cross_venue basis-portfolio-walkforward --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--evaluate-promotion]
/// <WALKFORWARD_SPEC>` and attach `ALEPH_MCUM_TRIALS`.
pub fn run_portfolio_walkforward_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_walkforward_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("spec_path", &parsed.spec)?;
    if let Some(md) = &parsed.markdown_out {
        validate_unsealed_path("markdown_out", md)?;
    }
    if let Some(js) = &parsed.json_out {
        validate_unsealed_path("json_out", js)?;
    }

    let env_trials = read_mcum_trials_env();
    let (report, max_min_trials) = run_walkforward_from_spec_file_with_options(
        &parsed.cohort,
        &parsed.spec,
        parsed.include_pair_rotation,
        parsed.evaluate_promotion,
        env_trials,
        ParityTolerance::default(),
    )?;

    if parsed.strict_parity {
        ensure!(
            report.all_parity_passed && report.all_conservation_passed,
            "basis-portfolio-walkforward strict parity failed for cohort '{}' (all_parity_passed={}, all_conservation_passed={})",
            report.cohort_label,
            report.all_parity_passed,
            report.all_conservation_passed
        );
    }

    let out_json = attach_mcum_trials_json(
        serde_json::to_value(&report)?,
        effective_mcum_trials(env_trials, max_min_trials),
    );
    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&out_json)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        let md = format!(
            "# Portfolio Walk-Forward Report — {}\n\n{}",
            report.cohort_label,
            report.summary_markdown()
        );
        write_artifact_file(md_path, &md, "markdown_out")?;
    }
    Ok(out_json)
}
