//! Cross-artifact binding logic, full cryptographic & semantic verification, and sanitized
//! Markdown rendering for [`super::OfflineReleasePacketAuditReport`] (`Milestone 39B`).

use super::super::ablation::guard::validate_unsealed_identifier;
use super::super::promotion::PromotionVerdict;
use super::super::stability::sanitize_md_cell;
use super::{
    OfflineReleasePacketAuditReport, PacketBundleSummary, PacketComparisonSummary,
    PacketLedgerSummary, RELEASE_PACKET_AUDIT_SCHEMA_VERSION,
    compute_canonical_packet_audit_sha256,
};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;
use std::fmt::Write as _;

fn validate_canonical_lower_sha256(field: &str, value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{field} must be a canonical 64-character lowercase hex SHA-256 digest"
    );
    Ok(())
}

/// Evaluate all pairwise cryptographic & semantic cross-bindings across supplied governance
/// summaries (`bundle <-> comparison`, `bundle <-> ledger HEAD`, `comparison <-> ledger HEAD`).
pub(super) fn evaluate_packet_cross_bindings(
    bundle: Option<&PacketBundleSummary>,
    comparison: Option<&PacketComparisonSummary>,
    ledger: Option<&PacketLedgerSummary>,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let (Some(b), Some(c)) = (bundle, comparison) {
        if c.challenger_dossier_sha256 != b.dossier_sha256 {
            failures.push("bundle_comparison_challenger_dossier_sha256_mismatch".to_owned());
        }
        if c.challenger_inputs_bundle_sha256 != b.inputs_bundle_sha256 {
            failures.push("bundle_comparison_challenger_inputs_sha256_mismatch".to_owned());
        }
        if c.challenger_cohort_label != b.cohort_label
            || c.challenger_target_arm != b.evaluated_target_arm
            || c.challenger_joint_verdict != b.joint_verdict
            || c.challenger_stress_survived_all != b.stress_survived_all
            || c.challenger_window_count != b.window_count
            || c.challenger_effective_trials != b.effective_trials_count
        {
            failures.push("bundle_comparison_challenger_metadata_mismatch".to_owned());
        }
    }
    if let (Some(b), Some(l)) = (bundle, ledger) {
        if l.head_dossier_sha256 != b.dossier_sha256 {
            failures.push("bundle_ledger_head_dossier_sha256_mismatch".to_owned());
        }
        if l.head_inputs_bundle_sha256 != b.inputs_bundle_sha256 {
            failures.push("bundle_ledger_head_inputs_sha256_mismatch".to_owned());
        }
        if l.head_cohort_label != b.cohort_label
            || l.head_target_arm != b.evaluated_target_arm
            || l.head_joint_verdict != b.joint_verdict
            || l.head_baseline_verdict != b.baseline_verdict
            || l.head_stress_survived_all != b.stress_survived_all
            || l.head_window_count != b.window_count
            || l.head_scenario_count != b.scenario_count
            || l.head_effective_trials_count != b.effective_trials_count
            || l.head_m_cum_trials_applied != b.m_cum_trials_applied
        {
            failures.push("bundle_ledger_head_metadata_mismatch".to_owned());
        }
    }
    if let (Some(c), Some(l)) = (comparison, ledger) {
        if c.challenger_dossier_sha256 != l.head_dossier_sha256 {
            failures.push("comparison_ledger_head_dossier_sha256_mismatch".to_owned());
        }
        if c.challenger_inputs_bundle_sha256 != l.head_inputs_bundle_sha256 {
            failures.push("comparison_ledger_head_inputs_sha256_mismatch".to_owned());
        }
        if c.challenger_cohort_label != l.head_cohort_label
            || c.challenger_target_arm != l.head_target_arm
            || c.challenger_joint_verdict != l.head_joint_verdict
            || c.challenger_stress_survived_all != l.head_stress_survived_all
            || c.challenger_window_count != l.head_window_count
            || c.challenger_effective_trials != l.head_effective_trials_count
        {
            failures.push("comparison_ledger_head_metadata_mismatch".to_owned());
        }
    }
    failures
}

