//! Pure paired-order routing and read-only decision evidence. Route intent is distinct from a crossing of before_send and from a fill.
use super::{
    OrderTimeInForce, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, SessionRegime,
    VenuePort,
};
use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{quantize_shared_step_qty, shared_step_lcm};
use crate::strategy::rwa_calendar::{live_rwa_session_regime_at, utc_ms_to_et_date_minute};
use chrono::Datelike;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[derive(Clone, Copy)]
pub(in crate::strategy::pair_basis) struct Calendar {
    pub regime: SessionRegime,
    nominal: SessionRegime,
    source: &'static str,
}
pub(super) fn exit_calendar(
    cfg: &PairBasisConfig,
    now: u64,
    nominal: SessionRegime,
    live: bool,
) -> Calendar {
    let legacy = Calendar {
        regime: nominal,
        nominal,
        source: "nominal",
    };
    let assets = [&cfg.primary, &cfg.hedge];
    if !live
        || assets
            .iter()
            .all(|leg| leg.asset_class.eq_ignore_ascii_case("crypto"))
    {
        return legacy;
    }
    let eq = assets
        .iter()
        .all(|l| l.asset_class.eq_ignore_ascii_case("equity"));
    let in_cal =
        utc_ms_to_et_date_minute(now).is_some_and(|(dt, _)| (2024..=2028).contains(&dt.year()));
    if !eq || !in_cal {
        return Calendar {
            source: "unknown",
            ..legacy
        };
    }
    Calendar {
        regime: live_rwa_session_regime_at(now),
        nominal,
        source: "nyse_2024_2028",
    }
}

pub(super) fn is_equity_pair(cfg: &PairBasisConfig) -> bool {
    cfg.primary.asset_class.eq_ignore_ascii_case("equity")
        && cfg.hedge.asset_class.eq_ignore_ascii_case("equity")
}

pub(super) fn regime_for(now_ms: u64, is_eq: bool) -> SessionRegime {
    crate::strategy::rwa_calendar::live_pair_session_regime_at(now_ms, is_eq)
}

fn regime_label(regime: SessionRegime) -> &'static str {
    match regime {
        SessionRegime::OffHours => "off_hours",
        SessionRegime::PreMarket => "pre_market",
        SessionRegime::UsRth => "us_rth",
        SessionRegime::PostMarket => "post_market",
    }
}

#[derive(Clone)]
pub(in crate::strategy::pair_basis) struct Candidate {
    pub now_ms: u64,
    pub kind: &'static str,
    pub first_leg: LegRole,
    pub calendar: Calendar,
    pub eligible: bool,
    pub timed_out: bool,
    pub bypass: bool,
    pub reason: &'static str,
    pub plan: Option<&'static str>,
    pub quantity: Decimal,
    pub effective_quantity: Decimal,
    pub leg2_visible_qty: Decimal,
    pub leg2_coverage_ratio: f64,
    pub book_ages_ms: [u64; 2],
    pub levels: [usize; 2],
}

fn depth_mode_label(levels: usize) -> &'static str {
    if levels > 1 { "l2" } else { "l1_only" }
}

/// RAII forensic telemetry guard guaranteeing `pair_basis_leg_clocks` is emitted on EVERY
/// terminal path (including pre-dispatch blocks, dispatch errors, uncertain halts, zero fills,
/// unwind errors/halts, and residual outcomes), bound to the exact same `decision_seq`.
pub(in crate::strategy::pair_basis) struct LegClocksGuard {
    pair_id: String,
    kind: &'static str,
    decision_seq: u64,
    session_epoch: u16,
    seq_start: u64,
    seq_end: u64,
    first_leg: LegRole,
    first_leg_passive: bool,
    decision_ms: u64,
    first_book_source_ms: u64,
    first_book_receipt_ms: u64,
    first_eff_receipt_ms: u64,
    second_book_source_ms: u64,
    second_book_receipt_ms: u64,
    second_eff_receipt_ms: u64,
    first_levels: usize,
    second_levels: usize,
    leg2_visible_qty: Decimal,
    leg2_coverage_ratio: f64,
    exec_started: std::time::Instant,
    pub(super) leg1_dispatch_ms: u64,
    pub(super) leg1_done_ms: Option<u64>,
    pub(super) leg2_dispatch_ms: Option<u64>,
    pub(super) leg2_done_ms: Option<u64>,
    pub(super) unwind_dispatch_ms: Option<u64>,
    pub(super) unwind_done_ms: Option<u64>,
    pub(super) leg2_reprice_receipt_ms: Option<u64>,
    pub(super) first_filled: Decimal,
    pub(super) second_filled: Decimal,
    pub(super) orphan_unwound: Decimal,
    pub(super) residual: Decimal,
    pub(super) terminal_status: &'static str,
}

