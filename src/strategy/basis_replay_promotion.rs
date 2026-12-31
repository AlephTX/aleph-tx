//! Pure-Rust deterministic multiple-testing Deflated Sharpe Ratio (DSR), paired circular block
//! bootstrap, and multi-gate offline promotion audit for walk-forward portfolio studies
//! (`Milestone 30A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, and
//! fail-closed on non-finite inputs, insufficient windows, parity breaches, or risk limit violations.

use super::concentration::{
    ArmConcentrationAudit, compute_arm_concentration_audit, evaluate_concentration_gates,
    summary_markdown as concentration_summary_markdown, validate_concentration_policy,
};
use super::fdr::{
    ArmMultipleTestingAudit, compute_family_multiple_testing_audits, evaluate_fdr_gates,
    summary_markdown as fdr_summary_markdown, validate_fdr_policy,
};
use super::pbo::{
    PboObjective, WalkForwardPboAudit, WalkForwardPboConfig, evaluate_walkforward_cscv_pbo,
};
use super::stats_math::{
    SplitMix64, WindowSeriesStats, compute_window_series_stats, deflated_sharpe_prob,
    quantile_sorted,
};
pub use super::stats_math::{expected_max_sharpe_null, norm_cdf, norm_inv_cdf};
use super::walkforward::{WalkForwardArmAggregate, WalkForwardReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

const DEFAULT_BOOTSTRAP_SEED: u64 = 0xA1E9_7030_2026_0030;
const MIN_BOOTSTRAP_SAMPLES: usize = 100;
const MAX_BOOTSTRAP_SAMPLES: usize = 50_000;

/// Three-tier deterministic research promotion outcome (strictly offline; never deploys).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PromotionVerdict {
    Retain,
    Hold,
    Eliminate,
}

impl PromotionVerdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retain => "RETAIN",
            Self::Hold => "HOLD",
            Self::Eliminate => "ELIMINATE",
        }
    }
}

/// Configurable thresholds governing [`evaluate_walkforward_promotion`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkForwardPromotionPolicy {
    /// Minimum walk-forward windows required for `RETAIN` (fewer -> `HOLD`).
    pub min_windows: usize,
    /// Minimum aggregate breakeven extra bps required (default `+0.25 bp`).
    pub min_breakeven_extra_bps: f64,
    /// Maximum allowed stitched close-to-close cumulative drawdown in USD.
    pub max_stitched_drawdown_usd: f64,
    /// Maximum allowed worst single-window intra-window drawdown in USD.
    pub max_window_drawdown_usd: f64,
    /// Maximum allowed total single-leg orphans across all windows.
    pub max_total_orphans: u64,
    /// Minimum Deflated Sharpe Ratio probability in `(0, 1)` required for `RETAIN`.
    pub min_dsr_prob: f64,
    /// Minimum paired bootstrap `P(arm > baseline)` in `(0, 1)` for non-baseline arms.
    pub min_prob_beat_baseline: f64,
    /// Number of deterministic paired circular block-bootstrap resamples (`100..=50_000`).
    pub bootstrap_samples: usize,
    /// Circular block length in windows (`>= 1`, clamped at runtime to `1..=K`).
    pub bootstrap_block_len: usize,
    /// Deterministic SplitMix64 seed for paired bootstrap resampling.
    pub bootstrap_seed: u64,
    /// Optional empirical cross-trial Sharpe standard deviation from an external `M_cum` trial
    /// registry. When `None`, uses the exact Lo (2002) zero-skill null sampling standard deviation
    /// `1 / sqrt(K - 1)` so small ablation matrices do not contaminate null variance with treatment
    /// effect. When `Some(s)`, uses `s.max(1 / sqrt(K - 1))`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_trial_sr_std: Option<f64>,
    /// Optional Combinatorial Purged Cross-Validation (`CSCV / PBO`) upper bound in `(0, 1)`
    /// (e.g., `0.50`). When `Some(limit)`, runs [`evaluate_walkforward_cscv_pbo`] and holds every
    /// non-eliminated arm if PBO is unavailable or exceeds `limit` (`Milestone 31A`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pbo: Option<f64>,
    /// Optional symmetric boundary embargo radius for CSCV/PBO (see [`WalkForwardPboConfig`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pbo_embargo_windows: Option<usize>,
    /// Ranking metric for CSCV/PBO when `max_pbo` is enabled (default `WindowSharpe`).
    #[serde(default, skip_serializing_if = "PboObjective::is_default")]
    pub pbo_objective: PboObjective,
    /// Optional Attack-3 cap on single-window share of positive window equities in `(0, 1)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_top_window_share: Option<f64>,
    /// Optional Attack-3 floor on Leave-One-Window-Out cumulative equity in USD (strictly `>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ex_best_window_equity_usd: Option<f64>,
    /// Optional Attack-2 cap on single-symbol share of positive symbol equities in `(0, 1)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_top_symbol_share: Option<f64>,
    /// Optional Attack-2 floor on Leave-One-Symbol-Out cumulative equity in USD (strictly `>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ex_best_symbol_equity_usd: Option<f64>,
    /// Optional upper bound in `(0, 1)` on arbitrary-dependence Benjamini-Yekutieli FDR q-value
    /// (`Milestone 34A`). When set, arms with missing or `by_fdr_q > max_by_fdr_q` are held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_by_fdr_q: Option<f64>,
    /// Optional upper bound in `(0, 1)` on `M_eff`-aware Holm-Bonferroni FWER adjusted p-value
    /// (`Milestone 34A`). When set, arms with missing or `holm_fwer_p > max_holm_fwer_p` are held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_holm_fwer_p: Option<f64>,
}

