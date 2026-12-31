//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-calibrate-risk`
//! (`Milestone 28A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`) across cohort labels, manifests, and `--json-out` artifact paths.

use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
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

fn parse_flag_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
) -> Result<Option<&'a str>> {
    let arg = args[*idx].as_str();
    if let Some(raw) = arg.strip_prefix(&format!("{flag}=")) {
        *idx += 1;
        return Ok(Some(raw));
    }
    if arg == flag {
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a value; {CALIBRATE_CLI_USAGE}"))?;
        *idx += 2;
        return Ok(Some(raw.as_str()));
    }
    Ok(None)
}

fn parse_f64_flag(slot: &mut Option<f64>, raw: &str, flag: &str) -> Result<()> {
    ensure!(slot.is_none(), "duplicate {flag} flag");
    let v: f64 = raw
        .parse()
        .with_context(|| format!("invalid {flag} value '{raw}'; {CALIBRATE_CLI_USAGE}"))?;
    *slot = Some(v);
    Ok(())
}

fn parse_u64_flag(slot: &mut Option<u64>, raw: &str, flag: &str) -> Result<()> {
    ensure!(slot.is_none(), "duplicate {flag} flag");
    let v: u64 = raw
        .parse()
        .with_context(|| format!("invalid {flag} value '{raw}'; {CALIBRATE_CLI_USAGE}"))?;
    *slot = Some(v);
    Ok(())
}

fn parse_usize_flag(slot: &mut Option<usize>, raw: &str, flag: &str) -> Result<()> {
    ensure!(slot.is_none(), "duplicate {flag} flag");
    let v: usize = raw
        .parse()
        .with_context(|| format!("invalid {flag} value '{raw}'; {CALIBRATE_CLI_USAGE}"))?;
    *slot = Some(v);
    Ok(())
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
        if let Some(raw) = parse_flag_value(args, &mut idx, "--cohort")? {
            ensure!(cohort.is_none(), "duplicate --cohort flag");
            cohort = Some(raw.to_owned());
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--total-cap-usd")? {
            parse_f64_flag(&mut total_cap_usd, raw, "--total-cap-usd")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--min-symbol-cap-usd")? {
            parse_f64_flag(&mut min_symbol_cap_usd, raw, "--min-symbol-cap-usd")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--max-symbol-cap-usd")? {
            parse_f64_flag(&mut max_symbol_cap_usd, raw, "--max-symbol-cap-usd")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--clip-fraction")? {
            parse_f64_flag(&mut clip_fraction, raw, "--clip-fraction")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--stress-rho-floor")? {
            parse_f64_flag(&mut stress_rho_floor, raw, "--stress-rho-floor")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--bucket-ms")? {
            parse_u64_flag(&mut bucket_ms, raw, "--bucket-ms")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--min-samples")? {
            parse_usize_flag(&mut min_samples, raw, "--min-samples")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--min-sigma-bps")? {
            parse_f64_flag(&mut min_sigma_bps, raw, "--min-sigma-bps")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--calibration-end-ms")? {
            parse_u64_flag(&mut calibration_end_ms, raw, "--calibration-end-ms")?;
        } else if let Some(raw) = parse_flag_value(args, &mut idx, "--json-out")? {
            ensure!(json_out.is_none(), "duplicate --json-out flag");
            ensure!(!raw.trim().is_empty(), "--json-out path cannot be empty");
            json_out = Some(PathBuf::from(raw));
        } else {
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
        let mut pretty = serde_json::to_string_pretty(&out_json)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    Ok(out_json)
}
