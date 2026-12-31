//! Pure-Rust window tail-risk, empirical VaR/CVaR(95%), downside semi-deviation, Sortino,
//! Ulcer Index (RMS drawdown), Ulcer Performance Index (Martin ratio), and drawdown-duration
//! audit for walk-forward portfolio studies (`Milestone 37A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`,
//! scale-safe against `f64` overflow/underflow in sum-of-squares, and fail-closed on non-finite
//! inputs or malformed gate thresholds.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::stability::sanitize_md_cell;
use super::walkforward::{WalkForwardArmAggregate, WalkForwardWindowReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Deterministic window-level tail-risk and drawdown-persistence diagnostics for a single
/// walk-forward ablation arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmTailRiskAudit {
    pub window_count: usize,
    /// Number of worst windows included in empirical CVaR(95%) (`ceil(0.05 * K).clamp(1, K)`).
    pub tail_sample_count: usize,
    /// Positive magnitude of the worst single-window loss in USD (`>= 0`, `0` if no losing window).
    pub worst_window_loss_usd: f64,
    /// Empirical 95% left-tail single-window loss magnitude in USD (`>= 0`).
    pub window_var95_loss_usd: f64,
    /// Empirical 95% Expected Shortfall (CVaR) loss magnitude in USD (`>= window_var95_loss_usd`).
    pub window_cvar95_loss_usd: f64,
    /// Scale-safe RMS downside semi-deviation below zero (`sqrt(mean(min(eq, 0)^2)) >= 0`).
    pub downside_deviation_usd: f64,
    /// Mean window equity divided by `downside_deviation_usd` (`None` when `downside_deviation == 0`
    /// or IEEE division overflows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_sortino_ratio: Option<f64>,
    /// Ulcer Index: scale-safe RMS stitched close-to-close underwater depth across windows (`>= 0`).
    pub ulcer_index_usd: f64,
    /// Ulcer Performance Index (Martin ratio): `cumulative_terminal_equity_usd / ulcer_index_usd`
    /// (`None` when `ulcer_index_usd == 0` or IEEE division overflows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ulcer_performance_index: Option<f64>,
    /// Longest contiguous run of windows strictly below prior stitched high-water mark (`0..=K`).
    pub max_drawdown_duration_windows: usize,
    /// Contiguous underwater duration ending at the final window (`0..=max_drawdown_duration`).
    pub ending_drawdown_duration_windows: usize,
}

/// Validate the optional tail-risk / Ulcer gate fields on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_tail_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let Some(cvar_cap) = policy.max_window_cvar95_loss_usd {
        ensure!(
            cvar_cap.is_finite() && cvar_cap >= 0.0,
            "promotion_policy.max_window_cvar95_loss_usd must be finite and >= 0"
        );
    }
    if let Some(ulcer_cap) = policy.max_ulcer_index_usd {
        ensure!(
            ulcer_cap.is_finite() && ulcer_cap >= 0.0,
            "promotion_policy.max_ulcer_index_usd must be finite and >= 0"
        );
    }
    Ok(())
}

/// Compute overflow/underflow-safe RMS `sqrt((1/n) * sum(x_i^2))` for non-negative finite `xs`.
fn safe_rms(xs: &[f64]) -> Result<f64> {
    if xs.is_empty() {
        return Ok(0.0);
    }
    let mut scale = 0.0_f64;
    for &x in xs {
        ensure!(
            x.is_finite() && x >= 0.0,
            "safe_rms input must be finite >= 0"
        );
        if x > scale {
            scale = x;
        }
    }
    if scale == 0.0 {
        return Ok(0.0);
    }
    let mut sum_sq = 0.0_f64;
    for &x in xs {
        let r = x / scale;
        sum_sq += r * r;
    }
    let mut rms = scale * (sum_sq / (xs.len() as f64)).sqrt();
    if rms == 0.0 {
        rms = f64::from_bits(1);
    }
    ensure!(
        rms.is_finite() && rms > 0.0,
        "safe_rms produced non-finite value"
    );
    Ok(rms)
}

