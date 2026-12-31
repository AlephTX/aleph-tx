//! Pure-Rust causal volatility / activity regime-stratification audit and promotion gates
//! (`Milestone 38A`).
//!
//! Stratifies walk-forward windows into strictly separated Quiet (low-regime) vs Active
//! (high-regime) partitions using strictly causal pre-eval warmup/prior calibration volatility
//! (`effective_sigma_bps`) whenever available across all windows (falling back deterministically
//! to per-window traded notional when synthetic fixtures omit calibration symbol stats).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, scale-safe
//! across subnormal-to-huge magnitudes, and fail-closed on degenerate/unstratifiable regimes.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::stability::sanitize_md_cell;
use super::walkforward::{WalkForwardArmAggregate, WalkForwardWindowReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Observable used to stratify walk-forward windows into Quiet vs Active regimes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegimeStratificationBasis {
    /// Strictly causal mean `effective_sigma_bps` from pre-eval warmup/prior risk calibration.
    CausalSigmaBps,
    /// Fallback per-window `portfolio_traded_notional_usd` when calibration symbol stats are absent.
    TradedNotionalUsd,
}

impl RegimeStratificationBasis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CausalSigmaBps => "causal_sigma_bps",
            Self::TradedNotionalUsd => "traded_notional_usd",
        }
    }
}

/// Deterministic two-regime (Quiet vs Active) robustness audit for one ablation arm across
/// chronological walk-forward windows (`Milestone 38A`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmRegimeAudit {
    pub window_count: usize,
    pub regime_basis: RegimeStratificationBasis,
    /// `true` iff `window_count >= 2` and window regime metrics exhibit strictly positive
    /// dispersion above floating-point rounding noise, allowing a strict Quiet < Active partition.
    pub regime_stratified: bool,
    pub quiet_window_count: usize,
    pub active_window_count: usize,
    pub quiet_metric_max: f64,
    pub active_metric_min: f64,
    pub quiet_cum_equity_usd: f64,
    pub active_cum_equity_usd: f64,
    pub quiet_mean_equity_usd: f64,
    pub active_mean_equity_usd: f64,
    pub quiet_win_rate: f64,
    pub active_win_rate: f64,
    pub min_regime_cum_equity_usd: f64,
    /// Share of positive regime cumulative equity contributed by the stronger regime in `[0.5, 1.0]`.
    /// Equals `Some(1.0)` when only one regime is positive; `None` when unstratified or neither
    /// regime has positive cumulative equity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime_dominance_share: Option<f64>,
    /// Scale-safe centered Pearson correlation between per-window regime metric and window equity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equity_regime_pearson: Option<f64>,
}

/// Validate optional regime-stratification policy thresholds on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_regime_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let Some(dom) = policy.max_regime_dominance_share {
        ensure!(
            dom.is_finite() && dom > 0.5 && dom < 1.0,
            "promotion_policy.max_regime_dominance_share must be finite and in (0.5, 1.0)"
        );
    }
    Ok(())
}

/// Scale-invariant share in `[0.5, 1.0]` of positive regime cumulative equity from the dominant
/// regime (`1.0 / (1.0 + lo / hi)` avoids overflow/underflow at extreme scales).
#[must_use]
pub(super) fn compute_regime_dominance_share(quiet_eq: f64, active_eq: f64) -> Option<f64> {
    if !quiet_eq.is_finite() || !active_eq.is_finite() {
        return None;
    }
    if quiet_eq > 0.0 && active_eq > 0.0 {
        let hi = quiet_eq.max(active_eq);
        let lo = quiet_eq.min(active_eq);
        let share = 1.0 / (1.0 + lo / hi);
        if share.is_finite() {
            Some(share.clamp(0.5, 1.0))
        } else {
            None
        }
    } else if quiet_eq > 0.0 || active_eq > 0.0 {
        Some(1.0)
    } else {
        None
    }
}

