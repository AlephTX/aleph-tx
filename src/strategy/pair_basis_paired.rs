//! Paired two-leg and single-leg emergency execution methods for [`super::PairBasisCoordinator`].

use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{LegRole, OrderTimeInForce, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::{PairLimitContext, PairStepOutcome, protective_unwind_price};
use anyhow::Result;
use rust_decimal::Decimal;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Record (for `supervised`) and constrain hedge valuation at `dispatch_ms` for a single
    /// confirmed fill that may have both a decision-time `base` book and a later `supervised`
    /// book, preserving advancing `base -> supervised` pin promotion while preventing a fresher
    /// companion from clobbering an active `unverified_pinned_source`.
    #[allow(clippy::too_many_arguments)]
    fn constrain_hedge_fill_with_supervised(
        &mut self,
        leg: LegRole,
        base: (&NormalizedLegBook, metrics::LegQuoteOrder, u64),
        supervised: Option<&(NormalizedLegBook, metrics::LegQuoteOrder, u64)>,
        dispatch_ms: u64,
        fill_confirm_ms: u64,
        fill_px: Option<Decimal>,
        rec_primary_rx: &mut u64,
        rec_hedge_rx: &mut u64,
    ) {
        let Some((sup_book, sup_order, sup_obs_ms)) = supervised else {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                base.0,
                base.1,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
            );
            return;
        };
        let base_fresh = leg != LegRole::Hedge
            || self
                .book_order
                .is_hedge_book_fresh_at(self.core.config(), base.0, base.1, base.2);
        let sup_fresh = leg != LegRole::Hedge
            || self.book_order.is_hedge_book_fresh_at(
                self.core.config(),
                sup_book,
                *sup_order,
                dispatch_ms,
            );
        if leg == LegRole::Hedge && !base_fresh {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                base.0,
                base.1,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
            );
        }
        self.book_order.record_traded_book(
            leg,
            sup_book,
            *sup_order,
            *sup_obs_ms,
            rec_primary_rx,
            rec_hedge_rx,
        );
        if leg == LegRole::Hedge && (!sup_fresh || base_fresh) {
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                sup_book,
                *sup_order,
                dispatch_ms,
                fill_confirm_ms,
                fill_px,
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
    pub(super) async fn execute_single_reduce(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        primary_book: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
        now_ms: u64,
        decision_now: &impl Fn() -> u64,
    ) -> Result<PairStepOutcome> {
        if self.cfg.dry_run {
            self.clear_in_flight_no_fill(now_ms);
            return Ok(PairStepOutcome::ShadowSignal {
                action_kind: match leg {
                    LegRole::Primary => "emergency_reduce_primary",
                    LegRole::Hedge => "emergency_reduce_hedge",
                },
                raw_edge_bp: None,
                req_edge_bp: None,
                qty: Some(qty),
            });
        }
        let exec_started = std::time::Instant::now();
        let sample_now = || {
            let elapsed = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            decision_now().max(now_ms.saturating_add(elapsed))
        };
        let dispatch_res = self
            .dispatch_leg(
                leg,
                OrderPurpose::Exit,
                is_buy,
                qty,
                limit_price,
                OrderTimeInForce::Ioc,
                true,
                now_ms,
                None,
            )
            .await;
        let post_fill_ms = sample_now();
        let res = match dispatch_res {
            Ok(res) => res,
            Err(err) => {
                self.clear_in_flight_no_fill(post_fill_ms);
                if self.journal.is_some() {
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                }
                return Err(err);
            }
        };
        if res.status == VenueOrderStatus::UncertainTimeout {
            self.clear_in_flight_no_fill(post_fill_ms);
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: res.client_order_id,
                leg,
                reason: res.reason.unwrap_or_else(|| "uncertain_timeout".to_owned()),
            });
        }
        let delta = if is_buy {
            res.filled_qty
        } else {
            -res.filled_qty
        };
        let (p_inv, h_inv) = match leg {
            LegRole::Primary => (self.core.inv_primary() + delta, self.core.inv_hedge()),
            LegRole::Hedge => (self.core.inv_primary(), self.core.inv_hedge() + delta),
        };
        let mut p_rx = metrics::bounded_receipt_ms(primary_book.receipt_ms, now_ms);
        let mut h_rx = metrics::bounded_receipt_ms(hedge_book.receipt_ms, now_ms);
        if res.filled_qty > Decimal::ZERO {
            let (traded_book, traded_order) = match leg {
                LegRole::Primary => (primary_book, admission.primary_order),
                LegRole::Hedge => (hedge_book, admission.hedge_order),
            };
            self.book_order.record_traded_book(
                leg,
                traded_book,
                traded_order,
                now_ms,
                &mut p_rx,
                &mut h_rx,
            );
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                traded_book,
                traded_order,
                now_ms,
                post_fill_ms,
                res.avg_fill_price,
            );
        }
        let p_rx = p_rx.max(self.book_order.primary_quote.max_receipt_ms);
        let h_rx = h_rx.max(self.book_order.hedge_quote.max_receipt_ms);
        self.core
            .reconcile_positions(p_inv, h_inv, p_rx, h_rx, post_fill_ms);
        Ok(PairStepOutcome::SingleLegReduced {
            leg,
            filled: res.filled_qty,
        })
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
        primary_price_scale: Decimal,
        primary_book: &NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        admission: metrics::BookAdmission,
        now_ms: u64,
        decision_now: &impl Fn() -> u64,
        entry: Option<super::entry::Guard<'_>>,
    ) -> Result<PairStepOutcome> {
        let first_leg = self.resolved_first_leg();
        let second_leg = first_leg.other();
        let (first_order, second_order) = match first_leg {
            LegRole::Primary => (admission.primary_order, admission.hedge_order),
            LegRole::Hedge => (admission.hedge_order, admission.primary_order),
        };
        let effective_exit_bp = self.effective_exit_bp(now_ms);
        let (primary_limit_px, hedge_limit_px) = self.cfg.bound_pair_limits(PairLimitContext {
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
        });
        let (first_buy, first_px, second_buy, second_px, second_step, first_book, second_book) =
            match first_leg {
                LegRole::Primary => (
                    direction_primary_buy,
                    primary_limit_px,
                    !direction_primary_buy,
                    hedge_limit_px,
                    self.cfg.hedge.step_size,
                    primary_book,
                    hedge_book,
                ),
                LegRole::Hedge => (
                    !direction_primary_buy,
                    hedge_limit_px,
                    direction_primary_buy,
                    primary_limit_px,
                    self.cfg.primary.step_size,
                    hedge_book,
                    primary_book,
                ),
            };
        let passive_eligible = reduce_only && !timed_out && self.cfg.passive_exit_wait_ms > 0;
        let use_passive_first_leg = metrics::should_use_passive_leg1_exit(
            &self.cfg,
            metrics::PassiveExitEval {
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
            },
        );
        if passive_eligible && !use_passive_first_leg {
            self.metrics.passive_exit_ioc_bypasses += 1;
        }

        let exec_started = std::time::Instant::now();
        let sample_now = || {
            let elapsed = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            decision_now().max(now_ms.saturating_add(elapsed))
        };
        let (leg1_res, supervised_second) = if use_passive_first_leg {
            match self
                .dispatch_passive_leg1_exit(
                    first_leg,
                    first_buy,
                    qty,
                    reduce_only,
                    first_book,
                    second_book,
                    primary_price_scale,
                    effective_exit_bp,
                    now_ms,
                    &sample_now,
                )
                .await
            {
                Ok((res, sup)) => (Ok(res), sup),
                Err(err) => (Err(err), None),
            }
        } else {
            (
                self.dispatch_leg(
                    first_leg,
                    if reduce_only {
                        OrderPurpose::Exit
                    } else {
                        OrderPurpose::Entry
                    },
                    first_buy,
                    qty,
                    first_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    now_ms,
                    entry,
                )
                .await,
                None,
            )
        };
        let post_leg1_ms = sample_now();
        let mut latest_ms = post_leg1_ms;
        let leg1 = match leg1_res {
            Ok(res) => res,
            Err(err) => {
                if let Some(block) = err.downcast_ref::<super::entry::Blocked>() {
                    self.core.clear_undispatched_in_flight();
                    return Ok(PairStepOutcome::Hold {
                        reason: block.reason.clone(),
                    });
                }
                self.clear_in_flight_no_fill(post_leg1_ms);
                if use_passive_first_leg || self.journal.is_some() {
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                }
                return Err(err);
            }
        };
        if leg1.status == VenueOrderStatus::UncertainTimeout {
            self.clear_in_flight_no_fill(post_leg1_ms);
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: leg1.client_order_id,
                leg: first_leg,
                reason: leg1.reason.unwrap_or_else(|| "leg1_uncertain".to_owned()),
            });
        }
        if leg1.filled_qty <= Decimal::ZERO {
            self.clear_in_flight_no_fill(post_leg1_ms);
            return Ok(PairStepOutcome::Hold {
                reason: format!("leg1_{}_zero_fill", first_leg.as_str()),
            });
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
        let mut repricing: Option<super::shutdown::ReduceOnlyLeg2Repricing> = None;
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
                        return Err(err);
                    }
                };
                leg2_dispatch_ms = rep.dispatch_ms;
                latest_ms = leg2_dispatch_ms;
                let px = rep.repriced_px.unwrap_or(second_px);
                repricing = Some(rep);
                px
            } else {
                second_px
            };
            let leg2_res = self
                .dispatch_leg(
                    second_leg,
                    OrderPurpose::Hedge,
                    second_buy,
                    hedge_qty,
                    leg2_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    leg2_dispatch_ms,
                    None,
                )
                .await;
            let post_leg2_ms = sample_now().max(latest_ms);
            latest_ms = post_leg2_ms;
            let leg2 = match leg2_res {
                Ok(res) => res,
                Err(err) => {
                    // Leg-1 has already filled; persist its inventory delta and fail-closed.
                    self.apply_confirmed_deltas(
                        first_leg,
                        first_buy,
                        leg1.filled_qty,
                        second_buy,
                        Decimal::ZERO,
                        rec_primary_rx,
                        rec_hedge_rx,
                        post_leg2_ms,
                    );
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                    return Err(err);
                }
            };
            if leg2.status == VenueOrderStatus::UncertainTimeout {
                self.apply_confirmed_deltas(
                    first_leg,
                    first_buy,
                    leg1.filled_qty,
                    second_buy,
                    Decimal::ZERO,
                    rec_primary_rx,
                    rec_hedge_rx,
                    post_leg2_ms,
                );
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                return Ok(PairStepOutcome::HaltedUncertain {
                    client_order_id: leg2.client_order_id,
                    leg: second_leg,
                    reason: leg2.reason.unwrap_or_else(|| "leg2_uncertain".to_owned()),
                });
            }
            second_filled = leg2.filled_qty;
            second_avg_px = leg2.avg_fill_price;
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
        }

        let mut residual = (leg1.filled_qty - second_filled).max(Decimal::ZERO);
        let mut orphan_unwound = Decimal::ZERO;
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
                fallback_book,
                fallback_order,
                fallback_obs_ms,
                sup_fallback,
            ) = if reduce_only {
                let q = quantize_step_qty(residual, second_step).unwrap_or(Decimal::ZERO);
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
                (second_leg, second_buy, q, fb_b, fb_o, fb_ms, sup_fb)
            } else {
                (
                    first_leg,
                    !first_buy,
                    residual,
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
                latest_ms = latest_ms.max(unwind_ms);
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
                        return Err(err);
                    }
                };
                let (used_order, used_exec_ms) = match unwind_quote_order {
                    Some(order) => (order, unwind_ms),
                    None => (fallback_order, fallback_obs_ms),
                };
                self.book_order.record_traded_book(
                    rec_leg,
                    unwind_book,
                    used_order,
                    used_exec_ms,
                    &mut rec_primary_rx,
                    &mut rec_hedge_rx,
                );
                let unwind_res = self
                    .dispatch_leg(
                        rec_leg,
                        OrderPurpose::Unwind,
                        rec_is_buy,
                        rec_qty,
                        unwind_px,
                        OrderTimeInForce::Ioc,
                        true,
                        unwind_ms,
                        None,
                    )
                    .await;
                let post_unwind_ms = sample_now().max(latest_ms);
                latest_ms = post_unwind_ms;
                let unwind = match unwind_res {
                    Ok(res) => res,
                    Err(err) => {
                        self.apply_confirmed_deltas(
                            first_leg,
                            first_buy,
                            leg1.filled_qty,
                            second_buy,
                            second_filled,
                            rec_primary_rx,
                            rec_hedge_rx,
                            post_unwind_ms,
                        );
                        self.halted = true;
                        self.metrics.uncertain_halts += 1;
                        return Err(err);
                    }
                };
                if unwind.status == VenueOrderStatus::UncertainTimeout {
                    self.apply_confirmed_deltas(
                        first_leg,
                        first_buy,
                        leg1.filled_qty,
                        second_buy,
                        second_filled,
                        rec_primary_rx,
                        rec_hedge_rx,
                        post_unwind_ms,
                    );
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                    return Ok(PairStepOutcome::HaltedUncertain {
                        client_order_id: unwind.client_order_id,
                        leg: rec_leg,
                        reason: unwind
                            .reason
                            .unwrap_or_else(|| "unwind_uncertain".to_owned()),
                    });
                }
                orphan_unwound = unwind.filled_qty;
                if orphan_unwound > Decimal::ZERO {
                    let sup_for_fallback =
                        live_rec_book.is_none().then_some(sup_fallback).flatten();
                    self.constrain_hedge_fill_with_supervised(
                        rec_leg,
                        (unwind_book, used_order, used_exec_ms),
                        sup_for_fallback,
                        unwind_ms,
                        post_unwind_ms,
                        unwind.avg_fill_price,
                        &mut rec_primary_rx,
                        &mut rec_hedge_rx,
                    );
                }
                if reduce_only {
                    second_avg_px = metrics::combine_fill_vwap(
                        second_filled,
                        second_avg_px,
                        orphan_unwound,
                        unwind.avg_fill_price,
                    );
                    second_filled += orphan_unwound;
                } else {
                    first_leg_unwound = orphan_unwound;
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
        let done_ms = sample_now().max(latest_ms);
        let realized_edge_bps = metrics::compute_realized_pair_edge_bps(
            first_leg,
            first_buy,
            leg1.avg_fill_price,
            second_avg_px,
            primary_price_scale,
        );
        let (est_cycle_fee_bps, est_fee_usd) = metrics::estimate_cycle_fees(
            &self.cfg,
            first_leg,
            use_passive_first_leg,
            (leg1.filled_qty, second_filled, first_leg_unwound),
            (
                leg1.avg_fill_price,
                second_avg_px,
                self.book_order.last_mid.mid_px,
            ),
        );
        self.metrics.total_est_fees_usd += est_fee_usd;
        if use_passive_first_leg && leg1.filled_qty > Decimal::ZERO {
            self.metrics.passive_exit_fills += 1;
        }
        let net_first = leg1.filled_qty - first_leg_unwound;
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

        Ok(PairStepOutcome::PairedExecuted {
            kind,
            first_leg,
            first_leg_passive: use_passive_first_leg,
            first_filled: leg1.filled_qty,
            second_filled,
            orphan_unwound,
            residual,
            first_avg_px: leg1.avg_fill_price,
            second_avg_px,
            realized_edge_bps,
            est_cycle_fee_bps,
            est_fee_usd,
            exec_ms,
        })
    }
}
