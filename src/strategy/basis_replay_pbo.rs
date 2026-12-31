//! Pure-Rust deterministic Combinatorial Purged Cross-Validation & Probability of Backtest
//! Overfitting (`CSCV / PBO`, Bailey, Borwein, López de Prado & Zhu 2017) for walk-forward
//! portfolio studies (`Milestone 31A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, and
//! fail-closed on tampered walk-forward aggregates, non-finite inputs, or `PriorWindow` calibration
//! splits lacking boundary embargo purging.

use super::promotion::verify_report_aggregates;
use super::stats_math::{SplitMix64, quantile_sorted};
use super::walkforward::{WalkForwardCalibrationMode, WalkForwardReport, WalkForwardWindowReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

const DEFAULT_PBO_SEED: u64 = 0xA1E9_7031_2026_0031;
const MIN_PBO_COMBINATIONS: usize = 100;
const MAX_PBO_COMBINATIONS: usize = 20_000;
const MAX_EXHAUSTIVE_WINDOWS: usize = 16;
const MIN_STD_EPS: f64 = 1e-15;

/// Performance ranking metric used to select the in-sample (IS) winner and rank it out-of-sample
/// (OOS) across CSCV splits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PboObjective {
    /// Per-window sample Sharpe ratio (`mean / sample_std`, default).
    #[default]
    WindowSharpe,
    /// Mean terminal net equity delta per window in USD.
    MeanWindowEquity,
}

impl PboObjective {
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::WindowSharpe)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowSharpe => "window_sharpe",
            Self::MeanWindowEquity => "mean_window_equity",
        }
    }
}

/// Configuration for [`evaluate_walkforward_cscv_pbo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkForwardPboConfig {
    /// Ranking metric for IS selection and OOS relative ranking (default `WindowSharpe`).
    pub objective: PboObjective,
    /// Optional symmetric boundary embargo radius in windows. When `None`, defaults to `1` for
    /// `PriorWindow` calibration (preventing prior-window calibration tape leakage across IS/OOS
    /// boundaries) and `0` for `WarmupSelf`. Explicit `Some(0)` under `PriorWindow` fails closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embargo_windows: Option<usize>,
    /// Upper bound on evaluated IS/OOS splits (`100..=20_000`). Exact `C(K, K/2)` enumeration runs
    /// whenever `K <= 16` and `C(K, K/2) <= max_combinations`; otherwise deterministic uniform
    /// sampling runs via `SplitMix64`.
    pub max_combinations: usize,
    /// Deterministic SplitMix64 seed used only when sampling combinations (`exhaustive == false`).
    pub sample_seed: u64,
}

impl Default for WalkForwardPboConfig {
    fn default() -> Self {
        Self {
            objective: PboObjective::WindowSharpe,
            embargo_windows: None,
            max_combinations: 2_000,
            sample_seed: DEFAULT_PBO_SEED,
        }
    }
}

impl WalkForwardPboConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (MIN_PBO_COMBINATIONS..=MAX_PBO_COMBINATIONS).contains(&self.max_combinations),
            "pbo.max_combinations must be in {MIN_PBO_COMBINATIONS}..={MAX_PBO_COMBINATIONS}"
        );
        Ok(())
    }
}

/// Frequency with which one eligible arm won in-sample selection across evaluated CSCV splits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PboArmSelectionStat {
    pub name: String,
    pub is_win_count: usize,
    pub is_win_fraction: f64,
}

/// Full Combinatorial Purged Cross-Validation (CSCV / PBO) diagnostic audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardPboAudit {
    pub config: WalkForwardPboConfig,
    pub window_count: usize,
    pub eligible_arm_count: usize,
    pub effective_embargo_windows: usize,
    pub exhaustive: bool,
    pub total_splits_evaluated: usize,
    pub skipped_splits_due_to_purge: usize,
    pub skipped_splits_due_to_degenerate_scores: usize,
    /// Probability of Backtest Overfitting: fraction of valid splits where the IS winner lands at
    /// or below the OOS median (`omega_bar <= 0.5`, equivalently `logit <= 0.0`).
    pub pbo: f64,
    /// Fraction of valid splits where the IS winner has non-positive OOS mean equity (`<= 0.0`).
    pub prob_oos_loss: f64,
    pub mean_logit: f64,
    pub median_logit: f64,
    /// Ordinary-least-squares slope of `OOS_score(n*)` regressed on `IS_score(n*)` across splits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oos_degradation_slope: Option<f64>,
    pub arm_selection_stats: Vec<PboArmSelectionStat>,
}

