//! Ablation matrix metrics, execution-quality & stress-tail telemetry, dual-kernel (`Legacy` vs
//! `SameKernel`) parity verification, and Markdown table rendering (`Milestones 25B–28B`).

use super::super::*;
use crate::strategy::basis_rotation::RotationAttributionSummary;
use std::fmt::Write as _;

/// Numerical tolerances for dual-kernel (`Legacy` vs `SameKernel`) parity verification.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ParityTolerance {
    pub pnl_usd: f64,
    pub gross_notional_usd: f64,
    pub attribution_usd: f64,
    pub attribution_bps: f64,
}

impl Default for ParityTolerance {
    fn default() -> Self {
        Self {
            pnl_usd: 1e-4,
            gross_notional_usd: 1e-3,
            attribution_usd: 1e-3,
            attribution_bps: 1e-3,
        }
    }
}

impl ParityTolerance {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pnl_usd.is_finite()
                && self.pnl_usd >= 0.0
                && self.gross_notional_usd.is_finite()
                && self.gross_notional_usd >= 0.0
                && self.attribution_usd.is_finite()
                && self.attribution_usd >= 0.0
                && self.attribution_bps.is_finite()
                && self.attribution_bps >= 0.0,
            "ParityTolerance fields must be finite and >= 0"
        );
        Ok(())
    }
}

/// Compact per-symbol equity & notional breakdown inside [`AblationKernelMetrics`]
/// (`Milestone 33A`, sorted deterministically by `(symbol, venue_pair)`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolEquitySummary {
    pub symbol: String,
    pub venue_pair: String,
    pub terminal_net_equity_delta_usd: f64,
    pub traded_notional_usd: f64,
}

/// Compact per-kernel summary metrics extracted from [`PortfolioBasisReplayReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationKernelMetrics {
    pub total_entries_filled: u64,
    pub total_exits_filled: u64,
    pub portfolio_realized_pnl_usd: f64,
    #[serde(default)]
    pub portfolio_fees_usd: f64,
    pub portfolio_net_cash_usd: f64,
    pub portfolio_net_cash_with_realized_funding_usd: f64,
    pub portfolio_terminal_net_equity_delta_usd: f64,
    #[serde(default)]
    pub portfolio_traded_notional_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portfolio_breakeven_extra_bps: Option<f64>,
    pub peak_portfolio_gross_notional_usd: f64,
    pub max_portfolio_drawdown_usd: f64,
    #[serde(default)]
    pub total_delayed_order_misses: u64,
    #[serde(default)]
    pub total_single_leg_orphans: u64,
    #[serde(default)]
    pub total_orphan_unwind_fills: u64,
    #[serde(default)]
    pub venue_cap_blocked_entries: u64,
    #[serde(default)]
    pub total_portfolio_downsized_entries: u64,
    pub total_imminent_funding_exits_emitted: u64,
    pub total_cap_rotation_exits_emitted: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_attribution: Option<RotationAttributionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_risk_cap_plan: Option<crate::strategy::portfolio_risk::BasisPortfolioCapPlan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbol_equity_deltas: Vec<SymbolEquitySummary>,
}