impl LegClocksGuard {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        pair_id: &str,
        kind: &'static str,
        decision_range: (u64, u16, u64, u64),
        first_leg: LegRole,
        first_leg_passive: bool,
        decision_ms: u64,
        first_book: &NormalizedLegBook,
        first_eff_receipt_ms: u64,
        second_book: &NormalizedLegBook,
        second_eff_receipt_ms: u64,
        levels: [usize; 2],
        leg2_visible_qty: Decimal,
        leg2_coverage_ratio: f64,
        exec_started: std::time::Instant,
    ) -> Self {
        let (decision_seq, session_epoch, seq_start, seq_end) = decision_range;
        Self {
            pair_id: pair_id.to_owned(),
            kind,
            decision_seq,
            session_epoch,
            seq_start,
            seq_end,
            first_leg,
            first_leg_passive,
            decision_ms,
            first_book_source_ms: first_book.source_ms,
            first_book_receipt_ms: first_book.receipt_ms,
            first_eff_receipt_ms,
            second_book_source_ms: second_book.source_ms,
            second_book_receipt_ms: second_book.receipt_ms,
            second_eff_receipt_ms,
            first_levels: levels[0],
            second_levels: levels[1],
            leg2_visible_qty,
            leg2_coverage_ratio,
            exec_started,
            leg1_dispatch_ms: decision_ms,
            leg1_done_ms: None,
            leg2_dispatch_ms: None,
            leg2_done_ms: None,
            unwind_dispatch_ms: None,
            unwind_done_ms: None,
            leg2_reprice_receipt_ms: None,
            first_filled: Decimal::ZERO,
            second_filled: Decimal::ZERO,
            orphan_unwound: Decimal::ZERO,
            residual: Decimal::ZERO,
            terminal_status: "aborted_early",
        }
    }

    pub(super) fn set_seq_end(&mut self, seq_end: u64) {
        self.seq_end = seq_end;
    }

    pub(super) fn mark_terminal(&mut self, status: &'static str, seq_end: u64, residual: Decimal) {
        self.terminal_status = status;
        self.seq_end = seq_end;
        self.residual = residual;
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_leg_clocks(
        &self,
        kind: &'static str,
        first_leg: LegRole,
        first_leg_passive: bool,
        decision_ms: u64,
        books: (&NormalizedLegBook, u64, &NormalizedLegBook, u64),
        levels: [usize; 2],
        leg2_visible_qty: Decimal,
        leg2_coverage_ratio: f64,
        exec_started: std::time::Instant,
    ) -> LegClocksGuard {
        LegClocksGuard::new(
            &self.cfg.pair_id,
            kind,
            self.decision_range(),
            first_leg,
            first_leg_passive,
            decision_ms,
            books.0,
            books.1,
            books.2,
            books.3,
            levels,
            leg2_visible_qty,
            leg2_coverage_ratio,
            exec_started,
        )
    }
}

