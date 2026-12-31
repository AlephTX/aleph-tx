//! Pure-Rust execution efficiency, fee-drag, profit-factor, Calmar, and order-miss audit for
//! walk-forward portfolio studies (`Milestone 36A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, and
//! fail-closed on non-finite inputs or malformed gate thresholds.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::stability::sanitize_md_cell;
use super::walkforward::{WalkForwardArmAggregate, WalkForwardWindowReport};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Minimum positive denominator below which ratios return `None` to prevent numerical blow-up.
const MIN_RATIO_DENOM_EPS: f64 = 1e-12;

/// Deterministic execution-efficiency, friction-drag, payoff-asymmetry, and capital-utilization
/// diagnostics for a single ablation arm across chronological walk-forward windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmExecutionEfficiencyAudit {
    pub window_count: usize,
    /// Cumulative pre-fee gross edge in USD (`cumulative_terminal_equity_usd + cumulative_fees_usd`).
    pub gross_edge_before_fees_usd: f64,
    /// Share of positive pre-fee gross edge consumed by fees (`fees / gross_edge`, `0.0` when
    /// `fees <= 0` and `gross_edge > 0`, `None` when pre-fee gross edge is non-positive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_to_gross_edge_ratio: Option<f64>,
    /// Realized net terminal equity per traded notional in basis points (`1e4 * net / notional`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_edge_bps: Option<f64>,
    /// Realized pre-fee gross edge per traded notional in basis points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross_edge_bps: Option<f64>,
    /// Realized fee drag per traded notional in basis points (`1e4 * fees / notional`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_drag_bps: Option<f64>,
    /// Cumulative traded notional divided by peak portfolio gross notional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capital_turnover_multiple: Option<f64>,
    /// Cumulative terminal equity as a percentage of peak portfolio gross notional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_on_peak_capital_pct: Option<f64>,
    /// Fraction of walk-forward windows ending with strictly positive terminal equity (`[0, 1]`).
    pub positive_window_rate: f64,
    /// Sum of strictly positive window terminal equities in USD (`>= 0`).
    pub gross_winning_windows_usd: f64,
    /// Sum of absolute values of strictly negative window terminal equities in USD (`>= 0`).
    pub gross_losing_windows_usd: f64,
    /// Window-level profit factor (`gross_winning_windows_usd / gross_losing_windows_usd`; `None`
    /// when `gross_losing_windows_usd <= 1e-12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_profit_factor: Option<f64>,
    /// Ratio of mean winning-window equity to mean losing-window magnitude (`None` unless both
    /// winning and losing windows exist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub win_loss_payoff_ratio: Option<f64>,
    /// Cumulative terminal equity divided by stitched close-to-close max drawdown (`None` when
    /// drawdown `<= 1e-12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stitched_calmar_ratio: Option<f64>,
    /// Delayed order miss rate (`delayed_misses / (entries + exits + delayed_misses)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delayed_miss_rate: Option<f64>,
    /// Combined count of venue-cap-blocked and portfolio-downsized entry attempts.
    pub total_capacity_constrained_entries: u64,
}

/// Validate the optional execution-efficiency gate fields on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_efficiency_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let Some(r) = policy.max_fee_to_gross_edge_ratio {
        ensure!(
            r.is_finite() && r > 0.0 && r < 1.0,
            "promotion_policy.max_fee_to_gross_edge_ratio must be finite and in (0, 1)"
        );
    }
    if let Some(bps) = policy.min_net_edge_bps {
        ensure!(
            bps.is_finite() && bps >= 0.0,
            "promotion_policy.min_net_edge_bps must be finite and >= 0"
        );
    }
    if let Some(pf) = policy.min_window_profit_factor {
        ensure!(
            pf.is_finite() && pf > 1.0,
            "promotion_policy.min_window_profit_factor must be finite and > 1"
        );
    }
    if let Some(mr) = policy.max_delayed_miss_rate {
        ensure!(
            mr.is_finite() && mr > 0.0 && mr < 1.0,
            "promotion_policy.max_delayed_miss_rate must be finite and in (0, 1)"
        );
    }
    Ok(())
}

fn checked_ratio(num: f64, denom: f64) -> Option<f64> {
    checked_scaled_ratio(num, denom, 1.0)
}