impl WalkForwardPboAudit {
    /// Render a compact Markdown section summarizing CSCV / PBO diagnostics and IS winner share.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let mode = if self.exhaustive {
            "exhaustive"
        } else {
            "sampled"
        };
        let slope_str = self
            .oos_degradation_slope
            .map_or_else(|| "-".into(), |s| format!("{s:+.3}"));
        let _ = writeln!(
            out,
            "\n## Combinatorial Purged CV / PBO Audit ({}, objective={}, embargo={}, splits={})\n",
            mode,
            self.config.objective.as_str(),
            self.effective_embargo_windows,
            self.total_splits_evaluated,
        );
        let _ = writeln!(
            out,
            "| Windows | EligibleArms | PBO | P(OOS<=0) | MeanLogit | MedianLogit | OOS Slope | PurgedSkips |"
        );
        let _ = writeln!(
            out,
            "| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        let _ = writeln!(
            out,
            "| {} | {} | {:.3} | {:.3} | {:+.3} | {:+.3} | {} | {} |",
            self.window_count,
            self.eligible_arm_count,
            self.pbo,
            self.prob_oos_loss,
            self.mean_logit,
            self.median_logit,
            slope_str,
            self.skipped_splits_due_to_purge,
        );
        out
    }
}

fn binomial_checked(n: usize, k: usize) -> Option<usize> {
    if k > n {
        return Some(0);
    }
    let k = k.min(n - k);
    let mut acc: u128 = 1;
    for i in 1..=k {
        acc = acc.checked_mul((n - k + i) as u128)?;
        acc /= i as u128;
        if acc > (usize::MAX as u128) {
            return None;
        }
    }
    Some(acc as usize)
}

fn next_combination(comb: &mut [usize], n: usize) -> bool {
    let r = comb.len();
    if r == 0 || r > n {
        return false;
    }
    let mut i = r;
    while i > 0 {
        i -= 1;
        if comb[i] != i + n - r {
            comb[i] += 1;
            for j in (i + 1)..r {
                comb[j] = comb[j - 1] + 1;
            }
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy)]
enum SplitScore {
    ConstantNegative(f64),
    Finite(f64),
    ConstantPositive(f64),
}

impl SplitScore {
    fn as_finite(self) -> Option<f64> {
        match self {
            Self::Finite(v) => Some(v),
            Self::ConstantNegative(_) | Self::ConstantPositive(_) => None,
        }
    }
}

fn split_score_cmp(a: SplitScore, b: SplitScore) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (SplitScore::ConstantNegative(x), SplitScore::ConstantNegative(y))
        | (SplitScore::Finite(x), SplitScore::Finite(y))
        | (SplitScore::ConstantPositive(x), SplitScore::ConstantPositive(y)) => {
            if (x - y).abs() <= 1e-12 {
                Ordering::Equal
            } else {
                x.total_cmp(&y)
            }
        }
        (SplitScore::ConstantNegative(_), _) => Ordering::Less,
        (_, SplitScore::ConstantNegative(_)) => Ordering::Greater,
        (SplitScore::Finite(_), SplitScore::ConstantPositive(_)) => Ordering::Less,
        (SplitScore::ConstantPositive(_), SplitScore::Finite(_)) => Ordering::Greater,
    }
}