/// Evaluate all readiness blocking reasons across supplied governance artifacts and cross-bindings.
pub(super) fn evaluate_packet_blocking_reasons(
    require_all_three: bool,
    bundle: Option<&PacketBundleSummary>,
    comparison: Option<&PacketComparisonSummary>,
    ledger: Option<&PacketLedgerSummary>,
    cross_binding_failures: &[String],
) -> Vec<String> {
    let mut reasons = Vec::new();
    if require_all_three && (bundle.is_none() || comparison.is_none() || ledger.is_none()) {
        reasons.push("missing_required_governance_artifacts".to_owned());
    }
    reasons.extend(cross_binding_failures.iter().cloned());
    if let Some(b) = bundle
        && !b.ready_for_human_signoff
    {
        reasons.push("bundle_not_ready_for_human_signoff".to_owned());
    }
    if let Some(c) = comparison {
        if !c.all_gates_passed {
            reasons.push("comparison_anti_regression_failed".to_owned());
        }
        if c.challenger_joint_verdict != PromotionVerdict::Retain
            || !c.challenger_stress_survived_all
        {
            reasons.push("comparison_challenger_not_retain".to_owned());
        }
        if c.champion_dossier_sha256 == c.challenger_dossier_sha256 {
            reasons.push("comparison_self_comparison_degenerate".to_owned());
        }
        if c.paired_window_count == 0 || c.paired_window_count != c.challenger_window_count {
            reasons.push("comparison_unaligned_windows".to_owned());
        }
        if c.unmatched_champion_scenarios > 0 {
            reasons.push("comparison_unmatched_champion_scenarios".to_owned());
        }
    }
    if let Some(l) = ledger {
        if !l.all_cohorts_parity_passed {
            reasons.push("ledger_parity_or_conservation_failed".to_owned());
        }
        if !l.all_gates_passed {
            reasons.push("ledger_governance_gates_failed".to_owned());
        }
        if l.head_joint_verdict != PromotionVerdict::Retain || !l.head_stress_survived_all {
            reasons.push("ledger_head_cohort_not_retain".to_owned());
        }
        if l.overlapping_window_pairs > 0 || l.duplicate_window_labels > 0 {
            reasons.push("ledger_contains_overlapping_or_duplicate_windows".to_owned());
        }
        if !l.non_decreasing_trials {
            reasons.push("ledger_trial_budget_non_monotonic".to_owned());
        }
    }
    reasons
}

fn validate_bundle_summary(b: &PacketBundleSummary) -> Result<()> {
    validate_canonical_lower_sha256("packet.bundle.bundle_audit_sha256", &b.bundle_audit_sha256)?;
    validate_canonical_lower_sha256("packet.bundle.dossier_sha256", &b.dossier_sha256)?;
    validate_canonical_lower_sha256(
        "packet.bundle.inputs_bundle_sha256",
        &b.inputs_bundle_sha256,
    )?;
    validate_canonical_lower_sha256("packet.bundle.patch_sha256", &b.patch_sha256)?;
    ensure!(
        !b.cohort_label.trim().is_empty() && !b.evaluated_target_arm.trim().is_empty(),
        "packet bundle labels cannot be blank"
    );
    validate_unsealed_identifier("packet.bundle.cohort_label", &b.cohort_label)?;
    validate_unsealed_identifier(
        "packet.bundle.evaluated_target_arm",
        &b.evaluated_target_arm,
    )?;
    ensure!(
        b.window_count >= 1 && b.scenario_count >= 1 && b.effective_trials_count >= 1,
        "packet bundle counts must be >= 1"
    );
    if let Some(m) = b.m_cum_trials_applied {
        ensure!(
            m >= 1 && m <= b.effective_trials_count,
            "packet bundle m_cum_trials_applied invalid"
        );
    }
    if !b.stress_survived_all || b.baseline_verdict == PromotionVerdict::Eliminate {
        ensure!(
            b.joint_verdict == PromotionVerdict::Eliminate,
            "packet bundle failed stress or ELIMINATE baseline requires joint_verdict=ELIMINATE"
        );
    } else if b.joint_verdict == PromotionVerdict::Hold {
        ensure!(
            b.baseline_verdict == PromotionVerdict::Hold,
            "packet bundle joint_verdict=HOLD contradicts baseline_verdict={}",
            b.baseline_verdict.as_str()
        );
    }
    if b.joint_verdict == PromotionVerdict::Retain || b.ready_for_human_signoff {
        ensure!(
            b.joint_verdict == PromotionVerdict::Retain
                && b.baseline_verdict == PromotionVerdict::Retain
                && b.stress_survived_all,
            "packet bundle ready/RETAIN contradicts baseline verdict or stress survival"
        );
    }
    Ok(())
}