fn checked_scaled_ratio(num: f64, denom: f64, scale: f64) -> Option<f64> {
    if num.is_finite() && denom.is_finite() && scale.is_finite() && denom > MIN_RATIO_DENOM_EPS {
        let r = (num / denom) * scale;
        if r.is_finite() { Some(r) } else { None }
    } else {
        None
    }
}

/// Compute [`ArmExecutionEfficiencyAudit`] for ablation arm `arm_idx` across chronological
/// walk-forward `windows` and its verified [`WalkForwardArmAggregate`].
pub fn compute_arm_efficiency_audit(
    windows: &[WalkForwardWindowReport],
    arm_idx: usize,
    arm: &WalkForwardArmAggregate,
) -> Result<ArmExecutionEfficiencyAudit> {
    let k = windows.len();
    ensure!(k >= 1, "efficiency audit requires >= 1 walk-forward window");
    ensure!(
        arm.window_count == k,
        "efficiency audit window_count mismatch ({} != {k}) for arm '{}'",
        arm.window_count,
        arm.name
    );
    ensure!(
        arm.cumulative_terminal_equity_usd.is_finite()
            && arm.cumulative_fees_usd.is_finite()
            && arm.cumulative_traded_notional_usd.is_finite()
            && arm.cumulative_traded_notional_usd >= 0.0
            && arm.peak_portfolio_gross_notional_usd.is_finite()
            && arm.peak_portfolio_gross_notional_usd >= 0.0
            && arm.stitched_close_max_drawdown_usd.is_finite()
            && arm.stitched_close_max_drawdown_usd >= 0.0,
        "non-finite or invalid aggregate efficiency metric for arm '{}'",
        arm.name
    );

    let gross_edge_before_fees_usd = arm.cumulative_terminal_equity_usd + arm.cumulative_fees_usd;
    ensure!(
        gross_edge_before_fees_usd.is_finite(),
        "non-finite gross_edge_before_fees_usd for arm '{}'",
        arm.name
    );

    let fee_to_gross_edge_ratio = if gross_edge_before_fees_usd > MIN_RATIO_DENOM_EPS {
        if arm.cumulative_fees_usd <= 0.0 {
            Some(0.0)
        } else {
            checked_ratio(arm.cumulative_fees_usd, gross_edge_before_fees_usd)
        }
    } else {
        None
    };

    let traded = arm.cumulative_traded_notional_usd;
    let net_edge_bps = checked_scaled_ratio(arm.cumulative_terminal_equity_usd, traded, 1e4);
    let gross_edge_bps = checked_scaled_ratio(gross_edge_before_fees_usd, traded, 1e4);
    let fee_drag_bps = checked_scaled_ratio(arm.cumulative_fees_usd, traded, 1e4);

    let peak_gross = arm.peak_portfolio_gross_notional_usd;
    let capital_turnover_multiple = checked_ratio(traded, peak_gross);
    let return_on_peak_capital_pct =
        checked_scaled_ratio(arm.cumulative_terminal_equity_usd, peak_gross, 100.0);

    let mut gross_win = 0.0_f64;
    let mut gross_loss = 0.0_f64;
    let mut win_count = 0_usize;
    let mut loss_count = 0_usize;
    for w in windows {
        let w_arm = w.ablation.arms.get(arm_idx).ok_or_else(|| {
            anyhow::anyhow!(
                "efficiency audit arm_idx {arm_idx} out of bounds for window '{}' (arms={})",
                w.window_label,
                w.ablation.arms.len()
            )
        })?;
        ensure!(
            w_arm.name == arm.name,
            "efficiency audit arm name mismatch in '{}' at arm_idx {arm_idx}: window='{}' aggregate='{}'",
            w.window_label,
            w_arm.name,
            arm.name
        );
        let eq = w_arm.same_kernel.portfolio_terminal_net_equity_delta_usd;
        ensure!(
            eq.is_finite(),
            "non-finite window terminal_equity_usd in '{}' for arm '{}'",
            w.window_label,
            arm.name
        );
        if eq > 0.0 {
            gross_win += eq;
            win_count += 1;
        } else if eq < 0.0 {
            gross_loss += -eq;
            loss_count += 1;
        }
    }
    ensure!(
        gross_win.is_finite() && gross_loss.is_finite(),
        "non-finite window win/loss sum for arm '{}'",
        arm.name
    );

    ensure!(
        win_count == arm.positive_equity_windows,
        "efficiency audit positive_equity_windows mismatch ({} != {win_count}) for arm '{}'",
        arm.positive_equity_windows,
        arm.name
    );
    let positive_window_rate = (win_count as f64) / (k as f64);
    let window_profit_factor = if gross_loss > 0.0 {
        let r = gross_win / gross_loss;
        if r.is_finite() { Some(r) } else { None }
    } else {
        None
    };
    let win_loss_payoff_ratio = if win_count > 0 && loss_count > 0 {
        let mean_win = gross_win / (win_count as f64);
        let mean_loss = gross_loss / (loss_count as f64);
        if mean_loss > 0.0 {
            let r = mean_win / mean_loss;
            if r.is_finite() { Some(r) } else { None }
        } else {
            None
        }
    } else {
        None
    };

    let stitched_calmar_ratio = checked_ratio(
        arm.cumulative_terminal_equity_usd,
        arm.stitched_close_max_drawdown_usd,
    );

    let total_attempts = arm
        .total_entries_filled
        .saturating_add(arm.total_exits_filled)
        .saturating_add(arm.total_delayed_order_misses);
    let delayed_miss_rate = if total_attempts > 0 {
        Some((arm.total_delayed_order_misses as f64) / (total_attempts as f64))
    } else {
        None
    };
    let total_capacity_constrained_entries = arm
        .total_venue_cap_blocked_entries
        .saturating_add(arm.total_portfolio_downsized_entries);

    Ok(ArmExecutionEfficiencyAudit {
        window_count: k,
        gross_edge_before_fees_usd,
        fee_to_gross_edge_ratio,
        net_edge_bps,
        gross_edge_bps,
        fee_drag_bps,
        capital_turnover_multiple,
        return_on_peak_capital_pct,
        positive_window_rate,
        gross_winning_windows_usd: gross_win,
        gross_losing_windows_usd: gross_loss,
        window_profit_factor,
        win_loss_payoff_ratio,
        stitched_calmar_ratio,
        delayed_miss_rate,
        total_capacity_constrained_entries,
    })
}

