//! Cryptographic & semantic digest verification, anti-regression gate evaluation, and sanitized
//! Markdown rendering for [`super::DossierComparisonReport`] (`Milestone 37B`).

use super::super::ablation::guard::validate_unsealed_identifier;
use super::super::dossier::validate_optional_sha256_hex;
use super::super::promotion::PromotionVerdict;
use super::super::stability::sanitize_md_cell;
use super::{
    DOSSIER_COMPARISON_SCHEMA_VERSION, DossierComparisonPolicy, DossierComparisonReport,
    ScenarioComparisonDiff, checked_i64_diff, compute_canonical_comparison_sha256,
};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;
use std::fmt::Write as _;

pub(super) fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

pub(super) struct ComparisonGateInputs<'a> {
    pub policy: &'a DossierComparisonPolicy,
    pub identical_inputs_bundle: bool,
    pub windows_aligned: bool,
    pub unmatched_champion_scenarios: usize,
    pub challenger_joint_verdict: PromotionVerdict,
    pub challenger_stress_survived_all: bool,
    pub delta_base_eq: f64,
    pub delta_base_dd: f64,
    pub delta_base_orph: i64,
    pub prob_challenger_beats_champion: Option<f64>,
    pub scenario_diffs: &'a [ScenarioComparisonDiff],
}

pub(super) fn evaluate_comparison_regressions(inp: &ComparisonGateInputs<'_>) -> Vec<String> {
    let policy = inp.policy;
    let mut regression_reasons = Vec::new();
    if policy.require_identical_inputs
        && (!inp.identical_inputs_bundle
            || !inp.windows_aligned
            || inp.unmatched_champion_scenarios > 0)
    {
        regression_reasons.push("inputs_windows_or_scenarios_diverged".to_owned());
    }
    if (policy.require_challenger_retain
        || policy.forbid_orphan_regression
        || policy.min_equity_delta_usd.is_some()
        || policy.max_drawdown_regression_usd.is_some())
        && !inp.windows_aligned
    {
        regression_reasons.push("unaligned_baseline_windows".to_owned());
    }
    if policy.require_challenger_retain
        && (inp.challenger_joint_verdict != PromotionVerdict::Retain
            || !inp.challenger_stress_survived_all)
    {
        regression_reasons.push(format!(
            "challenger_not_retain(verdict={},stress_survived={})",
            inp.challenger_joint_verdict.as_str(),
            inp.challenger_stress_survived_all
        ));
    }
    if policy.require_challenger_retain && inp.unmatched_champion_scenarios > 0 {
        regression_reasons.push(format!(
            "missing_champion_stress_scenarios({})",
            inp.unmatched_champion_scenarios
        ));
    }
    if inp.scenario_diffs.iter().any(|s| s.survival_regressed) {
        regression_reasons.push("stress_survival_regressed".to_owned());
    }
    if policy.forbid_orphan_regression
        && (inp.delta_base_orph > 0
            || inp.scenario_diffs.iter().any(|s| s.delta_orphans > 0)
            || inp.unmatched_champion_scenarios > 0)
    {
        regression_reasons.push("orphan_count_regressed".to_owned());
    }
    if let Some(min_eq) = policy.min_equity_delta_usd
        && inp.delta_base_eq < min_eq
    {
        regression_reasons.push(format!(
            "equity_delta_below_floor({:+.4}<{:+.4})",
            inp.delta_base_eq, min_eq
        ));
    }
    if let Some(max_dd) = policy.max_drawdown_regression_usd
        && inp.delta_base_dd > max_dd
    {
        regression_reasons.push(format!(
            "drawdown_regression_above_cap({:+.4}>{:+.4})",
            inp.delta_base_dd, max_dd
        ));
    }
    if let Some(min_prob) = policy.min_prob_beat_champion {
        if inp.delta_base_eq <= 0.0 {
            regression_reasons.push("non_positive_baseline_equity_delta".to_owned());
        }
        match inp.prob_challenger_beats_champion {
            None => regression_reasons.push("paired_bootstrap_unavailable".to_owned()),
            Some(p) if !p.is_finite() || p < min_prob => {
                regression_reasons.push(format!(
                    "prob_beat_champion_below_floor({:.3}<{:.3})",
                    p, min_prob
                ));
            }
            Some(_) => {}
        }
    }
    regression_reasons
}