fn validate_comparison_summary(c: &PacketComparisonSummary) -> Result<()> {
    validate_canonical_lower_sha256("packet.comparison.comparison_sha256", &c.comparison_sha256)?;
    validate_canonical_lower_sha256(
        "packet.comparison.champion_dossier_sha256",
        &c.champion_dossier_sha256,
    )?;
    validate_canonical_lower_sha256(
        "packet.comparison.challenger_dossier_sha256",
        &c.challenger_dossier_sha256,
    )?;
    validate_canonical_lower_sha256(
        "packet.comparison.challenger_inputs_bundle_sha256",
        &c.challenger_inputs_bundle_sha256,
    )?;
    ensure!(
        !c.champion_cohort_label.trim().is_empty()
            && !c.challenger_cohort_label.trim().is_empty()
            && !c.challenger_target_arm.trim().is_empty(),
        "packet comparison labels cannot be blank"
    );
    validate_unsealed_identifier(
        "packet.comparison.champion_cohort",
        &c.champion_cohort_label,
    )?;
    validate_unsealed_identifier(
        "packet.comparison.challenger_cohort",
        &c.challenger_cohort_label,
    )?;
    validate_unsealed_identifier("packet.comparison.challenger_arm", &c.challenger_target_arm)?;
    ensure!(
        c.challenger_window_count >= 1
            && c.challenger_effective_trials >= 1
            && (c.paired_window_count == 0 || c.paired_window_count == c.challenger_window_count),
        "packet comparison window or trial counts are out of domain"
    );
    if c.champion_dossier_sha256 == c.challenger_dossier_sha256 {
        ensure!(
            c.identical_inputs_bundle
                && c.champion_cohort_label == c.challenger_cohort_label
                && c.paired_window_count == c.challenger_window_count
                && c.unmatched_champion_scenarios == 0,
            "packet comparison equal champion/challenger dossier_sha256 contradicts identical_inputs, labels, windows, or scenarios"
        );
    }
    if c.challenger_joint_verdict == PromotionVerdict::Retain {
        ensure!(
            c.challenger_stress_survived_all,
            "packet comparison challenger RETAIN contradicts challenger_stress_survived_all=false"
        );
    }
    Ok(())
}

