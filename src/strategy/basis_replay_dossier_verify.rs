//! Deep cryptographic and semantic verification for serialized [`WalkForwardPromotionDossier`]
//! artifacts (`Milestone 32A`). Verifies schema tag, input provenance bundle SHA-256, canonical
//! dossier SHA-256, per-scenario walk-forward aggregate invariants, Attack-5 survival flags,
//! worst-scenario ranking, and full baseline/scenario DSR+Bootstrap+PBO promotion recomputation.

use super::super::ablation::guard::{validate_unsealed_identifier, validate_unsealed_path};
use super::super::concentration::concentration_audits_match;
use super::super::efficiency::efficiency_audits_match;
use super::super::elasticity::{
    StressElasticityPolicy, compute_stress_sensitivity_audit, stress_sensitivity_audits_match,
    verify_elasticity_policy_matches_or_tightens,
};
use super::super::fdr::multiple_testing_audits_match;
use super::super::promotion::{
    WalkForwardPromotionAudit, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
    verify_report_aggregates,
};
use super::super::regime::regime_audits_match;
use super::super::stability::stability_audits_match;
use super::super::stress::{
    WalkForwardStressScenario, WalkForwardStressSpec, is_worse_scenario_outcome,
    pick_best_arm_index, select_default_target_arm,
};
use super::super::tail::tail_risk_audits_match;
use super::super::walkforward::{WalkForwardCalibrationMode, load_manifest_and_configs};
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
                && concentration_audits_match(sa.concentration.as_ref(), ra.concentration.as_ref())
                && multiple_testing_audits_match(sa.fdr.as_ref(), ra.fdr.as_ref())
                && stability_audits_match(sa.stability.as_ref(), ra.stability.as_ref())
                && efficiency_audits_match(sa.efficiency.as_ref(), ra.efficiency.as_ref())
                && tail_risk_audits_match(sa.tail_risk.as_ref(), ra.tail_risk.as_ref())
                && regime_audits_match(sa.regime.as_ref(), ra.regime.as_ref()),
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
        validate_unsealed_identifier(
            "scenario.walkforward.cohort_label",
            &sc.walkforward.cohort_label,
        )?;
        for w in &sc.walkforward.windows {
            validate_unsealed_identifier("window.window_label", &w.window_label)?;
            validate_unsealed_identifier(
                "window.calibration.cohort_label",
                &w.calibration.cohort_label,
            )?;
            validate_unsealed_identifier("window.ablation.cohort_label", &w.ablation.cohort_label)?;
            for arm in &w.ablation.arms {
                for sym in &arm.same_kernel.symbol_equity_deltas {
                    validate_unsealed_identifier("window.symbol", &sym.symbol)?;
                }
            }
        }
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
    let elasticity_failures_empty = match &sr.sensitivity_audit {
        None => true,
        Some(stored_sens) => {
            let recomputed_sens =
                compute_stress_sensitivity_audit(&sr.scenarios, stored_sens.policy)?;
            ensure!(
                stress_sensitivity_audits_match(stored_sens, &recomputed_sens),
                "stress_report sensitivity_audit is inconsistent with scenarios"
            );
            recomputed_sens.elasticity_gate_failures.is_empty()
        }
    };
    let survived_all =
        sr.scenarios.iter().all(|s| s.scenario_survived) && elasticity_failures_empty;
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
    validate_unsealed_identifier("dossier.cohort_label", &dossier.cohort_label)?;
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
        validate_unsealed_identifier("dossier.input_digests.logical_ref", &d.logical_ref)?;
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

fn stress_scenarios_match(a: &WalkForwardStressScenario, b: &WalkForwardStressScenario) -> bool {
    a.label.trim() == b.label.trim()
        && f64_close(a.extra_fee_bps_per_leg, b.extra_fee_bps_per_leg)
        && a.add_primary_order_delay_ms == b.add_primary_order_delay_ms
        && a.add_hedge_order_delay_ms == b.add_hedge_order_delay_ms
        && a.add_primary_feed_delay_ms == b.add_primary_feed_delay_ms
        && a.add_hedge_feed_delay_ms == b.add_hedge_feed_delay_ms
        && f64_close(a.min_survival_equity_usd, b.min_survival_equity_usd)
        && a.max_survival_orphans == b.max_survival_orphans
}

fn cap_at_least_as_strict(dossier_cap: Option<f64>, spec_cap: Option<f64>) -> bool {
    match spec_cap {
        None => true,
        Some(sc) => dossier_cap.is_some_and(|dc| dc.is_finite() && dc <= sc + 1e-12),
    }
}

fn floor_at_least_as_strict(dossier_floor: Option<f64>, spec_floor: Option<f64>) -> bool {
    match spec_floor {
        None => true,
        Some(sf) => dossier_floor.is_some_and(|df| df.is_finite() && df + 1e-12 >= sf),
    }
}

