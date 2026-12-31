//! Offline CLI argument parser & runner for `cross_venue basis-portfolio-ablation`
//! (`Milestone 26B`). Strictly offline, fail-closed against sealed holdouts
//! (`W22`, `W28`, `W41–W46`) across cohort labels, manifests, and output artifact paths.

use super::super::*;
use super::guard::{
    validate_unsealed_identifier, validate_unsealed_manifest, validate_unsealed_path,
};
use super::{
    ParityTolerance, append_risk_cap_plan_ablation_arms, default_m19_m25_ablation_arms,
    default_m19_m26_ablation_arms, run_ablation_matrix_from_manifest_file,
};
use crate::strategy::basis_funding_ranking::ImminentFundingExitConfig;
use crate::strategy::basis_rotation::CapRotationConfig;

const ABLATION_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-ablation --cohort <LABEL> [--markdown-out <PATH>] [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--ablate-risk-cap-plan] <MANIFEST>";

#[derive(Debug, Clone)]
struct AblationCliArgs {
    cohort: String,
    manifest: PathBuf,
    markdown_out: Option<PathBuf>,
    json_out: Option<PathBuf>,
    strict_parity: bool,
    include_pair_rotation: bool,
    ablate_risk_cap_plan: bool,
}

fn parse_ablation_cli_args(args: &[String]) -> Result<AblationCliArgs> {
    let mut cohort: Option<String> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut markdown_out: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;
    let mut strict_parity = false;
    let mut include_pair_rotation = false;
    let mut ablate_risk_cap_plan = false;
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
                .with_context(|| format!("--cohort requires a label; {ABLATION_CLI_USAGE}"))?;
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
                .with_context(|| format!("--markdown-out requires a path; {ABLATION_CLI_USAGE}"))?;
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
                .with_context(|| format!("--json-out requires a path; {ABLATION_CLI_USAGE}"))?;
            ensure!(!raw.trim().is_empty(), "--json-out path cannot be empty");
            json_out = Some(PathBuf::from(raw));
            idx += 2;
        } else if arg == "--strict-parity" {
            strict_parity = true;
            idx += 1;
        } else if arg == "--include-pair-rotation" {
            include_pair_rotation = true;
            idx += 1;
        } else if arg == "--ablate-risk-cap-plan" {
            ablate_risk_cap_plan = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown basis-portfolio-ablation flag '{arg}'; {ABLATION_CLI_USAGE}");
        } else {
            ensure!(
                manifest.is_none(),
                "unexpected extra positional argument '{arg}'; {ABLATION_CLI_USAGE}"
            );
            manifest = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let cohort = cohort.with_context(|| format!("missing --cohort; {ABLATION_CLI_USAGE}"))?;
    let manifest = manifest.with_context(|| format!("missing MANIFEST; {ABLATION_CLI_USAGE}"))?;
    Ok(AblationCliArgs {
        cohort,
        manifest,
        markdown_out,
        json_out,
        strict_parity,
        include_pair_rotation,
        ablate_risk_cap_plan,
    })
}

fn write_artifact_file(path: &Path, content: &str, label: &str) -> Result<()> {
    ensure!(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "refusing to write {label} through symlink '{}'",
        path.display()
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {label} '{}'", path.display()))?;
        let canon_parent = fs::canonicalize(parent)
            .with_context(|| format!("canonicalize {label} parent '{}'", parent.display()))?;
        validate_unsealed_path(label, &canon_parent)?;
        if let Some(leaf) = path.file_name() {
            validate_unsealed_path(label, &canon_parent.join(leaf))?;
        }
    }
    validate_unsealed_path(label, path)?;
    ensure!(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "refusing to write {label} through symlink '{}'",
        path.display()
    );
    fs::write(path, content).with_context(|| format!("write {label} '{}'", path.display()))
}

