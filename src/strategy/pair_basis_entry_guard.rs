//! Read-only pre-dispatch revalidation of a new pair's first order.
//!
//! Never re-run the strategy or apply entry admission to hedges, exits, or emergency reductions.

use super::super::super::leg2_guard::Leg2MidJumpTracker;
use super::super::super::market_meta::{EntryMarketMetaDecision, revalidate_entry_market_meta};
use super::super::super::scale_book_prices_sided;
use super::super::*;
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::{BasisCoreEngine, NormalizedLegBook};

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotValuation {
    pub(crate) open_notional_usd: f64,
    pub(crate) valid_window: Option<(u64, u64)>,
    /// Current per-slot `(primary_venue_ded, hedge_venue_ded, portfolio_ded)` evaluated at the
    /// active venue observation watermarks so deferred intra-tick funding settlements booked
    /// inside `evaluate_tick` are immediately visible to `entry_gate` on the same tick (`P1-2`).
    pub(crate) slot_deductions: (f64, f64, f64),
}

impl SlotValuation {
    #[cfg(test)]
    pub(crate) const fn new(open_notional_usd: f64, valid_window: Option<(u64, u64)>) -> Self {
        Self {
            open_notional_usd,
            valid_window,
            slot_deductions: (0.0, 0.0, 0.0),
        }
    }
}

#[derive(Clone, Copy)]
pub(in super::super::super) struct Inputs {
    pub now_ms: u64,
    pub regime: SessionRegime,
    pub fx: Option<FxQuote>,
}

/// Planned wire execution bounds for a new pair's opening leg, used exclusively by
/// [`Guard::check`] to re-verify executable edge, Leg-1 IOC marketability, and Leg-2 depth
/// whenever a live local/SHM fast book publishes a strictly newer snapshot before wire send.
#[derive(Clone, Copy, Debug)]
pub(in super::super::super) struct EntryDispatchPlan {
    pub(in super::super::super) first_leg: LegRole,
    pub(in super::super::super) first_buy: bool,
    pub(in super::super::super) first_wire_px: Decimal,
    pub(in super::super::super) second_buy: bool,
    pub(in super::super::super) second_wire_px: Decimal,
    pub(in super::super::super) qty: Decimal,
    pub(in super::super::super) req_edge_bp: f64,
    pub(in super::super::super) decision_combined_spread_bps: f64,
}

/// Portfolio/runner entry gate decision evaluated at decision time and re-checked pre-dispatch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum EntryGateDecision {
    /// Entry allowed up to the slot's configured `clip_usd`.
    Allow,
    /// Entry allowed with a per-tick one-side USD clip ceiling `< cfg.clip_usd`.
    AllowCapped(f64),
    /// Entry blocked with diagnostic reason (never blocks P0 emergency reduces or P1 exits).
    Block(&'static str),
}

impl EntryGateDecision {
    #[must_use]
    pub(crate) fn block_reason(self) -> Option<&'static str> {
        match self {
            Self::Block(reason) => Some(reason),
            Self::Allow | Self::AllowCapped(_) => None,
        }
    }
}

pub(in crate::strategy::pair_basis) type Sample<'a> =
    dyn FnMut(&PairCapabilityAudit) -> Inputs + Send + 'a;
pub(in super::super::super) type BlockCheck<'a> =
    dyn FnMut(u64, SlotValuation) -> EntryGateDecision + Send + 'a;

pub(in super::super::super) struct Guard<'a> {
    pub(in super::super) decision: Inputs,
    pub(in super::super) slot_valuation: SlotValuation,
    pub(in super::super) sample: &'a mut Sample<'a>,
    pub(in super::super) check_blocked: &'a mut BlockCheck<'a>,
    pub(in super::super) raw_primary: &'a NormalizedLegBook,
    pub(in super::super) primary: &'a NormalizedLegBook,
    pub(in super::super) hedge: &'a NormalizedLegBook,
    pub(in super::super) admission: metrics::BookAdmission,
    pub(in super::super) second_leg: LegRole,
    pub(in super::super) fx_scales: FxScaleTriple,
    pub(in super::super) market_meta: EntryMarketMetaDecision,
    pub(in super::super) funding_carry_ranking:
        crate::strategy::basis_funding_ranking::FundingCarryRankingConfig,
    pub(in super::super) dispatch_plan: Option<EntryDispatchPlan>,
}