impl AblationKernelMetrics {
    pub(super) fn from_report(r: &PortfolioBasisReplayReport) -> Self {
        let mut symbol_equity_deltas: Vec<SymbolEquitySummary> = r
            .symbols
            .iter()
            .map(|s| SymbolEquitySummary {
                symbol: s.symbol.clone(),
                venue_pair: s.venue_pair.clone(),
                terminal_net_equity_delta_usd: s.report.terminal_net_equity_delta_usd,
                traded_notional_usd: s.report.traded_notional_usd,
            })
            .collect();
        symbol_equity_deltas.sort_by(|a, b| {
            a.symbol
                .cmp(&b.symbol)
                .then_with(|| a.venue_pair.cmp(&b.venue_pair))
        });
        Self {
            total_entries_filled: r.total_entries_filled,
            total_exits_filled: r.total_exits_filled,
            portfolio_realized_pnl_usd: r.portfolio_realized_pnl_usd,
            portfolio_fees_usd: r.portfolio_fees_usd,
            portfolio_net_cash_usd: r.portfolio_net_cash_usd,
            portfolio_net_cash_with_realized_funding_usd: r
                .portfolio_net_cash_with_realized_funding_usd,
            portfolio_terminal_net_equity_delta_usd: r.portfolio_terminal_net_equity_delta_usd,
            portfolio_traded_notional_usd: r.portfolio_traded_notional_usd,
            portfolio_breakeven_extra_bps: r.portfolio_breakeven_extra_bps,
            peak_portfolio_gross_notional_usd: r.peak_portfolio_gross_notional_usd,
            max_portfolio_drawdown_usd: r.max_portfolio_drawdown_usd,
            total_delayed_order_misses: r.total_delayed_order_misses,
            total_single_leg_orphans: r.total_single_leg_orphans,
            total_orphan_unwind_fills: r.total_orphan_unwind_fills,
            venue_cap_blocked_entries: r.venue_cap_blocked_entries,
            total_portfolio_downsized_entries: r.total_portfolio_downsized_entries,
            total_imminent_funding_exits_emitted: r.total_imminent_funding_exits_emitted,
            total_cap_rotation_exits_emitted: r.total_cap_rotation_exits_emitted,
            rotation_attribution: r.rotation_attribution.clone(),
            applied_risk_cap_plan: r.applied_risk_cap_plan.clone(),
            symbol_equity_deltas,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Marginal deltas of an arm's `SameKernel` report relative to the first (baseline) arm.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AblationBaselineDeltas {
    pub delta_entries_filled: i64,
    pub delta_exits_filled: i64,
    pub delta_net_cash_usd: f64,
    pub delta_net_cash_with_funding_usd: f64,
    pub delta_terminal_equity_usd: f64,
    pub delta_max_drawdown_usd: f64,
}

/// Dual-kernel (`Legacy` vs `SameKernel`) parity and closed-loop conservation audit for one arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DualKernelParityCheck {
    pub entries_filled_match: bool,
    pub exits_filled_match: bool,
    pub imminent_exits_match: bool,
    pub cap_rotation_exits_match: bool,
    #[serde(default)]
    pub realized_pnl_abs_diff_usd: f64,
    #[serde(default)]
    pub fees_abs_diff_usd: f64,
    pub net_cash_abs_diff_usd: f64,
    #[serde(default)]
    pub net_cash_with_realized_funding_abs_diff_usd: f64,
    pub terminal_equity_abs_diff_usd: f64,
    #[serde(default)]
    pub traded_notional_abs_diff_usd: f64,
    #[serde(default = "default_true")]
    pub breakeven_extra_bps_match: bool,
    pub peak_gross_abs_diff_usd: f64,
    #[serde(default)]
    pub max_drawdown_abs_diff_usd: f64,
    #[serde(default = "default_true")]
    pub delayed_order_misses_match: bool,
    #[serde(default = "default_true")]
    pub single_leg_orphans_match: bool,
    #[serde(default = "default_true")]
    pub orphan_unwind_fills_match: bool,
    #[serde(default = "default_true")]
    pub venue_cap_blocked_entries_match: bool,
    #[serde(default = "default_true")]
    pub downsized_entries_match: bool,
    pub rotation_conservation_ok: bool,
    pub rotation_attribution_parity_ok: bool,
    #[serde(default = "default_true")]
    pub applied_risk_cap_plan_match: bool,
    #[serde(default = "default_true")]
    pub symbol_equity_deltas_match: bool,
    pub parity_passed: bool,
}

fn symbol_equity_deltas_match(
    a: &[SymbolEquitySummary],
    b: &[SymbolEquitySummary],
    tol: ParityTolerance,
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.symbol == y.symbol
                && x.venue_pair == y.venue_pair
                && x.terminal_net_equity_delta_usd.is_finite()
                && y.terminal_net_equity_delta_usd.is_finite()
                && (x.terminal_net_equity_delta_usd - y.terminal_net_equity_delta_usd).abs()
                    <= tol.pnl_usd
                && x.traded_notional_usd.is_finite()
                && y.traded_notional_usd.is_finite()
                && (x.traded_notional_usd - y.traded_notional_usd).abs() <= tol.gross_notional_usd
        })
}

