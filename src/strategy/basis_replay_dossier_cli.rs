//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-dossier`
//! (`Milestone 32A`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`), parity failures (`--strict-parity`), and non-`RETAIN` verdicts
//! (`--require-retain`).

use super::super::ablation::ParityTolerance;
use super::super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::super::promotion::{PromotionVerdict, WalkForwardPromotionOverrides};
use super::super::stress::WalkForwardStressSpec;
use super::super::*;
use super::verify::verify_dossier_matches_stress_spec;
use super::{
    WalkForwardPromotionDossier, collect_stress_spec_input_digests, compute_inputs_bundle_sha256,
    run_promotion_dossier_from_stress_spec_file, validate_optional_sha256_hex,
    verify_dossier_digest,
};

const DOSSIER_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-dossier --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--require-retain] [--include-pair-rotation] [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] [--max-top-window-share <FLOAT>] [--max-top-symbol-share <FLOAT>] [--max-by-fdr-q <FLOAT>] [--max-holm-fwer-p <FLOAT>] [--require-positive-late-half] [--max-trailing-losing-windows <USIZE>] <STRESS_SPEC>";
const VERIFY_DOSSIER_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-verify-dossier [--expected-dossier-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--require-retain] <DOSSIER_JSON>";
pub(in super::super) const MAX_DOSSIER_JSON_BYTES: u64 = 64 * 1024 * 1024;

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
    max_top_window_share: Option<f64>,
    max_top_symbol_share: Option<f64>,
    max_by_fdr_q: Option<f64>,
    max_holm_fwer_p: Option<f64>,
    require_positive_late_half: bool,
    max_trailing_losing_windows: Option<usize>,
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
                format!("--max-top-window-share requires a float; {DOSSIER_CLI_USAGE}")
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
                format!("--max-top-symbol-share requires a float; {DOSSIER_CLI_USAGE}")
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
                .with_context(|| format!("--max-by-fdr-q requires a float; {DOSSIER_CLI_USAGE}"))?;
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
                format!("--max-holm-fwer-p requires a float; {DOSSIER_CLI_USAGE}")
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
                format!("--max-trailing-losing-windows requires an integer; {DOSSIER_CLI_USAGE}")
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
        max_top_window_share,
        max_top_symbol_share,
        max_by_fdr_q,
        max_holm_fwer_p,
        require_positive_late_half,
        max_trailing_losing_windows,
    })
}