/// Evaluate opt-in `min_carry_adjusted_edge_bps` floor against executable crossing-VWAP net edge
/// (`vwap_raw - req_edge_bp + eff_entry_bp`) and causal funding carry (`P1-2`).
#[allow(clippy::too_many_arguments)]
pub(in crate::strategy::pair_basis) fn entry_passes_funding_carry_floor(
    carry_cfg: &crate::strategy::basis_funding_ranking::FundingCarryRankingConfig,
    core_cfg: &crate::strategy::basis_core::BasisCoreConfig,
    regime: SessionRegime,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    qty: Decimal,
    req_edge_bp: f64,
    funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
    now_ms: u64,
) -> bool {
    if !carry_cfg.enabled || carry_cfg.min_carry_adjusted_edge_bps.is_none() {
        return true;
    }
    let Some(vwap_raw) =
        crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
            eval_primary,
            hedge_book,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            qty,
        )
    else {
        return false;
    };
    let eff_entry_bp = match core_cfg.session_bands {
        Some(bands) if bands.enabled => bands.active_band(regime).entry_bp,
        _ => core_cfg.entry_bp,
    };
    let net_edge_bp = vwap_raw - req_edge_bp + eff_entry_bp;
    if !net_edge_bp.is_finite() {
        return false;
    }
    let (_, carry_ok) = crate::strategy::basis_funding_ranking::apply_funding_carry_to_edge(
        carry_cfg,
        net_edge_bp,
        funding_clock,
        now_ms,
        direction_primary_buy,
        24.0,
    );
    carry_ok
}

#[derive(Debug, thiserror::Error)]
#[error("undispatched order: {reason}")]
pub(in super::super::super) struct Blocked {
    pub reason: String,
    pub(super) now_ms: u64,
}

/// Compute combined primary+hedge top-of-book spread in bps using the exact
/// [`BasisCoreEngine`](crate::strategy::basis_core::BasisCoreEngine) formula.
pub(in super::super::super) fn combined_spread_bps(
    eval_primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
) -> Option<f64> {
    let (pb, pa) = (eval_primary.bid_px.to_f64()?, eval_primary.ask_px.to_f64()?);
    let (hb, ha) = (hedge.bid_px.to_f64()?, hedge.ask_px.to_f64()?);
    let pm = 0.5 * (pb + pa);
    let hm = 0.5 * (hb + ha);
    if !(pb.is_finite()
        && pa.is_finite()
        && hb.is_finite()
        && ha.is_finite()
        && pm > 0.0
        && pa > 0.0
        && ha > 0.0
        && hm > 0.0
        && pa > pb
        && ha > hb)
    {
        return None;
    }
    Some((((pa - pb) / pm + (ha - hb) / hm) * 1e4).max(0.0))
}

fn mid_price_f64(book: &NormalizedLegBook) -> Option<f64> {
    let b = book.bid_px.to_f64()?;
    let a = book.ask_px.to_f64()?;
    let m = 0.5 * (b + a);
    (b.is_finite() && a.is_finite() && m.is_finite() && m > 0.0 && a > b).then_some(m)
}

pub(in super::super::super) enum FastBookObservation {
    Unchanged,
    FeedStale,
    SameSourceConflict,
    Newer(NormalizedLegBook),
}

/// Opportunistically read a zero-I/O local/SHM fast book when `port.has_fast_book_feed()` is true.
///
/// - Older `receipt_ms` or `source_ms` snapshots return [`FastBookObservation::Unchanged`] so
///   lagging SHM feeds never override fresher REST/WS decision books or deterministic replay.
/// - Un-timestamped (`source_ms == 0`) reads never override a source-timestamped decision book.
/// - Identical content returns [`FastBookObservation::Unchanged`] so feeder heartbeat duplicates
///   never spoof freshness or trigger false rejections.
/// - Same `source_ms` with conflicting prices/depth returns
///   [`FastBookObservation::SameSourceConflict`] so `Guard::check` fails closed identically to
///   quote-order admission.
pub(in super::super::super) fn observe_fast_book(
    port: &dyn VenuePort,
    decision_book: &NormalizedLegBook,
    now_ms: u64,
) -> FastBookObservation {
    if !port.has_fast_book_feed() {
        return FastBookObservation::Unchanged;
    }
    let Some(cand) = port.try_read_fast_book(now_ms) else {
        return FastBookObservation::FeedStale;
    };
    if cand.receipt_ms < decision_book.receipt_ms {
        return FastBookObservation::Unchanged;
    }
    if decision_book.source_ms > 0 && cand.source_ms == 0 {
        return FastBookObservation::Unchanged;
    }
    if decision_book.source_ms > 0 && cand.source_ms < decision_book.source_ms {
        return FastBookObservation::Unchanged;
    }
    let same_content = cand.bid_px == decision_book.bid_px
        && cand.ask_px == decision_book.ask_px
        && cand.bid_sz == decision_book.bid_sz
        && cand.ask_sz == decision_book.ask_sz
        && cand.bids == decision_book.bids
        && cand.asks == decision_book.asks;
    if same_content {
        return FastBookObservation::Unchanged;
    }
    if decision_book.source_ms > 0 && cand.source_ms == decision_book.source_ms {
        return FastBookObservation::SameSourceConflict;
    }
    FastBookObservation::Newer(cand)
}