fn attribution_summaries_match(
    a: Option<&RotationAttributionSummary>,
    b: Option<&RotationAttributionSummary>,
    tol: ParityTolerance,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.total_rotations == y.total_rotations
                && x.total_partial_tranches == y.total_partial_tranches
                && x.total_downsized_challengers == y.total_downsized_challengers
                && x.total_passive_preempts == y.total_passive_preempts
                && x.total_challengers_filled == y.total_challengers_filled
                && x.total_priority_windows_expired == y.total_priority_windows_expired
                && (x.total_rotated_notional_usd - y.total_rotated_notional_usd).abs()
                    <= tol.attribution_usd
                && (x.total_captured_challenger_notional_usd
                    - y.total_captured_challenger_notional_usd)
                    .abs()
                    <= tol.attribution_usd
                && (x.realized_sacrifice_bps - y.realized_sacrifice_bps).abs()
                    <= tol.attribution_bps
                && (x.expected_net_gain_bps - y.expected_net_gain_bps).abs() <= tol.attribution_bps
                && (x.realized_challenger_entry_edge_bps - y.realized_challenger_entry_edge_bps)
                    .abs()
                    <= tol.attribution_bps
                && (x.realized_net_rotation_gain_bps - y.realized_net_rotation_gain_bps).abs()
                    <= tol.attribution_bps
                && x.pairs.len() == y.pairs.len()
                && x.pairs.iter().zip(y.pairs.iter()).all(|(px, py)| {
                    px.incumbent_symbol == py.incumbent_symbol
                        && px.challenger_symbol == py.challenger_symbol
                        && px.rotations == py.rotations
                        && px.partial_tranches == py.partial_tranches
                        && px.downsized_challengers == py.downsized_challengers
                        && px.passive_preempts == py.passive_preempts
                        && px.challengers_filled == py.challengers_filled
                        && px.priority_windows_expired == py.priority_windows_expired
                        && (px.total_rotated_notional_usd - py.total_rotated_notional_usd).abs()
                            <= tol.attribution_usd
                        && (px.realized_sacrifice_bps - py.realized_sacrifice_bps).abs()
                            <= tol.attribution_bps
                        && (px.expected_net_gain_bps - py.expected_net_gain_bps).abs()
                            <= tol.attribution_bps
                        && (px.captured_challenger_notional_usd
                            - py.captured_challenger_notional_usd)
                            .abs()
                            <= tol.attribution_usd
                        && (px.realized_challenger_entry_edge_bps
                            - py.realized_challenger_entry_edge_bps)
                            .abs()
                            <= tol.attribution_bps
                        && (px.realized_net_rotation_gain_bps - py.realized_net_rotation_gain_bps)
                            .abs()
                            <= tol.attribution_bps
                })
        }
        _ => false,
    }
}