/// Optional CLI overrides merged onto a spec's `promotion_policy` without clobbering custom
/// thresholds already configured in the spec.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WalkForwardPromotionOverrides {
    pub evaluate_promotion: bool,
    pub max_pbo: Option<f64>,
    pub pbo_embargo_windows: Option<usize>,
    pub max_top_window_share: Option<f64>,
    pub max_top_symbol_share: Option<f64>,
    pub max_by_fdr_q: Option<f64>,
    pub max_holm_fwer_p: Option<f64>,
}

impl WalkForwardPromotionOverrides {
    /// Merge CLI overrides onto an optional spec policy and validate the resulting policy.
    pub fn resolve(
        self,
        spec_policy: Option<WalkForwardPromotionPolicy>,
    ) -> Result<Option<WalkForwardPromotionPolicy>> {
        let mut effective = spec_policy;
        if effective.is_none()
            && (self.evaluate_promotion
                || self.max_pbo.is_some()
                || self.pbo_embargo_windows.is_some()
                || self.max_top_window_share.is_some()
                || self.max_top_symbol_share.is_some()
                || self.max_by_fdr_q.is_some()
                || self.max_holm_fwer_p.is_some())
        {
            effective = Some(WalkForwardPromotionPolicy::default());
        }
        if let Some(p) = &mut effective {
            if let Some(mp) = self.max_pbo {
                p.max_pbo = Some(mp);
            }
            if let Some(emb) = self.pbo_embargo_windows {
                p.pbo_embargo_windows = Some(emb);
            }
            if let Some(w) = self.max_top_window_share {
                p.max_top_window_share = Some(w);
            }
            if let Some(s) = self.max_top_symbol_share {
                p.max_top_symbol_share = Some(s);
            }
            if let Some(q) = self.max_by_fdr_q {
                p.max_by_fdr_q = Some(q);
            }
            if let Some(hp) = self.max_holm_fwer_p {
                p.max_holm_fwer_p = Some(hp);
            }
            p.validate()?;
        }
        Ok(effective)
    }
}

