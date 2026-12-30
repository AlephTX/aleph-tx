//! Zero-blocking pre-dispatch revalidation of voluntary (`!timed_out`) paired exits.
//!
//! Runs strictly inside `before_send` right before Leg-1 wire transmission on voluntary
//! convergence exits (both IOC and initial Passive `PostOnly`), aborting cleanly to `Hold`
//! when a newer local/SHM fast book or live cross-stablecoin FX shift destroys executable
//! exit edge, thins L2 depth, or crosses a `PostOnly` quote.
//!
//! Mandatory `timed_out` exits, `forced_residual_exit`, Priority 0 single-leg reductions,
//! Leg-2 hedges, and orphan unwinds NEVER attach [`ExitGuard`] and remain 100% unblocked.

use super::super::super::{scale_book_prices, scale_book_prices_sided};
use super::super::*;
use super::guard::{Blocked, FastBookObservation, Guard, Sample, observe_fast_book};
use crate::runtime::venue_port::VenuePort;
pub(in crate::strategy::pair_basis) use crate::strategy::basis_core::exit_sizing::l2::book_crossing_vwap_within_limit;
use crate::strategy::basis_core::{BasisCoreEngine, NormalizedLegBook};

fn passive_l2_net_edge_bps(
    first_buy: bool,
    limit_common: Decimal,
    book_common: &NormalizedLegBook,
    unhedged_qty: Decimal,
) -> Option<f64> {
    let limit = limit_common.to_f64()?;
    let vwap =
        book_crossing_vwap_within_limit(book_common, !first_buy, None, unhedged_qty)?.to_f64()?;
    if !(limit.is_finite() && vwap.is_finite() && limit > 0.0 && vwap > 0.0) {
        return None;
    }
    let spread = if first_buy {
        vwap - limit
    } else {
        limit - vwap
    };
    let edge = (spread / limit) * 10_000.0;
    edge.is_finite().then_some(edge)
}

/// Evaluate whether `second_leg`'s displayed L2 book supports hedging `unhedged_qty` (the full
/// unhedged Leg-1 order target `req.qty`, since `hedged_leg2_qty == 0` while Leg 1 rests) at
/// `limit_common` while preserving `>= threshold_bp` net edge.
pub(in crate::strategy::pair_basis) fn hedge_book_allows_exit(
    raw: &NormalizedLegBook,
    first_leg: LegRole,
    scale: Decimal,
    first_buy: bool,
    limit_common: Decimal,
    unhedged_qty: Decimal,
    threshold_bp: f64,
) -> bool {
    if raw.bid_px <= Decimal::ZERO
        || raw.ask_px <= raw.bid_px
        || scale <= Decimal::ZERO
        || limit_common <= Decimal::ZERO
        || unhedged_qty <= Decimal::ZERO
        || !threshold_bp.is_finite()
    {
        return false;
    }
    match first_leg {
        LegRole::Primary => passive_l2_net_edge_bps(first_buy, limit_common, raw, unhedged_qty)
            .is_some_and(|edge| edge >= threshold_bp),
        LegRole::Hedge => scale_book_prices(raw, scale).is_ok_and(|book| {
            passive_l2_net_edge_bps(first_buy, limit_common, &book, unhedged_qty)
                .is_some_and(|edge| edge >= threshold_bp)
        }),
    }
}

/// Decision-time passive-exit L2 VWAP gate used by `plan_pair` so `use_passive_first_leg` is
/// authorized only when `second_book` supports the full planned clip `qty` at `passive_px`.
pub(in crate::strategy::pair_basis) fn passive_exit_plan_allows(
    second_book: &NormalizedLegBook,
    first_leg: LegRole,
    primary_price_scale: Decimal,
    first_buy: bool,
    passive_px: Decimal,
    qty: Decimal,
    threshold_bp: f64,
) -> bool {
    let Some(limit_common) = (match first_leg {
        LegRole::Primary => passive_px.checked_mul(primary_price_scale),
        LegRole::Hedge => Some(passive_px),
    }) else {
        return false;
    };
    hedge_book_allows_exit(
        second_book,
        first_leg,
        primary_price_scale,
        first_buy,
        limit_common,
        qty,
        threshold_bp,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::strategy::pair_basis) fn classify_pair_plan_reason(
    limits_none: bool,
    leg2_block_reason: Option<&'static str>,
    resolved: Option<(Decimal, Decimal, bool)>,
    reduce_only: bool,
    timed_out: bool,
    force_ioc_imminent: bool,
    passive_wait_ms: u64,
    passive_eligible: bool,
    use_passive_first_leg: bool,
    arrival_latency_gated: bool,
) -> &'static str {
    if limits_none {
        "entry_net_edge_floor"
    } else if let Some(block) = leg2_block_reason {
        block
    } else if resolved.is_none() {
        "infeasible"
    } else if !reduce_only {
        "entry"
    } else if timed_out {
        "timeout"
    } else if force_ioc_imminent {
        "imminent_funding_ioc"
    } else if passive_wait_ms == 0 {
        "passive_disabled"
    } else if !passive_eligible {
        "rth_disabled"
    } else if !use_passive_first_leg {
        "crossing_edge"
    } else if resolved.is_some_and(|(_, _, passive)| !passive) {
        "passive_infeasible"
    } else if arrival_latency_gated {
        "arrival_latency_gated"
    } else {
        "passive"
    }
}

