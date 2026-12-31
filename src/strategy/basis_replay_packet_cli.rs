//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-verify-packet`
//! (`Milestone 39B`). Strictly offline, fail-closed against tampered artifacts, mix-and-match
//! cross-binding mismatches, symlinks, sealed holdouts (`W22`, `W28`, `W41–W46`), and readiness
//! gate failures (`--require-ready`, `--require-all-three`).

use super::super::ablation::guard::write_artifact_file;
use super::super::io::{take_opt_path_flag, take_opt_string_flag, write_pretty_json_artifact};
use super::super::risk_verify::validate_canonical_output_path;
use super::super::*;
use super::{ReleasePacketFileOptions, audit_release_packet_files};

const VERIFY_PACKET_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-verify-packet [--bundle <BUNDLE_JSON>] [--comparison <COMPARISON_JSON>] [--ledger <LEDGER_JSON>] [--expected-bundle-sha256 <HEX64>] [--expected-comparison-sha256 <HEX64>] [--expected-ledger-sha256 <HEX64>] [--require-all-three] [--require-ready] [--json-out <PATH>] [--markdown-out <PATH>]";

#[derive(Debug, Clone, Default)]
struct VerifyPacketCliArgs {
    bundle_json: Option<PathBuf>,
    comparison_json: Option<PathBuf>,
    ledger_json: Option<PathBuf>,
    expected_bundle_sha256: Option<String>,
    expected_comparison_sha256: Option<String>,
    expected_ledger_sha256: Option<String>,
    require_all_three: bool,
    require_ready: bool,
    json_out: Option<PathBuf>,
    markdown_out: Option<PathBuf>,
}

fn parse_verify_packet_cli_args(args: &[String]) -> Result<VerifyPacketCliArgs> {
    let mut parsed = VerifyPacketCliArgs::default();
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if take_opt_path_flag(
            &mut parsed.bundle_json,
            "--bundle",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut parsed.comparison_json,
            "--comparison",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut parsed.ledger_json,
            "--ledger",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut parsed.json_out,
            "--json-out",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
        )? || take_opt_path_flag(
            &mut parsed.markdown_out,
            "--markdown-out",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
        )? || take_opt_string_flag(
            &mut parsed.expected_bundle_sha256,
            "--expected-bundle-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut parsed.expected_comparison_sha256,
            "--expected-comparison-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
            false,
        )? || take_opt_string_flag(
            &mut parsed.expected_ledger_sha256,
            "--expected-ledger-sha256",
            "a hex64 digest",
            args,
            &mut idx,
            VERIFY_PACKET_CLI_USAGE,
            false,
        )? {
            continue;
        }
        if arg == "--require-all-three" {
            parsed.require_all_three = true;
            idx += 1;
        } else if arg == "--require-ready" {
            parsed.require_ready = true;
            idx += 1;
        } else {
            anyhow::bail!(
                "unexpected basis-portfolio-verify-packet argument '{arg}'; {VERIFY_PACKET_CLI_USAGE}"
            );
        }
    }

    ensure!(
        parsed.bundle_json.is_some()
            || parsed.comparison_json.is_some()
            || parsed.ledger_json.is_some(),
        "missing governance artifact input (--bundle, --comparison, or --ledger); {VERIFY_PACKET_CLI_USAGE}"
    );
    Ok(parsed)
}

/// Execute `cross_venue basis-portfolio-verify-packet [...]` (`Milestone 39B`).
pub fn run_portfolio_verify_packet_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_verify_packet_cli_args(args)?;
    if let Some(js) = &parsed.json_out {
        validate_canonical_output_path("json_out", js)?;
    }
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }

    let report = audit_release_packet_files(&ReleasePacketFileOptions {
        bundle_json: parsed.bundle_json.as_deref(),
        comparison_json: parsed.comparison_json.as_deref(),
        ledger_json: parsed.ledger_json.as_deref(),
        expected_bundle_sha256: parsed.expected_bundle_sha256.as_deref(),
        expected_comparison_sha256: parsed.expected_comparison_sha256.as_deref(),
        expected_ledger_sha256: parsed.expected_ledger_sha256.as_deref(),
        require_all_three: parsed.require_all_three,
    })?;

    if !report.all_cross_bindings_ok {
        anyhow::bail!(
            "basis-portfolio-verify-packet cross-artifact binding failed: {:?}",
            report.cross_binding_failures
        );
    }
    if parsed.require_all_three
        && (report.bundle.is_none() || report.comparison.is_none() || report.ledger.is_none())
    {
        anyhow::bail!(
            "basis-portfolio-verify-packet --require-all-three failed: {:?}",
            report.blocking_reasons
        );
    }
    if parsed.require_ready && !report.packet_ready_for_human_signoff {
        anyhow::bail!(
            "basis-portfolio-verify-packet --require-ready failed: {:?}",
            report.blocking_reasons
        );
    }

    if let Some(js_path) = &parsed.json_out {
        write_pretty_json_artifact(js_path, &report, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &report.summary_markdown(), "markdown_out")?;
    }
    Ok(serde_json::to_value(&report)?)
}
