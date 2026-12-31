//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-stress`
//! (`Milestone 31B`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`), parity failures (`--strict-parity`), and stress survival failures
//! (`--require-survival`).

use super::super::ablation::ParityTolerance;
use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::promotion::WalkForwardPromotionOverrides;
use super::super::*;
use super::run_walkforward_stress_from_spec_file_with_options;

const STRESS_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-stress --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--require-survival] [--include-pair-rotation] [--evaluate-promotion] [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] [--max-top-window-share <FLOAT>] [--max-top-symbol-share <FLOAT>] [--max-by-fdr-q <FLOAT>] [--max-holm-fwer-p <FLOAT>] [--require-positive-late-half] [--max-trailing-losing-windows <USIZE>] <STRESS_SPEC>";

#[derive(Debug, Clone)]
struct StressCliArgs {
    cohort: String,
    spec: PathBuf,
    markdown_out: Option<PathBuf>,
    json_out: Option<PathBuf>,
    strict_parity: bool,
    require_survival: bool,
    include_pair_rotation: bool,
    evaluate_promotion: bool,
    max_pbo: Option<f64>,
    pbo_embargo: Option<usize>,
    max_top_window_share: Option<f64>,
    max_top_symbol_share: Option<f64>,
    max_by_fdr_q: Option<f64>,
    max_holm_fwer_p: Option<f64>,
    require_positive_late_half: bool,
    max_trailing_losing_windows: Option<usize>,
}

fn parse_stress_cli_args(args: &[String]) -> Result<StressCliArgs> {
    let mut cohort: Option<String> = None;
    let mut spec: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut strict_parity = false;
    let mut require_survival = false;
    let mut include_pair_rotation = false;
    let mut evaluate_promotion = false;
    let mut max_pbo: Option<f64> = None;
    let mut pbo_embargo: Option<usize> = None;
    let mut max_top_window_share: Option<f64> = None;
    let mut max_top_symbol_share: Option<f64> = None;
    let mut max_by_fdr_q: Option<f64> = None;
    let mut max_holm_fwer_p: Option<f64> = None;
    let mut require_positive_late_half = false;
    let mut max_trailing_losing_windows: Option<usize> = None;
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
                .with_context(|| format!("--cohort requires a label; {STRESS_CLI_USAGE}"))?;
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
                .with_context(|| format!("--markdown-out requires a path; {STRESS_CLI_USAGE}"))?;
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
                .with_context(|| format!("--json-out requires a path; {STRESS_CLI_USAGE}"))?;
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
                .with_context(|| format!("--max-pbo requires a float; {STRESS_CLI_USAGE}"))?;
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
                format!("--pbo-embargo requires an integer; {STRESS_CLI_USAGE}")
            })?;
            pbo_embargo = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --pbo-embargo '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-top-window-share=") {
            ensure!(
                max_top_window_share.is_none(),
                "duplicate --max-top-window-share flag"
            );
            max_top_window_share = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-top-window-share '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-top-window-share" {
            ensure!(
                max_top_window_share.is_none(),
                "duplicate --max-top-window-share flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--max-top-window-share requires a float; {STRESS_CLI_USAGE}")
            })?;
            max_top_window_share = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-top-window-share '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-top-symbol-share=") {
            ensure!(
                max_top_symbol_share.is_none(),
                "duplicate --max-top-symbol-share flag"
            );
            max_top_symbol_share = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-top-symbol-share '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-top-symbol-share" {
            ensure!(
                max_top_symbol_share.is_none(),
                "duplicate --max-top-symbol-share flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--max-top-symbol-share requires a float; {STRESS_CLI_USAGE}")
            })?;
            max_top_symbol_share = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-top-symbol-share '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-by-fdr-q=") {
            ensure!(max_by_fdr_q.is_none(), "duplicate --max-by-fdr-q flag");
            max_by_fdr_q = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-by-fdr-q '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-by-fdr-q" {
            ensure!(max_by_fdr_q.is_none(), "duplicate --max-by-fdr-q flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--max-by-fdr-q requires a float; {STRESS_CLI_USAGE}"))?;
            max_by_fdr_q = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-by-fdr-q '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-holm-fwer-p=") {
            ensure!(
                max_holm_fwer_p.is_none(),
                "duplicate --max-holm-fwer-p flag"
            );
            max_holm_fwer_p = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-holm-fwer-p '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-holm-fwer-p" {
            ensure!(
                max_holm_fwer_p.is_none(),
                "duplicate --max-holm-fwer-p flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--max-holm-fwer-p requires a float; {STRESS_CLI_USAGE}")
            })?;
            max_holm_fwer_p = Some(
                raw.parse::<f64>()
                    .with_context(|| format!("invalid --max-holm-fwer-p '{raw}'"))?,
            );
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--max-trailing-losing-windows=") {
            ensure!(
                max_trailing_losing_windows.is_none(),
                "duplicate --max-trailing-losing-windows flag"
            );
            max_trailing_losing_windows = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --max-trailing-losing-windows '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--max-trailing-losing-windows" {
            ensure!(
                max_trailing_losing_windows.is_none(),
                "duplicate --max-trailing-losing-windows flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--max-trailing-losing-windows requires an integer; {STRESS_CLI_USAGE}")
            })?;
            max_trailing_losing_windows = Some(
                raw.parse::<usize>()
                    .with_context(|| format!("invalid --max-trailing-losing-windows '{raw}'"))?,
            );
            idx += 2;
        } else if arg == "--require-positive-late-half" {
            require_positive_late_half = true;
            idx += 1;
        } else if arg == "--strict-parity" {
            strict_parity = true;
            idx += 1;
        } else if arg == "--require-survival" {
            require_survival = true;
            idx += 1;
        } else if arg == "--include-pair-rotation" {
            include_pair_rotation = true;
            idx += 1;
        } else if arg == "--evaluate-promotion" {
            evaluate_promotion = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown basis-portfolio-stress flag '{arg}'; {STRESS_CLI_USAGE}");
        } else {
            ensure!(
                spec.is_none(),
                "unexpected extra positional argument '{arg}'; {STRESS_CLI_USAGE}"
            );
            spec = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let cohort = cohort.with_context(|| format!("missing --cohort; {STRESS_CLI_USAGE}"))?;
    let spec = spec.with_context(|| format!("missing STRESS_SPEC; {STRESS_CLI_USAGE}"))?;
    Ok(StressCliArgs {
        cohort,
        spec,
        markdown_out,
        json_out,
        strict_parity,
        require_survival,
        include_pair_rotation,
        evaluate_promotion,
        max_pbo,
        pbo_embargo,
        max_top_window_share,
        max_top_symbol_share,
        max_by_fdr_q,
        max_holm_fwer_p,
        require_positive_late_half,
        max_trailing_losing_windows,
    })
}