/// Planned wire execution bounds for a voluntary (`!timed_out`) paired exit's first leg.
#[derive(Clone, Copy, Debug)]
pub(in super::super::super) struct ExitDispatchPlan {
    pub(in super::super::super) first_leg: LegRole,
    pub(in super::super::super) first_buy: bool,
    pub(in super::super::super) first_wire_px: Decimal,
    pub(in super::super::super) second_buy: bool,
    pub(in super::super::super) second_wire_px: Decimal,
    pub(in super::super::super) qty: Decimal,
    pub(in super::super::super) direction_primary_buy: bool,
    pub(in super::super::super) use_passive_first_leg: bool,
    /// Exact voluntary crossing exit hurdle authorized by [`BasisCoreEngine`].
    pub(in super::super::super) core_exit_bp: f64,
    /// Passive supervision edge floor (`effective_exit_bp - cancel_edge_floor_bps`).
    pub(in super::super::super) passive_threshold_bp: f64,
}

/// Zero-I/O pre-dispatch gate attached exclusively to voluntary (`!timed_out`) paired exits.
pub(in super::super::super) struct ExitGuard<'a, 's> {
    pub(in super::super::super) decision_now_ms: u64,
    pub(in super::super::super) sample: Option<&'a mut Sample<'s>>,
    pub(in super::super::super) raw_primary: &'a NormalizedLegBook,
    pub(in super::super::super) primary: &'a NormalizedLegBook,
    pub(in super::super::super) hedge: &'a NormalizedLegBook,
    pub(in super::super::super) decision_fx_scales: FxScaleTriple,
    pub(in super::super::super) plan: ExitDispatchPlan,
    pub(in super::super::super) out_primary_price_scale: &'a mut Decimal,
    pub(in super::super::super) out_decision_fx: &'a mut Option<FxQuote>,
}

/// Mutually exclusive zero-alloc borrowed pre-dispatch gate passed into `dispatch_leg*`.
pub(in super::super::super) enum DispatchGate<'g, 'e, 'a, 's> {
    None,
    Entry(&'g mut Guard<'e>),
    VoluntaryExit(&'g mut ExitGuard<'a, 's>),
}

#[allow(clippy::too_many_arguments)]
fn revalidate_voluntary_ioc_exit(
    plan: ExitDispatchPlan,
    live_action_scale: Decimal,
    eff_raw_primary: &NormalizedLegBook,
    eff_eval_primary: &NormalizedLegBook,
    eff_hedge: &NormalizedLegBook,
) -> Option<&'static str> {
    let (eff_first_raw, eff_second_raw, primary_wire_px, hedge_wire_px) = match plan.first_leg {
        LegRole::Primary => (
            eff_raw_primary,
            eff_hedge,
            plan.first_wire_px,
            plan.second_wire_px,
        ),
        LegRole::Hedge => (
            eff_hedge,
            eff_raw_primary,
            plan.second_wire_px,
            plan.first_wire_px,
        ),
    };

    // 1. Leg-1 IOC limit must remain marketable with sufficient depth for the voluntary clip.
    let leg1_marketable = if plan.first_buy {
        plan.first_wire_px >= eff_first_raw.ask_px
    } else {
        plan.first_wire_px <= eff_first_raw.bid_px
    };
    if !leg1_marketable {
        return Some("pre_dispatch_exit_leg1_unmarketable");
    }
    if eff_first_raw.visible_size_within_limit(plan.first_buy, plan.first_wire_px) < plan.qty {
        return Some("pre_dispatch_exit_leg1_thin_book");
    }