fn jump_exceeds_bps(
    now_ms: u64,
    decision_now_ms: u64,
    window_ms: u64,
    max_move_bps: f64,
    prior_extrema: Option<((u64, f64), (u64, f64))>,
    decision_mid: Option<f64>,
    fresh_mid: Option<f64>,
) -> bool {
    if window_ms == 0 || !max_move_bps.is_finite() || max_move_bps <= 0.0 {
        return false;
    }
    let Some(new_m) = fresh_mid.filter(|v| v.is_finite() && *v > 0.0) else {
        return false;
    };
    let mut lo = new_m;
    let mut hi = new_m;
    let mut include = |ts: u64, val: f64| {
        if val.is_finite() && val > 0.0 && ts <= now_ms && now_ms.saturating_sub(ts) <= window_ms {
            lo = lo.min(val);
            hi = hi.max(val);
        }
    };
    if let Some(((min_ts, min_v), (max_ts, max_v))) = prior_extrema {
        include(min_ts, min_v);
        include(max_ts, max_v);
    }
    if let Some(old_m) = decision_mid {
        include(decision_now_ms, old_m);
    }
    hi > lo && (hi / lo).ln().abs() * 1e4 > max_move_bps
}

#[allow(clippy::too_many_arguments)]
fn revalidate_newer_fast_books(
    cfg: &PairBasisConfig,
    core_engine: &BasisCoreEngine,
    leg2_jump_tracker: &Leg2MidJumpTracker,
    regime: SessionRegime,
    decision_now_ms: u64,
    now_ms: u64,
    fx_scales: FxScaleTriple,
    market_meta: EntryMarketMetaDecision,
    plan: EntryDispatchPlan,
    decision_raw_primary: &NormalizedLegBook,
    decision_hedge: &NormalizedLegBook,
    eff_raw_primary: &NormalizedLegBook,
    eff_eval_primary: &NormalizedLegBook,
    eff_hedge: &NormalizedLegBook,
    primary_newer: bool,
    hedge_newer: bool,
) -> Option<&'static str> {
    let core = core_engine.config();
    let Some(fresh_spread_bps) = combined_spread_bps(eff_eval_primary, eff_hedge) else {
        return Some("invalid_prices");
    };
    let limits = &cfg.toxicity_guard;
    if limits.enabled {
        if primary_newer
            && limits.max_entry_primary_age_ms > 0
            && now_ms.saturating_sub(eff_raw_primary.receipt_ms) > limits.max_entry_primary_age_ms
        {
            return Some("toxicity_stale_entry_primary");
        }
        if hedge_newer
            && limits.max_entry_hedge_age_ms > 0
            && now_ms.saturating_sub(eff_hedge.receipt_ms) > limits.max_entry_hedge_age_ms
        {
            return Some("toxicity_stale_entry_hedge");
        }
        if limits.max_entry_combined_spread_bps > 0.0
            && fresh_spread_bps > limits.max_entry_combined_spread_bps
        {
            return Some("toxicity_wide_spread");
        }
        if hedge_newer
            && jump_exceeds_bps(
                now_ms,
                decision_now_ms,
                limits.jump_window_ms,
                limits.max_hedge_abs_move_bps,
                core_engine.hedge_mid_window_extrema(now_ms),
                mid_price_f64(decision_hedge),
                mid_price_f64(eff_hedge),
            )
        {
            return Some("toxicity_hedge_jump_velocity");
        }
    }

    let (eff_first_raw, eff_second_raw, decision_second_raw, second_newer) = match plan.first_leg {
        LegRole::Primary => (eff_raw_primary, eff_hedge, decision_hedge, hedge_newer),
        LegRole::Hedge => (
            eff_hedge,
            eff_raw_primary,
            decision_raw_primary,
            primary_newer,
        ),
    };

    if second_newer && cfg.leg2_liquidity_guard.enabled {
        if let Some(stale) = super::super::super::leg2_guard::leg2_entry_staleness_block(
            &cfg.leg2_liquidity_guard,
            now_ms,
            eff_second_raw.receipt_ms,
            eff_second_raw.source_ms,
            cfg.max_venue_clock_skew_ms,
        ) {
            return Some(stale);
        }
        if jump_exceeds_bps(
            now_ms,
            decision_now_ms,
            cfg.leg2_liquidity_guard.jump_window_ms,
            cfg.leg2_liquidity_guard.max_leg2_abs_move_bps,
            leg2_jump_tracker.window_extrema(now_ms, cfg.leg2_liquidity_guard.jump_window_ms),
            mid_price_f64(decision_second_raw),
            mid_price_f64(eff_second_raw),
        ) {
            return Some("leg2_jump_velocity");
        }
    }

    // 1. Leg-1 IOC limit must remain marketable with positive visible size on the fresh book.
    let leg1_marketable = if plan.first_buy {
        plan.first_wire_px >= eff_first_raw.ask_px
    } else {
        plan.first_wire_px <= eff_first_raw.bid_px
    };
    if !leg1_marketable
        || eff_first_raw.visible_size_within_limit(plan.first_buy, plan.first_wire_px)
            <= Decimal::ZERO
    {
        return Some("pre_dispatch_leg1_unmarketable");
    }

    // 2. Leg-2 protective limit must remain marketable with sufficient depth coverage.
    let leg2_marketable = if plan.second_buy {
        plan.second_wire_px >= eff_second_raw.ask_px
    } else {
        plan.second_wire_px <= eff_second_raw.bid_px
    };
    if !leg2_marketable {
        return Some("pre_dispatch_leg2_unmarketable");
    }
    let second_visible =
        eff_second_raw.visible_size_within_limit(plan.second_buy, plan.second_wire_px);
    if cfg.leg2_liquidity_guard.enabled {
        let second_levels = if plan.second_buy {
            eff_second_raw.asks.len()
        } else {
            eff_second_raw.bids.len()
        };
        let Some(req_ratio) = cfg
            .leg2_liquidity_guard
            .effective_coverage_ratio(second_levels)
        else {
            return Some("leg2_l1_only_blocked");
        };
        let Some(ratio_dec) = Decimal::from_f64_retain(req_ratio).filter(|r| *r >= Decimal::ONE)
        else {
            return Some("thin_leg2_entry_book");
        };
        if plan
            .qty
            .checked_mul(ratio_dec)
            .is_none_or(|need| need > second_visible)
        {
            return Some("thin_leg2_entry_book");
        }
    } else if second_visible < plan.qty {
        return Some("pre_dispatch_leg2_thin_book");
    }

    // 3. Executable pair crossing edge must still clear the decision-time hurdle (plus any
    //    additional spread surcharge if combined spread widened).
    let (Some(pb), Some(pa), Some(hb), Some(ha)) = (
        eff_eval_primary.bid_px.to_f64(),
        eff_eval_primary.ask_px.to_f64(),
        eff_hedge.bid_px.to_f64(),
        eff_hedge.ask_px.to_f64(),
    ) else {
        return Some("invalid_prices");
    };
    let fresh_edge_bp = if market_meta.direction_primary_buy {
        (hb / pa - 1.0) * 1e4
    } else {
        (pb / ha - 1.0) * 1e4
    };
    let spread_delta = (fresh_spread_bps - plan.decision_combined_spread_bps).max(0.0);
    let extra_spread_bp = if core.spread_cost_entry_coeff > 0.0 {
        core.spread_cost_entry_coeff * spread_delta
    } else {
        0.0
    };
    let fresh_req_edge_bp = plan.req_edge_bp + extra_spread_bp;
    if !fresh_edge_bp.is_finite()
        || !fresh_req_edge_bp.is_finite()
        || fresh_edge_bp < fresh_req_edge_bp
    {
        return Some("pre_dispatch_entry_edge_evaporated");
    }
    let eff_max_entry_bp = match core.session_bands {
        Some(bands) if bands.enabled => bands.active_band(regime).max_entry_bp,
        _ => core.max_entry_bp,
    };
    if eff_max_entry_bp.is_finite() && eff_max_entry_bp > 0.0 && fresh_edge_bp > eff_max_entry_bp {
        return Some("leung_li_structural_cap");
    }

    // 4. Re-verify multi-level profitable L2 depth within the exact planned wire limits so a tiny
    //    L1 stub backed by negative-EV L2 levels cannot bypass decision-time `plan_arb` sizing.
    let (primary_wire_px, hedge_wire_px) = match plan.first_leg {
        LegRole::Primary => (plan.first_wire_px, plan.second_wire_px),
        LegRole::Hedge => (plan.second_wire_px, plan.first_wire_px),
    };
    let action_primary_scale = fx_scales.for_primary_side(market_meta.direction_primary_buy);
    let Some(eval_primary_wire_px) = primary_wire_px.checked_mul(action_primary_scale) else {
        return Some("invalid_cross_stablecoin_fx");
    };
    let Some(fresh_arb) = crate::strategy::basis_core::plan_arb(
        eff_eval_primary,
        eff_hedge,
        market_meta.direction_primary_buy,
        fresh_req_edge_bp,
        eval_primary_wire_px,
        hedge_wire_px,
        core.take_fraction,
    ) else {
        return Some("pre_dispatch_entry_edge_evaporated");
    };
    if fresh_arb.scaled_qty < plan.qty {
        return Some("pre_dispatch_thin_entry_book");
    }
    // 5. When `leg2_entry_slip_reserve_bps` is active, re-verify the net entry floor against the
    //    fresh Leg-2 SHM book & fresh FX scale so pre-send Leg-2 drift or FX depeg fails closed.
    if cfg.entry_wire_covers_second_book_ref(
        plan.first_leg,
        plan.first_buy,
        action_primary_scale,
        plan.first_wire_px,
        plan.second_wire_px,
        eff_second_raw,
        plan.qty,
    ) != Some(true)
    {
        return Some("entry_net_edge_floor");
    }
    None
}

