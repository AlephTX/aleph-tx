//! Paired two-leg and single-leg emergency execution methods for [`super::PairBasisCoordinator`].

use super::cash::{CycleFills, CycleReport};
use super::route::PairPlan;
use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{LegRole, OrderTimeInForce, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::{FxQuote, PairStepOutcome, protective_unwind_price};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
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
    pub(super) async fn execute_paired_order(
        &mut self,
        kind: &'static str,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_native_limit: Decimal,
        hedge_native_limit: Decimal,
        reduce_only: bool,
        timed_out: bool,
        shadow_edges: Option<(f64, f64)>,
        primary_price_scale: Decimal,
        decision_fx: Option<FxQuote>,
        primary_book: &NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
        now_ms: u64,
        regime: SessionRegime,
        clock: &impl Clock,
        entry: Option<super::entry::Guard<'_>>,
    ) -> Result<PairStepOutcome> {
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
        let mut clocks = self.start_leg_clocks(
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
        let (leg1_res, supervised_second, passive_end_ms) = if use_passive_first_leg {
            match self
                .dispatch_passive_leg1_exit(
                    first_leg,
                    first_buy,
                    effective_qty,
                    effective_first_wire_px,
                    reduce_only,
                    primary_price_scale,
                    effective_exit_bp,
                    now_ms,
                    &sample_now,
                )
                .await
            {
                Ok((res, sup, end_ms)) => (Ok(res), sup, end_ms),
                Err(err) => (Err(err), None, now_ms),
            }
        } else {
            let purpose = if reduce_only {
                OrderPurpose::Exit
            } else {
                OrderPurpose::Entry
            };
            (
                self.dispatch_leg(
                    first_leg,
                    purpose,
                    first_buy,
                    effective_qty,
                    effective_first_wire_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    now_ms,
                    entry,
                )
                .await,
                None,
                now_ms,
            )
        };
        let sample_now = || sample_now().max(passive_end_ms);
        let post_leg1_ms = sample_now();
        let mut latest_ms = post_leg1_ms;
        clocks.set_seq_end(self.decision_range().3);
        let leg1 = match leg1_res {
            Ok(res) => {
                clocks.leg1_done_ms = Some(post_leg1_ms);
                let rtt = post_leg1_ms.saturating_sub(clocks.leg1_dispatch_ms);
                if !use_passive_first_leg && (rtt > 0 || res.exchange_order_id.is_some()) {
                    self.record_execution_arrival_ms(rtt as f64);
                }
                res
            }
            Err(err) => {
                if let Some(block) = err.downcast_ref::<super::entry::Blocked>() {
                    self.core.clear_undispatched_in_flight();
                    if super::super::leg2_guard::is_leg2_guard_block_reason(&block.reason) {
                        self.metrics.leg2_liquidity_blocks += 1;
                    }
                    clocks.terminal_status = "entry_blocked";
                    return Ok(PairStepOutcome::Hold {
                        reason: block.reason.clone(),
                    });
                }
                clocks.leg1_done_ms = Some(post_leg1_ms);
                self.clear_in_flight_no_fill(post_leg1_ms);
                if use_passive_first_leg || self.journal.is_some() {
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                }
                clocks.terminal_status = "leg1_dispatch_err";
                return Err(err);
            }
        };
        clocks.first_filled = leg1.filled_qty;
        if leg1.status == VenueOrderStatus::UncertainTimeout {
            self.clear_in_flight_no_fill(post_leg1_ms);
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            clocks.terminal_status = "leg1_uncertain";
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: leg1.client_order_id,
                leg: first_leg,
                reason: leg1.reason.unwrap_or_else(|| "leg1_uncertain".to_owned()),
            });
        }
        if leg1.filled_qty <= Decimal::ZERO {
            self.clear_in_flight_no_fill(post_leg1_ms);
            clocks.terminal_status = "leg1_zero_fill";
            return Ok(self.hold_or_forced_exit_halt(
                reduce_only,
                post_leg1_ms,
                format!("leg1_{}_zero_fill", first_leg.as_str()),
            ));
        }

        let mut rec_primary_rx = metrics::bounded_receipt_ms(primary_book.receipt_ms, now_ms);
        let mut rec_hedge_rx = metrics::bounded_receipt_ms(hedge_book.receipt_ms, now_ms);
        self.book_order.record_traded_book(
            first_leg,
            first_book,
            first_order,
            now_ms,
            &mut rec_primary_rx,
            &mut rec_hedge_rx,
        );
        self.book_order.constrain_hedge_valuation_from_fill(
            self.core.config(),
            first_leg,
            first_book,
            first_order,
            now_ms,
            post_leg1_ms,
            leg1.avg_fill_price,
        );

        let hedge_qty = quantize_step_qty(leg1.filled_qty, second_step).unwrap_or(Decimal::ZERO);
        let mut second_filled = Decimal::ZERO;
        let mut second_avg_px = None;
        let mut second_slices = Vec::new();
        let mut repricing: Option<super::reconcile::ReduceOnlyLeg2Repricing> = None;
        let mut leg2_dispatch_ms = post_leg1_ms;
        if hedge_qty > Decimal::ZERO {
            let leg2_px = if reduce_only {
                let rep = match self
                    .resolve_reduce_only_leg2_repricing(
                        second_leg,
                        second_buy,
                        post_leg1_ms,
                        latest_ms,
                        &sample_now,
                        supervised_second.as_ref(),
                    )
                    .await
                {
                    Ok(rep) => rep,
                    Err(err) => {
                        let fail_ms = sample_now().max(latest_ms);
                        self.apply_confirmed_deltas(
                            first_leg,
                            first_buy,
                            leg1.filled_qty,
                            second_buy,
                            Decimal::ZERO,
                            rec_primary_rx,
                            rec_hedge_rx,
                            fail_ms,
                        );
                        self.halted = true;
                        self.metrics.uncertain_halts += 1;
                        clocks.mark_terminal(
                            "leg2_reprice_err",
                            self.decision_range().3,
                            leg1.filled_qty,
                        );
                        return Err(err);
                    }
                };
                leg2_dispatch_ms = rep.dispatch_ms;
                let px = rep.repriced_px.unwrap_or(second_px);
                repricing = Some(rep);
                px
            } else {
                second_px
            };
            clocks.leg2_dispatch_ms = Some(leg2_dispatch_ms);
            clocks.leg2_reprice_receipt_ms = repricing.as_ref().map(|r| {
                let (tb, _, _, _) = r.selected_book(
                    second_book,
                    second_order,
                    now_ms,
                    supervised_second.as_ref(),
                );
                tb.receipt_ms
            });
            let second_leg_pos = self.leg_position(second_leg);
            let leg2_out = self
                .dispatch_cap_compliant_slices(
                    second_leg,
                    OrderPurpose::Hedge,
                    second_buy,
                    hedge_qty,
                    second_leg_pos,
                    leg2_px,
                    reduce_only,
                    primary_price_scale,
                    leg2_dispatch_ms,
                    &sample_now,
                    "leg2_uncertain",
                )
                .await;
            let (post_leg2_ms, leg2_filled, leg2_avg_px, leg2_slices, leg2_err, halt_out) =
                match leg2_out {
                    Ok(out) => {
                        let (ms, f, px, sl, halt) = out.into_parts_with_slices(second_leg);
                        (ms, f, px, sl, None, halt)
                    }
                    Err((err, filled, avg_px, post_ms)) => {
                        (post_ms, filled, avg_px, Vec::new(), Some(err), None)
                    }
                };
            latest_ms = post_leg2_ms;
            clocks.leg2_done_ms = Some(post_leg2_ms);
            let leg2_rtt = post_leg2_ms.saturating_sub(leg2_dispatch_ms);
            if leg2_err.is_none() && (leg2_rtt > 0 || leg2_filled > Decimal::ZERO) {
                self.record_execution_arrival_ms(leg2_rtt as f64);
            }
            clocks.second_filled = leg2_filled;
            clocks.residual = (leg1.filled_qty - leg2_filled).max(Decimal::ZERO);
            clocks.set_seq_end(self.decision_range().3);
            second_filled = leg2_filled;
            second_avg_px = leg2_avg_px;
            second_slices = leg2_slices;
            if second_filled > Decimal::ZERO {
                let (t_book, t_order, t_obs_ms, t_sup) = repricing.as_ref().map_or(
                    (
                        second_book,
                        second_order,
                        now_ms,
                        supervised_second.as_ref(),
                    ),
                    |r| {
                        r.selected_book(
                            second_book,
                            second_order,
                            now_ms,
                            supervised_second.as_ref(),
                        )
                    },
                );
                self.book_order.record_traded_book(
                    second_leg,
                    t_book,
                    t_order,
                    t_obs_ms,
                    &mut rec_primary_rx,
                    &mut rec_hedge_rx,
                );
                self.constrain_hedge_fill_with_supervised(
                    second_leg,
                    (t_book, t_order, t_obs_ms),
                    t_sup,
                    leg2_dispatch_ms,
                    post_leg2_ms,
                    second_avg_px,
                    &mut rec_primary_rx,
                    &mut rec_hedge_rx,
                );
            }
            if let Some(err) = leg2_err {
                self.apply_confirmed_deltas(
                    first_leg,
                    first_buy,
                    leg1.filled_qty,
                    second_buy,
                    second_filled,
                    rec_primary_rx,
                    rec_hedge_rx,
                    post_leg2_ms,
                );
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                clocks.terminal_status = "leg2_dispatch_err";
                return Err(err);
            }
            if let Some(halt) = halt_out {
                self.apply_confirmed_deltas(
                    first_leg,
                    first_buy,
                    leg1.filled_qty,
                    second_buy,
                    second_filled,
                    rec_primary_rx,
                    rec_hedge_rx,
                    post_leg2_ms,
                );
                self.halted = true;
                if matches!(halt, PairStepOutcome::HaltedUncertain { .. }) {
                    self.metrics.uncertain_halts += 1;
                }
                clocks.terminal_status = "leg2_halt";
                return Ok(halt);
            }
        }

        let mut residual = (leg1.filled_qty - second_filled).max(Decimal::ZERO);
        let mut orphan_unwound = Decimal::ZERO;
        let mut unwind_avg_px = None;
        let mut first_leg_unwound = Decimal::ZERO;
        if residual > self.dust_qty {
            let fetch_ms = sample_now().max(latest_ms);
            // Entry residual: reverse the newly opened `first_leg` (`reduce_only = true`).
            // Exit residual: `first_leg` is already closed, so close the surviving `second_leg`
            // in `second_buy` with `reduce_only = true` instead of sending reduce_only to flat Leg-1.
            let (
                rec_leg,
                rec_is_buy,
                rec_qty,
                rec_leg_pos,
                fallback_book,
                fallback_order,
                fallback_obs_ms,
                sup_fallback,
            ) = if reduce_only {
                let q = quantize_step_qty(residual, second_step).unwrap_or(Decimal::ZERO);
                let live_second_pos = self.leg_position(second_leg)
                    + if second_buy {
                        second_filled
                    } else {
                        -second_filled
                    };
                let (fb_b, fb_o, fb_ms, sup_fb) = repricing.as_ref().map_or(
                    (
                        second_book,
                        second_order,
                        now_ms,
                        supervised_second.as_ref(),
                    ),
                    |r| {
                        r.selected_book(
                            second_book,
                            second_order,
                            now_ms,
                            supervised_second.as_ref(),
                        )
                    },
                );
                (
                    second_leg,
                    second_buy,
                    q,
                    live_second_pos,
                    fb_b,
                    fb_o,
                    fb_ms,
                    sup_fb,
                )
            } else {
                let q = quantize_step_qty(residual, first_step).unwrap_or(Decimal::ZERO);
                let live_first_pos = self.leg_position(first_leg)
                    + if first_buy {
                        leg1.filled_qty
                    } else {
                        -leg1.filled_qty
                    };
                (
                    first_leg,
                    !first_buy,
                    q,
                    live_first_pos,
                    first_book,
                    first_order,
                    now_ms,
                    None,
                )
            };
            if rec_qty > Decimal::ZERO {
                let live_rec_book = self
                    .fetch_fresh_leg_book_for_unwind(rec_leg, fetch_ms)
                    .await;
                let unwind_ms = sample_now().max(fetch_ms);
                let mut unwind_quote_order = None;
                if let Some(ref b) = live_rec_book {
                    let order = match rec_leg {
                        LegRole::Primary => metrics::record_primary_quote(
                            self.core.config(),
                            unwind_ms,
                            b,
                            &mut self.book_order.primary_quote,
                        ),
                        LegRole::Hedge => {
                            let (order, hm) = metrics::record_surviving_hedge_quote(
                                self.core.config(),
                                unwind_ms,
                                b,
                                &mut self.book_order,
                            );
                            if let Some(hm) = hm {
                                self.core.record_hedge_mid_sample(unwind_ms, hm);
                            }
                            order
                        }
                    };
                    unwind_quote_order = Some(order);
                }
                let unwind_book = live_rec_book.as_ref().unwrap_or(fallback_book);
                let unwind_px = match protective_unwind_price(
                    unwind_book,
                    rec_is_buy,
                    self.cfg.orphan_unwind_slippage_bps,
                ) {
                    Ok(px) => px,
                    Err(err) => {
                        self.apply_confirmed_deltas(
                            first_leg,
                            first_buy,
                            leg1.filled_qty,
                            second_buy,
                            second_filled,
                            rec_primary_rx,
                            rec_hedge_rx,
                            unwind_ms,
                        );
                        self.halted = true;
                        self.metrics.uncertain_halts += 1;
                        clocks.mark_terminal("unwind_price_err", self.decision_range().3, residual);
                        return Err(err);
                    }
                };
                let (used_order, used_exec_ms) = match unwind_quote_order {
                    Some(order) => (order, unwind_ms),
                    None => (fallback_order, fallback_obs_ms),
                };
                clocks.unwind_dispatch_ms = Some(unwind_ms);
                let unwind_out = self
                    .dispatch_cap_compliant_slices(
                        rec_leg,
                        OrderPurpose::Unwind,
                        rec_is_buy,
                        rec_qty,
                        rec_leg_pos,
                        unwind_px,
                        true,
                        primary_price_scale,
                        unwind_ms,
                        &sample_now,
                        "unwind_uncertain",
                    )
                    .await;
                let (post_unwind_ms, u_filled, u_avg_px, u_slices, u_err, u_halt) = match unwind_out
                {
                    Ok(out) => {
                        let (ms, f, px, sl, halt) = out.into_parts_with_slices(rec_leg);
                        (ms, f, px, sl, None, halt)
                    }
                    Err((err, filled, avg_px, post_ms)) => {
                        (post_ms, filled, avg_px, Vec::new(), Some(err), None)
                    }
                };
                latest_ms = post_unwind_ms;
                clocks.unwind_done_ms = Some(post_unwind_ms);
                orphan_unwound = u_filled;
                unwind_avg_px = u_avg_px;
                clocks.orphan_unwound = orphan_unwound;
                clocks.set_seq_end(self.decision_range().3);
                if orphan_unwound > Decimal::ZERO {
                    self.book_order.record_traded_book(
                        rec_leg,
                        unwind_book,
                        used_order,
                        used_exec_ms,
                        &mut rec_primary_rx,
                        &mut rec_hedge_rx,
                    );
                    let sup_for_fallback =
                        live_rec_book.is_none().then_some(sup_fallback).flatten();
                    self.constrain_hedge_fill_with_supervised(
                        rec_leg,
                        (unwind_book, used_order, used_exec_ms),
                        sup_for_fallback,
                        unwind_ms,
                        post_unwind_ms,
                        u_avg_px,
                        &mut rec_primary_rx,
                        &mut rec_hedge_rx,
                    );
                }
                if reduce_only {
                    second_avg_px = metrics::combine_fill_vwap(
                        second_filled,
                        second_avg_px,
                        orphan_unwound,
                        u_avg_px,
                    );
                    second_filled += orphan_unwound;
                    second_slices.extend(u_slices);
                } else {
                    first_leg_unwound = orphan_unwound;
                }
                if let Some(err) = u_err {
                    let net_first = leg1.filled_qty - first_leg_unwound;
                    self.apply_confirmed_deltas(
                        first_leg,
                        first_buy,
                        net_first,
                        second_buy,
                        second_filled,
                        rec_primary_rx,
                        rec_hedge_rx,
                        post_unwind_ms,
                    );
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                    clocks.second_filled = second_filled;
                    clocks.residual = (residual - orphan_unwound).max(Decimal::ZERO);
                    clocks.terminal_status = "unwind_dispatch_err";
                    return Err(err);
                }
                if let Some(halt) = u_halt {
                    let net_first = leg1.filled_qty - first_leg_unwound;
                    self.apply_confirmed_deltas(
                        first_leg,
                        first_buy,
                        net_first,
                        second_buy,
                        second_filled,
                        rec_primary_rx,
                        rec_hedge_rx,
                        post_unwind_ms,
                    );
                    self.halted = true;
                    if matches!(halt, PairStepOutcome::HaltedUncertain { .. }) {
                        self.metrics.uncertain_halts += 1;
                    }
                    clocks.second_filled = second_filled;
                    clocks.residual = (residual - orphan_unwound).max(Decimal::ZERO);
                    clocks.terminal_status = "unwind_halt";
                    return Ok(halt);
                }
                residual = (residual - orphan_unwound).max(Decimal::ZERO);
                self.metrics.orphan_unwinds += 1;
                if !reduce_only && self.cfg.orphan_unwind_cooldown_ms > 0 {
                    self.entry_cooldown_until_ms = self
                        .entry_cooldown_until_ms
                        .max(unwind_ms.saturating_add(self.cfg.orphan_unwind_cooldown_ms));
                }
            }
        }

        let exec_ms = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let net_first = leg1.filled_qty - first_leg_unwound;
        let (first_avg_px, second_avg_px) = self
            .backfill_paired_vwaps_if_hedged(
                (
                    first_leg,
                    first_buy,
                    net_first,
                    leg1.filled_qty,
                    leg1.exchange_order_id.as_deref(),
                    leg1.avg_fill_price,
                ),
                (
                    second_leg,
                    second_buy,
                    second_filled,
                    &second_slices,
                    second_avg_px,
                ),
            )
            .await;
        let done_ms = sample_now().max(latest_ms);
        clocks.second_filled = second_filled;
        clocks.orphan_unwound = orphan_unwound;
        let status = if residual > self.dust_qty {
            "paired_with_residual"
        } else {
            "paired_executed"
        };
        clocks.mark_terminal(status, self.decision_range().3, residual);
        drop(clocks);
        if use_passive_first_leg && leg1.filled_qty > Decimal::ZERO {
            self.metrics.passive_exit_fills += 1;
        }
        self.apply_confirmed_deltas(
            first_leg,
            first_buy,
            net_first,
            second_buy,
            second_filled,
            rec_primary_rx,
            rec_hedge_rx,
            done_ms,
        );

        Ok(self.report_paired_cash(
            CycleFills {
                first_leg,
                first_buy,
                passive: use_passive_first_leg,
                first: (leg1.filled_qty, first_avg_px),
                second: (second_filled, second_avg_px),
                entry_unwound: first_leg_unwound,
                unwind_avg_px,
            },
            CycleReport {
                kind,
                exec_ms,
                residual,
                orphan_unwound,
            },
            primary_price_scale,
            decision_fx,
        ))
    }
}
