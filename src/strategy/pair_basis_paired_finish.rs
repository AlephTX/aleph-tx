//! Shared Leg-2 hedge, orphan-unwind, VWAP backfill, and cash reporting continuation
//! invoked identically by both blocking [`super::paired::execute_paired_order`] and
//! non-blocking resumed [`super::super::passive::nonblocking::PendingPassiveExit`] flows.

use super::cash::{CycleFallbackPrices, CycleFills, CycleReport};
use super::route::LegClocksGuard;
use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{LegRole, VenueOrderResult, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::passive::SupervisedSecondBook;
use crate::strategy::pair_basis::{FxQuote, PairStepOutcome, protective_unwind_price};
use anyhow::Result;
use rust_decimal::Decimal;

/// Owned continuation state captured at Leg-1 dispatch so non-blocking passive exits
/// can resume the exact same Leg-2 / unwind / cash-accounting path once settled.
pub(in crate::strategy::pair_basis) struct PairedFinishCtx {
    pub(in crate::strategy::pair_basis) kind: &'static str,
    pub(in crate::strategy::pair_basis) first_leg: LegRole,
    pub(in crate::strategy::pair_basis) second_leg: LegRole,
    pub(in crate::strategy::pair_basis) first_buy: bool,
    pub(in crate::strategy::pair_basis) first_step: Decimal,
    pub(in crate::strategy::pair_basis) second_buy: bool,
    pub(in crate::strategy::pair_basis) second_px: Decimal,
    pub(in crate::strategy::pair_basis) second_step: Decimal,
    pub(in crate::strategy::pair_basis) reduce_only: bool,
    pub(in crate::strategy::pair_basis) use_passive_first_leg: bool,
    pub(in crate::strategy::pair_basis) primary_price_scale: Decimal,
    pub(in crate::strategy::pair_basis) decision_fx: Option<FxQuote>,
    pub(in crate::strategy::pair_basis) primary_book: NormalizedLegBook,
    pub(in crate::strategy::pair_basis) hedge_book: NormalizedLegBook,
    pub(in crate::strategy::pair_basis) first_book: NormalizedLegBook,
    pub(in crate::strategy::pair_basis) second_book: NormalizedLegBook,
    pub(in crate::strategy::pair_basis) first_order: metrics::LegQuoteOrder,
    pub(in crate::strategy::pair_basis) second_order: metrics::LegQuoteOrder,
    pub(in crate::strategy::pair_basis) now_ms: u64,
    pub(in crate::strategy::pair_basis) exec_started: std::time::Instant,
    pub(in crate::strategy::pair_basis) clocks: LegClocksGuard,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(in crate::strategy::pair_basis) async fn finish_paired_after_leg1(
        &mut self,
        ctx: PairedFinishCtx,
        leg1_res: Result<VenueOrderResult>,
        supervised_second: Option<SupervisedSecondBook>,
        sample_now: &impl Fn() -> u64,
        mut live_fx_sample: Option<&mut super::entry::Sample<'_>>,
    ) -> Result<PairStepOutcome> {
        let PairedFinishCtx {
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
            mut primary_price_scale,
            mut decision_fx,
            primary_book,
            hedge_book,
            first_book,
            second_book,
            first_order,
            second_order,
            now_ms,
            exec_started,
            mut clocks,
        } = ctx;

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
                    clocks.terminal_status = if reduce_only {
                        "exit_blocked"
                    } else {
                        "entry_blocked"
                    };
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
            &first_book,
            first_order,
            now_ms,
            &mut rec_primary_rx,
            &mut rec_hedge_rx,
        );
        self.book_order.constrain_hedge_valuation_from_fill(
            self.core.config(),
            first_leg,
            &first_book,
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
                    .resolve_reduce_only_leg2_repricing_with_fx(
                        first_leg,
                        first_buy,
                        second_leg,
                        second_buy,
                        post_leg1_ms,
                        latest_ms,
                        sample_now,
                        supervised_second.as_ref(),
                        &primary_book,
                        second_px,
                        &mut primary_price_scale,
                        &mut decision_fx,
                        live_fx_sample.as_deref_mut(),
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
            } else if let Some(rep) = self.resolve_entry_leg2_fast_repricing(
                first_leg,
                first_buy,
                second_leg,
                second_buy,
                hedge_qty,
                second_px,
                &second_book,
                leg1.avg_fill_price,
                &mut primary_price_scale,
                decision_fx,
                post_leg1_ms,
                live_fx_sample.as_deref_mut(),
            ) {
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
                    &second_book,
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
                    sample_now,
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
                        &second_book,
                        second_order,
                        now_ms,
                        supervised_second.as_ref(),
                    ),
                    |r| {
                        r.selected_book(
                            &second_book,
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
                        &second_book,
                        second_order,
                        now_ms,
                        supervised_second.as_ref(),
                    ),
                    |r| {
                        r.selected_book(
                            &second_book,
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
                    &first_book,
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
                        sample_now,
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

        let (settlement_scale, settlement_fx) = self.resolve_settlement_fx_at(
            first_leg,
            first_buy,
            primary_price_scale,
            decision_fx,
            done_ms,
            live_fx_sample,
        );

        let first_fb_px = if first_buy {
            first_book.ask_px
        } else {
            first_book.bid_px
        };
        let unwind_fb_px = if first_buy {
            first_book.bid_px
        } else {
            first_book.ask_px
        };
        let second_fb_px = if second_px > Decimal::ZERO {
            second_px
        } else if second_buy {
            second_book.ask_px
        } else {
            second_book.bid_px
        };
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
            CycleFallbackPrices {
                first: Some(first_fb_px),
                second: Some(second_fb_px),
                unwind: Some(unwind_fb_px),
            },
            CycleReport {
                kind,
                exec_ms,
                residual,
                orphan_unwound,
            },
            settlement_scale,
            settlement_fx,
            done_ms,
        ))
    }
}
