//! Cash estimates for reported paired executions only. A positive fill needs
//! its own VWAP. Neither the order limit nor a quote stands in for a fill.
use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairCycleCash, PairStepOutcome};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

#[derive(Clone, Copy)]
pub(super) struct CycleFills {
    pub first_leg: LegRole,
    pub first_buy: bool,
    pub passive: bool,
    pub first: (Decimal, Option<Decimal>),
    // On exit this already includes the recovery fill and its weighted price.
    pub second: (Decimal, Option<Decimal>),
    pub entry_unwound: Decimal,
    pub unwind_avg_px: Option<Decimal>,
}

pub(super) struct CycleReport {
    pub kind: &'static str,
    pub exec_ms: u64,
    pub residual: Decimal,
    pub orphan_unwound: Decimal,
}

struct CycleEstimate {
    cash: PairCycleCash,
    priced_fees_usd: f64,
    pair_fee_bps: f64,
}

fn notional((qty, px): (Decimal, Option<Decimal>), fx: Option<Decimal>) -> Option<Decimal> {
    if qty.is_zero() {
        return Some(Decimal::ZERO);
    }
    if qty < Decimal::ZERO || px? <= Decimal::ZERO {
        return None;
    }
    qty.checked_mul(px?)?.checked_mul(fx?)
}

fn fee(value: Option<Decimal>, bp: f64) -> Option<Decimal> {
    value?
        .checked_mul(Decimal::from_f64(bp)?)?
        .checked_div(Decimal::from(10_000))
}