/// Execute `cross_venue basis-portfolio-dossier --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--require-retain] [--include-pair-rotation]
/// [--max-pbo <FLOAT>] [--pbo-embargo <USIZE>] [--max-top-window-share <FLOAT>]
/// [--max-top-symbol-share <FLOAT>] <STRESS_SPEC>`.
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
    let (dossier, _max_min_trials) = run_promotion_dossier_from_stress_spec_file(
        &parsed.cohort,
        &parsed.spec,
        parsed.include_pair_rotation,
        WalkForwardPromotionOverrides {
            evaluate_promotion: true,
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

    let out_json = serde_json::to_value(&dossier)?;
    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&dossier)?;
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

#[derive(Debug, Clone)]
struct VerifyDossierCliArgs {
    dossier_json: PathBuf,
    expected_dossier_sha256: Option<String>,
    expected_inputs_sha256: Option<String>,
    verify_spec_inputs: Option<PathBuf>,
    require_retain: bool,
}

fn parse_verify_dossier_cli_args(args: &[String]) -> Result<VerifyDossierCliArgs> {
    let mut dossier_json: Option<PathBuf> = None;
    let mut expected_dossier_sha256: Option<String> = None;
    let mut expected_inputs_sha256: Option<String> = None;
    let mut verify_spec_inputs: Option<PathBuf> = None;
    let mut require_retain = false;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--expected-dossier-sha256=") {
            ensure!(
                expected_dossier_sha256.is_none(),
                "duplicate --expected-dossier-sha256 flag"
            );
            expected_dossier_sha256 = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-dossier-sha256" {
            ensure!(
                expected_dossier_sha256.is_none(),
                "duplicate --expected-dossier-sha256 flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!(
                    "--expected-dossier-sha256 requires a hex64 digest; {VERIFY_DOSSIER_CLI_USAGE}"
                )
            })?;
            expected_dossier_sha256 = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--expected-inputs-sha256=") {
            ensure!(
                expected_inputs_sha256.is_none(),
                "duplicate --expected-inputs-sha256 flag"
            );
            expected_inputs_sha256 = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-inputs-sha256" {
            ensure!(
                expected_inputs_sha256.is_none(),
                "duplicate --expected-inputs-sha256 flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!(
                    "--expected-inputs-sha256 requires a hex64 digest; {VERIFY_DOSSIER_CLI_USAGE}"
                )
            })?;
            expected_inputs_sha256 = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--verify-spec-inputs=") {
            ensure!(
                verify_spec_inputs.is_none(),
                "duplicate --verify-spec-inputs flag"
            );
            ensure!(
                !raw.trim().is_empty(),
                "--verify-spec-inputs path cannot be empty"
            );
            verify_spec_inputs = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--verify-spec-inputs" {
            ensure!(
                verify_spec_inputs.is_none(),
                "duplicate --verify-spec-inputs flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--verify-spec-inputs requires a path; {VERIFY_DOSSIER_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--verify-spec-inputs path cannot be empty"
            );
            verify_spec_inputs = Some(PathBuf::from(raw));
            idx += 2;
        } else if arg == "--require-retain" {
            require_retain = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-verify-dossier flag '{arg}'; {VERIFY_DOSSIER_CLI_USAGE}"
            );
        } else {
            ensure!(
                dossier_json.is_none(),
                "unexpected extra positional argument '{arg}'; {VERIFY_DOSSIER_CLI_USAGE}"
            );
            dossier_json = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let dossier_json = dossier_json
        .with_context(|| format!("missing DOSSIER_JSON; {VERIFY_DOSSIER_CLI_USAGE}"))?;
    validate_optional_sha256_hex(
        "--expected-dossier-sha256",
        expected_dossier_sha256.as_deref(),
    )?;
    validate_optional_sha256_hex(
        "--expected-inputs-sha256",
        expected_inputs_sha256.as_deref(),
    )?;
    Ok(VerifyDossierCliArgs {
        dossier_json,
        expected_dossier_sha256,
        expected_inputs_sha256,
        verify_spec_inputs,
        require_retain,
    })
}

pub(in super::super) fn reject_symlink_and_check_regular_file(
    path: &Path,
    label: &str,
) -> Result<u64> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("stat {label} '{}'", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlinked {label} '{}'",
        path.display()
    );
    ensure!(
        meta.file_type().is_file(),
        "{label} '{}' is not a regular file",
        path.display()
    );
    Ok(meta.len())
}