fn validate_ledger_summary(l: &PacketLedgerSummary) -> Result<()> {
    validate_canonical_lower_sha256("packet.ledger.ledger_sha256", &l.ledger_sha256)?;
    validate_canonical_lower_sha256("packet.ledger.head_chain_sha256", &l.head_chain_sha256)?;
    validate_canonical_lower_sha256("packet.ledger.head_dossier_sha256", &l.head_dossier_sha256)?;
    validate_canonical_lower_sha256(
        "packet.ledger.head_inputs_bundle_sha256",
        &l.head_inputs_bundle_sha256,
    )?;
    ensure!(
        !l.head_cohort_label.trim().is_empty() && !l.head_target_arm.trim().is_empty(),
        "packet ledger head labels cannot be blank"
    );
    validate_unsealed_identifier("packet.ledger.head_cohort", &l.head_cohort_label)?;
    validate_unsealed_identifier("packet.ledger.head_arm", &l.head_target_arm)?;
    ensure!(
        l.cohort_count >= 1
            && l.retain_cohort_count <= l.cohort_count
            && l.tracked_dossier_sha256s.len() == l.cohort_count
            && l.head_window_count >= 1
            && l.head_scenario_count >= 1
            && l.head_effective_trials_count >= 1,
        "packet ledger counts are out of domain"
    );
    if let Some(m) = l.head_m_cum_trials_applied {
        ensure!(
            m >= 1 && m <= l.head_effective_trials_count,
            "packet ledger head_m_cum_trials_applied invalid"
        );
    }
    let mut seen = BTreeSet::new();
    for (idx, sha) in l.tracked_dossier_sha256s.iter().enumerate() {
        validate_canonical_lower_sha256(&format!("packet.ledger.tracked[{idx}]"), sha)?;
        ensure!(
            seen.insert(sha.as_str()),
            "packet ledger tracked_dossier_sha256s contains duplicate digest '{sha}'"
        );
    }
    ensure!(
        l.tracked_dossier_sha256s.last().map(String::as_str)
            == Some(l.head_dossier_sha256.as_str()),
        "packet ledger head_dossier_sha256 does not match last tracked digest"
    );
    if l.all_gates_passed {
        ensure!(
            l.all_cohorts_parity_passed,
            "packet ledger all_gates_passed=true contradicts all_cohorts_parity_passed=false"
        );
    }
    if !l.head_stress_survived_all || l.head_baseline_verdict == PromotionVerdict::Eliminate {
        ensure!(
            l.head_joint_verdict == PromotionVerdict::Eliminate,
            "packet ledger failed head stress or ELIMINATE baseline requires head_joint_verdict=ELIMINATE"
        );
    } else if l.all_cohorts_parity_passed {
        ensure!(
            l.head_joint_verdict == l.head_baseline_verdict,
            "packet ledger parity-clean surviving head cohort must match head_baseline_verdict"
        );
    }
    if l.head_joint_verdict == PromotionVerdict::Retain {
        ensure!(
            l.head_baseline_verdict == PromotionVerdict::Retain
                && l.head_stress_survived_all
                && l.retain_cohort_count >= 1,
            "packet ledger head RETAIN contradicts baseline/stress/retain_cohort_count"
        );
    } else {
        ensure!(
            l.retain_cohort_count < l.cohort_count,
            "packet ledger non-RETAIN head cohort contradicts retain_cohort_count == cohort_count"
        );
    }
    if l.cohort_count == 1 {
        ensure!(
            l.non_decreasing_trials
                && l.duplicate_window_labels == 0
                && l.all_cohorts_stress_survived == l.head_stress_survived_all,
            "packet ledger single-cohort summary invariants violated"
        );
    } else if l.non_decreasing_trials {
        ensure!(
            l.head_m_cum_trials_applied.is_some(),
            "packet ledger multi-cohort non_decreasing_trials=true requires head_m_cum_trials_applied=Some(..)"
        );
    }
    if !l.all_cohorts_stress_survived || !l.all_cohorts_parity_passed {
        ensure!(
            l.retain_cohort_count < l.cohort_count,
            "packet ledger failed cohort stress or parity contradicts retain_cohort_count == cohort_count"
        );
    }
    if l.all_cohorts_stress_survived {
        ensure!(
            l.head_stress_survived_all,
            "packet ledger all_cohorts_stress_survived=true contradicts head_stress_survived_all=false"
        );
    }
    Ok(())
}

/// Cryptographically and semantically verify a serialized [`OfflineReleasePacketAuditReport`].
pub fn verify_release_packet_audit_digest(report: &OfflineReleasePacketAuditReport) -> Result<()> {
    ensure!(
        report.schema_version == RELEASE_PACKET_AUDIT_SCHEMA_VERSION,
        "unsupported release packet schema_version '{}'",
        report.schema_version
    );
    ensure!(
        !report.live_authorized && report.requires_explicit_operator_review,
        "release packet audit must remain strictly offline (live_authorized=false, requires_explicit_operator_review=true)"
    );
    ensure!(
        report.bundle.is_some() || report.comparison.is_some() || report.ledger.is_some(),
        "release packet audit must contain at least one verified artifact summary"
    );
    validate_canonical_lower_sha256("packet.packet_audit_sha256", &report.packet_audit_sha256)?;

    if let Some(b) = &report.bundle {
        validate_bundle_summary(b)?;
    }
    if let Some(c) = &report.comparison {
        validate_comparison_summary(c)?;
    }
    if let Some(l) = &report.ledger {
        validate_ledger_summary(l)?;
    }

    let expected_champ_tracked = match (&report.comparison, &report.ledger) {
        (Some(c), Some(l)) => Some(
            l.tracked_dossier_sha256s
                .iter()
                .any(|s| s == &c.champion_dossier_sha256),
        ),
        _ => None,
    };
    ensure!(
        report.champion_tracked_in_ledger == expected_champ_tracked,
        "release packet champion_tracked_in_ledger inconsistent with comparison and ledger"
    );
    if let (Some(c), Some(l), Some(true)) =
        (&report.comparison, &report.ledger, expected_champ_tracked)
    {
        let same_digest = c.champion_dossier_sha256 == l.head_dossier_sha256;
        let same_label = c.champion_cohort_label == l.head_cohort_label;
        ensure!(
            same_digest == same_label,
            "release packet ledger-tracked champion digest/label identity contradicts ledger head"
        );
        if !same_digest {
            ensure!(
                !c.champion_cohort_label
                    .trim()
                    .eq_ignore_ascii_case(l.head_cohort_label.trim()),
                "release packet distinct ledger-tracked champion collides case-insensitively with ledger head cohort_label"
            );
        }
    }

    let expected_cross = evaluate_packet_cross_bindings(
        report.bundle.as_ref(),
        report.comparison.as_ref(),
        report.ledger.as_ref(),
    );
    ensure!(
        report.cross_binding_failures == expected_cross
            && report.all_cross_bindings_ok == expected_cross.is_empty(),
        "release packet cross_binding_failures or all_cross_bindings_ok inconsistent"
    );
    let expected_blocking = evaluate_packet_blocking_reasons(
        report.require_all_three,
        report.bundle.as_ref(),
        report.comparison.as_ref(),
        report.ledger.as_ref(),
        &expected_cross,
    );
    ensure!(
        report.blocking_reasons == expected_blocking
            && report.packet_ready_for_human_signoff == expected_blocking.is_empty(),
        "release packet blocking_reasons or packet_ready_for_human_signoff inconsistent"
    );
    let expected_sha = compute_canonical_packet_audit_sha256(report)?;
    ensure!(
        report.packet_audit_sha256 == expected_sha,
        "packet_audit_sha256 mismatch: stored={} recomputed={expected_sha}",
        report.packet_audit_sha256
    );
    Ok(())
}