// Use the two USD rates observed at decision time. The price ratio alone
// cancels common-mode depeg and cannot value a USD cash flow.
fn estimate_cycle(
    cfg: &PairBasisConfig,
    fills: CycleFills,
    requires_peg: bool,
    decision_fx: Option<FxQuote>,
) -> CycleEstimate {
    let rates = if requires_peg {
        decision_fx.and_then(|fx| {
            let p = Decimal::from_f64(fx.primary_usd)?;
            let h = Decimal::from_f64(fx.hedge_usd)?;
            (p > Decimal::ZERO && h > Decimal::ZERO).then_some((p, h))
        })
    } else {
        Some((Decimal::ONE, Decimal::ONE))
    };
    let fx_basis = match (requires_peg, rates) {
        (false, _) => "same_settlement_at_par",
        (true, Some(_)) => "decision_quote",
        (true, None) => "missing",
    };
    let (p, h) = rates.unzip();
    let (first, second, fx1, fx2) = match fills.first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge, p, h),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary, h, p),
    };
    let first_bp = if fills.passive {
        first.maker_fee_bps
    } else {
        first.taker_fee_bps
    };
    let n1 = notional(fills.first, fx1);
    let n2 = notional(fills.second, fx2);
    let nu = notional((fills.entry_unwound, fills.unwind_avg_px), fx1);
    let fees = [
        fee(n1, first_bp),
        fee(n2, second.taker_fee_bps),
        fee(nu, first.taker_fee_bps),
    ];
    let subtotal = fees
        .iter()
        .flatten()
        .try_fold(Decimal::ZERO, |a, b| a.checked_add(*b));
    let est_fee_usd = subtotal.filter(|_| fees.iter().all(Option::is_some));
    let sign = |sale: Decimal| if fills.first_buy { -sale } else { sale };
    let trade_cash_usd = n1
        .and_then(|n| n.checked_sub(n2?)?.checked_sub(nu?))
        .map(sign);
    let entry_unwind_round_trip_usd = if fills.entry_unwound > Decimal::ZERO {
        notional((fills.entry_unwound, fills.first.1), fx1)
            .and_then(|cost| cost.checked_sub(nu?))
            .map(sign)
    } else {
        None
    };
    CycleEstimate {
        cash: PairCycleCash {
            fx_basis,
            unwind_avg_px: fills.unwind_avg_px,
            trade_cash_usd,
            est_fee_usd,
            est_net_cash_usd: trade_cash_usd.and_then(|cash| cash.checked_sub(est_fee_usd?)),
            entry_unwind_round_trip_usd,
        },
        priced_fees_usd: subtotal.and_then(|v| v.to_f64()).unwrap_or_default(),
        pair_fee_bps: first_bp + second.taker_fee_bps,
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Revalidate cross-stablecoin FX at final cycle completion (`done_ms`) after any multi-slice
    /// Leg-2 retries, orphan unwinds, or VWAP backfill. Refreshes from `live_fx_sample` when
    /// available and degrades stale, missing, future-skewed, or corrupt (`> 5_000 bp`) quotes
    /// cleanly to `(Decimal::ONE, None)` so `PairCycleCash` emits `fx_basis = "missing"`.
    pub(super) fn resolve_settlement_fx_at(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        primary_price_scale: Decimal,
        decision_fx: Option<FxQuote>,
        done_ms: u64,
        live_fx_sample: Option<&mut super::entry::Sample<'_>>,
    ) -> (Decimal, Option<FxQuote>) {
        if !self.audit.requires_cross_stablecoin_peg {
            return (primary_price_scale, decision_fx);
        }
        let primary_is_buy = (first_leg == LegRole::Primary) == first_buy;
        let (candidate_fx, fx_now) = if let Some(sample_fn) = live_fx_sample {
            let live = sample_fn(&self.audit);
            (live.fx, live.now_ms.max(done_ms))
        } else {
            (decision_fx, done_ms)
        };
        match self.cfg.resolve_fx(true, candidate_fx, fx_now) {
            Ok(resolved) if !resolved.parity_fallback => {
                (resolved.for_primary_side(primary_is_buy), candidate_fx)
            }
            _ => (Decimal::ONE, None),
        }
    }

    /// Report execution economics after inventory has already been updated.
    pub(super) fn report_paired_cash(
        &mut self,
        fills: CycleFills,
        report: CycleReport,
        primary_price_scale: Decimal,
        decision_fx: Option<FxQuote>,
        done_ms: u64,
    ) -> PairStepOutcome {
        let requires_peg = self.audit.requires_cross_stablecoin_peg;
        let primary_is_buy = (fills.first_leg == LegRole::Primary) == fills.first_buy;
        let (effective_scale, effective_fx) = if requires_peg {
            match self.cfg.resolve_fx(true, decision_fx, done_ms) {
                Ok(resolved) if !resolved.parity_fallback => {
                    (resolved.for_primary_side(primary_is_buy), decision_fx)
                }
                _ => (Decimal::ONE, None),
            }
        } else {
            (primary_price_scale, decision_fx)
        };
        // A protective exit may use a 1:1 fallback that cannot value an economic spread.
        let realized_edge_bps = if fills.first.0 > fills.entry_unwound
            && fills.second.0 > Decimal::ZERO
            && (!requires_peg || effective_fx.is_some())
        {
            metrics::compute_realized_pair_edge_bps(
                fills.first_leg,
                fills.first_buy,
                fills.first.1,
                fills.second.1,
                effective_scale,
            )
        } else {
            None
        };
        let estimate = estimate_cycle(&self.cfg, fills, requires_peg, effective_fx);
        self.metrics.total_est_fees_usd += estimate.priced_fees_usd;
        if estimate.cash.est_net_cash_usd.is_none() {
            self.metrics.incomplete_cash_cycles += 1;
        }
        PairStepOutcome::PairedExecuted {
            kind: report.kind,
            first_leg: fills.first_leg,
            first_leg_passive: fills.passive,
            first_filled: fills.first.0,
            second_filled: fills.second.0,
            orphan_unwound: report.orphan_unwound,
            residual: report.residual,
            first_avg_px: fills.first.1,
            second_avg_px: fills.second.1,
            realized_edge_bps,
            est_cycle_fee_bps: estimate.pair_fee_bps,
            est_fee_usd: estimate.priced_fees_usd,
            cash: Box::new(estimate.cash),
            exec_ms: report.exec_ms,
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_cash_tests.rs"]
mod cash_tests;