impl Default for WalkForwardPromotionPolicy {
    fn default() -> Self {
        Self {
            min_windows: 5,
            min_breakeven_extra_bps: 0.25,
            max_stitched_drawdown_usd: 50.0,
            max_window_drawdown_usd: 25.0,
            max_total_orphans: 0,
            min_dsr_prob: 0.95,
            min_prob_beat_baseline: 0.90,
            bootstrap_samples: 2_000,
            bootstrap_block_len: 2,
            bootstrap_seed: DEFAULT_BOOTSTRAP_SEED,
            historical_trial_sr_std: None,
            max_pbo: None,
            pbo_embargo_windows: None,
            pbo_objective: PboObjective::WindowSharpe,
            max_top_window_share: None,
            min_ex_best_window_equity_usd: None,
            max_top_symbol_share: None,
            min_ex_best_symbol_equity_usd: None,
            max_by_fdr_q: None,
            max_holm_fwer_p: None,
        }
    }
}

impl WalkForwardPromotionPolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.min_windows >= 1,
            "promotion_policy.min_windows must be >= 1"
        );
        ensure!(
            self.min_breakeven_extra_bps.is_finite() && self.min_breakeven_extra_bps >= 0.0,
            "promotion_policy.min_breakeven_extra_bps must be finite and >= 0"
        );
        ensure!(
            self.max_stitched_drawdown_usd.is_finite() && self.max_stitched_drawdown_usd >= 0.0,
            "promotion_policy.max_stitched_drawdown_usd must be finite and >= 0"
        );
        ensure!(
            self.max_window_drawdown_usd.is_finite() && self.max_window_drawdown_usd >= 0.0,
            "promotion_policy.max_window_drawdown_usd must be finite and >= 0"
        );
        ensure!(
            self.min_dsr_prob.is_finite() && self.min_dsr_prob >= 0.5 && self.min_dsr_prob < 1.0,
            "promotion_policy.min_dsr_prob must be finite and in [0.5, 1)"
        );
        ensure!(
            self.min_prob_beat_baseline.is_finite()
                && self.min_prob_beat_baseline >= 0.5
                && self.min_prob_beat_baseline < 1.0,
            "promotion_policy.min_prob_beat_baseline must be finite and in [0.5, 1)"
        );
        ensure!(
            (MIN_BOOTSTRAP_SAMPLES..=MAX_BOOTSTRAP_SAMPLES).contains(&self.bootstrap_samples),
            "promotion_policy.bootstrap_samples must be in {MIN_BOOTSTRAP_SAMPLES}..={MAX_BOOTSTRAP_SAMPLES}"
        );
        ensure!(
            self.bootstrap_block_len >= 1,
            "promotion_policy.bootstrap_block_len must be >= 1"
        );
        if let Some(sr_std) = self.historical_trial_sr_std {
            ensure!(
                sr_std.is_finite() && sr_std >= 0.0,
                "promotion_policy.historical_trial_sr_std must be finite and >= 0"
            );
        }
        if let Some(mp) = self.max_pbo {
            ensure!(
                mp.is_finite() && mp > 0.0 && mp < 1.0,
                "promotion_policy.max_pbo must be finite and in (0, 1)"
            );
        } else {
            ensure!(
                self.pbo_embargo_windows.is_none(),
                "promotion_policy.pbo_embargo_windows requires promotion_policy.max_pbo to be set"
            );
            ensure!(
                self.pbo_objective.is_default(),
                "promotion_policy.pbo_objective requires promotion_policy.max_pbo to be set"
            );
        }
        validate_concentration_policy(self)?;
        validate_fdr_policy(self)?;
        Ok(())
    }
}

/// Statistical & multi-gate promotion audit for a single ablation arm across walk-forward windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmPromotionAudit {
    pub name: String,
    pub verdict: PromotionVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_window_sharpe: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sr0_null_threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsr_prob: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prob_beat_baseline: Option<f64>,
    pub cum_eq_ci90_low_usd: f64,
    pub cum_eq_ci90_high_usd: f64,
    pub delta_eq_ci90_low_usd: f64,
    pub delta_eq_ci90_high_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concentration: Option<ArmConcentrationAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fdr: Option<ArmMultipleTestingAudit>,
    pub elimination_reasons: Vec<String>,
    pub hold_reasons: Vec<String>,
}

