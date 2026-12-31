//! Unified offline governance release-packet verifier and cross-artifact binder (`Milestone 39B`).
//!
//! Independently verifies and cryptographically cross-binds up to three serialized offline
//! governance artifacts in a single fail-closed pass:
//! 1. [`OfflinePromotionBundleAuditReport`] (`--bundle`)
//! 2. [`DossierComparisonReport`] (`--comparison`)
//! 3. [`PromotionLedgerReport`] (`--ledger`)
//!
//! Prevents mix-and-match spoofing (e.g., presenting a glowing comparison for Candidate A beside a
//! risk-cap bundle for Candidate B or an out-of-ledger dossier) and emits a tamper-evident
//! [`OfflineReleasePacketAuditReport`] permanently stamped `live_authorized: false`.

#[path = "basis_replay_packet_cli.rs"]
mod cli;
#[path = "basis_replay_packet_verify.rs"]
mod verify;

use super::ablation::guard::validate_unsealed_path;
use super::bundle_audit::{OfflinePromotionBundleAuditReport, verify_bundle_audit_digest};
use super::dossier::{hex_lower, stabilize_json_value_floats, validate_optional_sha256_hex};
use super::dossier_diff::{DossierComparisonReport, verify_dossier_comparison_digest};
use super::ledger::{PromotionLedgerReport, verify_promotion_ledger_digest};
use super::promotion::PromotionVerdict;
use super::*;
pub use cli::run_portfolio_verify_packet_cli_args;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
pub use verify::verify_release_packet_audit_digest;
use verify::{evaluate_packet_blocking_reasons, evaluate_packet_cross_bindings};

/// Schema version tag embedded in every serialized [`OfflineReleasePacketAuditReport`].
pub const RELEASE_PACKET_AUDIT_SCHEMA_VERSION: &str = "alephtx_release_packet_audit_v1";

const MAX_PACKET_ARTIFACT_JSON_BYTES: u64 = 64 * 1024 * 1024;

/// Verified summary of an [`OfflinePromotionBundleAuditReport`] embedded in the release packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketBundleSummary {
    pub bundle_audit_sha256: String,
    pub dossier_sha256: String,
    pub inputs_bundle_sha256: String,
    pub patch_sha256: String,
    pub cohort_label: String,
    pub evaluated_target_arm: String,
    pub joint_verdict: PromotionVerdict,
    pub baseline_verdict: PromotionVerdict,
    pub stress_survived_all: bool,
    pub window_count: usize,
    pub scenario_count: usize,
    pub effective_trials_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m_cum_trials_applied: Option<u64>,
    pub ready_for_human_signoff: bool,
}

/// Verified summary of a [`DossierComparisonReport`] embedded in the release packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketComparisonSummary {
    pub comparison_sha256: String,
    pub champion_dossier_sha256: String,
    pub challenger_dossier_sha256: String,
    pub challenger_inputs_bundle_sha256: String,
    pub champion_cohort_label: String,
    pub challenger_cohort_label: String,
    pub challenger_target_arm: String,
    pub challenger_joint_verdict: PromotionVerdict,
    pub challenger_stress_survived_all: bool,
    pub challenger_window_count: usize,
    pub paired_window_count: usize,
    pub unmatched_champion_scenarios: usize,
    pub challenger_effective_trials: u64,
    pub identical_inputs_bundle: bool,
    pub all_gates_passed: bool,
}

/// Verified summary of a [`PromotionLedgerReport`] embedded in the release packet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketLedgerSummary {
    pub ledger_sha256: String,
    pub head_chain_sha256: String,
    pub cohort_count: usize,
    pub retain_cohort_count: usize,
    pub overlapping_window_pairs: usize,
    pub duplicate_window_labels: usize,
    pub non_decreasing_trials: bool,
    pub all_cohorts_stress_survived: bool,
    pub all_cohorts_parity_passed: bool,
    pub all_gates_passed: bool,
    pub head_cohort_label: String,
    pub head_dossier_sha256: String,
    pub head_inputs_bundle_sha256: String,
    pub head_target_arm: String,
    pub head_joint_verdict: PromotionVerdict,
    pub head_baseline_verdict: PromotionVerdict,
    pub head_stress_survived_all: bool,
    pub head_window_count: usize,
    pub head_scenario_count: usize,
    pub head_effective_trials_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_m_cum_trials_applied: Option<u64>,
    pub tracked_dossier_sha256s: Vec<String>,
}

