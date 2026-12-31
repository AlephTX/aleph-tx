//! Pure-Rust zero-dependency chronological alpha-decay, half-split drift, losing-streak, and
//! ending-underwater stability audit for walk-forward portfolio studies (`Milestone 35B`).
//!
//! Catches strategies whose aggregate cumulative equity, DSR, PBO, BY-FDR, and LOWO/LOSO pass
//! while exhibiting late-half alpha collapse, negative chronological trend, or trailing losing
//! streaks. Strictly offline, zero external dependencies, zero `HashMap`s, zero `.unwrap()`.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::walkforward::WalkForwardWindowReport;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

const MIN_OLS_SSE_EPS: f64 = 1e-24;
const MIN_EARLY_MEAN_RATIO_DENOM: f64 = 1e-12;

/// Chronological stability and alpha-decay diagnostics for one walk-forward ablation arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmChronologicalStabilityAudit {
    pub window_count: usize,
    /// Number of windows in each equal-length split half (`window_count / 2`).
    pub half_window_count: usize,
    /// Sum of window equity deltas over the early half `0..half_window_count`.
    pub early_half_equity_usd: f64,
    /// Sum of window equity deltas over the late half `(K - half_window_count)..K`.
    pub late_half_equity_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_half_mean_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_half_mean_usd: Option<f64>,
    /// Ratio `late_half_mean_usd / early_half_mean_usd` when `early_half_mean_usd > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_to_early_mean_ratio: Option<f64>,
    /// OLS linear trend slope of window equity vs chronological index `0..K-1` (`K >= 3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ols_window_slope_usd: Option<f64>,
    /// Exact Student-t statistic (`df = K - 2`) for `ols_window_slope_usd` (`K >= 3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ols_slope_t_stat: Option<f64>,
    /// Longest contiguous run of non-positive (`<= 0`) window equity deltas.
    pub max_consecutive_losing_windows: usize,
    /// Contiguous run of non-positive (`<= 0`) window equity deltas ending at the final window.
    pub trailing_losing_windows: usize,
    /// Ending stitched close-to-close underwater depth `peak_stitched_eq - final_stitched_eq >= 0`.
    pub ending_underwater_usd: f64,
}

/// Validate optional chronological stability policy fields on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_stability_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let (Some(max_consec), Some(max_trail)) = (
        policy.max_consecutive_losing_windows,
        policy.max_trailing_losing_windows,
    ) {
        ensure!(
            max_trail <= max_consec,
            "promotion_policy.max_trailing_losing_windows ({max_trail}) cannot exceed max_consecutive_losing_windows ({max_consec})"
        );
    }
    Ok(())
}

