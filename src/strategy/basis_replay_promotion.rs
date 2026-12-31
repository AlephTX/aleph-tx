//! Pure-Rust deterministic multiple-testing Deflated Sharpe Ratio (DSR), paired circular block
//! bootstrap, and multi-gate offline promotion audit for walk-forward portfolio studies
//! (`Milestone 30A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, and
//! fail-closed on non-finite inputs, insufficient windows, parity breaches, or risk limit violations.

use super::walkforward::{WalkForwardArmAggregate, WalkForwardReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

const DEFAULT_BOOTSTRAP_SEED: u64 = 0xA1E9_7030_2026_0030;
const MIN_BOOTSTRAP_SAMPLES: usize = 100;
const MAX_BOOTSTRAP_SAMPLES: usize = 50_000;
const MIN_STD_EPS: f64 = 1e-15;
const MIN_DSR_DENOM_SQ: f64 = 1e-12;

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
        out
    }
}

/// Standard normal CDF `Phi(x)` via Abramowitz & Stegun 7.1.26 (`|err| < 1.5e-7`, strictly monotone).
#[must_use]
pub fn norm_cdf(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    if x.is_infinite() {
        return if x.is_sign_positive() { 1.0 } else { 0.0 };
    }
    if x <= -38.0 {
        return 0.0;
    }
    if x >= 38.0 {
        return 1.0;
    }
    let z = x.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erfc_z = poly * (-z * z).exp();
    let p = if x >= 0.0 {
        1.0 - 0.5 * erfc_z
    } else {
        0.5 * erfc_z
    };
    p.clamp(0.0, 1.0)
}

/// High-precision standard normal inverse CDF `Phi^{-1}(p)` via Acklam's rational approximation
/// (`|rel_err| < 1.15e-9` on `(0, 1)`). Returns `None` outside `(0, 1)` or on non-finite input.
#[must_use]
pub fn norm_inv_cdf(p: f64) -> Option<f64> {
    if !p.is_finite() || p <= 0.0 || p >= 1.0 {
        return None;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e+01,
        2.209_460_984_245_205e+02,
        -2.759_285_104_469_687e+02,
        1.383_577_518_672_69e+02,
        -3.066_479_806_614_716e+01,
        2.506_628_277_459_239e+00,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e+01,
        1.615_858_368_580_409e+02,
        -1.556_989_798_598_866e+02,
        6.680_131_188_771_972e+01,
        -1.328_068_155_288_572e+01,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-03,
        -3.223_964_580_411_365e-01,
        -2.400_758_277_161_838e+00,
        -2.549_732_539_343_734e+00,
        4.374_664_141_464_968e+00,
        2.938_163_982_698_783e+00,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-03,
        3.224_671_290_700_398e-01,
        2.445_134_137_142_996e+00,
        3.754_408_661_907_416e+00,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;

    let z = if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    z.is_finite().then_some(z)
}

/// Expected maximum Sharpe ratio under the zero-skill null over `n_trials` trials with cross-trial
/// Sharpe standard deviation `sr_std` (Bailey & López de Prado 2014).
#[must_use]
pub fn expected_max_sharpe_null(n_trials: u64, sr_std: f64) -> Option<f64> {
    if !sr_std.is_finite() || sr_std < 0.0 {
        return None;
    }
    if n_trials <= 1 || sr_std == 0.0 {
        return Some(0.0);
    }
    let n = n_trials as f64;
    // Symmetry Phi^{-1}(1 - q) = -Phi^{-1}(q) avoids catastrophic cancellation near 1.0 for large N.
    let z1 = -norm_inv_cdf(1.0 / n)?;
    let z2 = -norm_inv_cdf(1.0 / (n * std::f64::consts::E))?;
    let sr0 =
        sr_std * ((1.0 - std::f64::consts::EULER_GAMMA) * z1 + std::f64::consts::EULER_GAMMA * z2);
    sr0.is_finite().then_some(sr0.max(0.0))
}

struct WindowSeriesStats {
    observed_sharpe: f64,
    skewness: f64,
    kurtosis: f64,
}

fn compute_window_series_stats(values: &[f64]) -> Option<WindowSeriesStats> {
    let k = values.len();
    if k < 2 || !values.iter().all(|v| v.is_finite()) {
        return None;
    }
    let kf = k as f64;
    let mean = values.iter().sum::<f64>() / kf;
    let mut m2 = 0.0_f64;
    let mut m3 = 0.0_f64;
    let mut m4 = 0.0_f64;
    for &x in values {
        let d = x - mean;
        let d2 = d * d;
        m2 += d2;
        m3 += d2 * d;
        m4 += d2 * d2;
    }
    let sample_var = m2 / ((k - 1) as f64);
    if !sample_var.is_finite() || sample_var <= 0.0 {
        return None;
    }
    let sample_std = sample_var.sqrt();
    if !sample_std.is_finite() || sample_std <= MIN_STD_EPS {
        return None;
    }
    let pop_var = m2 / kf;
    let pop_std = pop_var.sqrt();
    if !pop_std.is_finite() || pop_std <= MIN_STD_EPS {
        return None;
    }
    let observed_sharpe = mean / sample_std;
    let skewness = (m3 / kf) / (pop_std * pop_std * pop_std);
    let kurtosis = (m4 / kf) / (pop_var * pop_var);
    if !observed_sharpe.is_finite() || !skewness.is_finite() || !kurtosis.is_finite() {
        return None;
    }
    Some(WindowSeriesStats {
        observed_sharpe,
        skewness,
        kurtosis,
    })
}

fn deflated_sharpe_prob(stats: &WindowSeriesStats, k: usize, sr0: f64) -> Option<f64> {
    if k < 2 || !sr0.is_finite() {
        return None;
    }
    let sr = stats.observed_sharpe;
    let denom_sq = 1.0 - stats.skewness * sr + 0.25 * (stats.kurtosis - 1.0) * sr * sr;
    if !denom_sq.is_finite() || denom_sq <= MIN_DSR_DENOM_SQ {
        return None;
    }
    let z = (sr - sr0) * ((k - 1) as f64).sqrt() / denom_sq.sqrt();
    z.is_finite().then(|| norm_cdf(z))
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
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

fn verify_report_aggregates(report: &WalkForwardReport) -> Result<Vec<WalkForwardArmAggregate>> {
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

        let elimination_reasons = collect_elimination_reasons(arm, policy);
        let mut hold_reasons = Vec::new();
        if elimination_reasons.is_empty() {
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
        best_retained_arm: best_retained.map(|(idx, _, _)| report.arms[idx].name.clone()),
        arms: arm_audits,
    })
}
