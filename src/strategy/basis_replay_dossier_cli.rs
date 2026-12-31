//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-dossier`
//! (`Milestone 32A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`), parity failures (`--strict-parity`), and non-`RETAIN` verdicts
//! (`--require-retain`).

use super::super::ablation::ParityTolerance;
use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::promotion::{PromotionVerdict, WalkForwardPromotionOverrides};
use super::super::*;
use super::run_promotion_dossier_from_stress_spec_file;

const DOSSIER_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-dossier --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--require-retain] [--include-pair-rotation] [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] <STRESS_SPEC>";

#[derive(Debug, Clone)]
struct DossierCliArgs {
    cohort: String,
    spec: PathBuf,
    markdown_out: Option<PathBuf>,
    json_out: Option<PathBuf>,
    strict_parity: bool,
    require_retain: bool,
    include_pair_rotation: bool,
    max_pbo: Option<f64>,
    pbo_embargo: Option<usize>,
}

fn parse_dossier_cli_args(args: &[String]) -> Result<DossierCliArgs> {
    let mut cohort: Option<String> = None;
    let mut spec: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut strict_parity = false;
    let mut require_retain = false;
    let mut include_pair_rotation = false;
    let mut max_pbo: Option<f64> = None;
    let mut pbo_embargo: Option<usize> = None;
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
                .with_context(|| format!("--cohort requires a label; {DOSSIER_CLI_USAGE}"))?;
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
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--markdown-out requires a path; {DOSSIER_CLI_USAGE}"))?;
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
                .with_context(|| format!("--json-out requires a path; {DOSSIER_CLI_USAGE}"))?;
            ensure!(!raw.trim().is_empty(), "--json-out path cannot be empty");
            json_out = Some(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-pbo=") {
            ensure!(max_pbo.is_none(), "duplicate --max-pbo flag");
            max_pbo = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-pbo '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-pbo" {
            ensure!(max_pbo.is_none(), "duplicate --max-pbo flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--max-pbo requires a float; {DOSSIER_CLI_USAGE}"))?;
            max_pbo = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-pbo '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--pbo-embargo=") {
            ensure!(pbo_embargo.is_none(), "duplicate --pbo-embargo flag");
            pbo_embargo = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --pbo-embargo '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--pbo-embargo" {
            ensure!(pbo_embargo.is_none(), "duplicate --pbo-embargo flag");
            let raw = args.get(idx + 1).with_context(|| {
                format!("--pbo-embargo requires an integer; {DOSSIER_CLI_USAGE}")
            })?;
            pbo_embargo = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --pbo-embargo '{raw}'"))?,
            );
            idx += 2;
        } else if arg == "--strict-parity" {
            strict_parity = true;
            idx += 1;
        } else if arg == "--require-retain" {
            require_retain = true;
            idx += 1;
        } else if arg == "--include-pair-rotation" {
            include_pair_rotation = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown basis-portfolio-dossier flag '{arg}'; {DOSSIER_CLI_USAGE}");
        } else {
            ensure!(
                spec.is_none(),
                "unexpected extra positional argument '{arg}'; {DOSSIER_CLI_USAGE}"
            );
            spec = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let cohort = cohort.with_context(|| format!("missing --cohort; {DOSSIER_CLI_USAGE}"))?;
    let spec = spec.with_context(|| format!("missing STRESS_SPEC; {DOSSIER_CLI_USAGE}"))?;
    Ok(DossierCliArgs {
        cohort,
        spec,
        markdown_out,
        json_out,
        strict_parity,
        require_retain,
        include_pair_rotation,
        max_pbo,
        pbo_embargo,
    })
}

/// Execute `cross_venue basis-portfolio-dossier --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--require-retain] [--include-pair-rotation]
/// [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] <STRESS_SPEC>`.
pub fn run_portfolio_dossier_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_dossier_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("stress_spec_path", &parsed.spec)?;
    if let Some(md) = &parsed.markdown_out {
        validate_unsealed_path("markdown_out", md)?;
    }
    if let Some(js) = &parsed.json_out {
        validate_unsealed_path("json_out", js)?;
    }

    let env_trials = read_mcum_trials_env();
    let (dossier, max_min_trials) = run_promotion_dossier_from_stress_spec_file(
        &parsed.cohort,
        &parsed.spec,
        parsed.include_pair_rotation,
        WalkForwardPromotionOverrides {
            evaluate_promotion: true,
            max_pbo: parsed.max_pbo,
            pbo_embargo_windows: parsed.pbo_embargo,
        },
        env_trials,
        ParityTolerance::default(),
    )?;

    if parsed.strict_parity {
        ensure!(
            dossier.all_scenarios_parity_passed && dossier.all_scenarios_conservation_passed,
            "basis-portfolio-dossier strict parity failed for cohort '{}' (all_scenarios_parity_passed={}, all_scenarios_conservation_passed={})",
            dossier.cohort_label,
            dossier.all_scenarios_parity_passed,
            dossier.all_scenarios_conservation_passed
        );
    }
    if parsed.require_retain {
        ensure!(
            dossier.joint_verdict == PromotionVerdict::Retain,
            "basis-portfolio-dossier --require-retain failed for cohort '{}' target '{}' (joint_verdict={}, blocking_reasons={:?})",
            dossier.cohort_label,
            dossier.evaluated_target_arm,
            dossier.joint_verdict.as_str(),
            dossier.blocking_reasons
        );
    }

    let out_json = attach_mcum_trials_json(
        serde_json::to_value(&dossier)?,
        effective_mcum_trials(env_trials, max_min_trials),
    );
    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&out_json)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        let md = format!(
            "# AlephTX Offline Promotion Dossier — {}\n\n{}",
            dossier.cohort_label,
            dossier.summary_markdown()
        );
        write_artifact_file(md_path, &md, "markdown_out")?;
    }
    Ok(out_json)
}
