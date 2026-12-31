//! Deep cryptographic and semantic verification for serialized [`WalkForwardPromotionDossier`]
//! artifacts (`Milestone 32A`). Verifies schema tag, input provenance bundle SHA-256, canonical
//! dossier SHA-256, per-scenario walk-forward aggregate invariants, Attack-5 survival flags,
//! worst-scenario ranking, and full baseline/scenario DSR+Bootstrap+PBO promotion recomputation.

use super::super::concentration::concentration_audits_match;
use super::super::promotion::{
    WalkForwardPromotionAudit, evaluate_walkforward_promotion, verify_report_aggregates,
};
use super::super::stress::{is_worse_scenario_outcome, pick_best_arm_index};
use super::super::*;
use super::{
    PROMOTION_DOSSIER_SCHEMA_VERSION, WalkForwardPromotionDossier,
    compute_canonical_dossier_sha256, compute_inputs_bundle_sha256, evaluate_joint_verdict,
    validate_optional_sha256_hex,
};
use std::collections::HashSet;

fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn opt_f64_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => f64_close(x, y),
        _ => false,
    }
}

fn verify_promotion_audit_matches(
    label: &str,
    stored: &WalkForwardPromotionAudit,
    recomputed: &WalkForwardPromotionAudit,
) -> Result<()> {
    ensure!(
        stored.policy == recomputed.policy
            && stored.effective_trials_count == recomputed.effective_trials_count
            && stored.window_count == recomputed.window_count
            && stored.effective_block_len == recomputed.effective_block_len
            && stored.recommended_overall_verdict == recomputed.recommended_overall_verdict
            && stored.best_retained_arm == recomputed.best_retained_arm
            && stored.arms.len() == recomputed.arms.len(),
        "{label}: stored promotion_audit header is inconsistent with walkforward windows"
    );
    match (&stored.pbo_audit, &recomputed.pbo_audit) {
        (None, None) => {}
        (Some(s), Some(r)) => {
            ensure!(
                s.config == r.config
                    && s.window_count == r.window_count
                    && s.eligible_arm_count == r.eligible_arm_count
                    && s.effective_embargo_windows == r.effective_embargo_windows
                    && s.exhaustive == r.exhaustive
                    && s.total_splits_evaluated == r.total_splits_evaluated
                    && s.skipped_splits_due_to_purge == r.skipped_splits_due_to_purge
                    && s.skipped_splits_due_to_degenerate_scores
                        == r.skipped_splits_due_to_degenerate_scores
                    && f64_close(s.pbo, r.pbo)
                    && f64_close(s.prob_oos_loss, r.prob_oos_loss)
                    && f64_close(s.mean_logit, r.mean_logit)
                    && f64_close(s.median_logit, r.median_logit)
                    && opt_f64_close(s.oos_degradation_slope, r.oos_degradation_slope)
                    && s.arm_selection_stats.len() == r.arm_selection_stats.len()
                    && s.arm_selection_stats
                        .iter()
                        .zip(r.arm_selection_stats.iter())
                        .all(|(a, b)| {
                            a.name == b.name
                                && a.is_win_count == b.is_win_count
                                && f64_close(a.is_win_fraction, b.is_win_fraction)
                        }),
                "{label}: stored pbo_audit is inconsistent with walkforward windows"
            );
        }
        _ => anyhow::bail!("{label}: stored pbo_audit presence mismatch"),
    }
    for (sa, ra) in stored.arms.iter().zip(recomputed.arms.iter()) {
        ensure!(
            sa.name == ra.name
                && sa.verdict == ra.verdict
                && sa.elimination_reasons == ra.elimination_reasons
                && sa.hold_reasons == ra.hold_reasons
                && opt_f64_close(sa.observed_window_sharpe, ra.observed_window_sharpe)
                && opt_f64_close(sa.sr0_null_threshold, ra.sr0_null_threshold)
                && opt_f64_close(sa.dsr_prob, ra.dsr_prob)
                && opt_f64_close(sa.prob_beat_baseline, ra.prob_beat_baseline)
                && f64_close(sa.cum_eq_ci90_low_usd, ra.cum_eq_ci90_low_usd)
                && f64_close(sa.cum_eq_ci90_high_usd, ra.cum_eq_ci90_high_usd)
                && f64_close(sa.delta_eq_ci90_low_usd, ra.delta_eq_ci90_low_usd)
                && f64_close(sa.delta_eq_ci90_high_usd, ra.delta_eq_ci90_high_usd)
                && concentration_audits_match(sa.concentration.as_ref(), ra.concentration.as_ref()),
            "{label}: stored arm promotion audit '{}' is inconsistent with walkforward windows",
            ra.name
        );
    }
    Ok(())
}