    // 2. Leg-2 protective IOC limit must remain marketable with full clip depth.
    let leg2_marketable = if plan.second_buy {
        plan.second_wire_px >= eff_second_raw.ask_px
    } else {
        plan.second_wire_px <= eff_second_raw.bid_px
    };
    if !leg2_marketable {
        return Some("pre_dispatch_exit_leg2_unmarketable");
    }
    if eff_second_raw.visible_size_within_limit(plan.second_buy, plan.second_wire_px) < plan.qty {
        return Some("pre_dispatch_exit_leg2_thin_book");
    }

    // 3. L1 crossing exit edge must still clear the BasisCore voluntary exit hurdle.
    let (Some(pb), Some(pa), Some(hb), Some(ha)) = (
        eff_eval_primary.bid_px.to_f64(),
        eff_eval_primary.ask_px.to_f64(),
        eff_hedge.bid_px.to_f64(),
        eff_hedge.ask_px.to_f64(),
    ) else {
        return Some("invalid_prices");
    };
    if !(pb.is_finite()
        && pa.is_finite()
        && hb.is_finite()
        && ha.is_finite()
        && pa > 0.0
        && ha > 0.0)
    {
        return Some("invalid_prices");
    }
    let fresh_l1_edge_bp = if plan.direction_primary_buy {
        (hb / pa - 1.0) * 1e4
    } else {
        (pb / ha - 1.0) * 1e4
    };
    if !fresh_l1_edge_bp.is_finite() || fresh_l1_edge_bp < plan.core_exit_bp {
        return Some("pre_dispatch_exit_edge_evaporated");
    }

    // 4. Size-weighted L2 VWAP across `plan.qty` within exact wire limits must also clear
    //    `core_exit_bp` so dust L1 stubs backed by gapped L2 books never sweep at a loss.
    let Some(p_raw_vwap) = book_crossing_vwap_within_limit(
        eff_raw_primary,
        plan.direction_primary_buy,
        Some(primary_wire_px),
        plan.qty,
    ) else {
        return Some("pre_dispatch_exit_thin_book");
    };
    let Some(p_eval_vwap) = p_raw_vwap
        .checked_mul(live_action_scale)
        .and_then(|v| v.to_f64())
    else {
        return Some("voluntary_exit_fx_untrusted");
    };
    let Some(h_vwap) = book_crossing_vwap_within_limit(
        eff_hedge,
        !plan.direction_primary_buy,
        Some(hedge_wire_px),
        plan.qty,
    )
    .and_then(|v| v.to_f64()) else {
        return Some("pre_dispatch_exit_thin_book");
    };
    if !(p_eval_vwap.is_finite() && h_vwap.is_finite() && p_eval_vwap > 0.0 && h_vwap > 0.0) {
        return Some("invalid_prices");
    }
    let fresh_l2_edge_bp = if plan.direction_primary_buy {
        (h_vwap / p_eval_vwap - 1.0) * 1e4
    } else {
        (p_eval_vwap / h_vwap - 1.0) * 1e4
    };
    if !fresh_l2_edge_bp.is_finite() || fresh_l2_edge_bp < plan.core_exit_bp {
        return Some("pre_dispatch_exit_edge_evaporated");
    }
    None
}

