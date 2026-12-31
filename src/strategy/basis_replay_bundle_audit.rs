//! Atomic offline promotion bundle auditor (`Milestone 36B`).
//!
//! Verifies a [`WalkForwardPromotionDossier`] and its exported [`VerifiedRiskCapPatch`] together
//! in a single fail-closed pass: cryptographic digests, bit-identical patch reproduction from the
//! dossier, optional on-disk [`WalkForwardStressSpec`] input provenance corroboration, cumulative
//! trial-budget floor (`--min-trials`), optional strictly read-only tighten-only manifest clamping
//! preview, and a tamper-evident [`OfflinePromotionBundleAuditReport`] (`live_authorized: false`).

use super::ablation::guard::{validate_unsealed_identifier, write_artifact_file};
use super::dossier::{
    hex_lower, load_and_verify_dossier_with_options, stabilize_json_value_floats,
    validate_optional_sha256_hex,
};
use super::efficiency::ArmExecutionEfficiencyAudit;
use super::promotion::PromotionVerdict;
use super::risk_verify::{
    RiskCapDryRunPreview, load_and_verify_risk_cap_patch_file,
    preview_risk_cap_patch_on_manifest_file, validate_canonical_output_path,
    verify_patch_against_dossier,
};
use super::stability::{ArmChronologicalStabilityAudit, sanitize_md_cell};
use super::*;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Schema version tag embedded in every serialized [`OfflinePromotionBundleAuditReport`].
pub const PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION: &str = "alephtx_promotion_bundle_audit_v1";

const AUDIT_BUNDLE_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-audit-bundle --dossier <DOSSIER_JSON> --risk-patch <PATCH_JSON> [--verify-spec-inputs <STRESS_SPEC>] [--preview-manifest <MANIFEST_JSON>] [--use-conservative-envelope] [--expected-dossier-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--expected-patch-sha256 <HEX64>] [--min-trials <U64>] [--require-retain] [--json-out <PATH>] [--markdown-out <PATH>]";

/// Tamper-evident, strictly offline readiness audit unifying a verified
/// [`WalkForwardPromotionDossier`] and its bit-identical [`VerifiedRiskCapPatch`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflinePromotionBundleAuditReport {
    pub schema_version: String,
    /// Permanently `false` (strictly offline review receipt; never authorizes live execution).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    /// `true` iff every cryptographic, provenance, trial-floor, `RETAIN`, stress-survival, and
    /// calibrated risk-cap binding gate passed (still strictly offline).
    pub ready_for_human_signoff: bool,
    pub cohort_label: String,
    pub evaluated_target_arm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_calibrated_arm: Option<String>,
    pub joint_verdict: PromotionVerdict,
    pub baseline_verdict: PromotionVerdict,
    pub promotion_status: String,
    pub stress_survived_all: bool,
    pub all_scenarios_parity_passed: bool,
    pub all_scenarios_conservation_passed: bool,
    pub symbols_consistent_across_all_windows: bool,
    pub window_count: usize,
    pub scenario_count: usize,
    pub effective_trials_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m_cum_trials_applied: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trials_required: Option<u64>,
    pub trials_floor_satisfied: bool,
    pub dossier_sha256: String,
    pub inputs_bundle_sha256: String,
    pub patch_sha256: String,
    pub spec_inputs_reverified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_arm_stability: Option<ArmChronologicalStabilityAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_arm_efficiency: Option<ArmExecutionEfficiencyAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run_preview: Option<RiskCapDryRunPreview>,
    pub blocking_reasons: Vec<String>,
    pub bundle_audit_sha256: String,
}

