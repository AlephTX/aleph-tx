//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-walkforward`
//! (`Milestone 29A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`) across cohort labels, specs, manifests, and output artifact paths.

use super::super::ablation::ParityTolerance;
use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::promotion::WalkForwardPromotionOverrides;
use super::super::*;
use super::{WalkForwardReport, run_walkforward_from_spec_file_with_promotion_overrides};
use std::fmt::Write as _;

const WALKFORWARD_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-walkforward --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--evaluate-promotion] [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] [--max-top-window-share <FLOAT>] [--max-top-symbol-share <FLOAT>] [--max-by-fdr-q <FLOAT>] [--max-holm-fwer-p <FLOAT>] [--require-positive-late-half] [--max-trailing-losing-windows <USIZE>] [--max-fee-to-gross-edge-ratio <FLOAT>] [--min-net-edge-bps <FLOAT>] [--min-window-profit-factor <FLOAT>] [--max-delayed-miss-rate <FLOAT>] [--max-window-cvar95-loss-usd <FLOAT>] [--max-ulcer-index-usd <FLOAT>] [--max-drawdown-duration-windows <USIZE>] [--require-both-regimes-positive] [--max-regime-dominance-share <FLOAT>] <WALKFORWARD_SPEC>";

impl WalkForwardReport {
    /// Render a compact Markdown report containing both the per-window causal calibration audit
    /// and the cross-window aggregated arm scorecard (plus optional promotion & PBO audit tables).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Per-Window Causal Calibration Audit\n");
        let _ = writeln!(
            out,
            "| Window | Syms | CalibEnd(ms) | AlphaPSD | StressX | Tightened | Reduc(%) | Parity |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"
        );
        for w in &self.windows {
            let bind = &w.risk_cap_binding;
            let reduc_pct = if bind.static_sum_max_notional_usd > 0.0 {
                ((1.0 - bind.effective_sum_max_notional_usd / bind.static_sum_max_notional_usd)
                    * 100.0)
                    .clamp(0.0, 100.0)
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {:.4} | {:.2}x | {}/{} | {:.1}% | {} |",
                super::super::stability::sanitize_md_cell(&w.window_label),
                w.calibration.symbol_count,
                w.calibration.calibration_end_ms,
                w.calibration.psd_shrinkage_alpha,
                w.calibration.plan.vol_stress_multiplier,
                bind.tightened_notional_symbols,
                bind.total_symbols,
                reduc_pct,
                if w.ablation.all_parity_passed && w.ablation.all_conservation_passed {
                    "PASS"
                } else {
                    "FAIL"
                },
            );
        }
        let _ = writeln!(out, "\n## Cross-Window Walk-Forward Arm Scorecard\n");
        let _ = writeln!(
            out,
            "| Arm | Win+/N | CumEq(\\$) | dCumEq(\\$) | StitchDD(\\$) | WorstDD(\\$) | WorstWin(\\$) | AggBE(bp) | Orph | t-Stat | Parity |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"
        );
        for arm in &self.arms {
            let be_str = arm
                .aggregate_breakeven_extra_bps
                .map_or_else(|| "-".into(), |v| format!("{v:+.2}"));
            let t_str = arm
                .t_stat_window_equity
                .map_or_else(|| "-".into(), |v| format!("{v:+.2}"));
            let _ = writeln!(
                out,
                "| `{}` | {}/{} | {:+.4} | {:+.4} | {:.4} | {:.4} | {:+.4} | {} | {} | {} | {} |",
                super::super::stability::sanitize_md_cell(&arm.name),
                arm.positive_equity_windows,
                arm.window_count,
                arm.cumulative_terminal_equity_usd,
                arm.delta_cumulative_equity_vs_baseline_usd,
                arm.stitched_close_max_drawdown_usd,
                arm.worst_window_drawdown_usd,
                arm.worst_window_equity_usd,
                be_str,
                arm.total_single_leg_orphans,
                t_str,
                if arm.all_windows_parity_passed && arm.all_windows_conservation_passed {
                    "PASS"
                } else {
                    "FAIL"
                },
            );
        }
        if let Some(promo) = &self.promotion_audit {
            out.push_str(&promo.summary_markdown());
        }
        out
    }
}

#[derive(Debug, Clone)]
struct WalkForwardCliArgs {
    cohort: String,
    spec: PathBuf,
    markdown_out: Option<PathBuf>,
    json_out: Option<PathBuf>,
    strict_parity: bool,
    include_pair_rotation: bool,
    promotion_overrides: WalkForwardPromotionOverrides,
}

fn parse_walkforward_cli_args(args: &[String]) -> Result<WalkForwardCliArgs> {
    let mut cohort: Option<String> = None;
    let mut spec: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut strict_parity = false;
    let mut include_pair_rotation = false;
    let mut promotion_overrides = WalkForwardPromotionOverrides::default();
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
        } else if promotion_overrides.try_parse_cli_arg(args, &mut idx, WALKFORWARD_CLI_USAGE)? {
            // Consumed shared promotion-gate override flag.
        } else if arg == "--strict-parity" {
            strict_parity = true;
            idx += 1;
        } else if arg == "--include-pair-rotation" {
            include_pair_rotation = true;
            idx += 1;
        } else if arg == "--evaluate-promotion" {
            promotion_overrides.evaluate_promotion = true;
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
        promotion_overrides,
    })
}

/// Execute `cross_venue basis-portfolio-walkforward --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--evaluate-promotion]
/// [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] [--max-top-window-share <FLOAT>]
/// [--max-top-symbol-share <FLOAT>] [--max-fee-to-gross-edge-ratio <FLOAT>]
/// [--min-net-edge-bps <FLOAT>] [--min-window-profit-factor <FLOAT>]
/// [--max-delayed-miss-rate <FLOAT>] <WALKFORWARD_SPEC>` and attach `ALEPH_MCUM_TRIALS`.
pub fn run_portfolio_walkforward_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_walkforward_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("spec_path", &parsed.spec)?;
    if let Some(md) = &parsed.markdown_out {
        super::super::risk_verify::validate_canonical_output_path("markdown_out", md)?;
    }
    if let Some(js) = &parsed.json_out {
        super::super::risk_verify::validate_canonical_output_path("json_out", js)?;
    }

    let env_trials = read_mcum_trials_env();
    let (report, max_min_trials) = run_walkforward_from_spec_file_with_promotion_overrides(
        &parsed.cohort,
        &parsed.spec,
        parsed.include_pair_rotation,
        parsed.promotion_overrides,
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
            super::super::stability::sanitize_md_cell(&report.cohort_label),
            report.summary_markdown()
        );
        write_artifact_file(md_path, &md, "markdown_out")?;
    }
    Ok(out_json)
}