/// Tamper-evident, strictly offline cross-bound governance sign-off packet audit (`Milestone 39B`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflineReleasePacketAuditReport {
    pub schema_version: String,
    /// Permanently `false` (strictly offline review receipt; never authorizes live execution).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    pub require_all_three: bool,
    pub packet_ready_for_human_signoff: bool,
    pub all_cross_bindings_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<PacketBundleSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<PacketComparisonSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<PacketLedgerSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub champion_tracked_in_ledger: Option<bool>,
    pub cross_binding_failures: Vec<String>,
    pub blocking_reasons: Vec<String>,
    pub packet_audit_sha256: String,
}

/// Compute the canonical SHA-256 hex digest of an [`OfflineReleasePacketAuditReport`] with
/// `packet_audit_sha256` cleared.
pub fn compute_canonical_packet_audit_sha256(
    report: &OfflineReleasePacketAuditReport,
) -> Result<String> {
    let mut canonical = report.clone();
    canonical.packet_audit_sha256.clear();
    let bytes =
        serde_json::to_vec(&canonical).context("serialize canonical release packet audit")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn stabilize_packet_json_roundtrip(report: &mut OfflineReleasePacketAuditReport) -> Result<()> {
    let mut val =
        serde_json::to_value(&*report).context("serialize release packet for stabilization")?;
    stabilize_json_value_floats(&mut val);
    *report = serde_json::from_value(val).context("deserialize stabilized release packet")?;
    let bytes = serde_json::to_vec(&*report).context("re-serialize stabilized release packet")?;
    let reparsed: OfflineReleasePacketAuditReport =
        serde_json::from_slice(&bytes).context("re-parse stabilized release packet")?;
    ensure!(
        reparsed == *report,
        "release packet audit failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

fn load_canonical_json_artifact<T: DeserializeOwned>(label: &str, path: &Path) -> Result<T> {
    validate_unsealed_path(label, path)?;
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("inspect {label} '{}'", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{label} '{}' cannot be a symlink",
        path.display()
    );
    ensure!(
        meta.file_type().is_file(),
        "{label} '{}' must be a regular file",
        path.display()
    );
    ensure!(
        meta.len() <= MAX_PACKET_ARTIFACT_JSON_BYTES,
        "{label} '{}' exceeds {MAX_PACKET_ARTIFACT_JSON_BYTES}-byte limit ({} bytes)",
        path.display(),
        meta.len()
    );
    let canon = fs::canonicalize(path)
        .with_context(|| format!("canonicalize {label} '{}'", path.display()))?;
    validate_unsealed_path(&format!("{label} canonical"), &canon)?;
    let raw = fs::read_to_string(&canon)
        .with_context(|| format!("read {label} '{}'", canon.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {label} '{}'", path.display()))
}

fn verify_expected_digest(field: &str, actual: &str, expected: Option<&str>) -> Result<()> {
    validate_optional_sha256_hex(field, expected)?;
    if let Some(exp) = expected {
        ensure!(
            actual.eq_ignore_ascii_case(exp.trim()),
            "{field} mismatch: expected={} actual={actual}",
            exp.trim().to_ascii_lowercase()
        );
    }
    Ok(())
}

/// Cryptographically verify and cross-bind up to three in-memory governance artifacts into an
/// [`OfflineReleasePacketAuditReport`].
pub fn audit_offline_release_packet(
    bundle: Option<&OfflinePromotionBundleAuditReport>,
    comparison: Option<&DossierComparisonReport>,
    ledger: Option<&PromotionLedgerReport>,
    require_all_three: bool,
) -> Result<OfflineReleasePacketAuditReport> {
    ensure!(
        bundle.is_some() || comparison.is_some() || ledger.is_some(),
        "release packet audit requires at least one artifact (--bundle, --comparison, or --ledger)"
    );

    let bundle_summary = if let Some(b) = bundle {
        verify_bundle_audit_digest(b).context("release packet bundle verification failed")?;
        Some(PacketBundleSummary {
            bundle_audit_sha256: b.bundle_audit_sha256.clone(),
            dossier_sha256: b.dossier_sha256.clone(),
            inputs_bundle_sha256: b.inputs_bundle_sha256.clone(),
            patch_sha256: b.patch_sha256.clone(),
            cohort_label: b.cohort_label.clone(),
            evaluated_target_arm: b.evaluated_target_arm.clone(),
            joint_verdict: b.joint_verdict,
            baseline_verdict: b.baseline_verdict,
            stress_survived_all: b.stress_survived_all,
            window_count: b.window_count,
            scenario_count: b.scenario_count,
            effective_trials_count: b.effective_trials_count,
            m_cum_trials_applied: b.m_cum_trials_applied,
            ready_for_human_signoff: b.ready_for_human_signoff,
        })
    } else {
        None
    };

    let comparison_summary = if let Some(c) = comparison {
        verify_dossier_comparison_digest(c)
            .context("release packet comparison verification failed")?;
        Some(PacketComparisonSummary {
            comparison_sha256: c.comparison_sha256.clone(),
            champion_dossier_sha256: c.champion_dossier_sha256.clone(),
            challenger_dossier_sha256: c.challenger_dossier_sha256.clone(),
            challenger_inputs_bundle_sha256: c.challenger_inputs_bundle_sha256.clone(),
            champion_cohort_label: c.champion_cohort_label.clone(),
            challenger_cohort_label: c.challenger_cohort_label.clone(),
            challenger_target_arm: c.challenger_target_arm.clone(),
            challenger_joint_verdict: c.challenger_joint_verdict,
            challenger_stress_survived_all: c.challenger_stress_survived_all,
            challenger_window_count: c.challenger_window_count,
            paired_window_count: c.paired_window_count,
            unmatched_champion_scenarios: c.unmatched_champion_scenarios,
            challenger_effective_trials: c.challenger_effective_trials,
            identical_inputs_bundle: c.identical_inputs_bundle,
            all_gates_passed: c.all_gates_passed,
        })
    } else {
        None
    };

    let ledger_summary = if let Some(l) = ledger {
        verify_promotion_ledger_digest(l).context("release packet ledger verification failed")?;
        let head = l
            .entries
            .last()
            .context("verified ledger unexpectedly empty")?;
        Some(PacketLedgerSummary {
            ledger_sha256: l.ledger_sha256.clone(),
            head_chain_sha256: l.head_chain_sha256.clone(),
            cohort_count: l.cohort_count,
            retain_cohort_count: l.retain_cohort_count,
            overlapping_window_pairs: l.overlapping_window_pairs,
            duplicate_window_labels: l.duplicate_window_labels,
            non_decreasing_trials: l.non_decreasing_trials,
            all_cohorts_stress_survived: l.all_cohorts_stress_survived,
            all_cohorts_parity_passed: l.all_cohorts_parity_passed,
            all_gates_passed: l.all_gates_passed,
            head_cohort_label: head.cohort_label.clone(),
            head_dossier_sha256: head.dossier_sha256.clone(),
            head_inputs_bundle_sha256: head.inputs_bundle_sha256.clone(),
            head_target_arm: head.evaluated_target_arm.clone(),
            head_joint_verdict: head.joint_verdict,
            head_baseline_verdict: head.baseline_verdict,
            head_stress_survived_all: head.stress_survived_all,
            head_window_count: head.window_count,
            head_scenario_count: head.scenario_count,
            head_effective_trials_count: head.effective_trials_count,
            head_m_cum_trials_applied: head.m_cum_trials_applied,
            tracked_dossier_sha256s: l.entries.iter().map(|e| e.dossier_sha256.clone()).collect(),
        })
    } else {
        None
    };

    let champion_tracked_in_ledger = match (&comparison_summary, &ledger_summary) {
        (Some(c), Some(l)) => Some(
            l.tracked_dossier_sha256s
                .iter()
                .any(|s| s == &c.champion_dossier_sha256),
        ),
        _ => None,
    };

    let cross_binding_failures = evaluate_packet_cross_bindings(
        bundle_summary.as_ref(),
        comparison_summary.as_ref(),
        ledger_summary.as_ref(),
    );
    let all_cross_bindings_ok = cross_binding_failures.is_empty();
    let blocking_reasons = evaluate_packet_blocking_reasons(
        require_all_three,
        bundle_summary.as_ref(),
        comparison_summary.as_ref(),
        ledger_summary.as_ref(),
        &cross_binding_failures,
    );
    let packet_ready_for_human_signoff = blocking_reasons.is_empty();

    let mut report = OfflineReleasePacketAuditReport {
        schema_version: RELEASE_PACKET_AUDIT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        require_all_three,
        packet_ready_for_human_signoff,
        all_cross_bindings_ok,
        bundle: bundle_summary,
        comparison: comparison_summary,
        ledger: ledger_summary,
        champion_tracked_in_ledger,
        cross_binding_failures,
        blocking_reasons,
        packet_audit_sha256: String::new(),
    };
    stabilize_packet_json_roundtrip(&mut report)?;
    report.packet_audit_sha256 = compute_canonical_packet_audit_sha256(&report)?;
    verify_release_packet_audit_digest(&report)?;
    Ok(report)
}

/// File-path & expected-digest options for [`audit_release_packet_files`].
#[derive(Debug, Clone, Default)]
pub struct ReleasePacketFileOptions<'a> {
    pub bundle_json: Option<&'a Path>,
    pub comparison_json: Option<&'a Path>,
    pub ledger_json: Option<&'a Path>,
    pub expected_bundle_sha256: Option<&'a str>,
    pub expected_comparison_sha256: Option<&'a str>,
    pub expected_ledger_sha256: Option<&'a str>,
    pub require_all_three: bool,
}

/// Load, verify, and cross-bind on-disk governance artifact JSONs into an
/// [`OfflineReleasePacketAuditReport`].
pub fn audit_release_packet_files(
    opts: &ReleasePacketFileOptions<'_>,
) -> Result<OfflineReleasePacketAuditReport> {
    ensure!(
        opts.expected_bundle_sha256.is_none() || opts.bundle_json.is_some(),
        "--expected-bundle-sha256 requires --bundle"
    );
    ensure!(
        opts.expected_comparison_sha256.is_none() || opts.comparison_json.is_some(),
        "--expected-comparison-sha256 requires --comparison"
    );
    ensure!(
        opts.expected_ledger_sha256.is_none() || opts.ledger_json.is_some(),
        "--expected-ledger-sha256 requires --ledger"
    );

    let bundle: Option<OfflinePromotionBundleAuditReport> = match opts.bundle_json {
        Some(p) => {
            let b: OfflinePromotionBundleAuditReport =
                load_canonical_json_artifact("bundle_json", p)?;
            verify_bundle_audit_digest(&b)?;
            verify_expected_digest(
                "expected_bundle_sha256",
                &b.bundle_audit_sha256,
                opts.expected_bundle_sha256,
            )?;
            Some(b)
        }
        None => None,
    };
    let comparison: Option<DossierComparisonReport> = match opts.comparison_json {
        Some(p) => {
            let c: DossierComparisonReport = load_canonical_json_artifact("comparison_json", p)?;
            verify_dossier_comparison_digest(&c)?;
            verify_expected_digest(
                "expected_comparison_sha256",
                &c.comparison_sha256,
                opts.expected_comparison_sha256,
            )?;
            Some(c)
        }
        None => None,
    };
    let ledger: Option<PromotionLedgerReport> = match opts.ledger_json {
        Some(p) => {
            let l: PromotionLedgerReport = load_canonical_json_artifact("ledger_json", p)?;
            verify_promotion_ledger_digest(&l)?;
            verify_expected_digest(
                "expected_ledger_sha256",
                &l.ledger_sha256,
                opts.expected_ledger_sha256,
            )?;
            Some(l)
        }
        None => None,
    };

    audit_offline_release_packet(
        bundle.as_ref(),
        comparison.as_ref(),
        ledger.as_ref(),
        opts.require_all_three,
    )
}