/// Execute `cross_venue basis-portfolio-stress --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--require-survival] [--include-pair-rotation]
/// [--evaluate-promotion] [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>]
/// [--max-top-window-share <FLOAT>] [--max-top-symbol-share <FLOAT>] <STRESS_SPEC>`.
pub fn run_portfolio_stress_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_stress_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("stress_spec_path", &parsed.spec)?;
    if let Some(md) = &parsed.markdown_out {
        validate_unsealed_path("markdown_out", md)?;
    }
    if let Some(js) = &parsed.json_out {
        validate_unsealed_path("json_out", js)?;
    }

    let env_trials = read_mcum_trials_env();
    let (report, max_min_trials) = run_walkforward_stress_from_spec_file_with_options(
        &parsed.cohort,
        &parsed.spec,
        parsed.include_pair_rotation,
        WalkForwardPromotionOverrides {
            evaluate_promotion: parsed.evaluate_promotion,
            max_pbo: parsed.max_pbo,
            pbo_embargo_windows: parsed.pbo_embargo,
            max_top_window_share: parsed.max_top_window_share,
            max_top_symbol_share: parsed.max_top_symbol_share,
            max_by_fdr_q: parsed.max_by_fdr_q,
            max_holm_fwer_p: parsed.max_holm_fwer_p,
            require_positive_late_half: parsed.require_positive_late_half,
            max_trailing_losing_windows: parsed.max_trailing_losing_windows,
        },
        env_trials,
        ParityTolerance::default(),
    )?;

    if parsed.strict_parity {
        ensure!(
            report.all_scenarios_parity_passed && report.all_scenarios_conservation_passed,
            "basis-portfolio-stress strict parity failed for cohort '{}' (all_scenarios_parity_passed={}, all_scenarios_conservation_passed={})",
            report.cohort_label,
            report.all_scenarios_parity_passed,
            report.all_scenarios_conservation_passed
        );
    }
    if parsed.require_survival {
        ensure!(
            report.survived_all_scenarios,
            "basis-portfolio-stress survival gate failed for cohort '{}' target arm '{}' (worst scenario '{}', equity={:+.4})",
            report.cohort_label,
            report.evaluated_target_arm,
            report.worst_scenario_label,
            report.worst_target_cum_equity_usd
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
            "# Portfolio Walk-Forward Stress Report — {}\n\n{}",
            report.cohort_label,
            report.summary_markdown()
        );
        write_artifact_file(md_path, &md, "markdown_out")?;
    }
    Ok(out_json)
}