/// Returns `true` when window `a`'s causal calibration interval `[calibration_start_ms, calib_end)`
/// overlaps window `b`'s evaluation/drain tape `[eval_start_ms, drain_end_ms)`.
fn calib_overlaps_eval(a: &WalkForwardWindowReport, b: &WalkForwardWindowReport) -> bool {
    let calib_start = a.calibration.calibration_start_ms;
    let calib_end = a
        .calibration
        .calibration_end_ms
        .max(a.calibration.effective_bucket_cutoff_ms);
    calib_start.max(b.eval_start_ms) < calib_end.min(b.drain_end_ms)
}

fn subset_mean_and_score(
    equities: &[f64],
    indices: &[usize],
    objective: PboObjective,
) -> Result<(f64, SplitScore)> {
    let m = indices.len();
    ensure!(m >= 2, "CSCV subset requires at least 2 windows");
    let mf = m as f64;
    let sum: f64 = indices.iter().map(|&idx| equities[idx]).sum();
    let mean = sum / mf;
    ensure!(
        sum.is_finite() && mean.is_finite(),
        "non-finite CSCV subset equity sum/mean"
    );
    match objective {
        PboObjective::MeanWindowEquity => Ok((mean, SplitScore::Finite(mean))),
        PboObjective::WindowSharpe => {
            let mut ss = 0.0_f64;
            for &idx in indices {
                let d = equities[idx] - mean;
                ss += d * d;
            }
            let sample_var = ss / ((m - 1) as f64);
            ensure!(
                sample_var.is_finite() && sample_var >= 0.0,
                "non-finite CSCV subset sample variance"
            );
            let sample_std = sample_var.sqrt();
            if !sample_std.is_finite() || sample_std <= MIN_STD_EPS {
                if mean.abs() <= MIN_STD_EPS {
                    // Flat zero-trade / zero-return subset scores a finite 0.0 Sharpe.
                    return Ok((0.0, SplitScore::Finite(0.0)));
                }
                let score = if mean > 0.0 {
                    SplitScore::ConstantPositive(mean)
                } else {
                    SplitScore::ConstantNegative(mean)
                };
                return Ok((mean, score));
            }
            let sr = mean / sample_std;
            ensure!(sr.is_finite(), "non-finite CSCV subset Sharpe ratio");
            Ok((mean, SplitScore::Finite(sr)))
        }
    }
}

fn compute_ols_slope(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len();
    if n < 2 || ys.len() != n {
        return None;
    }
    let nf = n as f64;
    let mean_x = xs.iter().sum::<f64>() / nf;
    let mean_y = ys.iter().sum::<f64>() / nf;
    if !mean_x.is_finite() || !mean_y.is_finite() {
        return None;
    }
    let mut sxx = 0.0_f64;
    let mut sxy = 0.0_f64;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let dx = x - mean_x;
        let dy = y - mean_y;
        sxx += dx * dx;
        sxy += dx * dy;
    }
    if !sxx.is_finite() || !sxy.is_finite() || sxx <= MIN_STD_EPS {
        return None;
    }
    let slope = sxy / sxx;
    slope.is_finite().then_some(slope)
}