fn verify_stress_report_semantics(dossier: &WalkForwardPromotionDossier) -> Result<()> {
    let sr = &dossier.stress_report;
    ensure!(
        dossier.cohort_label == sr.cohort_label,
        "dossier cohort_label '{}' does not match stress_report.cohort_label '{}'",
        dossier.cohort_label,
        sr.cohort_label
    );
    ensure!(
        dossier.m_cum_trials_applied.is_none_or(|m| m >= 1),
        "dossier m_cum_trials_applied must be >= 1 when present"
    );
    ensure!(
        !sr.scenarios.is_empty() && sr.scenario_count == sr.scenarios.len(),
        "dossier stress_report scenario_count ({}) does not match scenarios.len() ({})",
        sr.scenario_count,
        sr.scenarios.len()
    );
    ensure!(
        sr.scenarios[0].scenario.is_zero_stress(),
        "dossier scenarios[0] ('{}') must be an unstressed baseline",
        sr.scenarios[0].scenario.label.trim()
    );

    let mut seen_labels = HashSet::with_capacity(sr.scenarios.len());
    let mut worst_idx = 0_usize;
    let mut worst_survived = true;
    let mut worst_eq = f64::INFINITY;
    let mut worst_dd = 0.0_f64;

    for (idx, sc) in sr.scenarios.iter().enumerate() {
        sc.scenario.validate()?;
        let sc_label = sc.scenario.label.trim();
        ensure!(
            seen_labels.insert(sc_label.to_owned()),
            "duplicate stress scenario label '{sc_label}' in dossier"
        );
        let _ = verify_report_aggregates(&sc.walkforward)?;
        ensure!(
            sc.target_arm_name == sr.evaluated_target_arm,
            "scenario '{sc_label}' target_arm_name '{}' does not match '{}'",
            sc.target_arm_name,
            sr.evaluated_target_arm
        );
        let target = sc
            .walkforward
            .arms
            .iter()
            .find(|a| a.name == sr.evaluated_target_arm)
            .with_context(|| {
                format!(
                    "target arm '{}' missing in scenario '{sc_label}'",
                    sr.evaluated_target_arm
                )
            })?;
        let best_arm = pick_best_arm_index(&sc.walkforward.arms)
            .map_or(&sc.walkforward.arms[0], |b| &sc.walkforward.arms[b]);

        let mut failures = Vec::new();
        if !sc.walkforward.all_parity_passed || !sc.walkforward.all_conservation_passed {
            failures.push("scenario_dual_kernel_parity_or_conservation_failed".to_owned());
        }
        if !target.all_windows_parity_passed || !target.all_windows_conservation_passed {
            failures.push("target_arm_parity_or_conservation_failed".to_owned());
        }
        if !target.cumulative_terminal_equity_usd.is_finite()
            || target.cumulative_terminal_equity_usd <= sc.scenario.min_survival_equity_usd
        {
            failures.push(format!(
                "target_equity_below_survival_floor({:+.4}<={:+.4})",
                target.cumulative_terminal_equity_usd, sc.scenario.min_survival_equity_usd
            ));
        }
        if target.total_single_leg_orphans > sc.scenario.max_survival_orphans {
            failures.push(format!(
                "target_orphans_exceeded({}>{})",
                target.total_single_leg_orphans, sc.scenario.max_survival_orphans
            ));
        }
        let survived = failures.is_empty();
        ensure!(
            f64_close(
                sc.target_cum_equity_usd,
                target.cumulative_terminal_equity_usd
            ) && f64_close(
                sc.target_stitched_drawdown_usd,
                target.stitched_close_max_drawdown_usd
            ) && f64_close(
                sc.target_worst_window_drawdown_usd,
                target.worst_window_drawdown_usd
            ) && opt_f64_close(
                sc.target_aggregate_breakeven_extra_bps,
                target.aggregate_breakeven_extra_bps
            ) && sc.target_total_orphans == target.total_single_leg_orphans
                && sc.target_parity_passed == target.all_windows_parity_passed
                && sc.target_conservation_passed == target.all_windows_conservation_passed
                && sc.best_arm_name == best_arm.name
                && f64_close(
                    sc.best_arm_cum_equity_usd,
                    best_arm.cumulative_terminal_equity_usd
                )
                && sc.scenario_survived == survived
                && sc.survival_failure_reasons == failures,
            "scenario '{sc_label}' summary fields are inconsistent with walkforward report"
        );

        if let Some(audit) = &sc.walkforward.promotion_audit {
            let recomputed = evaluate_walkforward_promotion(
                &sc.walkforward,
                dossier.m_cum_trials_applied,
                &audit.policy,
            )?;
            verify_promotion_audit_matches(&format!("scenario '{sc_label}'"), audit, &recomputed)?;
        }

        if idx == 0
            || is_worse_scenario_outcome(
                survived,
                target.cumulative_terminal_equity_usd,
                worst_survived,
                worst_eq,
            )
        {
            worst_idx = idx;
            worst_survived = survived;
            worst_eq = target.cumulative_terminal_equity_usd;
        }
        if target.stitched_close_max_drawdown_usd.is_finite() {
            worst_dd = worst_dd.max(target.stitched_close_max_drawdown_usd);
        }
    }

    let all_parity = sr.scenarios.iter().all(|s| s.walkforward.all_parity_passed);
    let all_cons = sr
        .scenarios
        .iter()
        .all(|s| s.walkforward.all_conservation_passed);
    let survived_all = sr.scenarios.iter().all(|s| s.scenario_survived);
    let worst_label = sr.scenarios[worst_idx].scenario.label.trim();
    ensure!(
        sr.all_scenarios_parity_passed == all_parity
            && sr.all_scenarios_conservation_passed == all_cons
            && sr.survived_all_scenarios == survived_all
            && sr.worst_scenario_label == worst_label
            && f64_close(sr.worst_target_cum_equity_usd, worst_eq)
            && f64_close(sr.worst_target_stitched_drawdown_usd, worst_dd),
        "stress_report top-level envelope summary is inconsistent with scenarios"
    );
    Ok(())
}

