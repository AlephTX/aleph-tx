//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-audit-ledger`
//! (`Milestone 38B`). Strictly offline, fail-closed against tampered dossiers, replayed cohorts,
//! symlinked files/dirs, sealed holdouts (`W22`, `W28`, `W41–W46`), parity failures, and active
//! cross-cohort governance gate breaches.

use super::super::ablation::guard::write_artifact_file;
use super::super::io::{take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{LedgerAuditFileOptions, PromotionLedgerPolicy, audit_dossier_files_ledger};

const LEDGER_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-audit-ledger [--min-cohorts <USIZE>] [--min-retain-cohorts <USIZE>] [--min-retain-rate <FLOAT>] [--forbid-overlapping-windows] [--require-non-decreasing-trials] [--require-all-stress-survived] [--max-total-orphans <U64>] [--min-aggregate-equity-usd <FLOAT>] [--require-target-arm <ARM>] [--expected-dossier-sha256 <HEX64>...] [--json-out <PATH>] [--markdown-out <PATH>] <DOSSIER_JSON_1> [<DOSSIER_JSON_2> ...]";

#[derive(Debug, Clone)]
struct LedgerCliArgs {
    dossier_paths: Vec<PathBuf>,
    expected_dossier_sha256s: Vec<String>,
    policy: PromotionLedgerPolicy,
    json_out: Option<PathBuf>,
    markdown_out: Option<PathBuf>,
}

fn parse_ledger_cli_args(args: &[String]) -> Result<LedgerCliArgs> {
    let mut dossier_paths = Vec::new();
    let mut expected_dossier_sha256s = Vec::new();
    let mut policy = PromotionLedgerPolicy::default();
    let mut json_out: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if take_opt_path_flag(
            &mut json_out,
            "--json-out",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_cohorts,
            "--min-cohorts",
            "an integer",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_retain_cohorts,
            "--min-retain-cohorts",
            "an integer",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_retain_rate,
            "--min-retain-rate",
            "a float",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.max_total_orphans,
            "--max-total-orphans",
            "a u64",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_aggregate_equity_usd,
            "--min-aggregate-equity-usd",
            "a float",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut policy.required_target_arm,
            "--require-target-arm",
            "an arm name",
            args,
            &mut idx,
            LEDGER_CLI_USAGE,
            false,
        )? {
            continue;
        }
        if let Some(raw) = arg.strip_prefix("--dossier=") {
            ensure!(!raw.trim().is_empty(), "--dossier path cannot be empty");
            dossier_paths.push(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--dossier" {
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--dossier requires a path; {LEDGER_CLI_USAGE}"))?;
            ensure!(!raw.trim().is_empty(), "--dossier path cannot be empty");
            dossier_paths.push(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--expected-dossier-sha256=") {
            expected_dossier_sha256s.push(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-dossier-sha256" {
            let raw = args.get(idx + 1).with_context(|| {
                format!("--expected-dossier-sha256 requires a hex64 digest; {LEDGER_CLI_USAGE}")
            })?;
            expected_dossier_sha256s.push(raw.clone());
            idx += 2;
        } else if arg == "--forbid-overlapping-windows" {
            policy.forbid_overlapping_windows = true;
            idx += 1;
        } else if arg == "--require-non-decreasing-trials" {
            policy.require_non_decreasing_trials = true;
            idx += 1;
        } else if arg == "--require-all-stress-survived" {
            policy.require_all_stress_survived = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown basis-portfolio-audit-ledger flag '{arg}'; {LEDGER_CLI_USAGE}");
        } else {
            ensure!(!arg.trim().is_empty(), "dossier path cannot be empty");
            dossier_paths.push(PathBuf::from(arg));
            idx += 1;
        }
    }

    ensure!(
        !dossier_paths.is_empty(),
        "missing <DOSSIER_JSON> input(s); {LEDGER_CLI_USAGE}"
    );
    policy.validate()?;
    Ok(LedgerCliArgs {
        dossier_paths,
        expected_dossier_sha256s,
        policy,
        json_out,
        markdown_out,
    })
}

/// Execute `cross_venue basis-portfolio-audit-ledger [...] <DOSSIER_JSON_1> [...]` (`Milestone 38B`).
pub fn run_portfolio_audit_ledger_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_ledger_cli_args(args)?;
    if let Some(js) = &parsed.json_out {
        validate_canonical_output_path("json_out", js)?;
    }
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let report = audit_dossier_files_ledger(&LedgerAuditFileOptions {
        dossier_paths: &parsed.dossier_paths,
        expected_dossier_sha256s: &parsed.expected_dossier_sha256s,
        policy: parsed.policy.clone(),
    })?;

    if !report.all_cohorts_parity_passed
        || (parsed.policy.has_active_gates() && !report.all_gates_passed)
    {
        anyhow::bail!(
            "basis-portfolio-audit-ledger governance gate failed (cohorts={} retain={} reasons={:?})",
            report.cohort_count,
            report.retain_cohort_count,
            report.blocking_reasons
        );
    }

    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&report)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &report.summary_markdown(), "markdown_out")?;
    }
    Ok(serde_json::to_value(&report)?)
}