/// Full walk-forward promotion gate audit attached optionally to [`WalkForwardReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardPromotionAudit {
    pub policy: WalkForwardPromotionPolicy,
    pub effective_trials_count: u64,
    pub window_count: usize,
    pub effective_block_len: usize,
    pub recommended_overall_verdict: PromotionVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_retained_arm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pbo_audit: Option<WalkForwardPboAudit>,
    pub arms: Vec<ArmPromotionAudit>,
}

impl WalkForwardPromotionAudit {
    /// Render a compact Markdown section summarizing DSR, paired bootstrap uplift, and gate verdicts.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "\n## Statistical Promotion Gate Audit (DSR + Paired Bootstrap, N_trials={}, B={}, L={})\n",
            self.effective_trials_count, self.policy.bootstrap_samples, self.effective_block_len
        );
        let _ = writeln!(
            out,
            "| Arm | Verdict | SR | DSR | P(>Base) | dEq CI90(\\$) | Gate Notes |"
        );
        let _ = writeln!(out, "| --- | :---: | ---: | ---: | ---: | :---: | --- |");
        for arm in &self.arms {
            let sr_str = arm
                .observed_window_sharpe
                .map_or_else(|| "-".into(), |v| format!("{v:+.2}"));
            let dsr_str = arm
                .dsr_prob
                .map_or_else(|| "-".into(), |v| format!("{:.3}", v));
            let beat_str = arm
                .prob_beat_baseline
                .map_or_else(|| "-".into(), |v| format!("{:.3}", v));
            let ci_str = format!(
                "[{:+.3}, {:+.3}]",
                arm.delta_eq_ci90_low_usd, arm.delta_eq_ci90_high_usd
            );
            let notes = if !arm.elimination_reasons.is_empty() {
                arm.elimination_reasons.join(", ")
            } else if !arm.hold_reasons.is_empty() {
                arm.hold_reasons.join(", ")
            } else {
                "all_gates_passed".to_owned()
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} |",
                arm.name,
                arm.verdict.as_str(),
                sr_str,
                dsr_str,
                beat_str,
                ci_str,
                notes,
            );
        }
        if let Some(pbo) = &self.pbo_audit {
            out.push_str(&pbo.summary_markdown());
        }
        out.push_str(&fdr_summary_markdown(&self.arms));
        out.push_str(&concentration_summary_markdown(&self.arms));
        out
    }
}

fn collect_elimination_reasons(
    arm: &WalkForwardArmAggregate,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !arm.all_windows_parity_passed || !arm.all_windows_conservation_passed {
        reasons.push("dual_kernel_parity_or_conservation_failed".to_owned());
    }
    if !arm.cumulative_terminal_equity_usd.is_finite() || arm.cumulative_terminal_equity_usd <= 0.0
    {
        reasons.push("non_positive_cumulative_equity".to_owned());
    }
    if arm
        .aggregate_breakeven_extra_bps
        .is_none_or(|be| !be.is_finite() || be < policy.min_breakeven_extra_bps)
    {
        reasons.push("breakeven_extra_bps_below_floor".to_owned());
    }
    if !arm.stitched_close_max_drawdown_usd.is_finite()
        || arm.stitched_close_max_drawdown_usd > policy.max_stitched_drawdown_usd
    {
        reasons.push("stitched_drawdown_exceeded".to_owned());
    }
    if !arm.worst_window_drawdown_usd.is_finite()
        || arm.worst_window_drawdown_usd > policy.max_window_drawdown_usd
    {
        reasons.push("worst_window_drawdown_exceeded".to_owned());
    }
    if arm.total_single_leg_orphans > policy.max_total_orphans {
        reasons.push("orphan_count_exceeded".to_owned());
    }
    reasons
}

fn finite_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * b.abs())
}

fn opt_finite_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => finite_close(x, y),
        _ => false,
    }
}