/// Evaluate the optional execution-efficiency hold gates for one arm.
pub(super) fn evaluate_efficiency_gates(
    eff: &ArmExecutionEfficiencyAudit,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut holds = Vec::new();
    if let Some(max_fee_ratio) = policy.max_fee_to_gross_edge_ratio {
        match eff.fee_to_gross_edge_ratio {
            None => holds.push("fee_to_gross_edge_unavailable_or_non_positive_gross".to_owned()),
            Some(r) if !r.is_finite() || r > max_fee_ratio => {
                holds.push(format!(
                    "fee_to_gross_edge_above_cap({:.3}>{:.3})",
                    r, max_fee_ratio
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(min_bps) = policy.min_net_edge_bps {
        match eff.net_edge_bps {
            None => holds.push("net_edge_bps_unavailable".to_owned()),
            Some(bps) if !bps.is_finite() || bps < min_bps => {
                holds.push(format!(
                    "net_edge_bps_below_floor({:+.3}<{:+.3})",
                    bps, min_bps
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(min_pf) = policy.min_window_profit_factor {
        if !eff.gross_winning_windows_usd.is_finite()
            || !eff.gross_losing_windows_usd.is_finite()
            || eff.gross_winning_windows_usd < 0.0
            || eff.gross_losing_windows_usd < 0.0
        {
            holds.push("window_profit_factor_unavailable".to_owned());
        } else if eff.gross_losing_windows_usd == 0.0 {
            if eff.gross_winning_windows_usd <= MIN_RATIO_DENOM_EPS {
                holds.push("window_profit_factor_unavailable".to_owned());
            }
        } else {
            match eff.window_profit_factor {
                Some(pf) if pf.is_finite() => {
                    if pf < min_pf {
                        holds.push(format!(
                            "window_profit_factor_below_floor({:.3}<{:.3})",
                            pf, min_pf
                        ));
                    }
                }
                Some(_) => holds.push("window_profit_factor_unavailable".to_owned()),
                None => {
                    let raw = eff.gross_winning_windows_usd / eff.gross_losing_windows_usd;
                    if raw.is_infinite()
                        && raw.is_sign_positive()
                        && eff.gross_winning_windows_usd > MIN_RATIO_DENOM_EPS
                    {
                        // Genuine overflow to +inf with strictly positive winning sum passes.
                    } else if raw.is_finite() {
                        if raw < min_pf {
                            holds.push(format!(
                                "window_profit_factor_below_floor({:.3}<{:.3})",
                                raw, min_pf
                            ));
                        }
                    } else {
                        holds.push("window_profit_factor_unavailable".to_owned());
                    }
                }
            }
        }
    }
    if let Some(max_miss) = policy.max_delayed_miss_rate {
        match eff.delayed_miss_rate {
            None => holds.push("delayed_miss_rate_unavailable".to_owned()),
            Some(mr) if !mr.is_finite() || mr > max_miss => {
                holds.push(format!(
                    "delayed_miss_rate_above_cap({:.3}>{:.3})",
                    mr, max_miss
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
pub(super) fn efficiency_audits_match(
    a: Option<&ArmExecutionEfficiencyAudit>,
    b: Option<&ArmExecutionEfficiencyAudit>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.window_count == y.window_count
                && f64_close(x.gross_edge_before_fees_usd, y.gross_edge_before_fees_usd)
                && opt_f64_close(x.fee_to_gross_edge_ratio, y.fee_to_gross_edge_ratio)
                && opt_f64_close(x.net_edge_bps, y.net_edge_bps)
                && opt_f64_close(x.gross_edge_bps, y.gross_edge_bps)
                && opt_f64_close(x.fee_drag_bps, y.fee_drag_bps)
                && opt_f64_close(x.capital_turnover_multiple, y.capital_turnover_multiple)
                && opt_f64_close(x.return_on_peak_capital_pct, y.return_on_peak_capital_pct)
                && f64_close(x.positive_window_rate, y.positive_window_rate)
                && f64_close(x.gross_winning_windows_usd, y.gross_winning_windows_usd)
                && f64_close(x.gross_losing_windows_usd, y.gross_losing_windows_usd)
                && opt_f64_close(x.window_profit_factor, y.window_profit_factor)
                && opt_f64_close(x.win_loss_payoff_ratio, y.win_loss_payoff_ratio)
                && opt_f64_close(x.stitched_calmar_ratio, y.stitched_calmar_ratio)
                && opt_f64_close(x.delayed_miss_rate, y.delayed_miss_rate)
                && x.total_capacity_constrained_entries == y.total_capacity_constrained_entries
        }
        _ => false,
    }
}

/// Validate domain, sign, finiteness, and cross-field invariants on a serialized
/// [`ArmExecutionEfficiencyAudit`] (`Milestone 36 R2`).
pub(super) fn validate_efficiency_audit_invariants(
    ef: &ArmExecutionEfficiencyAudit,
    expected_window_count: usize,
) -> Result<()> {
    ensure!(
        ef.window_count >= 1 && ef.window_count == expected_window_count,
        "efficiency audit window_count ({}) != expected ({expected_window_count})",
        ef.window_count
    );
    ensure!(
        ef.gross_edge_before_fees_usd.is_finite()
            && ef.positive_window_rate.is_finite()
            && (0.0..=1.0).contains(&ef.positive_window_rate)
            && ef.gross_winning_windows_usd.is_finite()
            && ef.gross_winning_windows_usd >= 0.0
            && ef.gross_losing_windows_usd.is_finite()
            && ef.gross_losing_windows_usd >= 0.0,
        "efficiency audit contains non-finite or out-of-range scalar fields"
    );
    ensure!(
        (ef.positive_window_rate == 0.0) == (ef.gross_winning_windows_usd == 0.0),
        "efficiency audit positive_window_rate inconsistent with gross_winning_windows_usd"
    );
    if ef.gross_edge_before_fees_usd <= MIN_RATIO_DENOM_EPS {
        ensure!(
            ef.fee_to_gross_edge_ratio.is_none(),
            "efficiency audit fee_to_gross_edge_ratio must be None when gross_edge_before_fees_usd <= eps"
        );
    } else if let Some(r) = ef.fee_to_gross_edge_ratio {
        ensure!(
            r.is_finite() && r >= 0.0,
            "efficiency audit fee_to_gross_edge_ratio ({r}) must be finite and >= 0"
        );
    }
    ensure!(
        ef.net_edge_bps.is_none_or(f64::is_finite)
            && ef.gross_edge_bps.is_none_or(f64::is_finite)
            && ef.fee_drag_bps.is_none_or(f64::is_finite)
            && ef.return_on_peak_capital_pct.is_none_or(f64::is_finite)
            && ef.stitched_calmar_ratio.is_none_or(f64::is_finite)
            && ef
                .capital_turnover_multiple
                .is_none_or(|v| v.is_finite() && v >= 0.0)
            && ef
                .delayed_miss_rate
                .is_none_or(|r| r.is_finite() && (0.0..=1.0).contains(&r)),
        "efficiency audit contains invalid optional ratio field"
    );
    if ef.gross_losing_windows_usd == 0.0 {
        ensure!(
            ef.window_profit_factor.is_none(),
            "efficiency audit window_profit_factor must be None when gross_losing_windows_usd == 0"
        );
    } else {
        let raw = ef.gross_winning_windows_usd / ef.gross_losing_windows_usd;
        if raw.is_finite() {
            ensure!(
                ef.window_profit_factor
                    .is_some_and(|pf| pf >= 0.0 && f64_close(pf, raw)),
                "efficiency audit window_profit_factor inconsistent with win/loss sums"
            );
        } else {
            ensure!(
                ef.window_profit_factor.is_none(),
                "efficiency audit window_profit_factor must be None on ratio overflow"
            );
        }
    }
    if ef.gross_winning_windows_usd == 0.0 || ef.gross_losing_windows_usd == 0.0 {
        ensure!(
            ef.win_loss_payoff_ratio.is_none(),
            "efficiency audit win_loss_payoff_ratio must be None without both winning and losing windows"
        );
    } else {
        ensure!(
            ef.win_loss_payoff_ratio
                .is_none_or(|v| v.is_finite() && v > 0.0),
            "efficiency audit win_loss_payoff_ratio must be finite and > 0"
        );
    }
    Ok(())
}

/// Format window profit factor consistently across Markdown reports, rendering `"inf"` only for
/// genuinely zero-loss positive-profit arms (or IEEE overflow to `+inf`).
pub(super) fn format_profit_factor(ef: &ArmExecutionEfficiencyAudit) -> String {
    match ef.window_profit_factor {
        Some(v) if v.is_finite() => format!("{v:.2}"),
        None if ef.gross_losing_windows_usd == 0.0
            && ef.gross_winning_windows_usd > MIN_RATIO_DENOM_EPS =>
        {
            "inf".to_owned()
        }
        None if ef.gross_losing_windows_usd > 0.0
            && ef.gross_winning_windows_usd > MIN_RATIO_DENOM_EPS
            && (ef.gross_winning_windows_usd / ef.gross_losing_windows_usd).is_infinite() =>
        {
            "inf".to_owned()
        }
        _ => "-".to_owned(),
    }
}

/// Render a compact sanitized Markdown section summarizing execution efficiency, fee drag,
/// capital turnover, profit factor, Calmar, and delayed order miss rate across arms.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    if !arms.iter().any(|a| a.efficiency.is_some()) {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(out, "\n## Execution Efficiency & Fee-Drag Audit\n");
    let _ = writeln!(
        out,
        "| Arm | Net(bp) | Fee(bp) | Fee/Gross | Turn(x) | Win% | PF | Calmar | Miss% | CapLim |"
    );
    let _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for arm in arms {
        let Some(e) = &arm.efficiency else {
            continue;
        };
        let net_s = e
            .net_edge_bps
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let fee_s = e
            .fee_drag_bps
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}"));
        let fgr_s = e
            .fee_to_gross_edge_ratio
            .map_or_else(|| "-".to_owned(), |v| format!("{:.1}%", v * 100.0));
        let turn_s = e
            .capital_turnover_multiple
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.1}x"));
        let pf_s = format_profit_factor(e);
        let cal_s = e
            .stitched_calmar_ratio
            .map_or_else(|| "-".to_owned(), |v| format!("{v:+.2}"));
        let miss_s = e
            .delayed_miss_rate
            .map_or_else(|| "-".to_owned(), |v| format!("{:.1}%", v * 100.0));
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {:.1}% | {} | {} | {} | {} |",
            sanitize_md_cell(&arm.name),
            net_s,
            fee_s,
            fgr_s,
            turn_s,
            e.positive_window_rate * 100.0,
            pf_s,
            cal_s,
            miss_s,
            e.total_capacity_constrained_entries,
        );
    }
    out
}
