//! Paired two-leg Leg-1 dispatch for [`super::PairBasisCoordinator`].
//!
//! Leg-2 hedging, orphan unwind, VWAP backfill, and cash accounting live in
//! [`super::paired_finish`] so both blocking and non-blocking passive supervision
//! execute the exact same completion path.

use super::paired_finish::PairedFinishCtx;
use super::route::PairPlan;
use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderReq, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::passive::PassivePreDispatch;
use crate::strategy::pair_basis::passive::nonblocking::{ActivePassiveExit, PendingPassiveExit};
use crate::strategy::pair_basis::{FxQuote, FxScaleTriple, PairStepOutcome};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(super) fn record_leg2_jump_sample(
        &mut self,
        now_ms: u64,
        raw_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
    ) {
        if !(self.cfg.leg2_liquidity_guard.enabled
            && self.cfg.leg2_liquidity_guard.max_leg2_abs_move_bps > 0.0
            && self.cfg.leg2_liquidity_guard.jump_window_ms > 0)
        {
            return;
        }
        let leg2_sample = match self.resolved_first_leg().other() {
            LegRole::Primary => {
                let trusted = matches!(
                    admission.primary_order,
                    metrics::LegQuoteOrder::Fresh { .. }
                        | metrics::LegQuoteOrder::SameSourceDuplicate { .. }
                ) && self
                    .core
                    .config()
                    .primary_book_problem(now_ms, raw_primary)
                    .is_none();
                trusted.then_some(raw_primary)
            }
            LegRole::Hedge => {
                let trusted = !admission.hedge_quote_blocked
                    && self
                        .core
                        .config()
                        .hedge_book_problem(now_ms, hedge_book)
                        .is_none();
                trusted.then_some(hedge_book)
            }
        };
        if let Some(b) = leg2_sample
            && let (Some(bid), Some(ask)) = (b.bid_px.to_f64(), b.ask_px.to_f64())
            && bid.is_finite()
            && ask.is_finite()
            && ask > 0.0
        {
            self.leg2_jump_tracker.record(
                now_ms,
                0.5 * (bid + ask),
                self.cfg.leg2_liquidity_guard.jump_window_ms,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_confirmed_deltas(
        &mut self,
        first_leg: LegRole,
        first_buy: bool,
        net_first: Decimal,
        second_buy: bool,
        second_filled: Decimal,
        primary_rx_ms: u64,
        hedge_rx_ms: u64,
        now_ms: u64,
    ) {
        let first_signed = if first_buy { net_first } else { -net_first };
        let second_signed = if second_buy {
            second_filled
        } else {
            -second_filled
        };
        let (dp, dh) = match first_leg {
            LegRole::Primary => (first_signed, second_signed),
            LegRole::Hedge => (second_signed, first_signed),
        };
        let p_rx = primary_rx_ms.max(self.book_order.primary_quote.max_receipt_ms);
        let h_rx = hedge_rx_ms.max(self.book_order.hedge_quote.max_receipt_ms);
        self.core.reconcile_positions(
            self.core.inv_primary() + dp,
            self.core.inv_hedge() + dh,
            p_rx,
            h_rx,
            now_ms,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_paired_order<'a>(
        &mut self,
        kind: &'static str,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_native_limit: Decimal,
        hedge_native_limit: Decimal,
        reduce_only: bool,
        timed_out: bool,
        shadow_edges: Option<(f64, f64)>,
        fx_scales: FxScaleTriple,
        decision_fx: Option<FxQuote>,
        primary_book: &NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
        decision_ms: (u64, u64),
        regime: SessionRegime,
        clock: &impl Clock,
        mut entry: Option<super::entry::Guard<'a>>,
        mut live_fx_sample: Option<&mut super::entry::Sample<'a>>,
    ) -> Result<PairStepOutcome> {
        let (now_ms, sample_decision_now_ms) = decision_ms;
        let primary_price_scale = fx_scales.for_primary_side(direction_primary_buy);
        let first_leg = self.resolved_first_leg();
        let second_leg = first_leg.other();
        let (first_order, second_order) = match first_leg {
            LegRole::Primary => (admission.primary_order, admission.hedge_order),
            LegRole::Hedge => (admission.hedge_order, admission.primary_order),
        };
        let decision = super::route::exit_calendar(
            &self.cfg,
            now_ms,
            regime,
            reduce_only && self.route.live_calendar,
        );
        let plan = self.plan_pair(
            first_leg,
            direction_primary_buy,
            qty,
            primary_native_limit,
            hedge_native_limit,
            reduce_only,
            timed_out,
            primary_price_scale,
            primary_book,
            eval_primary,
            hedge_book,
            admission,
            now_ms,
            decision.regime,
        );
        self.route.candidate =
            Some(plan.to_candidate(now_ms, kind, first_leg, decision, qty, timed_out));
        let (first_age_rx, second_age_rx) = plan.effective_receipt_pair();
        let PairPlan {
            first_buy,
            first_step,
            second_buy,
            second_px,
            second_step,
            first_book,
            second_book,
            first_levels,
            second_levels,
            second_visible_qty,
            leg2_coverage_ratio,
            effective_exit_bp,
            passive_eligible,
            reason,
            resolved,
            ..
        } = plan;
        let Some((effective_qty, effective_first_wire_px, use_passive_first_leg)) = resolved else {
            self.core.reset_persist();
            if !reduce_only && reason == "entry_net_edge_floor" {
                self.core.clear_undispatched_in_flight();
                return Ok(PairStepOutcome::Hold {
                    reason: reason.to_owned(),
                });
            }
            if self.cfg.dry_run {
                if reduce_only {
                    self.core.rollback_undispatched_voluntary_exit_override();
                    self.clear_in_flight_no_fill(now_ms);
                } else {
                    self.core.clear_undispatched_in_flight();
                    if super::super::leg2_guard::is_leg2_guard_block_reason(reason) {
                        self.metrics.leg2_liquidity_blocks += 1;
                    }
                }
                let hold_reason = if !reduce_only
                    && super::super::leg2_guard::is_leg2_guard_block_reason(reason)
                {
                    reason.to_owned()
                } else {
                    "pair_order_unfeasible_under_venue_limits".to_owned()
                };
                return Ok(PairStepOutcome::Hold {
                    reason: hold_reason,
                });
            }
            if reduce_only {
                self.core.rollback_undispatched_voluntary_exit_override();
                self.clear_in_flight_no_fill(now_ms);
                self.core
                    .mark_paired_exit_venue_unfeasible(now_ms, qty, eval_primary, hedge_book);
            } else {
                self.core.clear_undispatched_in_flight();
                if super::super::leg2_guard::is_leg2_guard_block_reason(reason) {
                    self.metrics.leg2_liquidity_blocks += 1;
                    return Ok(PairStepOutcome::Hold {
                        reason: reason.to_owned(),
                    });
                }
            }
            return Ok(self.hold_or_forced_exit_halt(
                reduce_only,
                now_ms,
                "pair_order_unfeasible_under_venue_limits".to_owned(),
            ));
        };
        if self.cfg.dry_run {
            if reduce_only {
                self.clear_in_flight_no_fill(now_ms);
            } else {
                self.core.clear_undispatched_in_flight();
            }
            return Ok(PairStepOutcome::ShadowSignal {
                action_kind: if reduce_only {
                    "exit_pair_ioc"
                } else {
                    "enter_pair_ioc"
                },
                raw_edge_bp: shadow_edges.map(|(raw, _)| raw),
                req_edge_bp: shadow_edges.map(|(_, req)| req),
                qty: Some(effective_qty),
            });
        }
        self.record_passive_exit_route(passive_eligible, use_passive_first_leg, reason);

        let exec_started = std::time::Instant::now();
        let clocks = self.start_leg_clocks(
            kind,
            first_leg,
            use_passive_first_leg,
            now_ms,
            (first_book, first_age_rx, second_book, second_age_rx),
            [first_levels, second_levels],
            second_visible_qty,
            leg2_coverage_ratio,
            exec_started,
        );
        let start_mono_ns = clock.now_monotonic_ns().0;
        let sample_now = || {
            let elapsed = clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) / 1_000_000;
            clock.now_unix_ms().max(now_ms.saturating_add(elapsed))
        };
        let mut finish_ctx = PairedFinishCtx {
            kind,
            first_leg,
            second_leg,
            first_buy,
            first_step,
            second_buy,
            second_px,
            second_step,
            reduce_only,
            use_passive_first_leg,
            primary_price_scale,
            decision_fx,
            primary_book: primary_book.clone(),
            hedge_book: hedge_book.clone(),
            first_book: first_book.clone(),
            second_book: second_book.clone(),
            first_order,
            second_order,
            now_ms,
            exec_started,
            clocks,
        };

        let second_wire_px = self
            .quantize_leg_limit_price(second_leg, second_px, second_buy)
            .filter(|&px| {
                if second_buy {
                    px >= second_book.ask_px
                } else {
                    px <= second_book.bid_px
                }
            })
            .or_else(|| {
                reduce_only
                    .then(|| {
                        crate::strategy::pair_basis::protective_unwind_price(
                            second_book,
                            second_buy,
                            self.cfg.orphan_unwind_slippage_bps,
                        )
                        .ok()
                        .and_then(|px| self.quantize_leg_limit_price(second_leg, px, second_buy))
                    })
                    .flatten()
            })
            .unwrap_or(second_px);
        let voluntary_exit_plan =
            (reduce_only && !timed_out).then(|| super::entry::ExitDispatchPlan {
                first_leg,
                first_buy,
                first_wire_px: effective_first_wire_px,
                second_buy,
                second_wire_px,
                qty: effective_qty,
                direction_primary_buy,
                use_passive_first_leg,
                core_exit_bp: self.core.last_eff_exit_bp(),
                passive_threshold_bp: effective_exit_bp
                    - self.cfg.passive_exit_cancel_edge_floor_bps,
            });

        if use_passive_first_leg && self.cfg.non_blocking_passive_supervision {
            let mut exit_guard = voluntary_exit_plan.map(|exit_plan| super::entry::ExitGuard {
                decision_now_ms: now_ms,
                sample_decision_now_ms,
                sample: live_fx_sample.as_deref_mut(),
                raw_primary: primary_book,
                primary: eval_primary,
                hedge: hedge_book,
                decision_fx_scales: fx_scales,
                plan: exit_plan,
                out_primary_price_scale: &mut finish_ctx.primary_price_scale,
                out_decision_fx: &mut finish_ctx.decision_fx,
            });
            let gate = match exit_guard.as_mut() {
                Some(g) => super::entry::DispatchGate::VoluntaryExit(g),
                None => super::entry::DispatchGate::None,
            };
            let initial_res = self
                .dispatch_leg(
                    first_leg,
                    OrderPurpose::PassiveExit,
                    first_buy,
                    effective_qty,
                    effective_first_wire_px,
                    OrderTimeInForce::PostOnly,
                    reduce_only,
                    now_ms,
                    gate,
                )
                .await;
            if let Ok(ref initial) = initial_res
                && initial.status == VenueOrderStatus::Resting
            {
                let (has_fast_term, has_fast_book) = match first_leg {
                    LegRole::Primary => (
                        self.primary.has_fast_terminal_feed(),
                        self.hedge.has_fast_book_feed(),
                    ),
                    LegRole::Hedge => (
                        self.hedge.has_fast_terminal_feed(),
                        self.primary.has_fast_book_feed(),
                    ),
                };
                let req = VenueOrderReq {
                    client_order_id: initial.client_order_id.clone(),
                    is_buy: first_buy,
                    qty: effective_qty,
                    limit_price: effective_first_wire_px,
                    tif: OrderTimeInForce::PostOnly,
                    reduce_only,
                };
                let active = ActivePassiveExit::new(
                    req,
                    initial.clone(),
                    first_leg,
                    finish_ctx.primary_price_scale,
                    self.cfg.passive_exit_wait_ms,
                    effective_exit_bp,
                    self.cfg.passive_exit_cancel_edge_floor_bps,
                    std::time::Instant::now(),
                    has_fast_term,
                )
                .with_supervision_options(
                    has_fast_book,
                    self.passive_reconcile_at
                        .map(tokio::time::Instant::into_std),
                );
                self.active_passive_exit = Some(Box::new(PendingPassiveExit {
                    active,
                    finish_ctx,
                    start_mono_ns,
                    had_initial_order_id: initial.exchange_order_id.is_some(),
                    last_supervised: None,
                    route_candidate: self.route.candidate.clone(),
                    preempted_for_imminent_funding: false,
                    preempted_for_cap_rotation: false,
                }));
                return Ok(PairStepOutcome::Hold {
                    reason: "passive_exit_resting".to_owned(),
                });
            }
            return self
                .finish_paired_after_leg1(
                    finish_ctx,
                    initial_res,
                    None,
                    &sample_now,
                    live_fx_sample,
                )
                .await;
        }

        let (leg1_res, supervised_second, passive_end_ms, imminent_preempted) =
            if use_passive_first_leg {
                let pre_dispatch = voluntary_exit_plan.map(|plan| PassivePreDispatch {
                    plan,
                    sample_decision_now_ms,
                    raw_primary: primary_book,
                    eval_primary,
                    hedge: hedge_book,
                    fx_scales,
                });
                match self
                    .dispatch_passive_leg1_exit(
                        first_leg,
                        first_buy,
                        effective_qty,
                        effective_first_wire_px,
                        reduce_only,
                        effective_exit_bp,
                        now_ms,
                        &sample_now,
                        live_fx_sample.as_deref_mut(),
                        pre_dispatch,
                        &mut finish_ctx.primary_price_scale,
                        &mut finish_ctx.decision_fx,
                    )
                    .await
                {
                    Ok((res, sup, end_ms, preempted)) => (Ok(res), sup, end_ms, preempted),
                    Err(err) => (Err(err), None, now_ms, false),
                }
            } else {
                let purpose = if reduce_only {
                    OrderPurpose::Exit
                } else {
                    OrderPurpose::Entry
                };
                if let Some(gate) = entry.as_mut() {
                    let decision_combined_spread_bps =
                        super::entry::combined_spread_bps(eval_primary, hedge_book).unwrap_or(0.0);
                    let req_edge_bp = shadow_edges.map_or(0.0, |(_, req)| req);
                    gate.set_dispatch_plan(super::entry::EntryDispatchPlan {
                        first_leg,
                        first_buy,
                        first_wire_px: effective_first_wire_px,
                        second_buy,
                        second_wire_px,
                        qty: effective_qty,
                        req_edge_bp,
                        decision_combined_spread_bps,
                    });
                }
                let mut exit_guard = if entry.is_none() {
                    voluntary_exit_plan.map(|exit_plan| super::entry::ExitGuard {
                        decision_now_ms: now_ms,
                        sample_decision_now_ms,
                        sample: live_fx_sample.as_deref_mut(),
                        raw_primary: primary_book,
                        primary: eval_primary,
                        hedge: hedge_book,
                        decision_fx_scales: fx_scales,
                        plan: exit_plan,
                        out_primary_price_scale: &mut finish_ctx.primary_price_scale,
                        out_decision_fx: &mut finish_ctx.decision_fx,
                    })
                } else {
                    None
                };
                let gate = if let Some(entry_gate) = entry.as_mut() {
                    super::entry::DispatchGate::Entry(entry_gate)
                } else if let Some(eg) = exit_guard.as_mut() {
                    super::entry::DispatchGate::VoluntaryExit(eg)
                } else {
                    super::entry::DispatchGate::None
                };
                let leg1_submit_mono_ns = clock.now_monotonic_ns().0;
                let res = self
                    .dispatch_leg(
                        first_leg,
                        purpose,
                        first_buy,
                        effective_qty,
                        effective_first_wire_px,
                        OrderTimeInForce::Ioc,
                        reduce_only,
                        now_ms,
                        gate,
                    )
                    .await;
                if let Ok(ref fill) = res
                    && super::super::leg2_guard::is_ioc_arrival_result(fill)
                {
                    let ack_ms = self.leg_submit_ack_rtt_ms(first_leg).unwrap_or_else(|| {
                        clock
                            .now_monotonic_ns()
                            .0
                            .saturating_sub(leg1_submit_mono_ns)
                            / 1_000_000
                    });
                    if ack_ms > 0
                        || fill.filled_qty > Decimal::ZERO
                        || fill.exchange_order_id.is_some()
                    {
                        self.record_execution_arrival_rtt_ms(first_leg, ack_ms as f64);
                    }
                }
                (res, None, now_ms, false)
            };
        let post_fx_sample = live_fx_sample.or_else(|| entry.as_mut().map(|g| &mut *g.sample));
        let sample_now = || sample_now().max(passive_end_ms);
        let out = self
            .finish_paired_after_leg1(
                finish_ctx,
                leg1_res,
                supervised_second,
                &sample_now,
                post_fx_sample,
            )
            .await?;
        if imminent_preempted {
            self.metrics.imminent_funding_passive_preempts += 1;
            if matches!(out, PairStepOutcome::Hold { .. }) {
                return Ok(PairStepOutcome::Hold {
                    reason: "alo_imminent_funding_ioc".to_owned(),
                });
            }
        }
        Ok(out)
    }

    pub(super) fn leg_submit_ack_rtt_ms(&self, leg: LegRole) -> Option<u64> {
        match leg {
            LegRole::Primary => self.primary.last_submit_ack_rtt_ms(),
            LegRole::Hedge => self.hedge.last_submit_ack_rtt_ms(),
        }
    }

    pub fn effective_exit_bp_for_regime(&self, now_ms: u64, regime: SessionRegime) -> f64 {
        let hold = self
            .core
            .entry_open_ms()
            .map_or(0, |o| now_ms.saturating_sub(o));
        self.cfg.effective_exit_bp_for_regime(hold, regime)
    }

    pub(super) fn record_hedge_slice_arrival(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        fill: &crate::runtime::venue_port::VenueOrderResult,
        slice_mono_ms: f64,
        wall_fallback_ms: u64,
    ) {
        if matches!(purpose, OrderPurpose::Hedge)
            && super::super::leg2_guard::is_ioc_arrival_result(fill)
        {
            let rtt_ms = if let Some(ack) = self.leg_submit_ack_rtt_ms(leg) {
                ack as f64
            } else if slice_mono_ms.is_finite() && slice_mono_ms >= 1.0 {
                slice_mono_ms
            } else if wall_fallback_ms > 0 {
                wall_fallback_ms as f64
            } else if slice_mono_ms.is_finite() && slice_mono_ms > 0.0 {
                slice_mono_ms
            } else {
                0.0
            };
            if rtt_ms > 0.0 || fill.filled_qty > Decimal::ZERO || fill.exchange_order_id.is_some() {
                self.record_execution_arrival_rtt_ms(leg, rtt_ms);
            }
        }
    }
}
