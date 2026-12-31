//! Walk-forward report aggregate and dual-kernel parity verification helpers split out of
//! [`super::promotion`] to keep every modular Rust file well below the 800-LOC ratchet.

use super::super::walkforward::{
    WalkForwardArmAggregate, WalkForwardReport, aggregate_arms_across_windows,
};
use anyhow::{Result, ensure};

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

/// Recompute cross-window arm aggregates from `report.windows` and verify every stored integer,
/// boolean, floating-point summary field, and dual-kernel parity sub-flag on `report`.
pub(in super::super) fn verify_report_aggregates(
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
            super::super::ablation::verify_parity_internal_consistency(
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
    let verified = aggregate_arms_across_windows(&report.windows)?;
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