/// Shared fail-closed loader + cryptographic/semantic dossier verifier used by both
/// `basis-portfolio-verify-dossier` and `basis-portfolio-export-risk-caps`.
pub(in super::super) fn load_and_verify_dossier_with_options(
    dossier_json: &Path,
    expected_dossier_sha256: Option<&str>,
    expected_inputs_sha256: Option<&str>,
    verify_spec_inputs: Option<&Path>,
) -> Result<(WalkForwardPromotionDossier, bool)> {
    validate_unsealed_path("dossier_json", dossier_json)?;
    validate_optional_sha256_hex("--expected-dossier-sha256", expected_dossier_sha256)?;
    validate_optional_sha256_hex("--expected-inputs-sha256", expected_inputs_sha256)?;
    let byte_len = reject_symlink_and_check_regular_file(dossier_json, "dossier_json")?;
    ensure!(
        byte_len <= MAX_DOSSIER_JSON_BYTES,
        "dossier_json '{}' exceeds maximum allowed size ({byte_len} > {MAX_DOSSIER_JSON_BYTES} bytes)",
        dossier_json.display()
    );

    let raw = fs::read_to_string(dossier_json)
        .with_context(|| format!("read dossier_json '{}'", dossier_json.display()))?;
    let dossier: WalkForwardPromotionDossier = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parse WalkForwardPromotionDossier '{}'",
            dossier_json.display()
        )
    })?;
    validate_unsealed_identifier("dossier.cohort_label", &dossier.cohort_label)?;
    verify_dossier_digest(&dossier)?;

    if let Some(exp) = expected_dossier_sha256 {
        let exp_norm = exp.trim().to_ascii_lowercase();
        ensure!(
            dossier.dossier_sha256 == exp_norm,
            "dossier_sha256 mismatch against --expected-dossier-sha256: expected={exp_norm} actual={}",
            dossier.dossier_sha256
        );
    }
    if let Some(exp) = expected_inputs_sha256 {
        let exp_norm = exp.trim().to_ascii_lowercase();
        ensure!(
            dossier.inputs_bundle_sha256 == exp_norm,
            "inputs_bundle_sha256 mismatch against --expected-inputs-sha256: expected={exp_norm} actual={}",
            dossier.inputs_bundle_sha256
        );
    }

    let mut spec_inputs_reverified = false;
    if let Some(spec_path) = verify_spec_inputs {
        validate_unsealed_path("verify_spec_inputs", spec_path)?;
        let spec_len = reject_symlink_and_check_regular_file(spec_path, "verify_spec_inputs")?;
        ensure!(
            spec_len <= MAX_DOSSIER_JSON_BYTES,
            "verify_spec_inputs '{}' exceeds maximum allowed size ({spec_len} > {MAX_DOSSIER_JSON_BYTES} bytes)",
            spec_path.display()
        );
        let raw_spec = fs::read_to_string(spec_path)
            .with_context(|| format!("read verify_spec_inputs '{}'", spec_path.display()))?;
        let spec: WalkForwardStressSpec = serde_json::from_str(&raw_spec)
            .with_context(|| format!("parse WalkForwardStressSpec '{}'", spec_path.display()))?;
        spec.validate()?;
        let live_digests =
            collect_stress_spec_input_digests(&dossier.cohort_label, spec_path, &spec)?;
        let live_bundle_sha = compute_inputs_bundle_sha256(&live_digests);
        ensure!(
            live_digests == dossier.input_digests
                && live_bundle_sha == dossier.inputs_bundle_sha256,
            "on-disk inputs for '{}' diverge from dossier provenance (dossier_bundle={} live_bundle={live_bundle_sha})",
            spec_path.display(),
            dossier.inputs_bundle_sha256
        );
        verify_dossier_matches_stress_spec(&dossier, spec_path, &spec)?;
        spec_inputs_reverified = true;
    }
    Ok((dossier, spec_inputs_reverified))
}

/// Execute `cross_venue basis-portfolio-verify-dossier [--expected-dossier-sha256 <HEX64>]
/// [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--require-retain]
/// <DOSSIER_JSON>` (`Milestone 33B`).
pub fn run_portfolio_verify_dossier_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_verify_dossier_cli_args(args)?;
    let (dossier, spec_inputs_reverified) = load_and_verify_dossier_with_options(
        &parsed.dossier_json,
        parsed.expected_dossier_sha256.as_deref(),
        parsed.expected_inputs_sha256.as_deref(),
        parsed.verify_spec_inputs.as_deref(),
    )?;

    if parsed.require_retain {
        ensure!(
            dossier.joint_verdict == PromotionVerdict::Retain,
            "basis-portfolio-verify-dossier --require-retain failed for cohort '{}' target '{}' (joint_verdict={}, blocking_reasons={:?})",
            dossier.cohort_label,
            dossier.evaluated_target_arm,
            dossier.joint_verdict.as_str(),
            dossier.blocking_reasons
        );
    }

    Ok(serde_json::json!({
        "verified": true,
        "schema_version": dossier.schema_version,
        "cohort_label": dossier.cohort_label,
        "evaluated_target_arm": dossier.evaluated_target_arm,
        "joint_verdict": dossier.joint_verdict.as_str(),
        "baseline_verdict": dossier.baseline_verdict.as_str(),
        "stress_survived_all": dossier.stress_survived_all,
        "effective_trials_count": dossier.effective_trials_count,
        "dossier_sha256": dossier.dossier_sha256,
        "inputs_bundle_sha256": dossier.inputs_bundle_sha256,
        "input_files_verified": dossier.input_digests.len(),
        "spec_inputs_reverified": spec_inputs_reverified,
    }))
}