/// Scale-safe centered Pearson correlation resistant to both `1e200` overflow / `1e-200` underflow
/// and 1-ULP rounding noise on constant high-magnitude series.
fn safe_pearson(xs: &[f64], ys: &[f64]) -> Result<Option<f64>> {
    let k = xs.len();
    ensure!(k == ys.len(), "safe_pearson length mismatch");
    if k < 2 {
        return Ok(None);
    }
    let kf = k as f64;
    let mut x_max_abs = 0.0_f64;
    let mut y_max_abs = 0.0_f64;
    let mut x_sum = 0.0_f64;
    let mut y_sum = 0.0_f64;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        ensure!(
            x.is_finite() && y.is_finite(),
            "safe_pearson non-finite input"
        );
        x_max_abs = x_max_abs.max(x.abs());
        y_max_abs = y_max_abs.max(y.abs());
        x_sum += x;
        y_sum += y;
    }
    let x_mean = if x_sum.is_finite() {
        x_sum / kf
    } else {
        xs.iter().map(|&x| x / kf).sum()
    };
    let y_mean = if y_sum.is_finite() {
        y_sum / kf
    } else {
        ys.iter().map(|&y| y / kf).sum()
    };
    ensure!(
        x_mean.is_finite() && y_mean.is_finite(),
        "safe_pearson non-finite mean"
    );

    let mut dx = Vec::with_capacity(k);
    let mut dy = Vec::with_capacity(k);
    let mut sx = 0.0_f64;
    let mut sy = 0.0_f64;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let vx = x - x_mean;
        let vy = y - y_mean;
        ensure!(
            vx.is_finite() && vy.is_finite(),
            "safe_pearson non-finite delta"
        );
        sx = sx.max(vx.abs());
        sy = sy.max(vy.abs());
        dx.push(vx);
        dy.push(vy);
    }

    let noise_factor = 64.0 * f64::EPSILON * kf.min(1024.0);
    if sx <= noise_factor * x_max_abs || sy <= noise_factor * y_max_abs || sx == 0.0 || sy == 0.0 {
        return Ok(None);
    }

    let mut s_xy = 0.0_f64;
    let mut s_xx = 0.0_f64;
    let mut s_yy = 0.0_f64;
    for (&vx, &vy) in dx.iter().zip(dy.iter()) {
        let ux = vx / sx;
        let uy = vy / sy;
        s_xy += ux * uy;
        s_xx += ux * ux;
        s_yy += uy * uy;
    }
    let denom = (s_xx * s_yy).sqrt();
    if !denom.is_finite() || denom <= 0.0 || !s_xy.is_finite() {
        return Ok(None);
    }
    let r = (s_xy / denom).clamp(-1.0, 1.0);
    ensure!(
        r.is_finite(),
        "safe_pearson produced non-finite correlation"
    );
    Ok(Some(r))
}