fn compute_canonical_bundle_audit_sha256(
    report: &OfflinePromotionBundleAuditReport,
) -> Result<String> {
    let mut canonical = report.clone();
    canonical.bundle_audit_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical bundle audit")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn stabilize_bundle_audit_json_roundtrip(
    report: &mut OfflinePromotionBundleAuditReport,
) -> Result<()> {
    let mut val =
        serde_json::to_value(&*report).context("serialize bundle audit for stabilization")?;
    stabilize_json_value_floats(&mut val);
    *report = serde_json::from_value(val).context("deserialize stabilized bundle audit")?;
    let bytes = serde_json::to_vec(&*report).context("re-serialize stabilized bundle audit")?;
    let reparsed: OfflinePromotionBundleAuditReport =
        serde_json::from_slice(&bytes).context("re-parse stabilized bundle audit")?;
    ensure!(
        reparsed == *report,
        "bundle audit failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

/// Cryptographically and semantically verify a serialized [`OfflinePromotionBundleAuditReport`].
pub fn verify_bundle_audit_digest(report: &OfflinePromotionBundleAuditReport) -> Result<()> {
    ensure!(
        report.schema_version == PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION,
        "unsupported bundle audit schema_version '{}'",
        report.schema_version
    );
    ensure!(
        !report.live_authorized && report.requires_explicit_operator_review,
        "bundle audit must remain strictly offline (live_authorized=false, requires_explicit_operator_review=true)"
    );
    ensure!(
        !report.cohort_label.trim().is_empty() && !report.evaluated_target_arm.trim().is_empty(),
        "bundle audit identifier labels cannot be blank"
    );
    validate_unsealed_identifier("bundle_audit.cohort_label", &report.cohort_label)?;
    validate_unsealed_identifier(
        "bundle_audit.evaluated_target_arm",
        &report.evaluated_target_arm,
    )?;
    if let Some(cal) = &report.verified_calibrated_arm {
        ensure!(
            !cal.trim().is_empty(),
            "bundle audit verified_calibrated_arm cannot be blank when present"
        );
        validate_unsealed_identifier("bundle_audit.verified_calibrated_arm", cal)?;
    }
    validate_optional_sha256_hex("bundle_audit.dossier_sha256", Some(&report.dossier_sha256))?;
    validate_optional_sha256_hex(
        "bundle_audit.inputs_bundle_sha256",
        Some(&report.inputs_bundle_sha256),
    )?;
    validate_optional_sha256_hex("bundle_audit.patch_sha256", Some(&report.patch_sha256))?;
    validate_optional_sha256_hex(
        "bundle_audit.bundle_audit_sha256",
        Some(&report.bundle_audit_sha256),
    )?;
    ensure!(
        report.window_count >= 1
            && report.scenario_count >= 1
            && report.effective_trials_count >= 1,
        "bundle audit window_count, scenario_count, and effective_trials_count must be >= 1"
    );
    if let Some(m_applied) = report.m_cum_trials_applied {
        ensure!(
            m_applied >= 1 && m_applied <= report.effective_trials_count,
            "bundle audit m_cum_trials_applied ({m_applied}) is invalid for effective_trials_count ({})",
            report.effective_trials_count
        );
    }
    let expected_trials_ok = match report.min_trials_required {
        None => true,
        Some(req) => {
            ensure!(
                req >= 1,
                "bundle audit min_trials_required must be >= 1 when present"
            );
            report.effective_trials_count >= req
                && report.m_cum_trials_applied.is_some_and(|m| m >= req)
        }
    };
    ensure!(
        report.trials_floor_satisfied == expected_trials_ok,
        "bundle audit trials_floor_satisfied flag is inconsistent with trial counts"
    );
    let expected_status = if report.joint_verdict == PromotionVerdict::Retain
        && report.symbols_consistent_across_all_windows
        && report.verified_calibrated_arm.is_some()
    {
        "RETAIN_VERIFIED"
    } else {
        "DIAGNOSTIC_NON_RETAIN"
    };
    ensure!(
        report.promotion_status == expected_status,
        "bundle audit promotion_status '{}' inconsistent with verdict/calibration fields",
        report.promotion_status
    );
    if let Some(prev) = &report.dry_run_preview {
        ensure!(
            !prev.live_applied,
            "bundle audit dry_run_preview must keep live_applied=false"
        );
    }
    if let Some(st) = &report.target_arm_stability {
        ensure!(
            st.window_count == report.window_count,
            "bundle audit target_arm_stability window_count ({}) != report.window_count ({})",
            st.window_count,
            report.window_count
        );
    }
    if let Some(ef) = &report.target_arm_efficiency {
        ensure!(
            ef.window_count == report.window_count,
            "bundle audit target_arm_efficiency window_count ({}) != report.window_count ({})",
            ef.window_count,
            report.window_count
        );
    }
    let expected_ready = report.joint_verdict == PromotionVerdict::Retain
        && report.baseline_verdict == PromotionVerdict::Retain
        && report.stress_survived_all
        && report.all_scenarios_parity_passed
        && report.all_scenarios_conservation_passed
        && report.promotion_status == "RETAIN_VERIFIED"
        && report.verified_calibrated_arm.is_some()
        && report.symbols_consistent_across_all_windows
        && report.trials_floor_satisfied
        && report.blocking_reasons.is_empty();
    ensure!(
        report.ready_for_human_signoff == expected_ready,
        "bundle audit ready_for_human_signoff flag is inconsistent with gate fields"
    );
    let expected_sha = compute_canonical_bundle_audit_sha256(report)?;
    ensure!(
        report.bundle_audit_sha256 == expected_sha,
        "bundle_audit_sha256 mismatch: stored={} recomputed={expected_sha}",
        report.bundle_audit_sha256
    );
    Ok(())
}

impl OfflinePromotionBundleAuditReport {
    /// Render a sanitized executive Markdown readiness checklist for human review
    /// (permanently stamped `live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# AlephTX Offline Promotion Bundle Audit\n");
        let _ = writeln!(out, "| Gate / Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| Ready For Human Sign-Off | **{}** |",
            self.ready_for_human_signoff
        );
        let _ = writeln!(
            out,
            "| Live Authorized | `{}` (offline review only) |",
            self.live_authorized
        );
        let _ = writeln!(
            out,
            "| Cohort | `{}` |",
            sanitize_md_cell(&self.cohort_label)
        );
        let _ = writeln!(
            out,
            "| Target Arm | `{}` |",
            sanitize_md_cell(&self.evaluated_target_arm)
        );
        if let Some(arm) = &self.verified_calibrated_arm {
            let _ = writeln!(
                out,
                "| Verified Calibrated Arm | `{}` |",
                sanitize_md_cell(arm)
            );
        }
        let _ = writeln!(
            out,
            "| Joint / Baseline Verdict | **{}** / {} |",
            self.joint_verdict.as_str(),
            self.baseline_verdict.as_str()
        );
        let _ = writeln!(
            out,
            "| Patch Promotion Status | `{}` |",
            sanitize_md_cell(&self.promotion_status)
        );
        let _ = writeln!(
            out,
            "| Stress / Parity / Conservation | `{}` / `{}` / `{}` ({} scenarios, {} windows) |",
            self.stress_survived_all,
            self.all_scenarios_parity_passed,
            self.all_scenarios_conservation_passed,
            self.scenario_count,
            self.window_count
        );
        let _ = writeln!(
            out,
            "| Trials (M_eff / Applied / Floor) | {} / {} / {} (`satisfied={}`) |",
            self.effective_trials_count,
            self.m_cum_trials_applied
                .map_or_else(|| "-".to_owned(), |v| v.to_string()),
            self.min_trials_required
                .map_or_else(|| "-".to_owned(), |v| v.to_string()),
            self.trials_floor_satisfied
        );
        let _ = writeln!(
            out,
            "| Spec Inputs Reverified | `{}` |",
            self.spec_inputs_reverified
        );
        let _ = writeln!(
            out,
            "| Dossier SHA-256 | `{}` |",
            sanitize_md_cell(&self.dossier_sha256)
        );
        let _ = writeln!(
            out,
            "| Inputs Bundle SHA-256 | `{}` |",
            sanitize_md_cell(&self.inputs_bundle_sha256)
        );
        let _ = writeln!(
            out,
            "| Risk Patch SHA-256 | `{}` |",
            sanitize_md_cell(&self.patch_sha256)
        );
        let _ = writeln!(
            out,
            "| Bundle Audit SHA-256 | `{}` |",
            sanitize_md_cell(&self.bundle_audit_sha256)
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(
                out,
                "| Blocking Reasons | {} |",
                sanitize_md_cell(&self.blocking_reasons.join(", "))
            );
        }
        if let Some(eff) = &self.target_arm_efficiency {
            let net_s = eff
                .net_edge_bps
                .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
            let fee_s = eff
                .fee_to_gross_edge_ratio
                .map_or_else(|| "-".to_owned(), |v| format!("{:.1}%", v * 100.0));
            let pf_s = eff
                .window_profit_factor
                .map_or_else(|| "inf/-".to_owned(), |v| format!("{v:.2}"));
            let _ = writeln!(
                out,
                "\n## Target Arm Efficiency Summary (`Net={net_s} bp`, `Fee/Gross={fee_s}`, `PF={pf_s}`, `WinRate={:.1}%`)",
                eff.positive_window_rate * 100.0
            );
        }
        if let Some(prev) = &self.dry_run_preview {
            let pre_port_s = prev
                .pre_portfolio_max_gross_notional_usd
                .map_or_else(|| "unbounded".to_owned(), |v| format!("{v:.2}"));
            let _ = writeln!(
                out,
                "\n## Read-Only Dry-Run Clamping Preview (`live_applied=false`, PortfolioCap: `{pre_port_s}` -> `{:.2}`, Symbols: {})",
                prev.portfolio_cap_usd, prev.manifest_symbol_count
            );
        }
        out
    }
}

/// Configuration for [`audit_offline_promotion_bundle`].
#[derive(Debug, Clone)]
pub struct BundleAuditOptions<'a> {
    pub dossier_json: &'a Path,
    pub risk_patch_json: &'a Path,
    pub verify_spec_inputs: Option<&'a Path>,
    pub preview_manifest: Option<&'a Path>,
    pub use_conservative_envelope: bool,
    pub expected_dossier_sha256: Option<&'a str>,
    pub expected_inputs_sha256: Option<&'a str>,
    pub expected_patch_sha256: Option<&'a str>,
    pub min_trials: Option<u64>,
    pub require_retain: bool,
}