pub(super) fn verify_report_aggregates(
    report: &WalkForwardReport,
) -> Result<Vec<WalkForwardArmAggregate>> {
    ensure!(
        !report.windows.is_empty() && !report.arms.is_empty(),
        "promotion audit requires at least one walk-forward window and arm"
    );
    ensure!(
        report.window_count == report.windows.len(),
        "report.window_count ({}) does not match windows.len() ({})",
        report.window_count,
        report.windows.len()
    );
    for w in &report.windows {
        for a in &w.ablation.arms {
            super::ablation::verify_parity_internal_consistency(
                &a.legacy,
                &a.same_kernel,
                &a.parity,
            )?;
        }
        let w_parity = w.ablation.arms.iter().all(|a| a.parity.parity_passed);
        let w_cons = w
            .ablation
            .arms
            .iter()
            .all(|a| a.parity.rotation_conservation_ok);
        ensure!(
            w.ablation.all_parity_passed == w_parity
                && w.ablation.all_conservation_passed == w_cons,
            "window '{}' top-level parity/conservation summary inconsistent with arms",
            w.window_label
        );
    }
    let verified = super::walkforward::aggregate_arms_across_windows(&report.windows)?;
    ensure!(
        report.arms.len() == verified.len(),
        "report.arms.len() ({}) does not match verified arm count ({})",
        report.arms.len(),
        verified.len()
    );
    let top_parity = verified.iter().all(|a| a.all_windows_parity_passed);
    let top_cons = verified.iter().all(|a| a.all_windows_conservation_passed);
    ensure!(
        report.all_parity_passed == top_parity && report.all_conservation_passed == top_cons,
        "report top-level parity/conservation summary inconsistent with windows"
    );
    for (rep, ver) in report.arms.iter().zip(verified.iter()) {
        let integers_and_flags_match = rep.name == ver.name
            && rep.window_count == ver.window_count
            && rep.positive_equity_windows == ver.positive_equity_windows
            && rep.total_entries_filled == ver.total_entries_filled
            && rep.total_exits_filled == ver.total_exits_filled
            && rep.total_delayed_order_misses == ver.total_delayed_order_misses
            && rep.total_single_leg_orphans == ver.total_single_leg_orphans
            && rep.total_orphan_unwind_fills == ver.total_orphan_unwind_fills
            && rep.total_venue_cap_blocked_entries == ver.total_venue_cap_blocked_entries
            && rep.total_portfolio_downsized_entries == ver.total_portfolio_downsized_entries
            && rep.total_rotations == ver.total_rotations
            && rep.total_challengers_filled == ver.total_challengers_filled
            && rep.total_priority_windows_expired == ver.total_priority_windows_expired
            && rep.all_windows_parity_passed == ver.all_windows_parity_passed
            && rep.all_windows_conservation_passed == ver.all_windows_conservation_passed;
        let floats_match = finite_close(
            rep.cumulative_realized_pnl_usd,
            ver.cumulative_realized_pnl_usd,
        ) && finite_close(rep.cumulative_fees_usd, ver.cumulative_fees_usd)
            && finite_close(rep.cumulative_net_cash_usd, ver.cumulative_net_cash_usd)
            && finite_close(
                rep.cumulative_net_cash_with_funding_usd,
                ver.cumulative_net_cash_with_funding_usd,
            )
            && finite_close(
                rep.cumulative_terminal_equity_usd,
                ver.cumulative_terminal_equity_usd,
            )
            && finite_close(
                rep.delta_cumulative_equity_vs_baseline_usd,
                ver.delta_cumulative_equity_vs_baseline_usd,
            )
            && finite_close(
                rep.cumulative_traded_notional_usd,
                ver.cumulative_traded_notional_usd,
            )
            && opt_finite_close(
                rep.aggregate_breakeven_extra_bps,
                ver.aggregate_breakeven_extra_bps,
            )
            && finite_close(
                rep.peak_portfolio_gross_notional_usd,
                ver.peak_portfolio_gross_notional_usd,
            )
            && finite_close(rep.worst_window_drawdown_usd, ver.worst_window_drawdown_usd)
            && finite_close(
                rep.stitched_close_max_drawdown_usd,
                ver.stitched_close_max_drawdown_usd,
            )
            && finite_close(rep.mean_window_equity_usd, ver.mean_window_equity_usd)
            && opt_finite_close(rep.std_window_equity_usd, ver.std_window_equity_usd)
            && opt_finite_close(rep.t_stat_window_equity, ver.t_stat_window_equity)
            && finite_close(rep.worst_window_equity_usd, ver.worst_window_equity_usd)
            && finite_close(rep.best_window_equity_usd, ver.best_window_equity_usd);
        ensure!(
            integers_and_flags_match && floats_match,
            "report.arms['{}'] aggregate summary is inconsistent with report.windows",
            ver.name
        );
    }
    Ok(verified)
}

