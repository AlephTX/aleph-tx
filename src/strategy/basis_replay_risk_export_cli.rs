//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-export-risk-caps`
//! (`Milestone 34B`). Strictly offline, fail-closed on non-`RETAIN` dossiers (unless
//! `--allow-non-retain`), tampered digests, symlinked files, and sealed holdout paths.

use super::super::dossier::{load_and_verify_dossier_with_options, validate_optional_sha256_hex};
use super::super::io::{take_opt_path_flag, take_opt_string_flag, write_pretty_json_artifact};
use super::super::*;
use super::export_verified_risk_cap_patch;

const EXPORT_RISK_CAPS_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-export-risk-caps [--expected-dossier-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--allow-non-retain] [--out <PATCH_JSON>] <DOSSIER_JSON>";

#[derive(Debug, Clone)]
struct ExportRiskCapsCliArgs {
    dossier_json: PathBuf,
    expected_dossier_sha256: Option<String>,
    expected_inputs_sha256: Option<String>,
    verify_spec_inputs: Option<PathBuf>,
    allow_non_retain: bool,
    out: Option<PathBuf>,
}

fn parse_export_risk_caps_cli_args(args: &[String]) -> Result<ExportRiskCapsCliArgs> {
    let mut dossier_json: Option<PathBuf> = None;
    let mut expected_dossier_sha256: Option<String> = None;
    let mut expected_inputs_sha256: Option<String> = None;
    let mut verify_spec_inputs: Option<PathBuf> = None;
    let mut allow_non_retain = false;
    let mut out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        if take_opt_string_flag(
            &mut expected_dossier_sha256,
            "--expected-dossier-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            EXPORT_RISK_CAPS_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut expected_inputs_sha256,
            "--expected-inputs-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            EXPORT_RISK_CAPS_CLI_USAGE,
            false,
        )? || take_opt_path_flag(
            &mut verify_spec_inputs,
            "--verify-spec-inputs",
            args,
            &mut idx,
            EXPORT_RISK_CAPS_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut out,
            "--out",
            args,
            &mut idx,
            EXPORT_RISK_CAPS_CLI_USAGE,
        )? {
            continue;
        }
        let arg = args[idx].as_str();
        if arg == "--allow-non-retain" {
            allow_non_retain = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-export-risk-caps flag '{arg}'; {EXPORT_RISK_CAPS_CLI_USAGE}"
            );
        } else {
            ensure!(
                dossier_json.is_none(),
                "unexpected extra positional argument '{arg}'; {EXPORT_RISK_CAPS_CLI_USAGE}"
            );
            dossier_json = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let dossier_json = dossier_json
        .with_context(|| format!("missing DOSSIER_JSON; {EXPORT_RISK_CAPS_CLI_USAGE}"))?;
    validate_optional_sha256_hex(
        "--expected-dossier-sha256",
        expected_dossier_sha256.as_deref(),
    )?;
    validate_optional_sha256_hex(
        "--expected-inputs-sha256",
        expected_inputs_sha256.as_deref(),
    )?;
    Ok(ExportRiskCapsCliArgs {
        dossier_json,
        expected_dossier_sha256,
        expected_inputs_sha256,
        verify_spec_inputs,
        allow_non_retain,
        out,
    })
}

/// Execute `cross_venue basis-portfolio-export-risk-caps [--expected-dossier-sha256 <HEX64>]
/// [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--allow-non-retain]
/// [--out <PATCH_JSON>] <DOSSIER_JSON>` (`Milestone 34B`).
pub fn run_portfolio_export_risk_caps_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_export_risk_caps_cli_args(args)?;
    if let Some(out_path) = &parsed.out {
        super::super::risk_verify::validate_canonical_output_path("out", out_path)?;
    }
    let (dossier, spec_inputs_reverified) = load_and_verify_dossier_with_options(
        &parsed.dossier_json,
        parsed.expected_dossier_sha256.as_deref(),
        parsed.expected_inputs_sha256.as_deref(),
        parsed.verify_spec_inputs.as_deref(),
    )?;
    let patch =
        export_verified_risk_cap_patch(&dossier, spec_inputs_reverified, parsed.allow_non_retain)?;
    let out_json = serde_json::to_value(&patch)?;
    if let Some(out_path) = &parsed.out {
        write_pretty_json_artifact(out_path, &patch, "out")?;
    }
    Ok(out_json)
}
