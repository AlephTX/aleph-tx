//! Structured step outcomes, including partial hedges and recovery cash estimates.
use super::PortfolioTelemetry;
use crate::runtime::venue_port::VenuePort;
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use rust_decimal::prelude::ToPrimitive;

// Legacy fee-adjusted spread has a well-defined interpretation only for a clean
// paired fill. Cash estimates below also include reversals and residual exposure.
pub(super) fn clean_net_edge_bps(
    gross: Option<f64>,
    fee: f64,
    complete: bool,
    unwind: rust_decimal::Decimal,
    residual: rust_decimal::Decimal,
) -> Option<f64> {
    gross
        .filter(|_| complete && unwind.is_zero() && residual.is_zero())
        .map(|g| ((g - fee) * 100.0).round() / 100.0)
}

impl PortfolioTelemetry {
    pub(in super::super) fn record_step_outcome<P: VenuePort, H: VenuePort>(
        &self,
        coord: &PairBasisCoordinator<P, H>,
        outcome: &PairStepOutcome,
    ) {
        let pair_id = coord.config().pair_id.as_str();
        if matches!(
            outcome,
            PairStepOutcome::Hold { .. } | PairStepOutcome::ShadowSignal { .. }
        ) {
            return;
        }
        let inv_primary = coord.core().inv_primary();
        let inv_hedge = coord.core().inv_hedge();
        let open_notional_usd = coord.open_notional_usd();
        let cooldown_blocks = coord.metrics().cooldown_blocks;
        let (decision_seq, session_epoch, seq_start, seq_end) = coord.decision_range();
        match outcome {
            PairStepOutcome::PairedExecuted {
                kind,
                first_leg,
                first_leg_passive,
                first_filled,
                second_filled,
                orphan_unwound,
                residual,
                first_avg_px,
                second_avg_px,
                realized_edge_bps,
                est_cycle_fee_bps,
                cash,
                exec_ms,
                ..
            } => {
                let complete = cash.est_net_cash_usd.is_some();
                let net_edge_bps = clean_net_edge_bps(
                    *realized_edge_bps,
                    *est_cycle_fee_bps,
                    complete,
                    *orphan_unwound,
                    *residual,
                );
                tracing::info!(target: super::TELEMETRY_TARGET,
                    pair_id, kind, decision_seq,session_epoch,seq_start,seq_end, first_leg = first_leg.as_str(), first_leg_passive,
                    first_filled = %first_filled, second_filled = %second_filled,
                    orphan_unwound = %orphan_unwound, residual = %residual,
                    first_avg_px = ?first_avg_px.map(|p| p.to_string()),
                    second_avg_px = ?second_avg_px.map(|p| p.to_string()),
                    unwind_avg_px = ?cash.unwind_avg_px.map(|p| p.to_string()),
                    realized_edge_bps = ?realized_edge_bps.map(|v| (v * 100.0).round() / 100.0),
                    paired_gross_edge_bps = *realized_edge_bps,
                    est_cycle_fee_bps = (est_cycle_fee_bps * 100.0).round() / 100.0,
                    net_edge_bps = ?net_edge_bps,
                    cash_fx_basis = cash.fx_basis,
                    cash_estimate_complete = complete,
                    est_trade_cash_usd = cash.trade_cash_usd.and_then(|v| v.to_f64()),
                    est_fee_usd = cash.est_fee_usd.and_then(|v| v.to_f64()),
                    est_net_cash_usd = cash.est_net_cash_usd.and_then(|v| v.to_f64()),
                    est_entry_unwind_round_trip_usd = cash.entry_unwind_round_trip_usd.and_then(|v| v.to_f64()),
                    exec_ms, inv_primary = %inv_primary, inv_hedge = %inv_hedge,
                    open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                    cooldown_blocks, "pair_basis_cycle_exec"
                );
            }
            PairStepOutcome::SingleLegReduced { leg, filled } => {
                tracing::info!(target: super::TELEMETRY_TARGET,
                    pair_id,decision_seq,session_epoch,seq_start,seq_end,
                    leg = leg.as_str(),
                    filled = %filled,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                    "pair_basis_single_leg_reduced"
                );
            }
            PairStepOutcome::HaltedUncertain {
                client_order_id,
                leg,
                reason,
            } => {
                tracing::error!(target: super::TELEMETRY_TARGET,
                    pair_id,
                    client_order_id,
                    leg = leg.as_str(),
                    reason,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    "pair_basis_halted_uncertain"
                );
            }
            PairStepOutcome::HaltedRisk { reason } => {
                tracing::error!(target: super::TELEMETRY_TARGET,
                    pair_id,
                    reason,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    "pair_basis_halted_risk"
                );
            }
            PairStepOutcome::Hold { .. } | PairStepOutcome::ShadowSignal { .. } => {}
        }
    }
}