fn verify_policy_matches_or_tightens_spec(
    dossier_pol: &WalkForwardPromotionPolicy,
    spec_pol: &WalkForwardPromotionPolicy,
) -> Result<()> {
    let fixed_match = dossier_pol.min_windows == spec_pol.min_windows
        && f64_close(
            dossier_pol.min_breakeven_extra_bps,
            spec_pol.min_breakeven_extra_bps,
        )
        && f64_close(
            dossier_pol.max_stitched_drawdown_usd,
            spec_pol.max_stitched_drawdown_usd,
        )
        && f64_close(
            dossier_pol.max_window_drawdown_usd,
            spec_pol.max_window_drawdown_usd,
        )
        && dossier_pol.max_total_orphans == spec_pol.max_total_orphans
        && f64_close(dossier_pol.min_dsr_prob, spec_pol.min_dsr_prob)
        && f64_close(
            dossier_pol.min_prob_beat_baseline,
            spec_pol.min_prob_beat_baseline,
        )
        && dossier_pol.bootstrap_samples == spec_pol.bootstrap_samples
        && dossier_pol.bootstrap_block_len == spec_pol.bootstrap_block_len
        && dossier_pol.bootstrap_seed == spec_pol.bootstrap_seed
        && opt_f64_close(
            dossier_pol.historical_trial_sr_std,
            spec_pol.historical_trial_sr_std,
        )
        && dossier_pol.pbo_objective == spec_pol.pbo_objective
        && opt_f64_close(
            dossier_pol.min_ex_best_window_equity_usd,
            spec_pol.min_ex_best_window_equity_usd,
        )
        && opt_f64_close(
            dossier_pol.min_ex_best_symbol_equity_usd,
            spec_pol.min_ex_best_symbol_equity_usd,
        );
    let embargo_ok = match spec_pol.pbo_embargo_windows {
        None => true,
        Some(se) => dossier_pol.pbo_embargo_windows.is_some_and(|de| de >= se),
    };
    let late_half_ok =
        !spec_pol.require_positive_late_half || dossier_pol.require_positive_late_half;
    let consec_ok = match spec_pol.max_consecutive_losing_windows {
        None => true,
        Some(sc) => dossier_pol
            .max_consecutive_losing_windows
            .is_some_and(|dc| dc <= sc),
    };
    let trail_ok = match spec_pol.max_trailing_losing_windows {
        None => true,
        Some(sc) => dossier_pol
            .max_trailing_losing_windows
            .is_some_and(|dc| dc <= sc),
    };
    let dd_dur_ok = match spec_pol.max_drawdown_duration_windows {
        None => true,
        Some(sc) => dossier_pol
            .max_drawdown_duration_windows
            .is_some_and(|dc| dc <= sc),
    };
    let both_regimes_ok =
        !spec_pol.require_both_regimes_positive || dossier_pol.require_both_regimes_positive;
    ensure!(
        fixed_match
            && embargo_ok
            && late_half_ok
            && consec_ok
            && trail_ok
            && dd_dur_ok
            && both_regimes_ok
            && cap_at_least_as_strict(dossier_pol.max_pbo, spec_pol.max_pbo)
            && cap_at_least_as_strict(
                dossier_pol.max_top_window_share,
                spec_pol.max_top_window_share
            )
            && cap_at_least_as_strict(
                dossier_pol.max_top_symbol_share,
                spec_pol.max_top_symbol_share
            )
            && cap_at_least_as_strict(dossier_pol.max_by_fdr_q, spec_pol.max_by_fdr_q)
            && cap_at_least_as_strict(dossier_pol.max_holm_fwer_p, spec_pol.max_holm_fwer_p)
            && cap_at_least_as_strict(
                dossier_pol.max_fee_to_gross_edge_ratio,
                spec_pol.max_fee_to_gross_edge_ratio,
            )
            && floor_at_least_as_strict(dossier_pol.min_net_edge_bps, spec_pol.min_net_edge_bps)
            && floor_at_least_as_strict(
                dossier_pol.min_window_profit_factor,
                spec_pol.min_window_profit_factor,
            )
            && cap_at_least_as_strict(
                dossier_pol.max_delayed_miss_rate,
                spec_pol.max_delayed_miss_rate,
            )
            && cap_at_least_as_strict(
                dossier_pol.max_window_cvar95_loss_usd,
                spec_pol.max_window_cvar95_loss_usd,
            )
            && cap_at_least_as_strict(
                dossier_pol.max_ulcer_index_usd,
                spec_pol.max_ulcer_index_usd
            )
            && cap_at_least_as_strict(
                dossier_pol.max_regime_dominance_share,
                spec_pol.max_regime_dominance_share
            ),
        "dossier promotion_policy is weaker than or inconsistent with preregistered stress spec"
    );
    Ok(())
}