impl Guard<'_> {
    pub(in super::super::super) fn set_dispatch_plan(&mut self, plan: EntryDispatchPlan) {
        self.dispatch_plan = Some(plan);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check(
        &mut self,
        cfg: &PairBasisConfig,
        core_engine: &BasisCoreEngine,
        leg2_jump_tracker: &Leg2MidJumpTracker,
        audit: &PairCapabilityAudit,
        risk_scale: f64,
        cooldown_until_ms: u64,
        primary_port: &dyn VenuePort,
        hedge_port: &dyn VenuePort,
    ) -> Result<(), Blocked> {
        let core = core_engine.config();
        let current = (self.sample)(audit);
        let now_ms = current.now_ms;
        let deny = |reason: &str| Blocked {
            reason: reason.to_owned(),
            now_ms,
        };
        let Some(plan) = self.dispatch_plan else {
            return Err(deny("missing_entry_dispatch_plan"));
        };
        let gate_decision = (self.check_blocked)(now_ms, self.slot_valuation);
        if let EntryGateDecision::Block(reason) = gate_decision {
            return Err(deny(reason));
        }
        if now_ms < self.decision.now_ms || current.regime != self.decision.regime {
            return Err(deny("entry_clock_or_session_changed"));
        }
        if risk_scale <= 0.0 {
            return Err(deny("daily_loss_halted"));
        }
        if now_ms < cooldown_until_ms {
            return Err(deny("orphan_unwind_cooldown"));
        }
        if let Some(reason) = core.book_problem(now_ms, self.primary, self.hedge) {
            return Err(deny(reason));
        }
        let primary_eff_rx = self.admission.primary_effective_receipt_ms.unwrap_or(0);
        let hedge_eff_rx = self.admission.hedge_effective_receipt_ms.unwrap_or(0);
        for (eff_receipt_ms, max_age_ms, reason) in [
            (
                primary_eff_rx,
                core.max_primary_book_age_ms,
                "stale_primary_book",
            ),
            (hedge_eff_rx, core.max_hedge_book_age_ms, "stale_hedge_book"),
        ] {
            if eff_receipt_ms == 0
                || eff_receipt_ms > now_ms
                || now_ms.saturating_sub(eff_receipt_ms) > max_age_ms
            {
                return Err(deny(reason));
            }
        }
        if !self
            .admission
            .hedge_valuation_valid_window
            .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
        {
            return Err(deny("stale_hedge_valuation"));
        }
        let limits = &cfg.toxicity_guard;
        if limits.enabled {
            for (limit, eff_receipt_ms, reason) in [
                (
                    limits.max_entry_primary_age_ms,
                    primary_eff_rx,
                    "toxicity_stale_entry_primary",
                ),
                (
                    limits.max_entry_hedge_age_ms,
                    hedge_eff_rx,
                    "toxicity_stale_entry_hedge",
                ),
            ] {
                if limit > 0 && now_ms.saturating_sub(eff_receipt_ms) > limit {
                    return Err(deny(reason));
                }
            }
        }
        let (second_eff_rx, second_source_ms) = match self.second_leg {
            LegRole::Primary => (primary_eff_rx, self.primary.source_ms),
            LegRole::Hedge => (hedge_eff_rx, self.hedge.source_ms),
        };
        if let Some(reason) = super::super::super::leg2_guard::leg2_entry_revalidation_block(
            cfg,
            now_ms,
            second_eff_rx,
            second_source_ms,
        ) {
            return Err(deny(reason));
        }
        if audit.requires_cross_stablecoin_peg {
            if current.fx != self.decision.fx {
                return Err(deny("entry_fx_changed"));
            }
            let resolved = cfg
                .resolve_fx(true, current.fx, now_ms)
                .map_err(|_| deny("invalid_cross_stablecoin_fx"))?;
            if let Some(reason) = resolved.entry_block_reason {
                return Err(deny(&reason));
            }
            if resolved.parity_fallback {
                return Err(deny("invalid_cross_stablecoin_fx"));
            }
        }

        // Zero-blocking opportunistic fast-book (SHM) pre-dispatch revalidation.
        let newer_raw_primary = match observe_fast_book(primary_port, self.raw_primary, now_ms) {
            FastBookObservation::Unchanged | FastBookObservation::FeedStale => None,
            FastBookObservation::SameSourceConflict => {
                return Err(deny("primary_book_same_ms_conflict"));
            }
            FastBookObservation::Newer(book) => Some(book),
        };
        let newer_hedge = match observe_fast_book(hedge_port, self.hedge, now_ms) {
            FastBookObservation::Unchanged | FastBookObservation::FeedStale => None,
            FastBookObservation::SameSourceConflict => {
                return Err(deny("hedge_book_same_ms_conflict"));
            }
            FastBookObservation::Newer(book) => Some(book),
        };
        let primary_newer = newer_raw_primary.is_some();
        let hedge_newer = newer_hedge.is_some();

        let newer_eval_primary = if let Some(ref fresh_raw_p) = newer_raw_primary {
            if let Some(reason) = core.primary_book_problem(now_ms, fresh_raw_p) {
                return Err(deny(reason));
            }
            let scaled = scale_book_prices_sided(fresh_raw_p, self.fx_scales)
                .map_err(|_| deny("invalid_cross_stablecoin_fx"))?;
            if let Some(reason) = core.primary_book_problem(now_ms, &scaled) {
                return Err(deny(reason));
            }
            Some(scaled)
        } else {
            None
        };
        if let Some(ref fresh_h) = newer_hedge
            && let Some(reason) = core.hedge_book_problem(now_ms, fresh_h)
        {
            return Err(deny(reason));
        }

        let eff_raw_primary = newer_raw_primary.as_ref().unwrap_or(self.raw_primary);
        let eff_eval_primary = newer_eval_primary.as_ref().unwrap_or(self.primary);
        let eff_hedge = newer_hedge.as_ref().unwrap_or(self.hedge);
        if let EntryGateDecision::AllowCapped(cap_usd) = gate_decision {
            let direction_primary_buy = match plan.first_leg {
                LegRole::Primary => plan.first_buy,
                LegRole::Hedge => !plan.first_buy,
            };
            let (raw_p_wire_px, h_wire_px) = match plan.first_leg {
                LegRole::Primary => (plan.first_wire_px, plan.second_wire_px),
                LegRole::Hedge => (plan.second_wire_px, plan.first_wire_px),
            };
            let eval_p_wire_px = raw_p_wire_px
                .checked_mul(self.fx_scales.for_primary_side(direction_primary_buy))
                .ok_or_else(|| deny("invalid_cross_stablecoin_fx"))?;
            let eff_p_touch = if direction_primary_buy {
                eff_eval_primary.ask_px
            } else {
                eff_eval_primary.bid_px
            };
            let eff_h_touch = if direction_primary_buy {
                eff_hedge.bid_px
            } else {
                eff_hedge.ask_px
            };
            let cap_px = eff_p_touch
                .max(eval_p_wire_px)
                .max(eff_h_touch.max(h_wire_px).max(eff_hedge.mid_px_upper()));
            let est_ntl = plan.qty.to_f64().unwrap_or(f64::INFINITY)
                * cap_px.to_f64().unwrap_or(f64::INFINITY);
            if !cap_usd.is_finite()
                || cap_usd <= 0.0
                || !est_ntl.is_finite()
                || est_ntl > cap_usd + 1e-6
            {
                return Err(deny("portfolio_notional_cap"));
            }
        }
        if (primary_newer || hedge_newer)
            && let Some(reason) = revalidate_newer_fast_books(
                cfg,
                core_engine,
                leg2_jump_tracker,
                self.decision.regime,
                self.decision.now_ms,
                now_ms,
                self.fx_scales,
                self.market_meta,
                plan,
                self.raw_primary,
                self.hedge,
                eff_raw_primary,
                eff_eval_primary,
                eff_hedge,
                primary_newer,
                hedge_newer,
            )
        {
            return Err(deny(reason));
        }

        let need_carry_floor = self.funding_carry_ranking.enabled
            && self
                .funding_carry_ranking
                .min_carry_adjusted_edge_bps
                .is_some();
        let (primary_funding, hedge_funding) =
            if cfg.market_meta.funding_settlement.enabled || need_carry_floor {
                (
                    primary_port.try_read_funding_sample(now_ms),
                    hedge_port.try_read_funding_sample(now_ms),
                )
            } else {
                (None, None)
            };
        if let Some(reason) = revalidate_entry_market_meta(
            &cfg.market_meta,
            cfg.max_venue_clock_skew_ms,
            now_ms,
            eff_eval_primary,
            eff_hedge,
            self.market_meta,
            primary_funding,
            hedge_funding,
            primary_port.try_read_oracle_sample(now_ms),
            hedge_port.try_read_oracle_sample(now_ms),
        ) {
            return Err(deny(reason));
        }
        if need_carry_floor {
            let fresh_fc = super::super::super::market_meta::join_leg_funding_samples(
                primary_funding,
                hedge_funding,
                now_ms,
                cfg.market_meta.max_funding_sample_age_ms,
                cfg.market_meta.funding_settlement_sync_tol_ms,
            );
            if self.market_meta.had_funding_at_decision && fresh_fc.is_none() {
                return Err(deny("funding_carry_edge_below_min"));
            }
            let dir_buy = match plan.first_leg {
                LegRole::Primary => plan.first_buy,
                LegRole::Hedge => !plan.first_buy,
            };
            let (raw_p_px, h_px) = match plan.first_leg {
                LegRole::Primary => (plan.first_wire_px, plan.second_wire_px),
                LegRole::Hedge => (plan.second_wire_px, plan.first_wire_px),
            };
            let eval_p_px = raw_p_px
                .checked_mul(self.fx_scales.for_primary_side(dir_buy))
                .ok_or_else(|| deny("invalid_cross_stablecoin_fx"))?;
            let spread_delta = combined_spread_bps(eff_eval_primary, eff_hedge)
                .map_or(0.0, |s| (s - plan.decision_combined_spread_bps).max(0.0));
            let eff_req = plan.req_edge_bp + cfg.spread_cost_entry_coeff.max(0.0) * spread_delta;
            if !entry_passes_funding_carry_floor(
                &self.funding_carry_ranking,
                core_engine.config(),
                self.decision.regime,
                eff_eval_primary,
                eff_hedge,
                dir_buy,
                eval_p_px,
                h_px,
                plan.qty,
                eff_req,
                fresh_fc,
                now_ms,
            ) {
                return Err(deny("funding_carry_edge_below_min"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pair_basis_entry_guard_tests.rs"]
mod tests;