/// Execute `cross_venue basis-portfolio-ablation --cohort <LABEL> [--markdown-out <PATH>]
/// [--json-out <PATH>] [--strict-parity] [--include-pair-rotation] [--ablate-risk-cap-plan]
/// <MANIFEST>` and apply `ALEPH_MCUM_TRIALS`.
pub fn run_portfolio_ablation_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_ablation_cli_args(args)?;
    validate_unsealed_identifier("cohort_label", &parsed.cohort)?;
    validate_unsealed_path("manifest_path", &parsed.manifest)?;
    if let Some(md) = &parsed.markdown_out {
        validate_unsealed_path("markdown_out", md)?;
    }
    if let Some(js) = &parsed.json_out {
        validate_unsealed_path("json_out", js)?;
    }
    ensure!(
        parsed.manifest.is_file(),
        "portfolio manifest '{}' does not exist or is not a file",
        parsed.manifest.display()
    );
    let raw_manifest = fs::read_to_string(&parsed.manifest)
        .with_context(|| format!("read portfolio manifest '{}'", parsed.manifest.display()))?;
    let base_manifest: PortfolioReplayManifest =
        serde_json::from_str(&raw_manifest).with_context(|| {
            format!(
                "parse PortfolioReplayManifest '{}'",
                parsed.manifest.display()
            )
        })?;
    base_manifest.validate()?;
    let base_dir = parsed.manifest.parent();
    validate_unsealed_manifest(&parsed.cohort, &base_manifest, base_dir)?;

    let mut base_rot = base_manifest.cap_rotation;
    if base_rot.min_net_rotation_gain_bps <= 0.0 {
        base_rot.min_net_rotation_gain_bps = CapRotationConfig::default().min_net_rotation_gain_bps;
    }
    let mut base_imminent = ImminentFundingExitConfig::default();
    if let Some(first) = base_manifest.entries.first() {
        let cfg_path = resolve_manifest_path(base_dir, &first.config_path);
        if cfg_path.is_file()
            && let Ok(raw_cfg) = fs::read_to_string(&cfg_path)
            && let Ok(cfg) = serde_json::from_str::<BasisReplayConfig>(&raw_cfg)
        {
            let cand = cfg.core.funding_settlement.imminent_exit;
            if cand.horizon_ms > 0 && cand.min_adverse_funding_bps > 0.0 {
                base_imminent = cand;
            }
        }
    }

    let use_m26_arms = parsed.include_pair_rotation || base_rot.max_incumbents_per_rotation >= 2;
    let mut arms = if use_m26_arms {
        default_m19_m26_ablation_arms(base_manifest.funding_carry_ranking, base_imminent, base_rot)
    } else {
        default_m19_m25_ablation_arms(base_manifest.funding_carry_ranking, base_imminent, base_rot)
    };
    if parsed.ablate_risk_cap_plan {
        let plan = base_manifest.risk_cap_plan.as_ref().with_context(
            || "--ablate-risk-cap-plan requires manifest.risk_cap_plan to be configured",
        )?;
        append_risk_cap_plan_ablation_arms(&mut arms, plan);
    }

    let report = run_ablation_matrix_from_manifest_file(
        &parsed.cohort,
        &parsed.manifest,
        &arms,
        ParityTolerance::default(),
    )?;

    if parsed.strict_parity {
        ensure!(
            report.all_parity_passed && report.all_conservation_passed,
            "basis-portfolio-ablation strict parity failed for cohort '{}' (all_parity_passed={}, all_conservation_passed={})",
            report.cohort_label,
            report.all_parity_passed,
            report.all_conservation_passed
        );
    }

    let out_json = attach_mcum_trials_json(
        serde_json::to_value(&report)?,
        effective_mcum_trials(read_mcum_trials_env(), base_manifest.min_m_cum_trials),
    );
    if let Some(js_path) = &parsed.json_out {
        let mut pretty = serde_json::to_string_pretty(&out_json)?;
        pretty.push('\n');
        write_artifact_file(js_path, &pretty, "json_out")?;
    }
    if let Some(md_path) = &parsed.markdown_out {
        let md = format!(
            "# Portfolio Ablation Matrix — {}\n\n{}",
            report.cohort_label,
            report.summary_markdown()
        );
        write_artifact_file(md_path, &md, "markdown_out")?;
    }
    Ok(out_json)
}