/// Bind a verified [`WalkForwardPromotionDossier`] semantically to the preregistered
/// [`WalkForwardStressSpec`] loaded by `--verify-spec-inputs`: scenarios, target_arm,
/// calibration_mode, window labels, minimum `min_m_cum_trials` floor across spec and manifests,
/// and promotion_policy strictness.
pub(super) fn verify_dossier_matches_stress_spec(
    dossier: &WalkForwardPromotionDossier,
    spec_path: &Path,
    spec: &WalkForwardStressSpec,
) -> Result<()> {
    ensure!(
        spec.scenarios[0].is_zero_stress(),
        "verify_spec_inputs requires scenarios[0] ('{}') to be an unstressed baseline",
        spec.scenarios[0].label.trim()
    );
    let sr = &dossier.stress_report;
    ensure!(
        sr.scenarios.len() == spec.scenarios.len(),
        "dossier scenario count ({}) does not match stress spec scenario count ({})",
        sr.scenarios.len(),
        spec.scenarios.len()
    );
    for (idx, (sc_rep, sc_spec)) in sr.scenarios.iter().zip(spec.scenarios.iter()).enumerate() {
        ensure!(
            stress_scenarios_match(&sc_rep.scenario, sc_spec),
            "dossier scenarios[{idx}] ('{}') does not match stress spec ('{}')",
            sc_rep.scenario.label.trim(),
            sc_spec.label.trim()
        );
        ensure!(
            sc_rep.walkforward.calibration_mode == spec.walkforward.calibration_mode,
            "dossier scenarios[{idx}] calibration_mode does not match stress spec"
        );
        ensure!(
            sc_rep.walkforward.windows.len() == spec.walkforward.windows.len(),
            "dossier scenarios[{idx}] window count ({}) does not match stress spec ({})",
            sc_rep.walkforward.windows.len(),
            spec.walkforward.windows.len()
        );
        for (w_rep, w_spec) in sc_rep
            .walkforward
            .windows
            .iter()
            .zip(spec.walkforward.windows.iter())
        {
            ensure!(
                w_rep.window_label.trim() == w_spec.window_label.trim(),
                "dossier scenarios[{idx}] window_label '{}' does not match stress spec '{}'",
                w_rep.window_label.trim(),
                w_spec.window_label.trim()
            );
        }
    }
    let expected_target = match &spec.target_arm {
        Some(explicit_target) => explicit_target.trim().to_owned(),
        None => select_default_target_arm(&sr.scenarios[0].walkforward),
    };
    ensure!(
        dossier.evaluated_target_arm == expected_target,
        "dossier evaluated_target_arm '{}' does not match expected stress spec target_arm '{expected_target}'",
        dossier.evaluated_target_arm
    );

    let spec_dir = spec_path.parent();
    let mut min_trials: Option<u64> =
        match (spec.min_m_cum_trials, spec.walkforward.min_m_cum_trials) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    for w in &spec.walkforward.windows {
        let w_label = w.window_label.trim();
        let calib_label = format!("{}_{}", dossier.cohort_label, w_label);
        let mp = resolve_manifest_path(spec_dir, &w.manifest_path);
        validate_unsealed_path("verify_spec_inputs manifest_path", &mp)?;
        let (em, _) = load_manifest_and_configs(&calib_label, &mp)?;
        if let Some(m) = em.min_m_cum_trials {
            min_trials = Some(min_trials.map_or(m, |c| c.max(m)));
        }
        if spec.walkforward.calibration_mode == WalkForwardCalibrationMode::PriorWindow
            && let Some(raw_cp) = &w.calibration_manifest_path
        {
            let cp = resolve_manifest_path(spec_dir, raw_cp);
            validate_unsealed_path("verify_spec_inputs calibration_manifest_path", &cp)?;
            let (pm, _) = load_manifest_and_configs(&calib_label, &cp)?;
            if let Some(m) = pm.min_m_cum_trials {
                min_trials = Some(min_trials.map_or(m, |c| c.max(m)));
            }
        }
    }
    if let Some(req_min) = min_trials {
        ensure!(
            dossier.effective_trials_count >= req_min
                && dossier.m_cum_trials_applied.is_some_and(|m| m >= req_min),
            "dossier effective_trials_count ({}) / m_cum_trials_applied ({:?}) below stress spec min_m_cum_trials floor ({req_min})",
            dossier.effective_trials_count,
            dossier.m_cum_trials_applied
        );
    }

    let expected_base_pol = spec.walkforward.promotion_policy.unwrap_or_default();
    for (idx, sc) in sr.scenarios.iter().enumerate() {
        let promo = sc.walkforward.promotion_audit.as_ref().with_context(|| {
            format!("dossier scenarios[{idx}] missing required promotion_audit")
        })?;
        verify_policy_matches_or_tightens_spec(&promo.policy, &expected_base_pol)?;
    }
    let spec_elast = spec.elasticity_policy.unwrap_or_default();
    let dossier_elast = sr
        .sensitivity_audit
        .as_ref()
        .map_or_else(StressElasticityPolicy::default, |s| s.policy);
    verify_elasticity_policy_matches_or_tightens(&dossier_elast, &spec_elast)?;
    Ok(())
}
