//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-calibrate-risk`
//! (`Milestone 28A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`) across cohort labels, manifests, and `--json-out` artifact paths.

use super::super::ablation::guard::{validate_unsealed_identifier, validate_unsealed_path};
use super::super::io::{
    take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag, write_pretty_json_artifact,
};
use super::super::*;
use super::{
    BasisPortfolioRiskCalibrationConfig, calibrate_basis_portfolio_risk_from_manifest_file,
};

const CALIBRATE_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-calibrate-risk --cohort <LABEL> --total-cap-usd <USD> --min-symbol-cap-usd <USD> --max-symbol-cap-usd <USD> [--clip-fraction <F>] [--stress-rho-floor <F>] [--bucket-ms <MS>] [--min-samples <N>] [--min-sigma-bps <F>] [--calibration-end-ms <MS>] [--json-out <PATH>] <MANIFEST>";

#[derive(Debug, Clone)]
struct CalibrateCliArgs {
    cohort: String,
    manifest: PathBuf,
    json_out: Option<PathBuf>,
    config: BasisPortfolioRiskCalibrationConfig,
}

fn parse_calibrate_cli_args(args: &[String]) -> Result<CalibrateCliArgs> {
    let mut cohort: Option<String> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut total_cap_usd: Option<f64> = None;
    let mut min_symbol_cap_usd: Option<f64> = None;
    let mut max_symbol_cap_usd: Option<f64> = None;
    let mut clip_fraction: Option<f64> = None;
    let mut stress_rho_floor: Option<f64> = None;
    let mut bucket_ms: Option<u64> = None;
    let mut min_samples: Option<usize> = None;
    let mut min_sigma_bps: Option<f64> = None;
    let mut calibration_end_ms: Option<u64> = None;
    let mut idx = 0;

    while idx < args.len() {
        if take_opt_string_flag(
            &mut cohort,
            "--cohort",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
            false,
        )? || take_opt_parsed_flag(
            &mut total_cap_usd,
            "--total-cap-usd",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut min_symbol_cap_usd,
            "--min-symbol-cap-usd",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut max_symbol_cap_usd,
            "--max-symbol-cap-usd",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut clip_fraction,
            "--clip-fraction",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut stress_rho_floor,
            "--stress-rho-floor",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut bucket_ms,
            "--bucket-ms",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut min_samples,
            "--min-samples",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut min_sigma_bps,
            "--min-sigma-bps",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_parsed_flag(
            &mut calibration_end_ms,
            "--calibration-end-ms",
            "a value",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut json_out,
            "--json-out",
            args,
            &mut idx,
            CALIBRATE_CLI_USAGE,
        )? {
            continue;
        }
        let arg = args[idx].as_str();
        if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-calibrate-risk flag '{arg}'; {CALIBRATE_CLI_USAGE}"
            );
        }
        ensure!(
            manifest.is_none(),
            "unexpected extra positional argument '{arg}'; {CALIBRATE_CLI_USAGE}"
        );
        manifest = Some(PathBuf::from(arg));
        idx += 1;
    }

    let defaults = BasisPortfolioRiskCalibrationConfig::default();
    let cohort = cohort.with_context(|| format!("missing --cohort; {CALIBRATE_CLI_USAGE}"))?;
    let manifest = manifest.with_context(|| format!("missing MANIFEST; {CALIBRATE_CLI_USAGE}"))?;
    let total_cap_usd =
        total_cap_usd.with_context(|| format!("missing --total-cap-usd; {CALIBRATE_CLI_USAGE}"))?;
    let min_symbol_cap_usd = min_symbol_cap_usd
        .with_context(|| format!("missing --min-symbol-cap-usd; {CALIBRATE_CLI_USAGE}"))?;
    let max_symbol_cap_usd = max_symbol_cap_usd
        .with_context(|| format!("missing --max-symbol-cap-usd; {CALIBRATE_CLI_USAGE}"))?;

    Ok(CalibrateCliArgs {
        cohort,
        manifest,
        json_out,
        config: BasisPortfolioRiskCalibrationConfig {
            total_cap_usd,
            min_symbol_cap_usd,
            max_symbol_cap_usd,
            clip_fraction: clip_fraction.unwrap_or(defaults.clip_fraction),
            stress_rho_floor: stress_rho_floor.unwrap_or(defaults.stress_rho_floor),
            bucket_ms: bucket_ms.unwrap_or(defaults.bucket_ms),
            min_samples: min_samples.unwrap_or(defaults.min_samples),
            min_sigma_bps: min_sigma_bps.unwrap_or(defaults.min_sigma_bps),
            calibration_end_ms,
        },
    })
}

/// Execute `cross_venue basis-portfolio-calibrate-risk --cohort <LABEL> --total-cap-usd <USD>
/// --min-symbol-cap-usd <USD> --max-symbol-cap-usd <USD> [--clip-fraction <F>]
/// [--stress-rho-floor <F>] [--bucket-ms <MS>] [--min-samples <N>] [--min-sigma-bps <F>]
/// [--calibration-end-ms <MS>] [--json-out <PATH>] <MANIFEST>`.
pub fn run_portfolio_calibrate_risk_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_calibrate_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("manifest_path", &parsed.manifest)?;
    if let Some(js) = &parsed.json_out {
        validate_unsealed_path("json_out", js)?;
    }

    let report = calibrate_basis_portfolio_risk_from_manifest_file(
        &parsed.cohort,
        &parsed.manifest,
        &parsed.config,
    )?;
    let out_json = serde_json::to_value(&report)?;
    if let Some(js_path) = &parsed.json_out {
        write_pretty_json_artifact(js_path, &out_json, "json_out")?;
    }
    Ok(out_json)
}
