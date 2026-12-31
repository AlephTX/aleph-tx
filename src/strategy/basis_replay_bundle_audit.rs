//! Atomic offline promotion bundle auditor (`Milestone 36B`).
//!
//! Verifies a [`WalkForwardPromotionDossier`] and its exported [`VerifiedRiskCapPatch`] together
//! in a single fail-closed pass: cryptographic digests, bit-identical patch reproduction from the
//! dossier, optional on-disk [`WalkForwardStressSpec`] input provenance corroboration, cumulative
//! trial-budget floor (`--min-trials`), optional strictly read-only tighten-only manifest clamping
//! preview, and a tamper-evident [`OfflinePromotionBundleAuditReport`] (`live_authorized: false`).

#[path = "basis_replay_bundle_audit_cli.rs"]
mod cli;

use super::ablation::guard::validate_unsealed_identifier;
use super::dossier::{
    hex_lower, load_and_verify_dossier_with_options, stabilize_json_value_floats,
    validate_optional_sha256_hex,
};
use super::efficiency::{
    ArmExecutionEfficiencyAudit, format_profit_factor, validate_efficiency_audit_invariants,
};
use super::promotion::PromotionVerdict;
use super::regime::{ArmRegimeAudit, validate_regime_audit_invariants};
use super::risk_verify::{
    RiskCapDryRunPreview, load_and_verify_risk_cap_patch_file,
    preview_risk_cap_patch_on_manifest_file, verify_patch_against_dossier,
};
use super::stability::{
    ArmChronologicalStabilityAudit, sanitize_md_cell, validate_stability_audit_invariants,
};
use super::tail::{ArmTailRiskAudit, validate_tail_audit_invariants};
use super::*;
pub use cli::run_portfolio_audit_bundle_cli_args;
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Schema version tag embedded in every serialized [`OfflinePromotionBundleAuditReport`].
pub const PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION: &str = "alephtx_promotion_bundle_audit_v1";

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
    pub target_arm_tail_risk: Option<ArmTailRiskAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_arm_regime: Option<ArmRegimeAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run_preview: Option<RiskCapDryRunPreview>,
    pub blocking_reasons: Vec<String>,
    pub bundle_audit_sha256: String,
}