pub fn evaluate_dual_kernel_parity(
    legacy: &AblationKernelMetrics,
    same_kernel: &AblationKernelMetrics,
    tol: ParityTolerance,
) -> DualKernelParityCheck {
    let entries_filled_match = legacy.total_entries_filled == same_kernel.total_entries_filled;
    let exits_filled_match = legacy.total_exits_filled == same_kernel.total_exits_filled;
    let imminent_exits_match = legacy.total_imminent_funding_exits_emitted
        == same_kernel.total_imminent_funding_exits_emitted;
    let cap_rotation_exits_match =
        legacy.total_cap_rotation_exits_emitted == same_kernel.total_cap_rotation_exits_emitted;
    let realized_pnl_abs_diff_usd =
        (legacy.portfolio_realized_pnl_usd - same_kernel.portfolio_realized_pnl_usd).abs();
    let fees_abs_diff_usd = (legacy.portfolio_fees_usd - same_kernel.portfolio_fees_usd).abs();
    let net_cash_abs_diff_usd =
        (legacy.portfolio_net_cash_usd - same_kernel.portfolio_net_cash_usd).abs();
    let net_cash_with_realized_funding_abs_diff_usd = (legacy
        .portfolio_net_cash_with_realized_funding_usd
        - same_kernel.portfolio_net_cash_with_realized_funding_usd)
        .abs();
    let terminal_equity_abs_diff_usd = (legacy.portfolio_terminal_net_equity_delta_usd
        - same_kernel.portfolio_terminal_net_equity_delta_usd)
        .abs();
    let traded_notional_abs_diff_usd =
        (legacy.portfolio_traded_notional_usd - same_kernel.portfolio_traded_notional_usd).abs();
    let breakeven_extra_bps_match = match (
        legacy.portfolio_breakeven_extra_bps,
        same_kernel.portfolio_breakeven_extra_bps,
    ) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.is_finite() && b.is_finite() && (a - b).abs() <= tol.attribution_bps
        }
        _ => false,
    };
    let peak_gross_abs_diff_usd = (legacy.peak_portfolio_gross_notional_usd
        - same_kernel.peak_portfolio_gross_notional_usd)
        .abs();
    let max_drawdown_abs_diff_usd =
        (legacy.max_portfolio_drawdown_usd - same_kernel.max_portfolio_drawdown_usd).abs();
    let delayed_order_misses_match =
        legacy.total_delayed_order_misses == same_kernel.total_delayed_order_misses;
    let single_leg_orphans_match =
        legacy.total_single_leg_orphans == same_kernel.total_single_leg_orphans;
    let orphan_unwind_fills_match =
        legacy.total_orphan_unwind_fills == same_kernel.total_orphan_unwind_fills;
    let venue_cap_blocked_entries_match =
        legacy.venue_cap_blocked_entries == same_kernel.venue_cap_blocked_entries;
    let downsized_entries_match =
        legacy.total_portfolio_downsized_entries == same_kernel.total_portfolio_downsized_entries;
    let rotation_conservation_ok = legacy
        .rotation_attribution
        .as_ref()
        .is_none_or(RotationAttributionSummary::conservation_invariants_hold)
        && same_kernel
            .rotation_attribution
            .as_ref()
            .is_none_or(RotationAttributionSummary::conservation_invariants_hold);
    let rotation_attribution_parity_ok = attribution_summaries_match(
        legacy.rotation_attribution.as_ref(),
        same_kernel.rotation_attribution.as_ref(),
        tol,
    );
    let applied_risk_cap_plan_match =
        legacy.applied_risk_cap_plan == same_kernel.applied_risk_cap_plan;
    let symbol_equity_deltas_match = symbol_equity_deltas_match(
        &legacy.symbol_equity_deltas,
        &same_kernel.symbol_equity_deltas,
        tol,
    );
    let parity_passed = entries_filled_match
        && exits_filled_match
        && imminent_exits_match
        && cap_rotation_exits_match
        && realized_pnl_abs_diff_usd.is_finite()
        && realized_pnl_abs_diff_usd <= tol.pnl_usd
        && fees_abs_diff_usd.is_finite()
        && fees_abs_diff_usd <= tol.pnl_usd
        && net_cash_abs_diff_usd.is_finite()
        && net_cash_abs_diff_usd <= tol.pnl_usd
        && net_cash_with_realized_funding_abs_diff_usd.is_finite()
        && net_cash_with_realized_funding_abs_diff_usd <= tol.pnl_usd
        && terminal_equity_abs_diff_usd.is_finite()
        && terminal_equity_abs_diff_usd <= tol.pnl_usd
        && traded_notional_abs_diff_usd.is_finite()
        && traded_notional_abs_diff_usd <= tol.gross_notional_usd
        && breakeven_extra_bps_match
        && peak_gross_abs_diff_usd.is_finite()
        && peak_gross_abs_diff_usd <= tol.gross_notional_usd
        && max_drawdown_abs_diff_usd.is_finite()
        && max_drawdown_abs_diff_usd <= tol.pnl_usd
        && delayed_order_misses_match
        && single_leg_orphans_match
        && orphan_unwind_fills_match
        && venue_cap_blocked_entries_match
        && downsized_entries_match
        && rotation_conservation_ok
        && rotation_attribution_parity_ok
        && applied_risk_cap_plan_match
        && symbol_equity_deltas_match;
    DualKernelParityCheck {
        entries_filled_match,
        exits_filled_match,
        imminent_exits_match,
        cap_rotation_exits_match,
        realized_pnl_abs_diff_usd,
        fees_abs_diff_usd,
        net_cash_abs_diff_usd,
        net_cash_with_realized_funding_abs_diff_usd,
        terminal_equity_abs_diff_usd,
        traded_notional_abs_diff_usd,
        breakeven_extra_bps_match,
        peak_gross_abs_diff_usd,
        max_drawdown_abs_diff_usd,
        delayed_order_misses_match,
        single_leg_orphans_match,
        orphan_unwind_fills_match,
        venue_cap_blocked_entries_match,
        downsized_entries_match,
        rotation_conservation_ok,
        rotation_attribution_parity_ok,
        applied_risk_cap_plan_match,
        symbol_equity_deltas_match,
        parity_passed,
    }
}