/// Evaluate multiple-testing DSR, deterministic paired circular block-bootstrap confidence intervals,
/// and three-tier (`RETAIN`/`HOLD`/`ELIMINATE`) promotion verdicts across all arms of a
/// [`WalkForwardReport`].
pub fn evaluate_walkforward_promotion(
    report: &WalkForwardReport,
    m_cum_trials: Option<u64>,
    policy: &WalkForwardPromotionPolicy,
) -> Result<WalkForwardPromotionAudit> {
    policy.validate()?;
    ensure!(
        m_cum_trials.is_none_or(|m| m >= 1),
        "m_cum_trials must be >= 1 when provided"
    );
    let verified_arms = verify_report_aggregates(report)?;
    let k = report.windows.len();
    let arm_count = verified_arms.len();

    let mut per_arm_equities: Vec<Vec<f64>> = vec![Vec::with_capacity(k); arm_count];
    for w in &report.windows {
        for (a_idx, arm) in w.ablation.arms.iter().enumerate() {
            let eq = arm.same_kernel.portfolio_terminal_net_equity_delta_usd;
            ensure!(
                eq.is_finite(),
                "non-finite window equity on '{}' arm '{}'",
                w.window_label,
                arm.name
            );
            per_arm_equities[a_idx].push(eq);
        }
    }

    let series_stats: Vec<Option<WindowSeriesStats>> = per_arm_equities
        .iter()
        .map(|vals| compute_window_series_stats(vals))
        .collect();

    let effective_trials_count = m_cum_trials.unwrap_or(1).max(arm_count as u64);
    let mut conc_audits = Vec::with_capacity(arm_count);
    let mut elim_reasons_all = Vec::with_capacity(arm_count);
    let mut conc_holds_all = Vec::with_capacity(arm_count);
    let mut fdr_eligible_flags = Vec::with_capacity(arm_count);
    for (a_idx, arm) in verified_arms.iter().enumerate() {
        let conc = compute_arm_concentration_audit(&report.windows, a_idx)?;
        let (conc_elim, conc_hold) = evaluate_concentration_gates(&conc, policy);
        let mut elim = collect_elimination_reasons(arm, policy);
        elim.extend(conc_elim);
        // Only arms that survive all hard elimination gates (parity, conservation, positive
        // equity, breakeven floor, drawdown/orphan caps, Attack-2/3 concentration) may enter
        // step-up BH/BY ranking, preventing scale-inflated eliminated arms from subsidizing
        // surviving candidates' ranks while keeping all arms counted in M_eff.
        fdr_eligible_flags.push(elim.is_empty());
        conc_audits.push(conc);
        elim_reasons_all.push(elim);
        conc_holds_all.push(conc_hold);
    }
    let fdr_audits = compute_family_multiple_testing_audits(
        &series_stats,
        &fdr_eligible_flags,
        k,
        effective_trials_count,
    )?;
    let sr0_null_threshold = if k >= 2 {
        let null_sampling_std = 1.0 / ((k - 1) as f64).sqrt();
        let effective_sr_std = policy
            .historical_trial_sr_std
            .unwrap_or(0.0)
            .max(null_sampling_std);
        expected_max_sharpe_null(effective_trials_count, effective_sr_std)
    } else {
        None
    };
    let baseline_integrity_ok = verified_arms[0].all_windows_parity_passed
        && verified_arms[0].all_windows_conservation_passed;
    let baseline_cum_eq = verified_arms[0].cumulative_terminal_equity_usd;
    let pbo_audit = if policy.max_pbo.is_some() {
        let pbo_cfg = WalkForwardPboConfig {
            objective: policy.pbo_objective,
            embargo_windows: policy.pbo_embargo_windows,
            ..WalkForwardPboConfig::default()
        };
        evaluate_walkforward_cscv_pbo(report, &pbo_cfg)?
    } else {
        None
    };

    // Deterministic paired circular block bootstrap across windows (identical draw indices per arm).
    let effective_block_len = policy.bootstrap_block_len.clamp(1, k);
    let b_draws = policy.bootstrap_samples;
    let mut boot_cum: Vec<Vec<f64>> = vec![Vec::with_capacity(b_draws); arm_count];
    let mut boot_delta: Vec<Vec<f64>> = vec![Vec::with_capacity(b_draws); arm_count];
    let mut beat_counts: Vec<usize> = vec![0; arm_count];
    let mut rng = SplitMix64(policy.bootstrap_seed);
    let mut draw_indices = Vec::with_capacity(k);

    for _ in 0..b_draws {
        draw_indices.clear();
        while draw_indices.len() < k {
            let start = (rng.next_u64() % (k as u64)) as usize;
            for offset in 0..effective_block_len {
                if draw_indices.len() == k {
                    break;
                }
                draw_indices.push((start + offset) % k);
            }
        }
        let base_sum: f64 = draw_indices
            .iter()
            .map(|&idx| per_arm_equities[0][idx])
            .sum();
        ensure!(
            base_sum.is_finite(),
            "non-finite bootstrap baseline cumulative equity sum"
        );
        for a_idx in 0..arm_count {
            let arm_sum: f64 = draw_indices
                .iter()
                .map(|&idx| per_arm_equities[a_idx][idx])
                .sum();
            let delta = arm_sum - base_sum;
            ensure!(
                arm_sum.is_finite() && delta.is_finite(),
                "non-finite bootstrap equity sum/delta on arm '{}'",
                verified_arms[a_idx].name
            );
            boot_cum[a_idx].push(arm_sum);
            boot_delta[a_idx].push(delta);
            if a_idx > 0 && delta > 0.0 {
                beat_counts[a_idx] += 1;
            }
        }
    }

    let mut arm_audits = Vec::with_capacity(arm_count);
    let mut best_retained: Option<(usize, f64, f64)> = None;

    for (a_idx, arm) in verified_arms.iter().enumerate() {
        boot_cum[a_idx].sort_by(f64::total_cmp);
        boot_delta[a_idx].sort_by(f64::total_cmp);
        let cum_eq_ci90_low_usd = quantile_sorted(&boot_cum[a_idx], 0.05);
        let cum_eq_ci90_high_usd = quantile_sorted(&boot_cum[a_idx], 0.95);
        let delta_eq_ci90_low_usd = quantile_sorted(&boot_delta[a_idx], 0.05);
        let delta_eq_ci90_high_usd = quantile_sorted(&boot_delta[a_idx], 0.95);
        ensure!(
            cum_eq_ci90_low_usd.is_finite()
                && cum_eq_ci90_high_usd.is_finite()
                && delta_eq_ci90_low_usd.is_finite()
                && delta_eq_ci90_high_usd.is_finite(),
            "non-finite bootstrap CI90 quantile on arm '{}'",
            arm.name
        );
        let prob_beat_baseline =
            (a_idx > 0).then(|| (beat_counts[a_idx] as f64) / (b_draws as f64));
        let observed_window_sharpe = series_stats[a_idx].as_ref().map(|s| s.observed_sharpe);
        let dsr_prob = match (&series_stats[a_idx], sr0_null_threshold) {
            (Some(st), Some(sr0)) => deflated_sharpe_prob(st, k, sr0),
            _ => None,
        };

        let conc = conc_audits[a_idx].clone();
        let elimination_reasons = elim_reasons_all[a_idx].clone();
        let fdr_audit = fdr_audits[a_idx].clone();
        let fdr_hold = evaluate_fdr_gates(&fdr_audit, policy);
        let mut hold_reasons = Vec::new();
        if elimination_reasons.is_empty() {
            hold_reasons.extend(conc_holds_all[a_idx].iter().cloned());
            hold_reasons.extend(fdr_hold);
            if arm.window_count < policy.min_windows {
                hold_reasons.push(format!(
                    "insufficient_windows({}<{})",
                    arm.window_count, policy.min_windows
                ));
            }
            if dsr_prob.is_none_or(|p| !p.is_finite() || p < policy.min_dsr_prob) {
                hold_reasons.push("dsr_below_threshold".to_owned());
            }
            if a_idx > 0 {
                if !baseline_integrity_ok {
                    hold_reasons.push("baseline_parity_or_conservation_failed".to_owned());
                } else {
                    if arm.cumulative_terminal_equity_usd <= baseline_cum_eq {
                        hold_reasons.push("non_positive_uplift_vs_baseline".to_owned());
                    }
                    if prob_beat_baseline
                        .is_none_or(|p| !p.is_finite() || p < policy.min_prob_beat_baseline)
                    {
                        hold_reasons.push("prob_beat_baseline_below_threshold".to_owned());
                    }
                }
            }
            if let Some(max_pbo) = policy.max_pbo {
                match &pbo_audit {
                    None => hold_reasons.push("pbo_unavailable".to_owned()),
                    Some(pbo) if !pbo.pbo.is_finite() || pbo.pbo > max_pbo => {
                        hold_reasons.push(format!(
                            "pbo_above_threshold({:.3}>{:.3})",
                            pbo.pbo, max_pbo
                        ));
                    }
                    Some(_) => {}
                }
            }
        }

        let verdict = if !elimination_reasons.is_empty() {
            PromotionVerdict::Eliminate
        } else if !hold_reasons.is_empty() {
            PromotionVerdict::Hold
        } else {
            PromotionVerdict::Retain
        };

        if verdict == PromotionVerdict::Retain {
            let eq = arm.cumulative_terminal_equity_usd;
            let dd = arm.stitched_close_max_drawdown_usd;
            let better = match best_retained {
                None => true,
                Some((_, best_eq, best_dd)) => {
                    eq > best_eq + 1e-12 || ((eq - best_eq).abs() <= 1e-12 && dd < best_dd - 1e-12)
                }
            };
            if better {
                best_retained = Some((a_idx, eq, dd));
            }
        }

        arm_audits.push(ArmPromotionAudit {
            name: arm.name.clone(),
            verdict,
            observed_window_sharpe,
            sr0_null_threshold,
            dsr_prob,
            prob_beat_baseline,
            cum_eq_ci90_low_usd,
            cum_eq_ci90_high_usd,
            delta_eq_ci90_low_usd,
            delta_eq_ci90_high_usd,
            concentration: Some(conc),
            fdr: Some(fdr_audit),
            elimination_reasons,
            hold_reasons,
        });
    }

    let recommended_overall_verdict = if arm_audits
        .iter()
        .any(|a| a.verdict == PromotionVerdict::Retain)
    {
        PromotionVerdict::Retain
    } else if arm_audits
        .iter()
        .any(|a| a.verdict == PromotionVerdict::Hold)
    {
        PromotionVerdict::Hold
    } else {
        PromotionVerdict::Eliminate
    };

    Ok(WalkForwardPromotionAudit {
        policy: *policy,
        effective_trials_count,
        window_count: k,
        effective_block_len,
        recommended_overall_verdict,
        best_retained_arm: best_retained.map(|(idx, _, _)| verified_arms[idx].name.clone()),
        pbo_audit,
        arms: arm_audits,
    })
}
