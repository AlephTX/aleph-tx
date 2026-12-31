//! Walk-forward report aggregate and dual-kernel parity verification helpers split out of
//! [`super::promotion`] to keep every modular Rust file well below the 800-LOC ratchet.

use super::super::walkforward::{
    WalkForwardArmAggregate, WalkForwardReport, aggregate_arms_across_windows,
};
use super::{WalkForwardPromotionOverrides, WalkForwardPromotionPolicy};
use anyhow::{Context, Result, ensure};

fn parse_opt_f64_flag(
    slot: &mut Option<f64>,
    flag: &str,
    args: &[String],
    idx: &mut usize,
    usage: &str,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq_prefix = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq_prefix) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        *slot = Some(
            raw.parse::<f64>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a float; {usage}"))?;
        *slot = Some(
            raw.parse::<f64>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

fn parse_opt_usize_flag(
    slot: &mut Option<usize>,
    flag: &str,
    args: &[String],
    idx: &mut usize,
    usage: &str,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq_prefix = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq_prefix) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        *slot = Some(
            raw.parse::<usize>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires an integer; {usage}"))?;
        *slot = Some(
            raw.parse::<usize>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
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
                || self.max_holm_fwer_p.is_some()
                || self.require_positive_late_half
                || self.max_trailing_losing_windows.is_some()
                || self.max_fee_to_gross_edge_ratio.is_some()
                || self.min_net_edge_bps.is_some()
                || self.min_window_profit_factor.is_some()
                || self.max_delayed_miss_rate.is_some()
                || self.max_window_cvar95_loss_usd.is_some()
                || self.max_ulcer_index_usd.is_some()
                || self.max_drawdown_duration_windows.is_some()
                || self.require_both_regimes_positive
                || self.max_regime_dominance_share.is_some())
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
            if self.require_positive_late_half {
                p.require_positive_late_half = true;
            }
            if let Some(mt) = self.max_trailing_losing_windows {
                p.max_trailing_losing_windows = Some(mt);
            }
            if let Some(fr) = self.max_fee_to_gross_edge_ratio {
                p.max_fee_to_gross_edge_ratio = Some(fr);
            }
            if let Some(bps) = self.min_net_edge_bps {
                p.min_net_edge_bps = Some(bps);
            }
            if let Some(pf) = self.min_window_profit_factor {
                p.min_window_profit_factor = Some(pf);
            }
            if let Some(mr) = self.max_delayed_miss_rate {
                p.max_delayed_miss_rate = Some(mr);
            }
            if let Some(cvar) = self.max_window_cvar95_loss_usd {
                p.max_window_cvar95_loss_usd = Some(cvar);
            }
            if let Some(ulcer) = self.max_ulcer_index_usd {
                p.max_ulcer_index_usd = Some(ulcer);
            }
            if let Some(dd_dur) = self.max_drawdown_duration_windows {
                p.max_drawdown_duration_windows = Some(dd_dur);
            }
            if self.require_both_regimes_positive {
                p.require_both_regimes_positive = true;
            }
            if let Some(dom) = self.max_regime_dominance_share {
                p.max_regime_dominance_share = Some(dom);
            }
            p.validate()?;
        }
        Ok(effective)
    }

    /// Parse a shared promotion-gate CLI override flag at `args[*idx]`, advancing `*idx` and
    /// returning `Ok(true)` when consumed (`Milestone 36A` / `37A`).
    pub(in super::super) fn try_parse_cli_arg(
        &mut self,
        args: &[String],
        idx: &mut usize,
        usage: &str,
    ) -> Result<bool> {
        if parse_opt_f64_flag(&mut self.max_pbo, "--max-pbo", args, idx, usage)?
            || parse_opt_usize_flag(
                &mut self.pbo_embargo_windows,
                "--pbo-embargo",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_top_window_share,
                "--max-top-window-share",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_top_symbol_share,
                "--max-top-symbol-share",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(&mut self.max_by_fdr_q, "--max-by-fdr-q", args, idx, usage)?
            || parse_opt_f64_flag(
                &mut self.max_holm_fwer_p,
                "--max-holm-fwer-p",
                args,
                idx,
                usage,
            )?
            || parse_opt_usize_flag(
                &mut self.max_trailing_losing_windows,
                "--max-trailing-losing-windows",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_fee_to_gross_edge_ratio,
                "--max-fee-to-gross-edge-ratio",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.min_net_edge_bps,
                "--min-net-edge-bps",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.min_window_profit_factor,
                "--min-window-profit-factor",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_delayed_miss_rate,
                "--max-delayed-miss-rate",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_window_cvar95_loss_usd,
                "--max-window-cvar95-loss-usd",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_ulcer_index_usd,
                "--max-ulcer-index-usd",
                args,
                idx,
                usage,
            )?
            || parse_opt_usize_flag(
                &mut self.max_drawdown_duration_windows,
                "--max-drawdown-duration-windows",
                args,
                idx,
                usage,
            )?
            || parse_opt_f64_flag(
                &mut self.max_regime_dominance_share,
                "--max-regime-dominance-share",
                args,
                idx,
                usage,
            )?
        {
            return Ok(true);
        }
        if args[*idx] == "--require-positive-late-half" {
            self.require_positive_late_half = true;
            *idx += 1;
            return Ok(true);
        }
        if args[*idx] == "--require-both-regimes-positive" {
            self.require_both_regimes_positive = true;
            *idx += 1;
            return Ok(true);
        }
        Ok(false)
    }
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