pub(super) fn compute_canonical_bundle_audit_sha256(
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

fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn validate_dry_run_preview_invariants(prev: &RiskCapDryRunPreview) -> Result<()> {
    ensure!(
        !prev.live_applied,
        "bundle audit dry_run_preview must keep live_applied=false"
    );
    ensure!(
        prev.manifest_symbol_count >= 1
            && prev.per_symbol_diffs.len() == prev.manifest_symbol_count
            && prev.binding_summary.total_symbols == prev.manifest_symbol_count
            && prev.binding_summary.tightened_notional_symbols <= prev.manifest_symbol_count
            && prev.binding_summary.tightened_clip_symbols <= prev.manifest_symbol_count
            && prev
                .binding_summary
                .max_single_symbol_tightening_ratio
                .is_finite()
            && (0.0..=1.0).contains(&prev.binding_summary.max_single_symbol_tightening_ratio)
            && prev.binding_summary.static_sum_max_notional_usd.is_finite()
            && prev.binding_summary.static_sum_max_notional_usd >= 0.0
            && prev
                .binding_summary
                .effective_sum_max_notional_usd
                .is_finite()
            && prev.binding_summary.effective_sum_max_notional_usd >= 0.0
            && prev.binding_summary.effective_sum_max_notional_usd
                <= prev.binding_summary.static_sum_max_notional_usd + 1e-9,
        "bundle audit dry_run_preview binding_summary invariants violated"
    );
    ensure!(
        prev.patch_portfolio_cap_usd.is_finite()
            && prev.patch_portfolio_cap_usd > 0.0
            && prev.portfolio_cap_usd.is_finite()
            && prev.portfolio_cap_usd > 0.0,
        "bundle audit dry_run_preview portfolio cap must be finite and > 0"
    );
    match prev.pre_portfolio_max_gross_notional_usd {
        Some(pre) => {
            ensure!(
                pre.is_finite()
                    && pre > 0.0
                    && f64_close(
                        prev.portfolio_cap_usd,
                        pre.min(prev.patch_portfolio_cap_usd)
                    ),
                "bundle audit dry_run_preview violates tighten-only portfolio cap ({pre} -> {})",
                prev.portfolio_cap_usd
            );
        }
        None => {
            ensure!(
                f64_close(prev.portfolio_cap_usd, prev.patch_portfolio_cap_usd),
                "bundle audit dry_run_preview portfolio_cap_usd does not match patch_portfolio_cap_usd"
            );
        }
    }
    let mut sum_pre_ntl = 0.0_f64;
    let mut sum_post_ntl = 0.0_f64;
    for d in &prev.per_symbol_diffs {
        ensure!(
            !d.symbol.trim().is_empty()
                && !d.venue_pair.trim().is_empty()
                && !d.matched_cap_key.trim().is_empty(),
            "bundle audit dry_run_preview contains blank symbol metadata"
        );
        validate_unsealed_identifier("dry_run_preview.symbol", &d.symbol)?;
        validate_unsealed_identifier("dry_run_preview.venue_pair", &d.venue_pair)?;
        validate_unsealed_identifier("dry_run_preview.matched_cap_key", &d.matched_cap_key)?;
        for (pre_v, post_v) in [
            (d.pre_max_notional_usd, d.post_max_notional_usd),
            (d.pre_max_total_notional_usd, d.post_max_total_notional_usd),
            (d.pre_clip_usd, d.post_clip_usd),
            (d.pre_max_order_usd, d.post_max_order_usd),
        ] {
            ensure!(
                pre_v.is_finite()
                    && pre_v >= 0.0
                    && post_v.is_finite()
                    && post_v >= 0.0
                    && post_v <= pre_v + 1e-9,
                "bundle audit dry_run_preview violates tighten-only symbol cap for '{}'",
                d.symbol
            );
        }
        ensure!(
            d.notional_reduction_pct.is_finite()
                && (0.0..=100.0).contains(&d.notional_reduction_pct)
                && d.clip_reduction_pct.is_finite()
                && (0.0..=100.0).contains(&d.clip_reduction_pct),
            "bundle audit dry_run_preview reduction percentages out of [0, 100] for '{}'",
            d.symbol
        );
        sum_pre_ntl += d.pre_max_notional_usd.max(d.pre_max_total_notional_usd);
        sum_post_ntl += d.post_max_notional_usd.max(d.post_max_total_notional_usd);
    }
    ensure!(
        f64_close(
            sum_pre_ntl,
            prev.binding_summary.static_sum_max_notional_usd
        ) && f64_close(
            sum_post_ntl,
            prev.binding_summary.effective_sum_max_notional_usd
        ),
        "bundle audit dry_run_preview per_symbol_diffs totals diverge from binding_summary"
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
    if report.joint_verdict == PromotionVerdict::Retain {
        ensure!(
            report.baseline_verdict == PromotionVerdict::Retain
                && report.stress_survived_all
                && report.all_scenarios_parity_passed
                && report.all_scenarios_conservation_passed,
            "bundle audit joint_verdict=RETAIN contradicts baseline/stress/parity/conservation flags"
        );
    }
    let expected_status = if report.joint_verdict == PromotionVerdict::Retain
        && report.baseline_verdict == PromotionVerdict::Retain
        && report.stress_survived_all
        && report.all_scenarios_parity_passed
        && report.all_scenarios_conservation_passed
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
    ensure!(
        report.blocking_reasons.iter().all(|r| !r.trim().is_empty()),
        "bundle audit blocking_reasons cannot contain blank entries"
    );
    if let Some(prev) = &report.dry_run_preview {
        validate_dry_run_preview_invariants(prev)?;
    }
    if let Some(st) = &report.target_arm_stability {
        validate_stability_audit_invariants(st, report.window_count)?;
    }
    if let Some(ef) = &report.target_arm_efficiency {
        validate_efficiency_audit_invariants(ef, report.window_count)?;
    }
    if let Some(tl) = &report.target_arm_tail_risk {
        validate_tail_audit_invariants(tl, report.window_count)?;
    }
    if let Some(rg) = &report.target_arm_regime {
        validate_regime_audit_invariants(rg, report.window_count)?;
        if rg.regime_stratified
            && let Some(ef) = &report.target_arm_efficiency
        {
            let regime_net_eq = rg.quiet_cum_equity_usd + rg.active_cum_equity_usd;
            let eff_net_eq = ef.gross_winning_windows_usd - ef.gross_losing_windows_usd;
            let eq_scale = ef
                .gross_winning_windows_usd
                .abs()
                .max(ef.gross_losing_windows_usd.abs())
                .max(rg.quiet_cum_equity_usd.abs())
                .max(rg.active_cum_equity_usd.abs());
            let eq_tol = 1e-9_f64.max(1e-9 * eq_scale);
            ensure!(
                (regime_net_eq - eff_net_eq).abs() <= eq_tol,
                "bundle audit target_arm_regime net equity ({regime_net_eq}) contradicts target_arm_efficiency ({eff_net_eq})"
            );
            let regime_pos_rate = (rg.quiet_win_rate * (rg.quiet_window_count as f64)
                + rg.active_win_rate * (rg.active_window_count as f64))
                / (report.window_count as f64);
            ensure!(
                f64_close(regime_pos_rate, ef.positive_window_rate),
                "bundle audit target_arm_regime positive window rate ({regime_pos_rate}) contradicts target_arm_efficiency ({})",
                ef.positive_window_rate
            );
        }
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
    if !report.ready_for_human_signoff && report.trials_floor_satisfied {
        ensure!(
            !report.blocking_reasons.is_empty(),
            "bundle audit with ready_for_human_signoff=false must list at least one blocking_reason"
        );
    }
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
            let pf_s = format_profit_factor(eff);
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
        target_arm_tail_risk: target_arm_audit.and_then(|a| a.tail_risk.clone()),
        target_arm_regime: target_arm_audit.and_then(|a| a.regime.clone()),
        dry_run_preview,
        blocking_reasons,
        bundle_audit_sha256: String::new(),
    };
    stabilize_bundle_audit_json_roundtrip(&mut report)?;
    report.bundle_audit_sha256 = compute_canonical_bundle_audit_sha256(&report)?;
    verify_bundle_audit_digest(&report)?;
    Ok(report)
}