impl OfflineReleasePacketAuditReport {
    /// Render a sanitized executive Markdown human sign-off verification packet
    /// (permanently stamped `live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# AlephTX Offline Governance Release-Packet Verification\n"
        );
        let _ = writeln!(out, "| Gate / Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| Packet Ready For Human Sign-Off | **{}** (`live_authorized={}`) |",
            self.packet_ready_for_human_signoff, self.live_authorized
        );
        let _ = writeln!(
            out,
            "| All Cross-Artifact Bindings OK | `{}` (`require_all_three={}`) |",
            self.all_cross_bindings_ok, self.require_all_three
        );
        if let Some(b) = &self.bundle {
            let _ = writeln!(
                out,
                "| Promotion Bundle | cohort=`{}` arm=`{}` verdict=**{}** ready=`{}` sha=`{}` |",
                sanitize_md_cell(&b.cohort_label),
                sanitize_md_cell(&b.evaluated_target_arm),
                b.joint_verdict.as_str(),
                b.ready_for_human_signoff,
                sanitize_md_cell(&b.bundle_audit_sha256),
            );
        }
        if let Some(c) = &self.comparison {
            let _ = writeln!(
                out,
                "| Champion vs Challenger | `{}` -> `{}` arm=`{}` verdict=**{}** passed=`{}` sha=`{}` |",
                sanitize_md_cell(&c.champion_cohort_label),
                sanitize_md_cell(&c.challenger_cohort_label),
                sanitize_md_cell(&c.challenger_target_arm),
                c.challenger_joint_verdict.as_str(),
                c.all_gates_passed,
                sanitize_md_cell(&c.comparison_sha256),
            );
        }
        if let Some(l) = &self.ledger {
            let _ = writeln!(
                out,
                "| Multi-Cohort Ledger | cohorts={} (retain={}) head=`{}` monotonic=`{}` overlaps={} sha=`{}` |",
                l.cohort_count,
                l.retain_cohort_count,
                sanitize_md_cell(&l.head_cohort_label),
                l.non_decreasing_trials,
                l.overlapping_window_pairs,
                sanitize_md_cell(&l.ledger_sha256),
            );
        }
        if let Some(tracked) = self.champion_tracked_in_ledger {
            let _ = writeln!(out, "| Champion Tracked In Ledger | `{tracked}` |");
        }
        let _ = writeln!(
            out,
            "| Packet Audit SHA-256 | `{}` |",
            sanitize_md_cell(&self.packet_audit_sha256)
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(
                out,
                "| Blocking Reasons | {} |",
                sanitize_md_cell(&self.blocking_reasons.join(", "))
            );
        }
        out
    }
}