/// Compute [`ArmRegimeAudit`] for ablation arm `arm_idx` across chronological walk-forward
/// `windows` and its verified [`WalkForwardArmAggregate`].
pub fn compute_arm_regime_audit(
    windows: &[WalkForwardWindowReport],
    arm_idx: usize,
    arm: &WalkForwardArmAggregate,
) -> Result<ArmRegimeAudit> {
    let k = windows.len();
    ensure!(k >= 1, "regime audit requires >= 1 walk-forward window");
    ensure!(
        arm.window_count == k,
        "regime audit window_count mismatch ({} != {k}) for arm '{}'",
        arm.window_count,
        arm.name
    );

    // Validate calibration sigma stats whenever present (never silently swallow corrupt stats).
    let mut all_have_calib_sigma = true;
    for w in windows {
        if w.calibration.per_symbol_stats.is_empty() {
            all_have_calib_sigma = false;
        } else {
            for st in &w.calibration.per_symbol_stats {
                ensure!(
                    st.effective_sigma_bps.is_finite() && st.effective_sigma_bps > 0.0,
                    "regime audit invalid calibration effective_sigma_bps in '{}' symbol '{}'",
                    w.window_label,
                    st.symbol
                );
            }
        }
    }

    let regime_basis = if all_have_calib_sigma {
        RegimeStratificationBasis::CausalSigmaBps
    } else {
        RegimeStratificationBasis::TradedNotionalUsd
    };

    let mut metrics = Vec::with_capacity(k);
    let mut eqs = Vec::with_capacity(k);
    for w in windows {
        let w_arm = w.ablation.arms.get(arm_idx).ok_or_else(|| {
            anyhow::anyhow!(
                "regime audit arm_idx {arm_idx} out of bounds for window '{}' (arms={})",
                w.window_label,
                w.ablation.arms.len()
            )
        })?;
        ensure!(
            w_arm.name == arm.name,
            "regime audit arm name mismatch in '{}' at arm_idx {arm_idx}: window='{}' aggregate='{}'",
            w.window_label,
            w_arm.name,
            arm.name
        );
        let eq = w_arm.same_kernel.portfolio_terminal_net_equity_delta_usd;
        ensure!(
            eq.is_finite(),
            "non-finite window equity in '{}' for arm '{}'",
            w.window_label,
            arm.name
        );
        let metric = match regime_basis {
            RegimeStratificationBasis::CausalSigmaBps => {
                let n = w.calibration.per_symbol_stats.len() as f64;
                let mean_sigma: f64 = w
                    .calibration
                    .per_symbol_stats
                    .iter()
                    .map(|s| s.effective_sigma_bps / n)
                    .sum();
                ensure!(
                    mean_sigma.is_finite() && mean_sigma > 0.0,
                    "non-finite mean calibration sigma in '{}'",
                    w.window_label
                );
                mean_sigma
            }
            RegimeStratificationBasis::TradedNotionalUsd => {
                let traded = w_arm.same_kernel.portfolio_traded_notional_usd;
                ensure!(
                    traded.is_finite() && traded >= 0.0,
                    "invalid window traded_notional_usd in '{}' for arm '{}'",
                    w.window_label,
                    arm.name
                );
                traded
            }
        };
        metrics.push(metric);
        eqs.push(eq);
    }

    let mut sorted = metrics.clone();
    sorted.sort_by(f64::total_cmp);
    let min_m = sorted[0];
    let max_m = sorted[k - 1];
    let metric_scale = min_m.abs().max(max_m.abs());
    let metric_tol = 64.0 * f64::EPSILON * (k as f64).min(1024.0) * metric_scale;

    if k < 2 || (max_m - min_m) <= metric_tol {
        return Ok(ArmRegimeAudit {
            window_count: k,
            regime_basis,
            regime_stratified: false,
            quiet_window_count: 0,
            active_window_count: 0,
            quiet_metric_max: 0.0,
            active_metric_min: 0.0,
            quiet_cum_equity_usd: 0.0,
            active_cum_equity_usd: 0.0,
            quiet_mean_equity_usd: 0.0,
            active_mean_equity_usd: 0.0,
            quiet_win_rate: 0.0,
            active_win_rate: 0.0,
            min_regime_cum_equity_usd: 0.0,
            regime_dominance_share: None,
            equity_regime_pearson: None,
        });
    }

    let median = if k % 2 == 1 {
        sorted[k / 2]
    } else {
        sorted[k / 2 - 1] + 0.5 * (sorted[k / 2] - sorted[k / 2 - 1])
    };
    let use_strict_lt = sorted.iter().all(|&m| m <= median);

    let mut q_cnt = 0_usize;
    let mut a_cnt = 0_usize;
    let mut q_pos = 0_usize;
    let mut a_pos = 0_usize;
    let mut q_eq = 0.0_f64;
    let mut a_eq = 0.0_f64;
    let mut q_metric_max = f64::NEG_INFINITY;
    let mut a_metric_min = f64::INFINITY;

    for (&m, &eq) in metrics.iter().zip(eqs.iter()) {
        let is_quiet = if use_strict_lt {
            m < median
        } else {
            m <= median
        };
        if is_quiet {
            q_cnt += 1;
            q_eq += eq;
            if eq > 0.0 {
                q_pos += 1;
            }
            q_metric_max = q_metric_max.max(m);
        } else {
            a_cnt += 1;
            a_eq += eq;
            if eq > 0.0 {
                a_pos += 1;
            }
            a_metric_min = a_metric_min.min(m);
        }
    }

    ensure!(
        q_cnt >= 1 && a_cnt >= 1 && q_cnt + a_cnt == k,
        "regime audit failed to produce non-empty quiet/active partition"
    );
    ensure!(
        q_eq.is_finite()
            && a_eq.is_finite()
            && q_metric_max.is_finite()
            && a_metric_min.is_finite()
            && q_metric_max < a_metric_min,
        "regime audit produced non-finite sums or overlapping quiet/active bounds"
    );

    let quiet_mean_equity_usd = q_eq / (q_cnt as f64);
    let active_mean_equity_usd = a_eq / (a_cnt as f64);
    let quiet_win_rate = (q_pos as f64) / (q_cnt as f64);
    let active_win_rate = (a_pos as f64) / (a_cnt as f64);
    let min_regime_cum_equity_usd = q_eq.min(a_eq);
    let regime_dominance_share = compute_regime_dominance_share(q_eq, a_eq);
    let equity_regime_pearson = safe_pearson(&metrics, &eqs)?;

    Ok(ArmRegimeAudit {
        window_count: k,
        regime_basis,
        regime_stratified: true,
        quiet_window_count: q_cnt,
        active_window_count: a_cnt,
        quiet_metric_max: q_metric_max,
        active_metric_min: a_metric_min,
        quiet_cum_equity_usd: q_eq,
        active_cum_equity_usd: a_eq,
        quiet_mean_equity_usd,
        active_mean_equity_usd,
        quiet_win_rate,
        active_win_rate,
        min_regime_cum_equity_usd,
        regime_dominance_share,
        equity_regime_pearson,
    })
}

