//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-audit-bundle`
//! (`Milestone 36B`). Strictly offline, fail-closed against tampered digests, stale trial counts,
//! symlinked files/dirs, and sealed holdout paths (`W22`, `W28`, `W41–W46`).

use super::super::ablation::guard::write_artifact_file;
use super::super::io::{take_opt_parsed_flag, take_opt_path_flag, take_opt_string_flag};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{BundleAuditOptions, audit_offline_promotion_bundle};

const AUDIT_BUNDLE_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-audit-bundle --dossier <DOSSIER_JSON> --risk-patch <PATCH_JSON> [--verify-spec-inputs <STRESS_SPEC>] [--preview-manifest <MANIFEST_JSON>] [--use-conservative-envelope] [--expected-dossier-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--expected-patch-sha256 <HEX64>] [--min-trials <U64>] [--require-retain] [--json-out <PATH>] [--markdown-out <PATH>]";

#[derive(Debug, Clone)]
struct AuditBundleCliArgs {
    dossier_json: PathBuf,
    risk_patch_json: PathBuf,
    verify_spec_inputs: Option<PathBuf>,
    preview_manifest: Option<PathBuf>,
    use_conservative_envelope: bool,
    expected_dossier_sha256: Option<String>,
    expected_inputs_sha256: Option<String>,
    expected_patch_sha256: Option<String>,
    min_trials: Option<u64>,
    require_retain: bool,
    json_out: Option<PathBuf>,
    markdown_out: Option<PathBuf>,
}

fn parse_audit_bundle_cli_args(args: &[String]) -> Result<AuditBundleCliArgs> {
    let mut dossier_json: Option<PathBuf> = None;
    let mut risk_patch_json: Option<PathBuf> = None;
    let mut verify_spec_inputs: Option<PathBuf> = None;
    let mut preview_manifest: Option<PathBuf> = None;
    let mut use_conservative_envelope = false;
    let mut expected_dossier_sha256: Option<String> = None;
    let mut expected_inputs_sha256: Option<String> = None;
    let mut expected_patch_sha256: Option<String> = None;
    let mut min_trials: Option<u64> = None;
    let mut require_retain = false;
    let mut json_out: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if take_opt_path_flag(
            &mut dossier_json,
            "--dossier",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut risk_patch_json,
            "--risk-patch",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut verify_spec_inputs,
            "--verify-spec-inputs",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut preview_manifest,
            "--preview-manifest",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut expected_dossier_sha256,
            "--expected-dossier-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut expected_inputs_sha256,
            "--expected-inputs-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut expected_patch_sha256,
            "--expected-patch-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
            false,
        )? || take_opt_parsed_flag(
            &mut min_trials,
            "--min-trials",
            "an integer",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut json_out,
            "--json-out",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            AUDIT_BUNDLE_CLI_USAGE,
        )? {
            continue;
        }
        if arg == "--use-conservative-envelope" {
            use_conservative_envelope = true;
            idx += 1;
        } else if arg == "--require-retain" {
            require_retain = true;
            idx += 1;
        } else {
            anyhow::bail!(
                "unexpected basis-portfolio-audit-bundle argument '{arg}'; {AUDIT_BUNDLE_CLI_USAGE}"
            );
        }
    }

    let dossier_json =
        dossier_json.with_context(|| format!("missing --dossier; {AUDIT_BUNDLE_CLI_USAGE}"))?;
    let risk_patch_json = risk_patch_json
        .with_context(|| format!("missing --risk-patch; {AUDIT_BUNDLE_CLI_USAGE}"))?;
    Ok(AuditBundleCliArgs {
        dossier_json,
        risk_patch_json,
        verify_spec_inputs,
        preview_manifest,
        use_conservative_envelope,
        expected_dossier_sha256,
        expected_inputs_sha256,
        expected_patch_sha256,
        min_trials,
        require_retain,
        json_out,
        markdown_out,
    })
}

/// Execute `cross_venue basis-portfolio-audit-bundle --dossier <DOSSIER_JSON> --risk-patch
/// <PATCH_JSON> [...]` (`Milestone 36B`).
pub fn run_portfolio_audit_bundle_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_audit_bundle_cli_args(args)?;
    if let Some(js) = &parsed.json_out {
        validate_canonical_output_path("json_out", js)?;
    }
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let report = audit_offline_promotion_bundle(&BundleAuditOptions {
        dossier_json: &parsed.dossier_json,
        risk_patch_json: &parsed.risk_patch_json,
        verify_spec_inputs: parsed.verify_spec_inputs.as_deref(),
        preview_manifest: parsed.preview_manifest.as_deref(),
        use_conservative_envelope: parsed.use_conservative_envelope,
        expected_dossier_sha256: parsed.expected_dossier_sha256.as_deref(),
        expected_inputs_sha256: parsed.expected_inputs_sha256.as_deref(),
        expected_patch_sha256: parsed.expected_patch_sha256.as_deref(),
        min_trials: parsed.min_trials,
        require_retain: parsed.require_retain,
    })?;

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
