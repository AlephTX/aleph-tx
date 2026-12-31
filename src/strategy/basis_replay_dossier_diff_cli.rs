//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-compare-dossiers`
//! (`Milestone 37B`). Strictly offline, fail-closed against tampered digests, unaligned inputs,
//! symlinked files/dirs, sealed holdouts (`W22`, `W28`, `W41–W46`), and active anti-regression
//! gate failures.

use super::super::ablation::guard::write_artifact_file;
use super::super::io::{take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{DossierCompareFileOptions, DossierComparisonPolicy, compare_dossier_files};

const COMPARE_DOSSIERS_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-compare-dossiers --champion <DOSSIER_JSON> --challenger <DOSSIER_JSON> [--expected-champion-sha256 <HEX64>] [--expected-challenger-sha256 <HEX64>] [--require-identical-inputs] [--require-challenger-retain] [--forbid-orphan-regression] [--min-equity-delta-usd <FLOAT>] [--max-drawdown-regression-usd <FLOAT>] [--min-prob-beat-champion <FLOAT>] [--bootstrap-samples <USIZE>] [--bootstrap-block-len <USIZE>] [--bootstrap-seed <U64>] [--json-out <PATH>] [--markdown-out <PATH>]";

#[derive(Debug, Clone)]
struct CompareDossiersCliArgs {
    champion_dossier_json: PathBuf,
    challenger_dossier_json: PathBuf,
    expected_champion_sha256: Option<String>,
    expected_challenger_sha256: Option<String>,
    policy: DossierComparisonPolicy,
    json_out: Option<PathBuf>,
    markdown_out: Option<PathBuf>,
}

fn parse_compare_dossiers_cli_args(args: &[String]) -> Result<CompareDossiersCliArgs> {
    let mut champion: Option<PathBuf> = None;
    let mut challenger: Option<PathBuf> = None;
    let mut expected_champ_sha: Option<String> = None;
    let mut expected_chal_sha: Option<String> = None;
    let mut policy = DossierComparisonPolicy::default();
    let mut bootstrap_samples: Option<usize> = None;
    let mut bootstrap_block_len: Option<usize> = None;
    let mut bootstrap_seed: Option<u64> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if take_opt_path_flag(
            &mut champion,
            "--champion",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut challenger,
            "--challenger",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut expected_champ_sha,
            "--expected-champion-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut expected_chal_sha,
            "--expected-challenger-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
            false,
        )? || take_opt_parsed_flag(
            &mut policy.min_equity_delta_usd,
            "--min-equity-delta-usd",
            "a float",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.max_drawdown_regression_usd,
            "--max-drawdown-regression-usd",
            "a float",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut policy.min_prob_beat_champion,
            "--min-prob-beat-champion",
            "a float",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut bootstrap_samples,
            "--bootstrap-samples",
            "an integer",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut bootstrap_block_len,
            "--bootstrap-block-len",
            "an integer",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut bootstrap_seed,
            "--bootstrap-seed",
            "an integer",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut json_out,
            "--json-out",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            COMPARE_DOSSIERS_CLI_USAGE,
        )? {
            continue;
        }
        if arg == "--require-identical-inputs" {
            policy.require_identical_inputs = true;
            idx += 1;
        } else if arg == "--require-challenger-retain" {
            policy.require_challenger_retain = true;
            idx += 1;
        } else if arg == "--forbid-orphan-regression" {
            policy.forbid_orphan_regression = true;
            idx += 1;
        } else {
            anyhow::bail!(
                "unexpected basis-portfolio-compare-dossiers argument '{arg}'; {COMPARE_DOSSIERS_CLI_USAGE}"
            );
        }
    }

    if let Some(b) = bootstrap_samples {
        policy.bootstrap_samples = b;
    }
    if let Some(l) = bootstrap_block_len {
        policy.bootstrap_block_len = l;
    }
    if let Some(s) = bootstrap_seed {
        policy.bootstrap_seed = s;
    }
    policy.validate()?;

    let champion_dossier_json =
        champion.with_context(|| format!("missing --champion; {COMPARE_DOSSIERS_CLI_USAGE}"))?;
    let challenger_dossier_json = challenger
        .with_context(|| format!("missing --challenger; {COMPARE_DOSSIERS_CLI_USAGE}"))?;
    Ok(CompareDossiersCliArgs {
        champion_dossier_json,
        challenger_dossier_json,
        expected_champion_sha256: expected_champ_sha,
        expected_challenger_sha256: expected_chal_sha,
        policy,
        json_out,
        markdown_out,
    })
}

/// Execute `cross_venue basis-portfolio-compare-dossiers --champion <DOSSIER_JSON> --challenger
/// <DOSSIER_JSON> [...]` (`Milestone 37B`).
pub fn run_portfolio_compare_dossiers_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_compare_dossiers_cli_args(args)?;
    if let Some(js) = &parsed.json_out {
        validate_canonical_output_path("json_out", js)?;
    }
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let report = compare_dossier_files(&DossierCompareFileOptions {
        champion_dossier_json: &parsed.champion_dossier_json,
        challenger_dossier_json: &parsed.challenger_dossier_json,
        expected_champion_sha256: parsed.expected_champion_sha256.as_deref(),
        expected_challenger_sha256: parsed.expected_challenger_sha256.as_deref(),
        policy: parsed.policy,
    })?;

    if parsed.policy.has_active_gates() && !report.all_gates_passed {
        anyhow::bail!(
            "basis-portfolio-compare-dossiers anti-regression gate failed (champion='{}' challenger='{}' reasons={:?})",
            report.champion_cohort_label,
            report.challenger_cohort_label,
            report.regression_reasons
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