/// Cryptographically and semantically verify a serialized [`DossierComparisonReport`].
pub fn verify_dossier_comparison_digest(report: &DossierComparisonReport) -> Result<()> {
    ensure!(
        report.schema_version == DOSSIER_COMPARISON_SCHEMA_VERSION,
        "unsupported dossier comparison schema_version '{}'",
        report.schema_version
    );
    ensure!(
        !report.live_authorized && report.requires_explicit_operator_review,
        "dossier comparison must remain strictly offline (live_authorized=false, requires_explicit_operator_review=true)"
    );
    report.policy.validate()?;
    ensure!(
        !report.champion_cohort_label.trim().is_empty()
            && !report.challenger_cohort_label.trim().is_empty()
            && !report.champion_target_arm.trim().is_empty()
            && !report.challenger_target_arm.trim().is_empty(),
        "dossier comparison labels cannot be blank"
    );
    validate_unsealed_identifier(
        "comparison.champion_cohort_label",
        &report.champion_cohort_label,
    )?;
    validate_unsealed_identifier(
        "comparison.challenger_cohort_label",
        &report.challenger_cohort_label,
    )?;
    validate_unsealed_identifier(
        "comparison.champion_target_arm",
        &report.champion_target_arm,
    )?;
    validate_unsealed_identifier(
        "comparison.challenger_target_arm",
        &report.challenger_target_arm,
    )?;
    validate_optional_sha256_hex(
        "comparison.champion_dossier_sha256",
        Some(&report.champion_dossier_sha256),
    )?;
    validate_optional_sha256_hex(
        "comparison.challenger_dossier_sha256",
        Some(&report.challenger_dossier_sha256),
    )?;
    validate_optional_sha256_hex(
        "comparison.champion_inputs_bundle_sha256",
        Some(&report.champion_inputs_bundle_sha256),
    )?;
    validate_optional_sha256_hex(
        "comparison.challenger_inputs_bundle_sha256",
        Some(&report.challenger_inputs_bundle_sha256),
    )?;
    validate_optional_sha256_hex(
        "comparison.comparison_sha256",
        Some(&report.comparison_sha256),
    )?;
    if report.identical_inputs_bundle {
        ensure!(
            report.champion_inputs_bundle_sha256 == report.challenger_inputs_bundle_sha256,
            "identical_inputs_bundle=true contradicts differing inputs_bundle_sha256 digests"
        );
    }
    if report.champion_dossier_sha256 == report.challenger_dossier_sha256 {
        ensure!(
            report.identical_inputs_bundle,
            "identical champion/challenger dossier_sha256 requires identical_inputs_bundle=true"
        );
    }
    ensure!(
        report.champion_window_count >= 1
            && report.challenger_window_count >= 1
            && report.champion_effective_trials >= 1
            && report.challenger_effective_trials >= 1
            && report
                .scenario_diffs
                .len()
                .saturating_add(report.unmatched_champion_scenarios)
                >= 1,
        "dossier comparison window, trial, and scenario counts must be >= 1"
    );
    ensure!(
        report.champion_baseline_cum_equity_usd.is_finite()
            && report.challenger_baseline_cum_equity_usd.is_finite()
            && f64_close(
                report.delta_baseline_cum_equity_usd,
                report.challenger_baseline_cum_equity_usd - report.champion_baseline_cum_equity_usd
            )
            && report.champion_baseline_stitched_drawdown_usd.is_finite()
            && report.champion_baseline_stitched_drawdown_usd >= 0.0
            && report.challenger_baseline_stitched_drawdown_usd.is_finite()
            && report.challenger_baseline_stitched_drawdown_usd >= 0.0
            && f64_close(
                report.delta_baseline_stitched_drawdown_usd,
                report.challenger_baseline_stitched_drawdown_usd
                    - report.champion_baseline_stitched_drawdown_usd
            )
            && report.delta_baseline_orphans
                == checked_i64_diff(
                    report.challenger_baseline_orphans,
                    report.champion_baseline_orphans
                )?,
        "dossier comparison baseline delta fields are inconsistent"
    );
    if report.champion_joint_verdict == PromotionVerdict::Retain {
        ensure!(
            report.champion_stress_survived_all && report.champion_baseline_cum_equity_usd > 0.0,
            "champion_joint_verdict=RETAIN contradicts stress survival or non-positive baseline equity"
        );
    }
    if report.challenger_joint_verdict == PromotionVerdict::Retain {
        ensure!(
            report.challenger_stress_survived_all
                && report.challenger_baseline_cum_equity_usd > 0.0,
            "challenger_joint_verdict=RETAIN contradicts stress survival or non-positive baseline equity"
        );
    }
    ensure!(
        report
            .champion_baseline_breakeven_bps
            .is_none_or(f64::is_finite)
            && report
                .challenger_baseline_breakeven_bps
                .is_none_or(f64::is_finite)
            && report
                .champion_dsr_prob
                .is_none_or(|p| p.is_finite() && (0.0..=1.0).contains(&p))
            && report
                .challenger_dsr_prob
                .is_none_or(|p| p.is_finite() && (0.0..=1.0).contains(&p))
            && report
                .champion_ulcer_index_usd
                .is_none_or(|u| u.is_finite() && u >= 0.0)
            && report
                .challenger_ulcer_index_usd
                .is_none_or(|u| u.is_finite() && u >= 0.0),
        "dossier comparison optional metric fields are out of domain"
    );
    if report.paired_window_count == 0 {
        ensure!(
            report.challenger_win_windows == 0
                && report.prob_challenger_beats_champion.is_none()
                && report.paired_delta_ci90_low_usd.is_none()
                && report.paired_delta_ci90_high_usd.is_none(),
            "paired bootstrap fields must be None when paired_window_count == 0"
        );
    } else {
        let p = report
            .prob_challenger_beats_champion
            .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
            .ok_or_else(|| {
                anyhow::anyhow!("paired bootstrap probability missing or out of [0, 1]")
            })?;
        ensure!(
            report.paired_window_count == report.champion_window_count
                && report.paired_window_count == report.challenger_window_count
                && report.challenger_win_windows <= report.paired_window_count,
            "paired bootstrap window count invariants violated"
        );
        let (Some(lo), Some(hi)) = (
            report.paired_delta_ci90_low_usd,
            report.paired_delta_ci90_high_usd,
        ) else {
            anyhow::bail!("paired bootstrap CI90 bounds missing when paired_window_count > 0");
        };
        let scale_tol = 1e-9_f64.max(
            1e-9 * report
                .champion_baseline_cum_equity_usd
                .abs()
                .max(report.challenger_baseline_cum_equity_usd.abs()),
        );
        ensure!(
            lo.is_finite() && hi.is_finite() && lo <= hi + scale_tol,
            "paired bootstrap CI90 bounds are invalid ({lo}..{hi})"
        );
        if report.challenger_win_windows == 0 {
            ensure!(
                report.delta_baseline_cum_equity_usd <= scale_tol
                    && f64_close(p, 0.0)
                    && hi <= scale_tol,
                "paired bootstrap fields contradict challenger_win_windows == 0"
            );
        } else if report.challenger_win_windows == report.paired_window_count {
            ensure!(
                report.delta_baseline_cum_equity_usd >= -scale_tol && f64_close(p, 1.0) && lo > 0.0,
                "paired bootstrap fields contradict challenger_win_windows == paired_window_count"
            );
        }
    }
    let mut seen_labels = BTreeSet::new();
    for sc in &report.scenario_diffs {
        let lbl = sc.label.trim();
        ensure!(!lbl.is_empty(), "scenario comparison label cannot be blank");
        ensure!(
            seen_labels.insert(lbl.to_owned()),
            "duplicate scenario comparison label '{lbl}'"
        );
        validate_unsealed_identifier("comparison.scenario.label", &sc.label)?;
        ensure!(
            sc.champion_cum_equity_usd.is_finite()
                && sc.challenger_cum_equity_usd.is_finite()
                && sc.survival_regressed == (sc.champion_survived && !sc.challenger_survived)
                && f64_close(
                    sc.delta_cum_equity_usd,
                    sc.challenger_cum_equity_usd - sc.champion_cum_equity_usd
                )
                && sc.champion_stitched_drawdown_usd.is_finite()
                && sc.champion_stitched_drawdown_usd >= 0.0
                && sc.challenger_stitched_drawdown_usd.is_finite()
                && sc.challenger_stitched_drawdown_usd >= 0.0
                && f64_close(
                    sc.delta_stitched_drawdown_usd,
                    sc.challenger_stitched_drawdown_usd - sc.champion_stitched_drawdown_usd
                )
                && sc.delta_orphans
                    == checked_i64_diff(sc.challenger_orphans, sc.champion_orphans)?,
            "scenario comparison '{}' fields are inconsistent",
            sc.label
        );
    }
    if report.champion_stress_survived_all {
        ensure!(
            report.scenario_diffs.iter().all(|s| s.champion_survived),
            "champion_stress_survived_all=true contradicts failed scenario_diffs"
        );
    }
    if report.challenger_stress_survived_all {
        ensure!(
            report.scenario_diffs.iter().all(|s| s.challenger_survived),
            "challenger_stress_survived_all=true contradicts failed scenario_diffs"
        );
    }
    ensure!(
        report
            .regression_reasons
            .iter()
            .all(|r| !r.trim().is_empty()),
        "dossier comparison regression_reasons cannot contain blank entries"
    );
    let expected_reasons = evaluate_comparison_regressions(&ComparisonGateInputs {
        policy: &report.policy,
        identical_inputs_bundle: report.identical_inputs_bundle,
        windows_aligned: report.paired_window_count > 0,
        unmatched_champion_scenarios: report.unmatched_champion_scenarios,
        challenger_joint_verdict: report.challenger_joint_verdict,
        challenger_stress_survived_all: report.challenger_stress_survived_all,
        delta_base_eq: report.delta_baseline_cum_equity_usd,
        delta_base_dd: report.delta_baseline_stitched_drawdown_usd,
        delta_base_orph: report.delta_baseline_orphans,
        prob_challenger_beats_champion: report.prob_challenger_beats_champion,
        scenario_diffs: &report.scenario_diffs,
    });
    ensure!(
        report.regression_reasons == expected_reasons,
        "dossier comparison regression_reasons inconsistent with policy and metrics"
    );
    ensure!(
        report.all_gates_passed == report.regression_reasons.is_empty(),
        "dossier comparison all_gates_passed contradicts regression_reasons"
    );
    let expected_sha = compute_canonical_comparison_sha256(report)?;
    ensure!(
        report.comparison_sha256 == expected_sha,
        "comparison_sha256 mismatch: stored={} recomputed={expected_sha}",
        report.comparison_sha256
    );
    Ok(())
}