/// Atomically audit an offline `(dossier, risk_patch)` promotion bundle with optional spec-input
/// corroboration, cumulative trial floor, and strictly read-only tighten-only manifest preview.
pub fn audit_offline_promotion_bundle(
    opts: &BundleAuditOptions<'_>,
) -> Result<OfflinePromotionBundleAuditReport> {
    ensure!(
        !opts.use_conservative_envelope || opts.preview_manifest.is_some(),
        "--use-conservative-envelope requires --preview-manifest"
    );
    if let Some(req_trials) = opts.min_trials {
        ensure!(req_trials >= 1, "--min-trials must be >= 1");
    }

    let (dossier, spec_inputs_reverified) = load_and_verify_dossier_with_options(
        opts.dossier_json,
        opts.expected_dossier_sha256,
        opts.expected_inputs_sha256,
        opts.verify_spec_inputs,
    )?;
    let patch =
        load_and_verify_risk_cap_patch_file(opts.risk_patch_json, opts.expected_patch_sha256)?;
    verify_patch_against_dossier(&patch, &dossier, spec_inputs_reverified)?;

    if let Some(req_trials) = opts.min_trials {
        ensure!(
            dossier.effective_trials_count >= req_trials
                && patch.effective_trials_count >= req_trials
                && dossier
                    .m_cum_trials_applied
                    .is_some_and(|m| m >= req_trials),
            "promotion bundle trial floor violation: dossier M_eff={} m_cum_applied={:?} patch M_eff={} < --min-trials {req_trials}",
            dossier.effective_trials_count,
            dossier.m_cum_trials_applied,
            patch.effective_trials_count
        );
    }

    if opts.require_retain {
        ensure!(
            dossier.joint_verdict == PromotionVerdict::Retain
                && dossier.stress_survived_all
                && patch.promotion_status == "RETAIN_VERIFIED"
                && patch.verified_calibrated_arm.is_some()
                && patch.symbols_consistent_across_all_windows,
            "basis-portfolio-audit-bundle --require-retain failed for cohort '{}' (joint_verdict={}, patch_status={}, blocking_reasons={:?})",
            dossier.cohort_label,
            dossier.joint_verdict.as_str(),
            patch.promotion_status,
            dossier.blocking_reasons
        );
    }

    let dry_run_preview = if let Some(mp) = opts.preview_manifest {
        Some(preview_risk_cap_patch_on_manifest_file(
            &patch,
            mp,
            opts.use_conservative_envelope,
        )?)
    } else {
        None
    };

    let base_promo = dossier
        .stress_report
        .scenarios
        .first()
        .and_then(|s| s.walkforward.promotion_audit.as_ref());
    let target_arm_audit = base_promo.and_then(|p| {
        p.arms
            .iter()
            .find(|a| a.name == dossier.evaluated_target_arm)
    });

    let mut blocking_reasons = dossier.blocking_reasons.clone();
    if patch.promotion_status != "RETAIN_VERIFIED" {
        blocking_reasons.push(format!("patch_status_{}", patch.promotion_status));
    }
    if patch.verified_calibrated_arm.is_none() {
        blocking_reasons.push("missing_verified_calibrated_arm".to_owned());
    }
    if !patch.symbols_consistent_across_all_windows {
        blocking_reasons.push("inconsistent_calibrated_symbol_universe".to_owned());
    }

    let ready_for_human_signoff = dossier.joint_verdict == PromotionVerdict::Retain
        && dossier.baseline_verdict == PromotionVerdict::Retain
        && dossier.stress_survived_all
        && dossier.all_scenarios_parity_passed
        && dossier.all_scenarios_conservation_passed
        && patch.promotion_status == "RETAIN_VERIFIED"
        && patch.verified_calibrated_arm.is_some()
        && patch.symbols_consistent_across_all_windows
        && blocking_reasons.is_empty();

    let mut report = OfflinePromotionBundleAuditReport {
        schema_version: PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        ready_for_human_signoff,
        cohort_label: dossier.cohort_label,
        evaluated_target_arm: dossier.evaluated_target_arm,
        verified_calibrated_arm: patch.verified_calibrated_arm,
        joint_verdict: dossier.joint_verdict,
        baseline_verdict: dossier.baseline_verdict,
        promotion_status: patch.promotion_status,
        stress_survived_all: dossier.stress_survived_all,
        all_scenarios_parity_passed: dossier.all_scenarios_parity_passed,
        all_scenarios_conservation_passed: dossier.all_scenarios_conservation_passed,
        symbols_consistent_across_all_windows: patch.symbols_consistent_across_all_windows,
        window_count: patch.window_count,
        scenario_count: dossier.stress_report.scenario_count,
        effective_trials_count: dossier.effective_trials_count,
        m_cum_trials_applied: dossier.m_cum_trials_applied,
        min_trials_required: opts.min_trials,
        trials_floor_satisfied: true,
        dossier_sha256: dossier.dossier_sha256,
        inputs_bundle_sha256: dossier.inputs_bundle_sha256,
        patch_sha256: patch.patch_sha256,
        spec_inputs_reverified,
        target_arm_stability: target_arm_audit.and_then(|a| a.stability.clone()),
        target_arm_efficiency: target_arm_audit.and_then(|a| a.efficiency.clone()),
        dry_run_preview,
        blocking_reasons,
        bundle_audit_sha256: String::new(),
    };
    stabilize_bundle_audit_json_roundtrip(&mut report)?;
    report.bundle_audit_sha256 = compute_canonical_bundle_audit_sha256(&report)?;
    verify_bundle_audit_digest(&report)?;
    Ok(report)
}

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