/// Compute chronological alpha-decay, equal-length early/late half split, OLS trend slope/t-stat,
/// losing-streak counts, and ending underwater depth for `arm_idx` across walk-forward windows.
pub fn compute_arm_stability_audit(
    windows: &[WalkForwardWindowReport],
    arm_idx: usize,
) -> Result<ArmChronologicalStabilityAudit> {
    ensure!(
        !windows.is_empty(),
        "stability audit requires at least one walk-forward window"
    );
    let k = windows.len();
    let mut eqs = Vec::with_capacity(k);
    for w in windows {
        ensure!(
            arm_idx < w.ablation.arms.len(),
            "stability audit arm_idx ({arm_idx}) out of bounds for window '{}' (arms.len()={})",
            w.window_label,
            w.ablation.arms.len()
        );
        let eq = w.ablation.arms[arm_idx]
            .same_kernel
            .portfolio_terminal_net_equity_delta_usd;
        ensure!(
            eq.is_finite(),
            "non-finite window equity on '{}' arm '{}'",
            w.window_label,
            w.ablation.arms[arm_idx].name
        );
        eqs.push(eq);
    }

    let half = k / 2;
    let early_half_equity_usd: f64 = eqs[..half].iter().sum();
    let late_half_equity_usd: f64 = eqs[k - half..].iter().sum();
    ensure!(
        early_half_equity_usd.is_finite() && late_half_equity_usd.is_finite(),
        "non-finite half-split cumulative equity"
    );
    let early_half_mean_usd = (half > 0)
        .then(|| early_half_equity_usd / (half as f64))
        .filter(|v| v.is_finite());
    let late_half_mean_usd = (half > 0)
        .then(|| late_half_equity_usd / (half as f64))
        .filter(|v| v.is_finite());
    let late_to_early_mean_ratio = match (early_half_mean_usd, late_half_mean_usd) {
        (Some(e), Some(l)) if e > MIN_EARLY_MEAN_RATIO_DENOM && l.is_finite() => {
            let ratio = l / e;
            ratio.is_finite().then_some(ratio)
        }
        _ => None,
    };

    let (ols_window_slope_usd, ols_slope_t_stat) = if k >= 3 {
        let kf = k as f64;
        let x_mean = 0.5 * (kf - 1.0);
        let y_mean = eqs.iter().sum::<f64>() / kf;
        let mut s_xx = 0.0_f64;
        let mut s_xy = 0.0_f64;
        let mut s_yy = 0.0_f64;
        let mut max_abs_y = 0.0_f64;
        for (i, &y) in eqs.iter().enumerate() {
            let dx = (i as f64) - x_mean;
            let dy = y - y_mean;
            s_xx += dx * dx;
            s_xy += dx * dy;
            s_yy += dy * dy;
            max_abs_y = max_abs_y.max(y.abs());
        }
        if s_xx.is_finite() && s_xx > 0.0 && s_xy.is_finite() && s_yy.is_finite() {
            let slope = s_xy / s_xx;
            let mut sse = 0.0_f64;
            for (i, &y) in eqs.iter().enumerate() {
                let resid = (y - y_mean) - slope * ((i as f64) - x_mean);
                sse += resid * resid;
            }
            let sse_floor = MIN_OLS_SSE_EPS
                .max(1e-20 * s_yy)
                .max(1e-22 * kf * max_abs_y * max_abs_y);
            let t_stat = if sse.is_finite() && sse > sse_floor {
                let se_slope = ((sse / ((k - 2) as f64)) / s_xx).sqrt();
                if se_slope.is_finite() && se_slope > 0.0 {
                    let t = slope / se_slope;
                    t.is_finite().then_some(t)
                } else {
                    None
                }
            } else {
                None
            };
            (slope.is_finite().then_some(slope), t_stat)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let mut max_consecutive_losing_windows = 0_usize;
    let mut cur_losing = 0_usize;
    let mut cum = 0.0_f64;
    let mut peak = 0.0_f64;
    for &eq in &eqs {
        if eq <= 0.0 {
            cur_losing += 1;
            if cur_losing > max_consecutive_losing_windows {
                max_consecutive_losing_windows = cur_losing;
            }
        } else {
            cur_losing = 0;
        }
        cum += eq;
        ensure!(
            cum.is_finite(),
            "non-finite stitched cumulative equity in stability audit"
        );
        if cum > peak {
            peak = cum;
        }
    }
    let trailing_losing_windows = cur_losing;
    let ending_underwater_usd = (peak - cum).max(0.0);
    ensure!(
        ending_underwater_usd.is_finite(),
        "non-finite ending_underwater_usd"
    );

    Ok(ArmChronologicalStabilityAudit {
        window_count: k,
        half_window_count: half,
        early_half_equity_usd,
        late_half_equity_usd,
        early_half_mean_usd,
        late_half_mean_usd,
        late_to_early_mean_ratio,
        ols_window_slope_usd,
        ols_slope_t_stat,
        max_consecutive_losing_windows,
        trailing_losing_windows,
        ending_underwater_usd,
    })
}

/// Evaluate optional chronological stability / alpha-decay promotion gates on one arm.
/// Returns `HOLD` reasons (non-fatal structural drift warnings that block `RETAIN`).
pub(super) fn evaluate_stability_gates(
    audit: &ArmChronologicalStabilityAudit,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut hold = Vec::new();
    if policy.require_positive_late_half {
        if audit.half_window_count == 0 {
            hold.push("late_half_unavailable_single_window".to_owned());
        } else if !audit.late_half_equity_usd.is_finite() || audit.late_half_equity_usd <= 0.0 {
            hold.push(format!(
                "late_half_non_positive({:+.4}<=0)",
                audit.late_half_equity_usd
            ));
        }
    }
    if let Some(max_consec) = policy.max_consecutive_losing_windows
        && audit.max_consecutive_losing_windows > max_consec
    {
        hold.push(format!(
            "consecutive_losing_windows_exceeded({}>{max_consec})",
            audit.max_consecutive_losing_windows
        ));
    }
    if let Some(max_trail) = policy.max_trailing_losing_windows
        && audit.trailing_losing_windows > max_trail
    {
        hold.push(format!(
            "trailing_losing_windows_exceeded({}>{max_trail})",
            audit.trailing_losing_windows
        ));
    }
    hold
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
pub(super) fn stability_audits_match(
    a: Option<&ArmChronologicalStabilityAudit>,
    b: Option<&ArmChronologicalStabilityAudit>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.window_count == y.window_count
                && x.half_window_count == y.half_window_count
                && f64_close(x.early_half_equity_usd, y.early_half_equity_usd)
                && f64_close(x.late_half_equity_usd, y.late_half_equity_usd)
                && opt_f64_close(x.early_half_mean_usd, y.early_half_mean_usd)
                && opt_f64_close(x.late_half_mean_usd, y.late_half_mean_usd)
                && opt_f64_close(x.late_to_early_mean_ratio, y.late_to_early_mean_ratio)
                && opt_f64_close(x.ols_window_slope_usd, y.ols_window_slope_usd)
                && opt_f64_close(x.ols_slope_t_stat, y.ols_slope_t_stat)
                && x.max_consecutive_losing_windows == y.max_consecutive_losing_windows
                && x.trailing_losing_windows == y.trailing_losing_windows
                && f64_close(x.ending_underwater_usd, y.ending_underwater_usd)
        }
        _ => false,
    }
}

/// Validate domain, finiteness, and streak bounds on a serialized
/// [`ArmChronologicalStabilityAudit`] (`Milestone 36 R2`).
pub(super) fn validate_stability_audit_invariants(
    st: &ArmChronologicalStabilityAudit,
    expected_window_count: usize,
) -> Result<()> {
    ensure!(
        st.window_count >= 1 && st.window_count == expected_window_count,
        "stability audit window_count ({}) != expected ({expected_window_count})",
        st.window_count
    );
    ensure!(
        st.half_window_count == st.window_count / 2,
        "stability audit half_window_count ({}) != window_count / 2 ({})",
        st.half_window_count,
        st.window_count / 2
    );
    ensure!(
        st.early_half_equity_usd.is_finite()
            && st.late_half_equity_usd.is_finite()
            && st.early_half_mean_usd.is_none_or(f64::is_finite)
            && st.late_half_mean_usd.is_none_or(f64::is_finite)
            && st.late_to_early_mean_ratio.is_none_or(f64::is_finite)
            && st.ols_window_slope_usd.is_none_or(f64::is_finite)
            && st.ols_slope_t_stat.is_none_or(f64::is_finite)
            && st.ending_underwater_usd.is_finite()
            && st.ending_underwater_usd >= 0.0,
        "stability audit contains non-finite or negative underwater fields"
    );
    if st.half_window_count == 0 {
        ensure!(
            st.early_half_mean_usd.is_none()
                && st.late_half_mean_usd.is_none()
                && st.late_to_early_mean_ratio.is_none(),
            "stability audit half means must be None when half_window_count == 0"
        );
    }
    ensure!(
        st.max_consecutive_losing_windows <= st.window_count
            && st.trailing_losing_windows <= st.max_consecutive_losing_windows,
        "stability audit losing streak bounds invalid (trailing={}, max_consec={}, windows={})",
        st.trailing_losing_windows,
        st.max_consecutive_losing_windows,
        st.window_count
    );
    Ok(())
}

pub(super) fn sanitize_md_cell(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || c == '|' || c == '`' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Render a compact Markdown section summarizing chronological half-split drift, OLS slope,
/// losing streaks, and ending underwater depth across arms.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    if !arms.iter().any(|a| a.stability.is_some()) {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(out, "\n## Chronological Stability & Alpha-Decay Audit\n");
    let _ = writeln!(
        out,
        "| Arm | EarlyHalf(\\$) | LateHalf(\\$) | Late/Early | Slope(\\$) | Slope t | MaxLoseStreak | TrailLose | EndUW(\\$) |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for arm in arms {
        if let Some(st) = &arm.stability {
            let ratio_s = st
                .late_to_early_mean_ratio
                .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}x"));
            let slope_s = st
                .ols_window_slope_usd
                .map_or_else(|| "-".to_owned(), |v| format!("{v:+.4}"));
            let t_s = st
                .ols_slope_t_stat
                .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
            let _ = writeln!(
                out,
                "| `{}` | {:+.4} | {:+.4} | {} | {} | {} | {} | {} | {:.4} |",
                sanitize_md_cell(&arm.name),
                st.early_half_equity_usd,
                st.late_half_equity_usd,
                ratio_s,
                slope_s,
                t_s,
                st.max_consecutive_losing_windows,
                st.trailing_losing_windows,
                st.ending_underwater_usd,
            );
        }
    }
    out
}