impl Drop for LegClocksGuard {
    fn drop(&mut self) {
        let exec_ms = u64::try_from(self.exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let leg1_elapsed_ms = self
            .leg1_done_ms
            .map(|d| d.saturating_sub(self.leg1_dispatch_ms));
        let leg2_elapsed_ms = self
            .leg2_dispatch_ms
            .zip(self.leg2_done_ms)
            .map(|(s, d)| d.saturating_sub(s));
        let leg1_to_leg2_gap_ms = self
            .leg1_done_ms
            .zip(self.leg2_dispatch_ms)
            .map(|(l1, l2)| l2.saturating_sub(l1));
        tracing::info!(
            pair_id = %self.pair_id,
            kind = self.kind,
            terminal_status = self.terminal_status,
            decision_seq = self.decision_seq,
            session_epoch = self.session_epoch,
            seq_start = self.seq_start,
            seq_end = self.seq_end,
            first_leg = self.first_leg.as_str(),
            first_leg_passive = self.first_leg_passive,
            decision_ms = self.decision_ms,
            leg1_dispatch_ms = self.leg1_dispatch_ms,
            leg1_done_ms = self.leg1_done_ms,
            leg1_elapsed_ms,
            leg2_dispatch_ms = self.leg2_dispatch_ms,
            leg2_done_ms = self.leg2_done_ms,
            leg2_elapsed_ms,
            leg1_to_leg2_gap_ms,
            unwind_dispatch_ms = self.unwind_dispatch_ms,
            unwind_done_ms = self.unwind_done_ms,
            first_book_source_ms = self.first_book_source_ms,
            first_book_receipt_ms = self.first_book_receipt_ms,
            first_eff_receipt_ms = self.first_eff_receipt_ms,
            second_book_source_ms = self.second_book_source_ms,
            second_book_receipt_ms = self.second_book_receipt_ms,
            second_eff_receipt_ms = self.second_eff_receipt_ms,
            leg2_reprice_receipt_ms = self.leg2_reprice_receipt_ms,
            first_levels = self.first_levels,
            second_levels = self.second_levels,
            first_depth_mode = depth_mode_label(self.first_levels),
            second_depth_mode = depth_mode_label(self.second_levels),
            leg2_visible_qty = %self.leg2_visible_qty,
            leg2_coverage_ratio = (self.leg2_coverage_ratio * 100.0).round() / 100.0,
            first_filled = %self.first_filled,
            second_filled = %self.second_filled,
            orphan_unwound = %self.orphan_unwound,
            residual = %self.residual,
            exec_ms,
            "pair_basis_leg_clocks"
        );
    }
}

#[derive(Default)]
pub(in crate::strategy::pair_basis) struct RouteTrace {
    pub live_calendar: bool,
    pub candidate: Option<Candidate>,
    start: u64,
    sent: Option<&'static str>,
    deferred: Option<(u64, u64)>,
    warned_calendar: bool,
}
impl RouteTrace {
    pub fn begin(&mut self, start: u64, live: bool) {
        self.start = start;
        self.live_calendar = live;
        self.candidate = None;
        self.sent = None;
    }
    pub fn note_submission(&mut self, tif: OrderTimeInForce) {
        self.sent.get_or_insert(match tif {
            OrderTimeInForce::Ioc => "ioc",
            OrderTimeInForce::PostOnly => "post_only",
            OrderTimeInForce::Gtc => "gtc",
        });
    }
    pub fn note_deferral(&mut self, now: u64, hold_ms: u64, pair_id: &str) {
        if let Some((_, n)) = &mut self.deferred {
            *n = n.saturating_add(1);
            return;
        }
        self.deferred = Some((now, 1));
        tracing::info!(
            pair_id,
            hold_ms,
            decision_ms = now,
            "pair_basis_exit_deferral_start"
        );
    }
    #[cfg(test)]
    pub fn deferred_checks(&self) -> Option<u64> {
        self.deferred.map(|(_, n)| n)
    }
    pub fn end_deferral(&mut self, now: u64, pair_id: &str, reason: &str) {
        if let Some((start, rechecks)) = self.deferred.take() {
            tracing::info!(
                pair_id,
                reason,
                rechecks,
                duration_ms = now.saturating_sub(start),
                decision_ms = now,
                "pair_basis_exit_deferral_end"
            );
        }
    }
}
impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Exclusive end. Failed prechecks can consume a sequence number without submitting.
    pub(crate) fn decision_range(&self) -> (u64, u16, u64, u64) {
        (
            self.metrics.ticks,
            self.journal.as_ref().map_or(1, |j| j.session_epoch()),
            self.route.start,
            self.seq_counter + 1,
        )
    }
    pub(in super::super) fn log_route(&mut self, out: &anyhow::Result<PairStepOutcome>) {
        let Some(c) = self.route.candidate.as_ref() else {
            return;
        };
        if c.calendar.source == "unknown" && !self.route.warned_calendar {
            self.route.warned_calendar = true;
            tracing::warn!("equity route outside actual calendar coverage");
        }
        let (decision_seq, session_epoch, seq_start, seq_end) = self.decision_range();
        let outcome = match out {
            Ok(PairStepOutcome::PairedExecuted { .. }) => "executed",
            Ok(PairStepOutcome::ShadowSignal { .. }) => "shadow",
            Ok(PairStepOutcome::Hold { .. }) => "hold",
            Ok(PairStepOutcome::HaltedRisk { .. }) => "halted",
            Ok(PairStepOutcome::HaltedUncertain { .. }) => "uncertain",
            Ok(PairStepOutcome::SingleLegReduced { .. }) => "reduced",
            Err(_) => "error",
        };
        tracing::info!(pair_id=%self.cfg.pair_id,decision_seq,session_epoch,seq_start,seq_end,
            decision_ms=c.now_ms,kind=c.kind,first_leg=c.first_leg.as_str(),
            qty=%c.quantity,effective_qty=%c.effective_quantity,
            leg2_visible_qty=%c.leg2_visible_qty,
            leg2_coverage_ratio=(c.leg2_coverage_ratio*100.0).round()/100.0,
            first_book_age_ms=c.book_ages_ms[0],second_book_age_ms=c.book_ages_ms[1],
            timed_out=c.timed_out,bypass=c.bypass,
            session_regime=if c.calendar.source=="unknown" {"unknown"} else {regime_label(c.calendar.regime)},
            nominal_regime=regime_label(c.calendar.nominal),
            calendar=c.calendar.source,eligible=c.eligible,planned_route=c.plan.unwrap_or("none"),
            actual_route=self.route.sent.unwrap_or("none"),reason=c.reason,outcome,
            first_levels=c.levels[0],second_levels=c.levels[1],
            first_depth_mode=depth_mode_label(c.levels[0]),
            second_depth_mode=depth_mode_label(c.levels[1]),
            "pair_basis_route_decision");
    }
}