impl ExitGuard<'_, '_> {
    pub(super) fn check(
        &mut self,
        cfg: &PairBasisConfig,
        core_engine: &BasisCoreEngine,
        audit: &PairCapabilityAudit,
        primary_port: &dyn VenuePort,
        hedge_port: &dyn VenuePort,
    ) -> Result<(), Blocked> {
        let core = core_engine.config();
        let (now_ms, live_fx_opt) = if let Some(sample_fn) = self.sample.as_deref_mut() {
            let cur = sample_fn(audit);
            (cur.now_ms, cur.fx)
        } else {
            (self.decision_now_ms, *self.out_decision_fx)
        };
        let deny = |reason: &str| Blocked {
            reason: reason.to_owned(),
            now_ms,
        };
        if now_ms < self.decision_now_ms {
            return Err(deny("exit_clock_regressed"));
        }

        // 1. Live cross-stablecoin FX check (fresh valid depeg allowed; untrusted/parity_fallback
        //    holds fail-closed on voluntary exits).
        let (live_fx_scales, fx_changed) = if audit.requires_cross_stablecoin_peg {
            let resolved = cfg
                .resolve_fx(true, live_fx_opt, now_ms)
                .map_err(|_| deny("voluntary_exit_fx_untrusted"))?;
            if resolved.parity_fallback {
                return Err(deny("voluntary_exit_fx_untrusted"));
            }
            let changed = resolved.scales != self.decision_fx_scales;
            (resolved.scales, changed)
        } else {
            (FxScaleTriple::PARITY, false)
        };
        let live_action_scale = live_fx_scales.for_primary_side(self.plan.direction_primary_buy);

        // 2. Single-pass zero-I/O opportunistic SHM fast-book observation on both legs.
        let primary_obs = observe_fast_book(primary_port, self.raw_primary, now_ms);
        let hedge_obs = observe_fast_book(hedge_port, self.hedge, now_ms);
        if self.plan.use_passive_first_leg {
            let second_stale = match self.plan.first_leg {
                LegRole::Primary => matches!(hedge_obs, FastBookObservation::FeedStale),
                LegRole::Hedge => matches!(primary_obs, FastBookObservation::FeedStale),
            };
            if second_stale {
                return Err(deny("pre_dispatch_passive_book_stale"));
            }
        }
        let newer_raw_primary = match primary_obs {
            FastBookObservation::Unchanged | FastBookObservation::FeedStale => None,
            FastBookObservation::SameSourceConflict => {
                return Err(deny("primary_book_same_ms_conflict"));
            }
            FastBookObservation::Newer(book) => Some(book),
        };
        let newer_hedge = match hedge_obs {
            FastBookObservation::Unchanged | FastBookObservation::FeedStale => None,
            FastBookObservation::SameSourceConflict => {
                return Err(deny("hedge_book_same_ms_conflict"));
            }
            FastBookObservation::Newer(book) => Some(book),
        };
        let primary_newer = newer_raw_primary.is_some();

        let eff_raw_primary = newer_raw_primary.as_ref().unwrap_or(self.raw_primary);
        let eff_hedge = newer_hedge.as_ref().unwrap_or(self.hedge);

        let rescaled_primary = if primary_newer || fx_changed {
            if let Some(reason) = core.primary_book_problem(now_ms, eff_raw_primary) {
                return Err(deny(reason));
            }
            let scaled = scale_book_prices_sided(eff_raw_primary, live_fx_scales)
                .map_err(|_| deny("voluntary_exit_fx_untrusted"))?;
            if let Some(reason) = core.primary_book_problem(now_ms, &scaled) {
                return Err(deny(reason));
            }
            Some(scaled)
        } else {
            if let Some(reason) = core.primary_book_problem(now_ms, self.primary) {
                return Err(deny(reason));
            }
            None
        };
        if let Some(reason) = core.hedge_book_problem(now_ms, eff_hedge) {
            return Err(deny(reason));
        }
        let eff_eval_primary = rescaled_primary.as_ref().unwrap_or(self.primary);

        // 4. Mode-specific pre-dispatch revalidation.
        if self.plan.use_passive_first_leg {
            let (eff_first_raw, eff_second_raw) = match self.plan.first_leg {
                LegRole::Primary => (eff_raw_primary, eff_hedge),
                LegRole::Hedge => (eff_hedge, eff_raw_primary),
            };
            // Leg-1 PostOnly must remain strictly non-crossing against live BBO.
            let crosses_bbo = if self.plan.first_buy {
                self.plan.first_wire_px >= eff_first_raw.ask_px
            } else {
                self.plan.first_wire_px <= eff_first_raw.bid_px
            };
            if crosses_bbo {
                return Err(deny("pre_dispatch_passive_leg1_crossed"));
            }
            // Leg-2 L2 VWAP across `plan.qty` must clear the passive supervision edge floor.
            let limit_common = match self.plan.first_leg {
                LegRole::Primary => self
                    .plan
                    .first_wire_px
                    .checked_mul(live_action_scale)
                    .ok_or_else(|| deny("voluntary_exit_fx_untrusted"))?,
                LegRole::Hedge => self.plan.first_wire_px,
            };
            if !hedge_book_allows_exit(
                eff_second_raw,
                self.plan.first_leg,
                live_action_scale,
                self.plan.first_buy,
                limit_common,
                self.plan.qty,
                self.plan.passive_threshold_bp,
            ) {
                return Err(deny("pre_dispatch_passive_exit_edge_evaporated"));
            }
        } else if let Some(reason) = revalidate_voluntary_ioc_exit(
            self.plan,
            live_action_scale,
            eff_raw_primary,
            eff_eval_primary,
            eff_hedge,
        ) {
            return Err(deny(reason));
        }

        if audit.requires_cross_stablecoin_peg {
            *self.out_primary_price_scale = live_action_scale;
            *self.out_decision_fx = live_fx_opt;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pair_basis_exit_guard_tests.rs"]
mod tests;