/// Compute [`ArmTailRiskAudit`] for ablation arm `arm_idx` across chronological walk-forward
/// `windows` and its verified [`WalkForwardArmAggregate`].
pub fn compute_arm_tail_risk_audit(
    windows: &[WalkForwardWindowReport],
    arm_idx: usize,
    arm: &WalkForwardArmAggregate,
) -> Result<ArmTailRiskAudit> {
    let k = windows.len();
    ensure!(k >= 1, "tail risk audit requires >= 1 walk-forward window");
    ensure!(
        arm.window_count == k,
        "tail risk audit window_count mismatch ({} != {k}) for arm '{}'",
        arm.window_count,
        arm.name
    );
    ensure!(
        arm.cumulative_terminal_equity_usd.is_finite() && arm.mean_window_equity_usd.is_finite(),
        "tail risk audit requires finite aggregate equity for arm '{}'",
        arm.name
    );

    let mut eqs = Vec::with_capacity(k);
    let mut downsides = Vec::with_capacity(k);
    let mut underwaters = Vec::with_capacity(k);
    let mut stitched_eq = 0.0_f64;
    let mut stitched_peak = 0.0_f64;
    let mut max_abs_step = 0.0_f64;
    let k_tol_factor = 64.0 * f64::EPSILON * (k as f64).min(1024.0);
    let mut cur_dd_dur = 0_usize;
    let mut max_dd_dur = 0_usize;

    for w in windows {
        let w_arm = w.ablation.arms.get(arm_idx).ok_or_else(|| {
            anyhow::anyhow!(
                "tail risk audit arm_idx {arm_idx} out of bounds for window '{}' (arms={})",
                w.window_label,
                w.ablation.arms.len()
            )
        })?;
        ensure!(
            w_arm.name == arm.name,
            "tail risk audit arm name mismatch in '{}' at arm_idx {arm_idx}: window='{}' aggregate='{}'",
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
        eqs.push(eq);
        downsides.push(if eq < 0.0 { -eq } else { 0.0 });

        max_abs_step = max_abs_step.max(eq.abs());
        stitched_eq += eq;
        ensure!(
            stitched_eq.is_finite(),
            "non-finite stitched equity in tail risk audit for arm '{}'",
            arm.name
        );
        let dd_tol = k_tol_factor * max_abs_step.max(stitched_peak.abs());
        if stitched_peak - stitched_eq <= dd_tol {
            stitched_peak = stitched_peak.max(stitched_eq);
            cur_dd_dur = 0;
            underwaters.push(0.0);
        } else {
            let uw = (stitched_peak - stitched_eq).max(0.0);
            ensure!(
                uw.is_finite(),
                "non-finite underwater depth in tail risk audit"
            );
            cur_dd_dur += 1;
            if cur_dd_dur > max_dd_dur {
                max_dd_dur = cur_dd_dur;
            }
            underwaters.push(uw);
        }
    }

    let mut sorted_eqs = eqs;
    sorted_eqs.sort_by(f64::total_cmp);
    let tail_sample_count = k.div_ceil(20).clamp(1, k);
    let worst_window_loss_usd = (-sorted_eqs[0]).max(0.0);
    let window_var95_loss_usd = (-sorted_eqs[tail_sample_count - 1]).max(0.0);
    let window_cvar95_loss_usd = if worst_window_loss_usd == 0.0 {
        0.0
    } else {
        let scaled_sum: f64 = sorted_eqs[..tail_sample_count]
            .iter()
            .map(|&v| (-v).max(0.0) / worst_window_loss_usd)
            .sum();
        worst_window_loss_usd * (scaled_sum / (tail_sample_count as f64))
    };
    ensure!(
        worst_window_loss_usd.is_finite()
            && window_var95_loss_usd.is_finite()
            && window_cvar95_loss_usd.is_finite(),
        "non-finite empirical VaR/CVaR for arm '{}'",
        arm.name
    );

    let downside_deviation_usd = safe_rms(&downsides)?;
    let window_sortino_ratio = if downside_deviation_usd > 0.0 {
        let r = arm.mean_window_equity_usd / downside_deviation_usd;
        if r.is_finite() { Some(r) } else { None }
    } else {
        None
    };

    let ulcer_index_usd = safe_rms(&underwaters)?;
    let ulcer_performance_index = if ulcer_index_usd > 0.0 {
        let r = arm.cumulative_terminal_equity_usd / ulcer_index_usd;
        if r.is_finite() { Some(r) } else { None }
    } else {
        None
    };

    Ok(ArmTailRiskAudit {
        window_count: k,
        tail_sample_count,
        worst_window_loss_usd,
        window_var95_loss_usd,
        window_cvar95_loss_usd,
        downside_deviation_usd,
        window_sortino_ratio,
        ulcer_index_usd,
        ulcer_performance_index,
        max_drawdown_duration_windows: max_dd_dur,
        ending_drawdown_duration_windows: cur_dd_dur,
    })
}

/// Evaluate optional tail-risk / Ulcer hold gates for one arm.
pub(super) fn evaluate_tail_gates(
    tail: &ArmTailRiskAudit,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut holds = Vec::new();
    if let Some(max_cvar) = policy.max_window_cvar95_loss_usd
        && (!tail.window_cvar95_loss_usd.is_finite() || tail.window_cvar95_loss_usd > max_cvar)
    {
        holds.push(format!(
            "window_cvar95_loss_above_cap({:.4}>{:.4})",
            tail.window_cvar95_loss_usd, max_cvar
        ));
    }
    if let Some(max_ulcer) = policy.max_ulcer_index_usd
        && (!tail.ulcer_index_usd.is_finite() || tail.ulcer_index_usd > max_ulcer)
    {
        holds.push(format!(
            "ulcer_index_above_cap({:.4}>{:.4})",
            tail.ulcer_index_usd, max_ulcer
        ));
    }
    if let Some(max_dur) = policy.max_drawdown_duration_windows
        && tail.max_drawdown_duration_windows > max_dur
    {
        holds.push(format!(
            "max_drawdown_duration_exceeded({}>{})",
            tail.max_drawdown_duration_windows, max_dur
        ));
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
pub(super) fn tail_risk_audits_match(
    a: Option<&ArmTailRiskAudit>,
    b: Option<&ArmTailRiskAudit>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.window_count == y.window_count
                && x.tail_sample_count == y.tail_sample_count
                && f64_close(x.worst_window_loss_usd, y.worst_window_loss_usd)
                && f64_close(x.window_var95_loss_usd, y.window_var95_loss_usd)
                && f64_close(x.window_cvar95_loss_usd, y.window_cvar95_loss_usd)
                && f64_close(x.downside_deviation_usd, y.downside_deviation_usd)
                && opt_f64_close(x.window_sortino_ratio, y.window_sortino_ratio)
                && f64_close(x.ulcer_index_usd, y.ulcer_index_usd)
                && opt_f64_close(x.ulcer_performance_index, y.ulcer_performance_index)
                && x.max_drawdown_duration_windows == y.max_drawdown_duration_windows
                && x.ending_drawdown_duration_windows == y.ending_drawdown_duration_windows
        }
        _ => false,
    }
}

/// Validate domain, monotonicity, finiteness, and duration invariants on a serialized
/// [`ArmTailRiskAudit`].
pub(super) fn validate_tail_audit_invariants(
    t: &ArmTailRiskAudit,
    expected_window_count: usize,
) -> Result<()> {
    ensure!(
        t.window_count >= 1 && t.window_count == expected_window_count,
        "tail risk audit window_count ({}) != expected ({expected_window_count})",
        t.window_count
    );
    let expected_tail_n = t.window_count.div_ceil(20).clamp(1, t.window_count);
    ensure!(
        t.tail_sample_count == expected_tail_n,
        "tail risk audit tail_sample_count ({}) != expected ({expected_tail_n})",
        t.tail_sample_count
    );
    ensure!(
        t.worst_window_loss_usd.is_finite()
            && t.worst_window_loss_usd >= 0.0
            && t.window_var95_loss_usd.is_finite()
            && t.window_var95_loss_usd >= 0.0
            && t.window_cvar95_loss_usd.is_finite()
            && t.window_cvar95_loss_usd >= 0.0
            && t.downside_deviation_usd.is_finite()
            && t.downside_deviation_usd >= 0.0
            && t.ulcer_index_usd.is_finite()
            && t.ulcer_index_usd >= 0.0,
        "tail risk audit contains non-finite or negative loss/index fields"
    );
    // Ordering invariants: 0 <= VaR95 <= CVaR95 <= worst_window_loss, downside_dev <= worst_loss
    let tol = 1e-9_f64.max(1e-9 * t.worst_window_loss_usd);
    ensure!(
        t.window_var95_loss_usd <= t.window_cvar95_loss_usd + tol
            && t.window_cvar95_loss_usd <= t.worst_window_loss_usd + tol
            && t.downside_deviation_usd <= t.worst_window_loss_usd + tol,
        "tail risk audit violates VaR95 <= CVaR95 <= worst_window_loss or downside_deviation bounds"
    );
    ensure!(
        (t.downside_deviation_usd == 0.0) == (t.worst_window_loss_usd == 0.0),
        "tail risk audit downside_deviation_usd zero state contradicts worst_window_loss_usd"
    );
    ensure!(
        (t.ulcer_index_usd == 0.0) == (t.max_drawdown_duration_windows == 0),
        "tail risk audit ulcer_index_usd zero state contradicts max_drawdown_duration_windows"
    );
    if t.tail_sample_count == 1 {
        ensure!(
            f64_close(t.window_var95_loss_usd, t.worst_window_loss_usd)
                && f64_close(t.window_cvar95_loss_usd, t.worst_window_loss_usd),
            "tail risk audit VaR95/CVaR95 must equal worst_window_loss when tail_sample_count == 1"
        );
    }
    if t.downside_deviation_usd == 0.0 {
        ensure!(
            t.window_sortino_ratio.is_none(),
            "tail risk audit window_sortino_ratio must be None when downside_deviation_usd == 0"
        );
    } else {
        ensure!(
            t.window_sortino_ratio.is_none_or(f64::is_finite),
            "tail risk audit window_sortino_ratio must be finite"
        );
    }
    if t.ulcer_index_usd == 0.0 {
        ensure!(
            t.ulcer_performance_index.is_none(),
            "tail risk audit ulcer_performance_index must be None when ulcer_index_usd == 0"
        );
    } else {
        ensure!(
            t.ulcer_performance_index.is_none_or(f64::is_finite),
            "tail risk audit ulcer_performance_index must be finite"
        );
    }
    ensure!(
        t.max_drawdown_duration_windows <= t.window_count
            && t.ending_drawdown_duration_windows <= t.max_drawdown_duration_windows,
        "tail risk audit drawdown duration bounds invalid"
    );
    Ok(())
}

/// Render a compact sanitized Markdown section summarizing empirical VaR/CVaR(95%), Sortino,
/// Ulcer Index, Ulcer Performance Index (Martin ratio), and drawdown durations across arms.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    if !arms.iter().any(|a| a.tail_risk.is_some()) {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(out, "\n## Window Tail-Risk & Drawdown-Persistence Audit\n");
    let _ = writeln!(
        out,
        "| Arm | WorstLoss(\\$) | VaR95(\\$) | CVaR95(\\$) | DownDev(\\$) | Sortino | Ulcer(\\$) | UPI | MaxDDDur | EndDDDur |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for arm in arms {
        let Some(t) = &arm.tail_risk else {
            continue;
        };
        let sort_s = t
            .window_sortino_ratio
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let upi_s = t
            .ulcer_performance_index
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let _ = writeln!(
            out,
            "| `{}` | {:.4} | {:.4} | {:.4} | {:.4} | {} | {:.4} | {} | {} | {} |",
            sanitize_md_cell(&arm.name),
            t.worst_window_loss_usd,
            t.window_var95_loss_usd,
            t.window_cvar95_loss_usd,
            t.downside_deviation_usd,
            sort_s,
            t.ulcer_index_usd,
            upi_s,
            t.max_drawdown_duration_windows,
            t.ending_drawdown_duration_windows,
        );
    }
    out
}