/// Fail-closed internal consistency check for a serialized [`DualKernelParityCheck`]: whenever
/// `parity_passed` is claimed `true`, every sub-boolean must be `true` and every diff metric must
/// be finite and non-negative; whenever a sub-boolean is claimed `true`, the corresponding exact
/// kernel predicate must hold.
pub(in crate::strategy::basis_replay) fn verify_parity_internal_consistency(
    legacy: &AblationKernelMetrics,
    same_kernel: &AblationKernelMetrics,
    p: &DualKernelParityCheck,
) -> Result<()> {
    if p.parity_passed {
        let all_bools = p.entries_filled_match
            && p.exits_filled_match
            && p.imminent_exits_match
            && p.cap_rotation_exits_match
            && p.breakeven_extra_bps_match
            && p.delayed_order_misses_match
            && p.single_leg_orphans_match
            && p.orphan_unwind_fills_match
            && p.venue_cap_blocked_entries_match
            && p.downsized_entries_match
            && p.rotation_conservation_ok
            && p.rotation_attribution_parity_ok
            && p.applied_risk_cap_plan_match
            && p.symbol_equity_deltas_match;
        let all_diffs_valid = [
            p.realized_pnl_abs_diff_usd,
            p.fees_abs_diff_usd,
            p.net_cash_abs_diff_usd,
            p.net_cash_with_realized_funding_abs_diff_usd,
            p.terminal_equity_abs_diff_usd,
            p.traded_notional_abs_diff_usd,
            p.peak_gross_abs_diff_usd,
            p.max_drawdown_abs_diff_usd,
        ]
        .iter()
        .all(|&d| d.is_finite() && d >= 0.0);
        ensure!(
            all_bools && all_diffs_valid,
            "DualKernelParityCheck claims parity_passed=true with failing sub-check or invalid diff"
        );
    }
    ensure!(
        (!p.entries_filled_match
            || legacy.total_entries_filled == same_kernel.total_entries_filled)
            && (!p.exits_filled_match
                || legacy.total_exits_filled == same_kernel.total_exits_filled)
            && (!p.imminent_exits_match
                || legacy.total_imminent_funding_exits_emitted
                    == same_kernel.total_imminent_funding_exits_emitted)
            && (!p.cap_rotation_exits_match
                || legacy.total_cap_rotation_exits_emitted
                    == same_kernel.total_cap_rotation_exits_emitted)
            && (!p.delayed_order_misses_match
                || legacy.total_delayed_order_misses == same_kernel.total_delayed_order_misses)
            && (!p.single_leg_orphans_match
                || legacy.total_single_leg_orphans == same_kernel.total_single_leg_orphans)
            && (!p.orphan_unwind_fills_match
                || legacy.total_orphan_unwind_fills == same_kernel.total_orphan_unwind_fills)
            && (!p.venue_cap_blocked_entries_match
                || legacy.venue_cap_blocked_entries == same_kernel.venue_cap_blocked_entries)
            && (!p.downsized_entries_match
                || legacy.total_portfolio_downsized_entries
                    == same_kernel.total_portfolio_downsized_entries)
            && (!p.applied_risk_cap_plan_match
                || legacy.applied_risk_cap_plan == same_kernel.applied_risk_cap_plan),
        "DualKernelParityCheck sub-boolean contradicts legacy vs same_kernel metrics"
    );
    if p.rotation_conservation_ok {
        let cons_ok = legacy
            .rotation_attribution
            .as_ref()
            .is_none_or(RotationAttributionSummary::conservation_invariants_hold)
            && same_kernel
                .rotation_attribution
                .as_ref()
                .is_none_or(RotationAttributionSummary::conservation_invariants_hold);
        ensure!(
            cons_ok,
            "DualKernelParityCheck claims rotation_conservation_ok=true despite violated invariants"
        );
    }
    if p.symbol_equity_deltas_match {
        let syms_ok = legacy.symbol_equity_deltas.len() == same_kernel.symbol_equity_deltas.len()
            && legacy
                .symbol_equity_deltas
                .iter()
                .zip(same_kernel.symbol_equity_deltas.iter())
                .all(|(x, y)| {
                    x.symbol == y.symbol
                        && x.venue_pair == y.venue_pair
                        && x.terminal_net_equity_delta_usd.is_finite()
                        && y.terminal_net_equity_delta_usd.is_finite()
                        && x.traded_notional_usd.is_finite()
                        && y.traded_notional_usd.is_finite()
                });
        ensure!(
            syms_ok,
            "DualKernelParityCheck claims symbol_equity_deltas_match=true with mismatched symbol breakdowns"
        );
    }
    Ok(())
}