/// Evaluate optional two-regime robustness hold gates for one arm.
pub(super) fn evaluate_regime_gates(
    regime: &ArmRegimeAudit,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut holds = Vec::new();
    let wants_gate =
        policy.require_both_regimes_positive || policy.max_regime_dominance_share.is_some();
    if !wants_gate {
        return holds;
    }
    if !regime.regime_stratified {
        holds.push("regime_stratification_unavailable".to_owned());
        return holds;
    }
    if policy.require_both_regimes_positive
        && (!regime.quiet_cum_equity_usd.is_finite()
            || !regime.active_cum_equity_usd.is_finite()
            || regime.quiet_cum_equity_usd <= 0.0
            || regime.active_cum_equity_usd <= 0.0)
    {
        holds.push(format!(
            "non_positive_regime_equity(quiet={:+.4},active={:+.4})",
            regime.quiet_cum_equity_usd, regime.active_cum_equity_usd
        ));
    }
    if let Some(max_dom) = policy.max_regime_dominance_share {
        match regime.regime_dominance_share {
            None => holds.push("regime_dominance_unavailable".to_owned()),
            Some(dom) if !dom.is_finite() || dom > max_dom => {
                holds.push(format!(
                    "regime_dominance_above_cap({:.3}>{:.3})",
                    dom, max_dom
                ));
            }
            Some(_) => {}
        }
    }
    holds
}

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

/// Deep semantic equality check used by [`super::dossier::verify_dossier_digest`].
pub(super) fn regime_audits_match(a: Option<&ArmRegimeAudit>, b: Option<&ArmRegimeAudit>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.window_count == y.window_count
                && x.regime_basis == y.regime_basis
                && x.regime_stratified == y.regime_stratified
                && x.quiet_window_count == y.quiet_window_count
                && x.active_window_count == y.active_window_count
                && f64_close(x.quiet_metric_max, y.quiet_metric_max)
                && f64_close(x.active_metric_min, y.active_metric_min)
                && f64_close(x.quiet_cum_equity_usd, y.quiet_cum_equity_usd)
                && f64_close(x.active_cum_equity_usd, y.active_cum_equity_usd)
                && f64_close(x.quiet_mean_equity_usd, y.quiet_mean_equity_usd)
                && f64_close(x.active_mean_equity_usd, y.active_mean_equity_usd)
                && f64_close(x.quiet_win_rate, y.quiet_win_rate)
                && f64_close(x.active_win_rate, y.active_win_rate)
                && f64_close(x.min_regime_cum_equity_usd, y.min_regime_cum_equity_usd)
                && opt_f64_close(x.regime_dominance_share, y.regime_dominance_share)
                && opt_f64_close(x.equity_regime_pearson, y.equity_regime_pearson)
        }
        _ => false,
    }
}

fn validate_partition_win_rate(cnt: usize, win_rate: f64, cum_eq: f64, label: &str) -> Result<()> {
    let cf = cnt as f64;
    let pos = (win_rate * cf).round();
    ensure!(
        win_rate.is_finite()
            && (0.0..=1.0).contains(&win_rate)
            && pos.is_finite()
            && pos >= 0.0
            && pos <= cf
            && f64_close(win_rate, pos / cf),
        "regime audit {label} win_rate ({win_rate}) is not an integer multiple of 1/{cnt}"
    );
    if pos == 0.0 {
        ensure!(
            cum_eq <= 0.0,
            "regime audit {label} win_rate=0 contradicts positive cum_equity_usd ({cum_eq})"
        );
    } else if pos == cf {
        ensure!(
            cum_eq > 0.0,
            "regime audit {label} win_rate=1 contradicts non-positive cum_equity_usd ({cum_eq})"
        );
    }
    Ok(())
}