use super::{leg2::ForeseeablePairArgs, metrics};
use crate::strategy::{basis_core::NormalizedLegBook, pair_basis::PairLimitContext};
pub(super) struct PairPlan<'a> {
    pub(super) first_buy: bool,
    pub(super) first_step: Decimal,
    pub(super) second_buy: bool,
    pub(super) second_px: Decimal,
    pub(super) second_step: Decimal,
    pub(super) first_book: &'a NormalizedLegBook,
    pub(super) second_book: &'a NormalizedLegBook,
    pub(super) first_eff_receipt_ms: u64,
    pub(super) second_eff_receipt_ms: u64,
    pub(super) first_levels: usize,
    pub(super) second_levels: usize,
    pub(super) second_visible_qty: Decimal,
    pub(super) leg2_coverage_ratio: f64,
    pub(super) effective_exit_bp: f64,
    pub(super) passive_eligible: bool,
    pub(super) bypass: bool,
    pub(super) reason: &'static str,
    pub(super) resolved: Option<(Decimal, Decimal, bool)>,
}

impl PairPlan<'_> {
    pub(super) fn effective_receipt_pair(&self) -> (u64, u64) {
        (
            if self.first_eff_receipt_ms > 0 {
                self.first_eff_receipt_ms
            } else {
                self.first_book.receipt_ms
            },
            if self.second_eff_receipt_ms > 0 {
                self.second_eff_receipt_ms
            } else {
                self.second_book.receipt_ms
            },
        )
    }

    pub(super) fn to_candidate(
        &self,
        now_ms: u64,
        kind: &'static str,
        first_leg: LegRole,
        calendar: Calendar,
        qty: Decimal,
        timed_out: bool,
    ) -> Candidate {
        let (first_rx, second_rx) = self.effective_receipt_pair();
        Candidate {
            now_ms,
            kind,
            first_leg,
            calendar,
            reason: self.reason,
            eligible: self.passive_eligible,
            timed_out,
            bypass: self.bypass,
            plan: self
                .resolved
                .map(|(_, _, passive)| if passive { "post_only" } else { "ioc" }),
            quantity: qty,
            effective_quantity: self.resolved.map_or(Decimal::ZERO, |(q, _, _)| q),
            leg2_visible_qty: self.second_visible_qty,
            leg2_coverage_ratio: self.leg2_coverage_ratio,
            book_ages_ms: [
                now_ms.saturating_sub(first_rx),
                now_ms.saturating_sub(second_rx),
            ],
            levels: [self.first_levels, self.second_levels],
        }
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_pair<'a>(
        &self,
        first_leg: LegRole,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_native_limit: Decimal,
        hedge_native_limit: Decimal,
        reduce_only: bool,
        timed_out: bool,
        primary_price_scale: Decimal,
        primary_book: &'a NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &'a NormalizedLegBook,
        admission: metrics::BookAdmission,
        now_ms: u64,
        regime: SessionRegime,
    ) -> PairPlan<'a> {
        let effective_exit_bp = if reduce_only && !timed_out {
            self.core.last_eff_exit_bp()
        } else {
            self.effective_exit_bp(now_ms)
        };
        let passive_floor = effective_exit_bp - self.cfg.passive_exit_cancel_edge_floor_bps;
        let context = PairLimitContext {
            first_leg,
            direction_primary_buy,
            reduce_only,
            timed_out,
            effective_exit_bp,
            eval_primary,
            hedge_book,
            primary_price_scale,
            primary_native_limit,
            hedge_native_limit,
        };
        let bounded_entry = !reduce_only && self.cfg.leg1_edge_bounded_min_net_bps.is_some();
        let limits = if bounded_entry {
            self.cfg.bounded_entry_limits(context, |leg, px, buy| {
                self.quantize_leg_limit_price(leg, px, buy)
            })
        } else {
            Some(self.cfg.bound_pair_limits(context))
        };
        // Keep the original prices solely for diagnostics when the floor rejects the plan.
        let (primary_limit_px, hedge_limit_px) =
            limits.unwrap_or((primary_native_limit, hedge_native_limit));
        let (
            first_buy,
            first_px,
            first_step,
            second_buy,
            second_px,
            second_step,
            first_book,
            second_book,
        ) = match first_leg {
            LegRole::Primary => (
                direction_primary_buy,
                primary_limit_px,
                self.cfg.primary.step_size,
                !direction_primary_buy,
                hedge_limit_px,
                self.cfg.hedge.step_size,
                primary_book,
                hedge_book,
            ),
            LegRole::Hedge => (
                !direction_primary_buy,
                hedge_limit_px,
                self.cfg.hedge.step_size,
                direction_primary_buy,
                primary_limit_px,
                self.cfg.primary.step_size,
                hedge_book,
                primary_book,
            ),
        };
        let force_ioc_reason = self.core_voluntary_force_ioc_reason(reduce_only, timed_out);
        let passive_eligible = force_ioc_reason.is_none()
            && metrics::is_passive_leg1_exit_eligible(&self.cfg, reduce_only, timed_out, regime);
        let passive_eval = metrics::PassiveExitEval {
            first_leg,
            first_buy,
            reduce_only,
            timed_out,
            qty,
            primary_book,
            hedge_book,
            primary_limit_px,
            hedge_limit_px,
            primary_price_scale,
        };
        let use_passive_first_leg = passive_eligible
            && metrics::should_use_passive_leg1_exit_at_latency(
                &self.cfg,
                passive_eval,
                regime,
                self.observed_arrival_ms(),
            );
        let arrival_latency_gated = use_passive_first_leg
            && metrics::is_passive_exit_arrival_latency_gated(
                &self.cfg,
                passive_eval,
                regime,
                self.observed_arrival_ms(),
            );
        let second_leg = first_leg.other();
        let (first_eff_receipt_ms, second_eff_receipt_ms) = match first_leg {
            LegRole::Primary => (
                admission.primary_effective_receipt_ms.unwrap_or(0),
                admission.hedge_effective_receipt_ms.unwrap_or(0),
            ),
            LegRole::Hedge => (
                admission.hedge_effective_receipt_ms.unwrap_or(0),
                admission.primary_effective_receipt_ms.unwrap_or(0),
            ),
        };
        let first_levels = if first_buy {
            first_book.asks.len()
        } else {
            first_book.bids.len()
        };
        let second_levels = if second_buy {
            second_book.asks.len()
        } else {
            second_book.bids.len()
        };
        let second_visible_qty = self
            .quantize_leg_limit_price(second_leg, second_px, second_buy)
            .map_or(Decimal::ZERO, |wire_px| {
                second_book.visible_size_within_limit(second_buy, wire_px)
            });
        let (sizing_primary, sizing_hedge) = if bounded_entry {
            (primary_limit_px, hedge_limit_px)
        } else {
            (primary_native_limit, hedge_native_limit)
        };
        let eval_primary_limit = sizing_primary * primary_price_scale;
        let mut plan_qty = qty;
        let mut leg2_block_reason: Option<&'static str> = None;
        if !reduce_only && self.cfg.leg2_liquidity_guard.enabled {
            let guard = self.cfg.leg2_liquidity_guard;
            let is_equity_pair = self.cfg.primary.asset_class.eq_ignore_ascii_case("equity")
                || self.cfg.hedge.asset_class.eq_ignore_ascii_case("equity");
            if is_equity_pair
                && super::super::leg2_guard::is_in_rth_open_blackout(
                    now_ms,
                    guard.rth_open_blackout_ms,
                )
            {
                leg2_block_reason = Some("rth_open_blackout");
            } else if self.leg2_jump_tracker.exceeds_bps(
                now_ms,
                guard.jump_window_ms,
                guard.max_leg2_abs_move_bps,
            ) {
                leg2_block_reason = Some("leg2_jump_velocity");
            } else if let Some(stale) = super::super::leg2_guard::leg2_entry_staleness_block(
                &guard,
                now_ms,
                second_eff_receipt_ms,
                second_book.source_ms,
                self.cfg.max_venue_clock_skew_ms,
            ) {
                leg2_block_reason = Some(stale);
            } else if let Some(req_ratio) = guard.effective_coverage_ratio(second_levels) {
                let ratio_dec = Decimal::from_f64_retain(req_ratio);
                let safe_qty = ratio_dec
                    .filter(|r| *r >= Decimal::ONE)
                    .and_then(|r| {
                        let raw_safe = second_visible_qty.checked_div(r)?;
                        if raw_safe <= Decimal::ZERO {
                            return Some(Decimal::ZERO);
                        }
                        let mut q = quantize_shared_step_qty(
                            raw_safe,
                            self.cfg.primary.step_size,
                            self.cfg.hedge.step_size,
                        )
                        .ok()?;
                        // Ensure exact conservative coverage (`q * r <= second_visible_qty`)
                        // even under repeating Decimal division (e.g. `1 / 3`).
                        if q > Decimal::ZERO
                            && q.checked_mul(r)
                                .is_none_or(|need| need > second_visible_qty)
                        {
                            let step = shared_step_lcm(
                                self.cfg.primary.step_size,
                                self.cfg.hedge.step_size,
                            )
                            .ok()?;
                            q = (q - step).max(Decimal::ZERO);
                        }
                        Some(q)
                    })
                    .unwrap_or(Decimal::ZERO);
                if safe_qty <= self.dust_qty {
                    leg2_block_reason = Some("thin_leg2_entry_book");
                } else {
                    let cand_qty = plan_qty.min(safe_qty);
                    if cand_qty < qty
                        && !self.core.entry_qty_ok(
                            cand_qty,
                            (eval_primary, hedge_book),
                            direction_primary_buy,
                            (eval_primary_limit, sizing_hedge),
                        )
                    {
                        leg2_block_reason = Some("thin_leg2_entry_book");
                    } else {
                        plan_qty = cand_qty;
                    }
                }
            } else {
                leg2_block_reason = Some("leg2_l1_only_blocked");
            }
        }
        let mk_args = |wire_px: Decimal| ForeseeablePairArgs {
            first_leg,
            first_buy,
            second_buy,
            qty: plan_qty,
            first_wire_px: wire_px,
            second_px,
            first_book,
            second_book,
            reduce_only,
            primary_price_scale,
        };
        let try_resolve = |wire_px: Decimal| {
            self.resolve_feasible_pair_qty(
                mk_args(wire_px),
                direction_primary_buy,
                eval_primary,
                hedge_book,
                eval_primary_limit,
                sizing_hedge,
            )
        };
        let passive_px = use_passive_first_leg
            .then(|| {
                self.passive_leg1_wire_price(
                    first_leg,
                    first_buy,
                    first_book,
                    second_book,
                    primary_price_scale,
                    effective_exit_bp,
                )
            })
            .flatten();
        let ioc_px = if bounded_entry {
            // The two wire prices have already been quantized and checked together.
            limits.map(|_| first_px)
        } else {
            self.quantize_leg_limit_price(first_leg, first_px, first_buy)
        };
        let passive_ok = |px: Decimal, q: Decimal| {
            super::entry::passive_exit_plan_allows(
                second_book,
                first_leg,
                primary_price_scale,
                first_buy,
                px,
                q,
                passive_floor,
            )
        };
        let resolved = if limits.is_none() || leg2_block_reason.is_some() {
            None
        } else if let Some(px) = passive_px
            && self.foreseeable_pair_legs_feasible(mk_args(px))
            && passive_ok(px, plan_qty)
        {
            Some((plan_qty, px, true))
        } else if let Some(px) = ioc_px
            && self.foreseeable_pair_legs_feasible(mk_args(px))
        {
            Some((plan_qty, px, false))
        } else if let Some(px) = passive_px
            && let Some(q) = try_resolve(px).filter(|&q| passive_ok(px, q))
        {
            Some((q, px, true))
        } else if let Some(px) = ioc_px
            && let Some(q) = try_resolve(px)
        {
            Some((q, px, false))
        } else {
            None
        };
        let cov_denom = resolved.map_or(plan_qty, |(q, _, _)| q);
        let leg2_coverage_ratio = (cov_denom > Decimal::ZERO)
            .then(|| second_visible_qty.checked_div(cov_denom)?.to_f64())
            .flatten()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let reason = super::entry::classify_pair_plan_reason(
            limits.is_none(),
            leg2_block_reason,
            resolved,
            reduce_only,
            timed_out,
            force_ioc_reason,
            self.cfg.passive_exit_wait_ms,
            passive_eligible,
            use_passive_first_leg,
            arrival_latency_gated,
        );
        PairPlan {
            first_buy,
            first_step,
            second_buy,
            second_px,
            second_step,
            first_book,
            second_book,
            first_eff_receipt_ms,
            second_eff_receipt_ms,
            first_levels,
            second_levels,
            second_visible_qty,
            leg2_coverage_ratio,
            effective_exit_bp,
            passive_eligible,
            bypass: passive_eligible && !use_passive_first_leg,
            reason,
            resolved,
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_leg2_guard_tests.rs"]
mod leg2_guard_audit_tests;