/// Result for one arm in a [`PortfolioAblationMatrixReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationArmReport {
    pub name: String,
    pub legacy: AblationKernelMetrics,
    pub same_kernel: AblationKernelMetrics,
    pub deltas_vs_baseline: AblationBaselineDeltas,
    pub parity: DualKernelParityCheck,
}

/// Full deterministic multi-feature ablation & dual-kernel parity matrix output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioAblationMatrixReport {
    pub cohort_label: String,
    pub symbol_count: usize,
    pub all_parity_passed: bool,
    pub all_conservation_passed: bool,
    pub arms: Vec<AblationArmReport>,
}

impl PortfolioAblationMatrixReport {
    /// Render a compact Markdown table summarizing every arm's SameKernel metrics, baseline
    /// deltas, breakeven extra bps, orphan stress count, active risk-cap plan, rotation
    /// conversions, and dual-kernel parity status.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "| Arm | Entries | Exits | NetEq(\\$) | dEq(\\$) | MaxDD(\\$) | BE(bp) | Orph | RiskCap(\\$) | Rot/Fill/Exp | RealGain(bp) | Parity |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"
        );
        for arm in &self.arms {
            let sk = &arm.same_kernel;
            let be_str = sk
                .portfolio_breakeven_extra_bps
                .map_or_else(|| "-".into(), |v| format!("{v:+.2}"));
            let risk_cap_str = sk
                .applied_risk_cap_plan
                .as_ref()
                .map_or_else(|| "-".into(), |p| format!("{:.0}", p.allocated_total_usd));
            let (rot_str, gain_str) = match &sk.rotation_attribution {
                Some(a) => (
                    format!(
                        "{}/{}/{}",
                        a.total_rotations,
                        a.total_challengers_filled,
                        a.total_priority_windows_expired
                    ),
                    format!("{:+.2}", a.realized_net_rotation_gain_bps),
                ),
                None => ("0/0/0".into(), "0.00".into()),
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {:+.4} | {:+.4} | {:.4} | {} | {} | {} | {} | {} | {} |",
                arm.name,
                sk.total_entries_filled,
                sk.total_exits_filled,
                sk.portfolio_terminal_net_equity_delta_usd,
                arm.deltas_vs_baseline.delta_terminal_equity_usd,
                sk.max_portfolio_drawdown_usd,
                be_str,
                sk.total_single_leg_orphans,
                risk_cap_str,
                rot_str,
                gain_str,
                if arm.parity.parity_passed {
                    "PASS"
                } else {
                    "FAIL"
                },
            );
        }
        out
    }
}