/// Validate domain, partition separation, and dominance consistency on a serialized
/// [`ArmRegimeAudit`].
pub(super) fn validate_regime_audit_invariants(
    r: &ArmRegimeAudit,
    expected_window_count: usize,
) -> Result<()> {
    ensure!(
        r.window_count >= 1 && r.window_count == expected_window_count,
        "regime audit window_count ({}) != expected ({expected_window_count})",
        r.window_count
    );
    if !r.regime_stratified {
        ensure!(
            r.quiet_window_count == 0
                && r.active_window_count == 0
                && r.quiet_metric_max == 0.0
                && r.active_metric_min == 0.0
                && r.quiet_cum_equity_usd == 0.0
                && r.active_cum_equity_usd == 0.0
                && r.quiet_mean_equity_usd == 0.0
                && r.active_mean_equity_usd == 0.0
                && r.quiet_win_rate == 0.0
                && r.active_win_rate == 0.0
                && r.min_regime_cum_equity_usd == 0.0
                && r.regime_dominance_share.is_none()
                && r.equity_regime_pearson.is_none(),
            "unstratified regime audit must carry zeroed counts/equities and None metrics"
        );
        return Ok(());
    }
    ensure!(
        r.window_count >= 2
            && r.quiet_window_count >= 1
            && r.active_window_count >= 1
            && r.quiet_window_count + r.active_window_count == r.window_count,
        "stratified regime audit partition counts are invalid"
    );
    ensure!(
        r.quiet_metric_max.is_finite()
            && r.active_metric_min.is_finite()
            && r.quiet_metric_max < r.active_metric_min,
        "stratified regime audit quiet_metric_max must be strictly < active_metric_min"
    );
    if r.regime_basis == RegimeStratificationBasis::CausalSigmaBps {
        ensure!(
            r.quiet_metric_max > 0.0 && r.active_metric_min > 0.0,
            "causal_sigma_bps regime metrics must be strictly positive"
        );
    } else {
        ensure!(
            r.quiet_metric_max >= 0.0 && r.active_metric_min > 0.0,
            "traded_notional_usd regime metrics must be non-negative with positive active min"
        );
    }
    ensure!(
        r.quiet_cum_equity_usd.is_finite()
            && r.active_cum_equity_usd.is_finite()
            && f64_close(
                r.quiet_mean_equity_usd,
                r.quiet_cum_equity_usd / (r.quiet_window_count as f64)
            )
            && f64_close(
                r.active_mean_equity_usd,
                r.active_cum_equity_usd / (r.active_window_count as f64)
            )
            && f64_close(
                r.min_regime_cum_equity_usd,
                r.quiet_cum_equity_usd.min(r.active_cum_equity_usd)
            ),
        "stratified regime audit means or min_regime_cum_equity_usd are inconsistent"
    );
    validate_partition_win_rate(
        r.quiet_window_count,
        r.quiet_win_rate,
        r.quiet_cum_equity_usd,
        "quiet",
    )?;
    validate_partition_win_rate(
        r.active_window_count,
        r.active_win_rate,
        r.active_cum_equity_usd,
        "active",
    )?;
    let expected_dom =
        compute_regime_dominance_share(r.quiet_cum_equity_usd, r.active_cum_equity_usd);
    ensure!(
        opt_f64_close(r.regime_dominance_share, expected_dom),
        "regime audit regime_dominance_share inconsistent with quiet/active cumulative equities"
    );
    ensure!(
        r.equity_regime_pearson
            .is_none_or(|p| p.is_finite() && (-1.0..=1.0).contains(&p)),
        "regime audit equity_regime_pearson out of [-1, 1]"
    );
    Ok(())
}

/// Render a compact sanitized Markdown section summarizing Quiet vs Active regime stratification.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    if !arms.iter().any(|a| a.regime.is_some()) {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n## Causal Regime Stratification Audit (Quiet vs Active)\n"
    );
    let _ = writeln!(
        out,
        "| Arm | Basis | Split(Q/A) | QuietEq(\\$) | ActiveEq(\\$) | MinRegEq(\\$) | DomShare | Corr(r) |"
    );
    let _ = writeln!(
        out,
        "| --- | --- | :---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for arm in arms {
        let Some(r) = &arm.regime else { continue };
        let split_s = if r.regime_stratified {
            format!("{}/{}", r.quiet_window_count, r.active_window_count)
        } else {
            "unstrat".to_owned()
        };
        let dom_s = r
            .regime_dominance_share
            .map_or_else(|| "-".to_owned(), |v| format!("{:.1}%", v * 100.0));
        let corr_s = r
            .equity_regime_pearson
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {:+.4} | {:+.4} | {:+.4} | {} | {} |",
            sanitize_md_cell(&arm.name),
            r.regime_basis.as_str(),
            split_s,
            r.quiet_cum_equity_usd,
            r.active_cum_equity_usd,
            r.min_regime_cum_equity_usd,
            dom_s,
            corr_s,
        );
    }
    out
}