/// Cryptographically and logically verify a serialized [`WalkForwardPromotionDossier`]: checks
/// schema tag, `inputs_bundle_sha256`, canonical `dossier_sha256`, deep per-scenario walk-forward
/// aggregates + survival + DSR/Bootstrap/PBO promotion recomputation, and consistency of
/// `joint_verdict` and top-level flags against `stress_report`.
pub fn verify_dossier_digest(dossier: &WalkForwardPromotionDossier) -> Result<()> {
    ensure!(
        dossier.schema_version == PROMOTION_DOSSIER_SCHEMA_VERSION,
        "unsupported dossier schema_version '{}'",
        dossier.schema_version
    );
    validate_optional_sha256_hex(
        "dossier.inputs_bundle_sha256",
        Some(&dossier.inputs_bundle_sha256),
    )?;
    validate_optional_sha256_hex("dossier.dossier_sha256", Some(&dossier.dossier_sha256))?;
    ensure!(
        !dossier.input_digests.is_empty(),
        "dossier input_digests cannot be empty"
    );
    for d in &dossier.input_digests {
        validate_optional_sha256_hex(
            &format!("input_digests[{}].sha256", d.logical_ref),
            Some(&d.sha256),
        )?;
    }
    let expected_inputs_sha = compute_inputs_bundle_sha256(&dossier.input_digests);
    ensure!(
        dossier.inputs_bundle_sha256 == expected_inputs_sha,
        "dossier inputs_bundle_sha256 mismatch: stored={} recomputed={expected_inputs_sha}",
        dossier.inputs_bundle_sha256
    );
    let expected_dossier_sha = compute_canonical_dossier_sha256(dossier)?;
    ensure!(
        dossier.dossier_sha256 == expected_dossier_sha,
        "dossier_sha256 mismatch: stored={} recomputed={expected_dossier_sha}",
        dossier.dossier_sha256
    );

    verify_stress_report_semantics(dossier)?;

    let (joint, base_v, trials, reasons) = evaluate_joint_verdict(&dossier.stress_report)?;
    ensure!(
        dossier.evaluated_target_arm == dossier.stress_report.evaluated_target_arm
            && dossier.joint_verdict == joint
            && dossier.baseline_verdict == base_v
            && dossier.effective_trials_count == trials
            && dossier.stress_survived_all == dossier.stress_report.survived_all_scenarios
            && dossier.all_scenarios_parity_passed
                == dossier.stress_report.all_scenarios_parity_passed
            && dossier.all_scenarios_conservation_passed
                == dossier.stress_report.all_scenarios_conservation_passed
            && dossier.blocking_reasons == reasons,
        "dossier top-level summary fields are inconsistent with stress_report"
    );
    Ok(())
}