fn parse_path_flag(
    slot: &mut Option<PathBuf>,
    flag: &str,
    args: &[String],
    idx: &mut usize,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq_prefix = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq_prefix) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a path; {AUDIT_BUNDLE_CLI_USAGE}"))?;
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

fn parse_hex_flag(
    slot: &mut Option<String>,
    flag: &str,
    args: &[String],
    idx: &mut usize,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq_prefix = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq_prefix) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        *slot = Some(raw.to_owned());
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a hex64 digest; {AUDIT_BUNDLE_CLI_USAGE}"))?;
        *slot = Some(raw.clone());
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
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
        if parse_path_flag(&mut dossier_json, "--dossier", args, &mut idx)?
            || parse_path_flag(&mut risk_patch_json, "--risk-patch", args, &mut idx)?
            || parse_path_flag(
                &mut verify_spec_inputs,
                "--verify-spec-inputs",
                args,
                &mut idx,
            )?
            || parse_path_flag(&mut preview_manifest, "--preview-manifest", args, &mut idx)?
            || parse_hex_flag(
                &mut expected_dossier_sha256,
                "--expected-dossier-sha256",
                args,
                &mut idx,
            )?
            || parse_hex_flag(
                &mut expected_inputs_sha256,
                "--expected-inputs-sha256",
                args,
                &mut idx,
            )?
            || parse_hex_flag(
                &mut expected_patch_sha256,
                "--expected-patch-sha256",
                args,
                &mut idx,
            )?
            || parse_path_flag(&mut json_out, "--json-out", args, &mut idx)?
            || parse_path_flag(&mut markdown_out, "--markdown-out", args, &mut idx)?
        {
            continue;
        }
        if let Some(raw) = arg.strip_prefix("--min-trials=") {
            ensure!(min_trials.is_none(), "duplicate --min-trials flag");
            min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 1;
        } else if arg == "--min-trials" {
            ensure!(min_trials.is_none(), "duplicate --min-trials flag");
            let raw = args.get(idx + 1).with_context(|| {
                format!("--min-trials requires an integer; {AUDIT_BUNDLE_CLI_USAGE}")
            })?;
            min_trials = Some(
                raw.parse::<u64>()
                    .with_context(|| format!("invalid --min-trials '{raw}'"))?,
            );
            idx += 2;
        } else if arg == "--use-conservative-envelope" {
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