impl DossierComparisonReport {
    /// Render a sanitized executive Markdown Champion-vs-Challenger scorecard
    /// (permanently stamped `live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# AlephTX Offline Champion-vs-Challenger Dossier Comparison\n"
        );
        let _ = writeln!(out, "| Field | Champion | Challenger | Delta / Status |");
        let _ = writeln!(out, "| --- | --- | --- | --- |");
        let _ = writeln!(
            out,
            "| All Anti-Regression Gates Passed | - | - | **{}** (`live_authorized={}`) |",
            self.all_gates_passed, self.live_authorized
        );
        let _ = writeln!(
            out,
            "| Cohort | `{}` | `{}` | `identical_inputs={}` |",
            sanitize_md_cell(&self.champion_cohort_label),
            sanitize_md_cell(&self.challenger_cohort_label),
            self.identical_inputs_bundle
        );
        let _ = writeln!(
            out,
            "| Target Arm | `{}` | `{}` | - |",
            sanitize_md_cell(&self.champion_target_arm),
            sanitize_md_cell(&self.challenger_target_arm),
        );
        let _ = writeln!(
            out,
            "| Joint Verdict | **{}** | **{}** | StressSurvived: `{}` -> `{}` |",
            self.champion_joint_verdict.as_str(),
            self.challenger_joint_verdict.as_str(),
            self.champion_stress_survived_all,
            self.challenger_stress_survived_all,
        );
        let _ = writeln!(
            out,
            "| Baseline CumEq(\\$) | {:+.4} | {:+.4} | {:+.4} |",
            self.champion_baseline_cum_equity_usd,
            self.challenger_baseline_cum_equity_usd,
            self.delta_baseline_cum_equity_usd,
        );
        let _ = writeln!(
            out,
            "| Baseline StitchDD(\\$) | {:.4} | {:.4} | {:+.4} |",
            self.champion_baseline_stitched_drawdown_usd,
            self.challenger_baseline_stitched_drawdown_usd,
            self.delta_baseline_stitched_drawdown_usd,
        );
        let _ = writeln!(
            out,
            "| Baseline Orphans | {} | {} | {:+} |",
            self.champion_baseline_orphans,
            self.challenger_baseline_orphans,
            self.delta_baseline_orphans,
        );
        let prob_s = self
            .prob_challenger_beats_champion
            .map_or_else(|| "-".to_owned(), |p| format!("{:.3}", p));
        let ci_s = match (
            self.paired_delta_ci90_low_usd,
            self.paired_delta_ci90_high_usd,
        ) {
            (Some(lo), Some(hi)) => format!("[{lo:+.4}, {hi:+.4}]"),
            _ => "-".to_owned(),
        };
        let _ = writeln!(
            out,
            "| Paired Bootstrap (Win+/K) | {}/{} | P(Chal>Champ)={prob_s} | CI90={ci_s} |",
            self.challenger_win_windows, self.paired_window_count
        );
        let _ = writeln!(
            out,
            "| Comparison SHA-256 | `{}` | `{}` | `{}` |",
            sanitize_md_cell(&self.champion_dossier_sha256),
            sanitize_md_cell(&self.challenger_dossier_sha256),
            sanitize_md_cell(&self.comparison_sha256),
        );
        if !self.regression_reasons.is_empty() {
            let _ = writeln!(
                out,
                "| Regression Reasons | - | - | {} |",
                sanitize_md_cell(&self.regression_reasons.join(", "))
            );
        }
        if !self.scenario_diffs.is_empty() {
            let _ = writeln!(out, "\n## Matched Stress Scenario Deltas\n");
            let _ = writeln!(
                out,
                "| Scenario | ChampSurv | ChalSurv | dCumEq(\\$) | dStitchDD(\\$) | dOrph |"
            );
            let _ = writeln!(out, "| --- | :---: | :---: | ---: | ---: | ---: |");
            for sc in &self.scenario_diffs {
                let _ = writeln!(
                    out,
                    "| `{}` | `{}` | `{}` | {:+.4} | {:+.4} | {:+} |",
                    sanitize_md_cell(&sc.label),
                    sc.champion_survived,
                    sc.challenger_survived,
                    sc.delta_cum_equity_usd,
                    sc.delta_stitched_drawdown_usd,
                    sc.delta_orphans,
                );
            }
        }
        out
    }
}