/// Evaluate Combinatorial Purged Cross-Validation (CSCV / PBO) across the chronological
/// non-overlapping windows of a [`WalkForwardReport`].
///
/// Returns `Ok(None)` when fewer than `4` windows exist, fewer than `2` parity-and-conservation
/// passing arms exist, or zero splits retain at least `2` OOS windows after boundary embargo
/// purging and finite score validation (callers treat `None` fail-closed).
pub fn evaluate_walkforward_cscv_pbo(
    report: &WalkForwardReport,
    cfg: &WalkForwardPboConfig,
) -> Result<Option<WalkForwardPboAudit>> {
    cfg.validate()?;
    let verified_arms = verify_report_aggregates(report)?;
    let k = report.windows.len();
    let effective_embargo = cfg
        .embargo_windows
        .unwrap_or(match report.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => 0,
            WalkForwardCalibrationMode::PriorWindow => 1,
        });
    if report.calibration_mode == WalkForwardCalibrationMode::PriorWindow {
        ensure!(
            effective_embargo >= 1,
            "PriorWindow walk-forward PBO requires embargo_windows >= 1 to prevent prior-window calibration leakage"
        );
    }

    let eligible_indices: Vec<usize> = verified_arms
        .iter()
        .enumerate()
        .filter_map(|(idx, arm)| {
            (arm.all_windows_parity_passed && arm.all_windows_conservation_passed).then_some(idx)
        })
        .collect();
    let m_eligible = eligible_indices.len();
    if k < 4 || m_eligible < 2 {
        return Ok(None);
    }

    let mut eligible_equities: Vec<Vec<f64>> = vec![Vec::with_capacity(k); m_eligible];
    for w in &report.windows {
        for (local_i, &arm_idx) in eligible_indices.iter().enumerate() {
            let eq = w.ablation.arms[arm_idx]
                .same_kernel
                .portfolio_terminal_net_equity_delta_usd;
            ensure!(
                eq.is_finite(),
                "non-finite window equity on '{}' arm '{}'",
                w.window_label,
                verified_arms[arm_idx].name
            );
            eligible_equities[local_i].push(eq);
        }
    }

    let is_len = k / 2;
    let exact_binom = binomial_checked(k, is_len);
    let exhaustive = k <= MAX_EXHAUSTIVE_WINDOWS
        && exact_binom.is_some_and(|c| c > 0 && c <= cfg.max_combinations);

    let mut splits: Vec<Vec<usize>> = Vec::new();
    if exhaustive {
        let total = exact_binom.unwrap_or(0);
        splits.reserve(total);
        let mut comb: Vec<usize> = (0..is_len).collect();
        loop {
            splits.push(comb.clone());
            if !next_combination(&mut comb, k) {
                break;
            }
        }
    } else {
        splits.reserve(cfg.max_combinations);
        let mut rng = SplitMix64(cfg.sample_seed);
        let mut perm: Vec<usize> = (0..k).collect();
        for _ in 0..cfg.max_combinations {
            for pos in 0..is_len {
                let pick = pos + rng.next_index(k - pos);
                perm.swap(pos, pick);
            }
            let mut chosen = perm[..is_len].to_vec();
            chosen.sort_unstable();
            splits.push(chosen);
        }
    }

    let mut is_mask = vec![false; k];
    let mut oos_indices = Vec::with_capacity(k - is_len);
    let mut logits = Vec::with_capacity(splits.len());
    let mut winner_is_scores = Vec::with_capacity(splits.len());
    let mut winner_oos_scores = Vec::with_capacity(splits.len());
    let mut win_counts = vec![0_usize; m_eligible];
    let mut pbo_hits = 0_usize;
    let mut oos_loss_hits = 0_usize;
    let mut skipped_purge = 0_usize;
    let mut is_scores = Vec::with_capacity(m_eligible);
    let mut oos_scores = Vec::with_capacity(m_eligible);
    let skipped_degenerate = 0_usize;

    for is_idx in &splits {
        is_mask.fill(false);
        for &i in is_idx {
            is_mask[i] = true;
        }
        oos_indices.clear();
        for j in 0..k {
            if is_mask[j] {
                continue;
            }
            let mut purged = false;
            if effective_embargo > 0 {
                for d in 1..=effective_embargo {
                    if (j >= d && is_mask[j - d]) || (j + d < k && is_mask[j + d]) {
                        purged = true;
                        break;
                    }
                }
            }
            // Also purge any OOS window whose calibration interval overlaps any IS eval/drain
            // window (or whose eval/drain window was consumed by any IS window's calibration).
            if !purged {
                let w_j = &report.windows[j];
                if is_idx.iter().any(|&i| {
                    let w_i = &report.windows[i];
                    calib_overlaps_eval(w_j, w_i) || calib_overlaps_eval(w_i, w_j)
                }) {
                    purged = true;
                }
            }
            if !purged {
                oos_indices.push(j);
            }
        }
        if oos_indices.len() < 2 {
            skipped_purge += 1;
            continue;
        }

        // (1) Score ALL eligible arms strictly on IS (zero peeking into OOS!).
        is_scores.clear();
        for eqs in &eligible_equities {
            is_scores.push(subset_mean_and_score(eqs, is_idx, cfg.objective)?);
        }

        // Select IS winner deterministically: highest IS score, tie-break highest IS mean, then
        // lowest arm index.
        let mut win_local_i = 0_usize;
        for pos in 1..m_eligible {
            let (best_mean, best_score) = is_scores[win_local_i];
            let (cand_mean, cand_score) = is_scores[pos];
            let ord = split_score_cmp(cand_score, best_score);
            let better = ord == std::cmp::Ordering::Greater
                || (ord == std::cmp::Ordering::Equal && cand_mean > best_mean + 1e-12);
            if better {
                win_local_i = pos;
            }
        }
        let (_, win_is_score) = is_scores[win_local_i];

        // (2) Evaluate ALL eligible arms strictly on OOS (never dropping any IS participant).
        oos_scores.clear();
        for eqs in &eligible_equities {
            oos_scores.push(subset_mean_and_score(eqs, &oos_indices, cfg.objective)?);
        }
        let (win_oos_mean, win_oos_score) = oos_scores[win_local_i];

        // Exact symmetric mid-rank on OOS across ALL eligible arms (M_eligible >= 2).
        let mut strictly_lower = 0_usize;
        let mut equal = 0_usize;
        for &(_, s) in &oos_scores {
            match split_score_cmp(s, win_oos_score) {
                std::cmp::Ordering::Less => strictly_lower += 1,
                std::cmp::Ordering::Equal => equal += 1,
                std::cmp::Ordering::Greater => {}
            }
        }
        let m_s = m_eligible as f64;
        let mid_rank = (strictly_lower as f64) + 0.5 * ((equal + 1) as f64);
        let omega_bar = (mid_rank / (m_s + 1.0)).clamp(1e-12, 1.0 - 1e-12);
        let logit = (omega_bar / (1.0 - omega_bar)).ln();
        ensure!(logit.is_finite(), "non-finite CSCV logit");

        win_counts[win_local_i] += 1;
        if omega_bar <= 0.5 + 1e-12 {
            pbo_hits += 1;
        }
        if win_oos_mean <= 0.0 {
            oos_loss_hits += 1;
        }
        logits.push(logit);
        if let (Some(is_f), Some(oos_f)) = (win_is_score.as_finite(), win_oos_score.as_finite()) {
            winner_is_scores.push(is_f);
            winner_oos_scores.push(oos_f);
        }
    }

    let total_evaluated = logits.len();
    if total_evaluated == 0 {
        return Ok(None);
    }
    let tf = total_evaluated as f64;
    let pbo = (pbo_hits as f64) / tf;
    let prob_oos_loss = (oos_loss_hits as f64) / tf;
    let mean_logit = logits.iter().sum::<f64>() / tf;
    let mut sorted_logits = logits;
    sorted_logits.sort_by(f64::total_cmp);
    let median_logit = quantile_sorted(&sorted_logits, 0.5);
    let oos_degradation_slope = compute_ols_slope(&winner_is_scores, &winner_oos_scores);
    ensure!(
        pbo.is_finite()
            && prob_oos_loss.is_finite()
            && mean_logit.is_finite()
            && median_logit.is_finite(),
        "non-finite CSCV PBO summary statistic"
    );

    let arm_selection_stats = eligible_indices
        .iter()
        .enumerate()
        .map(|(local_i, &arm_idx)| PboArmSelectionStat {
            name: verified_arms[arm_idx].name.clone(),
            is_win_count: win_counts[local_i],
            is_win_fraction: (win_counts[local_i] as f64) / tf,
        })
        .collect();

    Ok(Some(WalkForwardPboAudit {
        config: *cfg,
        window_count: k,
        eligible_arm_count: m_eligible,
        effective_embargo_windows: effective_embargo,
        exhaustive,
        total_splits_evaluated: total_evaluated,
        skipped_splits_due_to_purge: skipped_purge,
        skipped_splits_due_to_degenerate_scores: skipped_degenerate,
        pbo,
        prob_oos_loss,
        mean_logit,
        median_logit,
        oos_degradation_slope,
        arm_selection_stats,
    }))
}
