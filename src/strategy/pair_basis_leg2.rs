//! Cap-compliant balanced order slicing and wire-price quantization for paired Leg-2 hedges and
//! orphan unwinds in [`super::PairBasisCoordinator`].

#[path = "pair_basis_slices.rs"]
mod slices;

use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueMarketSpec, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{BasisCoreAction, NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::{PairStepOutcome, protective_unwind_price};
use anyhow::Result;
use rust_decimal::Decimal;
#[cfg(test)]
use slices::{MAX_CAP_COMPLIANT_SLICES, SlicePlan, leg_min_step_floors};
use slices::{SlicePlanRequest, is_slice_venue_legal, leg_usd_prices, plan_cap_compliant_slices};

pub(super) enum CappedDispatchOutcome {
    Done {
        filled: Decimal,
        avg_px: Option<Decimal>,
        post_ms: u64,
    },
    HaltedUncertain {
        client_order_id: String,
        reason: String,
        filled: Decimal,
        avg_px: Option<Decimal>,
        post_ms: u64,
    },
    HaltedRisk {
        reason: String,
        filled: Decimal,
        avg_px: Option<Decimal>,
        post_ms: u64,
    },
}

impl CappedDispatchOutcome {
    pub(super) fn into_parts(
        self,
        leg: LegRole,
    ) -> (u64, Decimal, Option<Decimal>, Option<PairStepOutcome>) {
        match self {
            Self::Done {
                filled,
                avg_px,
                post_ms,
            } => (post_ms, filled, avg_px, None),
            Self::HaltedUncertain {
                client_order_id,
                reason,
                filled,
                avg_px,
                post_ms,
            } => (
                post_ms,
                filled,
                avg_px,
                Some(PairStepOutcome::HaltedUncertain {
                    client_order_id,
                    leg,
                    reason,
                }),
            ),
            Self::HaltedRisk {
                reason,
                filled,
                avg_px,
                post_ms,
            } => (
                post_ms,
                filled,
                avg_px,
                Some(PairStepOutcome::HaltedRisk { reason }),
            ),
        }
    }
}

pub(super) struct ForeseeablePairArgs<'a> {
    pub(super) first_leg: LegRole,
    pub(super) first_buy: bool,
    pub(super) second_buy: bool,
    pub(super) qty: Decimal,
    pub(super) first_wire_px: Decimal,
    pub(super) second_px: Decimal,
    pub(super) second_book: &'a NormalizedLegBook,
    pub(super) reduce_only: bool,
    pub(super) primary_price_scale: Decimal,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(super) fn leg_spec(&self, leg: LegRole) -> &VenueMarketSpec {
        match leg {
            LegRole::Primary => &self.cfg.primary,
            LegRole::Hedge => &self.cfg.hedge,
        }
    }

    pub(super) fn leg_position(&self, leg: LegRole) -> Decimal {
        match leg {
            LegRole::Primary => self.core.inv_primary(),
            LegRole::Hedge => self.core.inv_hedge(),
        }
    }

    pub(in super::super) fn quantize_leg_limit_price(
        &self,
        leg: LegRole,
        raw_px: Decimal,
        is_buy: bool,
    ) -> Decimal {
        let quantized = match leg {
            LegRole::Primary => self.primary.quantize_limit_price(raw_px, is_buy),
            LegRole::Hedge => self.hedge.quantize_limit_price(raw_px, is_buy),
        };
        quantized.unwrap_or(raw_px)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_slice_plan_request(
        &self,
        leg: LegRole,
        total_qty: Decimal,
        leg_pos: Decimal,
        is_buy: bool,
        reduce_only: bool,
        wire_px: Decimal,
        primary_price_scale: Decimal,
    ) -> SlicePlanRequest {
        let spec = self.leg_spec(leg);
        let (cap_px_usd, min_notional_px_usd) = leg_usd_prices(leg, wire_px, primary_price_scale);
        SlicePlanRequest {
            total_qty,
            leg_pos,
            is_buy,
            reduce_only,
            full_close_min_size_exempt: spec.venue.supports_reduce_only_sub_min_size_full_close(),
            cap_px_usd,
            min_notional_px_usd,
            step_size: spec.step_size,
            min_order_size: spec.min_order_size,
            min_order_notional_usd: spec.min_order_notional_usd,
            max_order_usd: self.cfg.max_order_usd,
        }
    }

    pub(super) fn is_leg_single_slice_legal(
        &self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        wire_px: Decimal,
        reduce_only: bool,
        primary_price_scale: Decimal,
    ) -> bool {
        let leg_pos = self.leg_position(leg);
        let req = self.build_slice_plan_request(
            leg,
            qty,
            leg_pos,
            is_buy,
            reduce_only,
            wire_px,
            primary_price_scale,
        );
        is_slice_venue_legal(qty, leg_pos, &req)
    }

    /// Pre-Leg-1 check verifying that Leg-1 (IOC or passive `PostOnly`) and the foreseeable Leg-2
    /// order at both `second_px` and (for exits) `protective_unwind_price` are completely legal
    /// under quantized wire prices, `max_order_usd`, venue minimums, and live leg positions.
    pub(super) fn foreseeable_pair_legs_feasible(&self, args: ForeseeablePairArgs<'_>) -> bool {
        if !self.is_leg_single_slice_legal(
            args.first_leg,
            args.first_buy,
            args.qty,
            args.first_wire_px,
            args.reduce_only,
            args.primary_price_scale,
        ) {
            return false;
        }
        let second_leg = args.first_leg.other();
        let second_spec = self.leg_spec(second_leg);
        let hedge_qty = quantize_step_qty(args.qty, second_spec.step_size).unwrap_or(Decimal::ZERO);
        if hedge_qty <= Decimal::ZERO {
            return false;
        }
        let second_pos = self.leg_position(second_leg);
        let check_second = |raw_px: Decimal| -> bool {
            let wire_px = self.quantize_leg_limit_price(second_leg, raw_px, args.second_buy);
            let req = self.build_slice_plan_request(
                second_leg,
                hedge_qty,
                second_pos,
                args.second_buy,
                args.reduce_only,
                wire_px,
                args.primary_price_scale,
            );
            plan_cap_compliant_slices(req).is_ok_and(|plan| plan.complete)
        };
        if !check_second(args.second_px) {
            return false;
        }
        if args.reduce_only {
            let unwind_px = protective_unwind_price(
                args.second_book,
                args.second_buy,
                self.cfg.orphan_unwind_slippage_bps,
            )
            .unwrap_or(args.second_px);
            if !check_second(unwind_px) {
                return false;
            }
        }
        true
    }

    /// Dispatch a Leg-2 hedge, orphan-unwind, or single-leg emergency reduction across one or more
    /// `max_order_usd`- and venue-minimum-compliant IOC slices at the leg's quantized wire price.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_cap_compliant_slices(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        is_buy: bool,
        total_qty: Decimal,
        leg_pos: Decimal,
        raw_limit_px: Decimal,
        reduce_only: bool,
        primary_price_scale: Decimal,
        initial_dispatch_ms: u64,
        sample_now: &impl Fn() -> u64,
        uncertain_fallback_reason: &'static str,
    ) -> std::result::Result<CappedDispatchOutcome, (anyhow::Error, Decimal, Option<Decimal>, u64)>
    {
        let wire_px = self.quantize_leg_limit_price(leg, raw_limit_px, is_buy);
        let plan_req = self.build_slice_plan_request(
            leg,
            total_qty,
            leg_pos,
            is_buy,
            reduce_only,
            wire_px,
            primary_price_scale,
        );
        let plan = match plan_cap_compliant_slices(plan_req) {
            Ok(p) => p,
            Err(reason) => {
                if matches!(purpose, OrderPurpose::Hedge) {
                    return Ok(CappedDispatchOutcome::Done {
                        filled: Decimal::ZERO,
                        avg_px: None,
                        post_ms: initial_dispatch_ms,
                    });
                }
                return Ok(CappedDispatchOutcome::HaltedRisk {
                    reason: format!("{}:{reason}", leg.as_str()),
                    filled: Decimal::ZERO,
                    avg_px: None,
                    post_ms: initial_dispatch_ms,
                });
            }
        };
        let mut remaining_leg_pos = leg_pos;
        let mut acc_filled = Decimal::ZERO;
        let mut acc_avg_px = None;
        let mut last_ms = initial_dispatch_ms;
        for (idx, slice_qty) in plan.slices.into_iter().enumerate() {
            if !is_slice_venue_legal(slice_qty, remaining_leg_pos, &plan_req) {
                return Ok(CappedDispatchOutcome::HaltedRisk {
                    reason: format!("{}:illegal_cap_slice_guard", leg.as_str()),
                    filled: acc_filled,
                    avg_px: acc_avg_px,
                    post_ms: last_ms,
                });
            }
            let slice_dispatch_ms = if idx == 0 {
                initial_dispatch_ms
            } else {
                sample_now().max(last_ms)
            };
            let res = self
                .dispatch_leg(
                    leg,
                    purpose,
                    is_buy,
                    slice_qty,
                    wire_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    slice_dispatch_ms,
                    None,
                )
                .await;
            let post_ms = sample_now().max(slice_dispatch_ms);
            last_ms = post_ms;
            let fill = match res {
                Ok(r) => r,
                Err(err) => return Err((err, acc_filled, acc_avg_px, post_ms)),
            };
            if fill.status == VenueOrderStatus::UncertainTimeout {
                return Ok(CappedDispatchOutcome::HaltedUncertain {
                    client_order_id: fill.client_order_id,
                    reason: fill
                        .reason
                        .unwrap_or_else(|| uncertain_fallback_reason.to_owned()),
                    filled: acc_filled,
                    avg_px: acc_avg_px,
                    post_ms,
                });
            }
            if fill.filled_qty > Decimal::ZERO {
                acc_avg_px = metrics::combine_fill_vwap(
                    acc_filled,
                    acc_avg_px,
                    fill.filled_qty,
                    fill.avg_fill_price,
                );
                acc_filled += fill.filled_qty;
                remaining_leg_pos += if is_buy {
                    fill.filled_qty
                } else {
                    -fill.filled_qty
                };
            }
            if fill.filled_qty < slice_qty {
                break;
            }
        }
        if matches!(purpose, OrderPurpose::Unwind) && acc_filled < total_qty {
            let rem_req = SlicePlanRequest {
                total_qty: total_qty - acc_filled,
                leg_pos: remaining_leg_pos,
                ..plan_req
            };
            if plan_cap_compliant_slices(rem_req).is_err() {
                return Ok(CappedDispatchOutcome::HaltedRisk {
                    reason: format!("{}:no_feasible_cap_compliant_slice", leg.as_str()),
                    filled: acc_filled,
                    avg_px: acc_avg_px,
                    post_ms: last_ms,
                });
            }
        }
        Ok(CappedDispatchOutcome::Done {
            filled: acc_filled,
            avg_px: acc_avg_px,
            post_ms: last_ms,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_reduce(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        primary_price_scale: Decimal,
        traded_book: &NormalizedLegBook,
        traded_order: metrics::LegQuoteOrder,
        other_receipt_ms: Option<u64>,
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
        let leg_pos = self.leg_position(leg);
        let wire_px = self.quantize_leg_limit_price(leg, limit_price, is_buy);
        let mut target_qty = qty;
        let (step_size, min_order_size, full_close_exempt) = {
            let spec = self.leg_spec(leg);
            (
                spec.step_size,
                spec.min_order_size,
                spec.venue.supports_reduce_only_sub_min_size_full_close(),
            )
        };
        if !full_close_exempt && target_qty < leg_pos.abs() {
            let rem = (leg_pos.abs() - target_qty).max(Decimal::ZERO);
            if rem > self.dust_qty && rem < min_order_size && leg_pos.abs() > min_order_size {
                let stepped = quantize_step_qty(leg_pos.abs() - min_order_size, step_size)
                    .unwrap_or(Decimal::ZERO);
                let step_req = self.build_slice_plan_request(
                    leg,
                    stepped,
                    leg_pos,
                    is_buy,
                    true,
                    wire_px,
                    primary_price_scale,
                );
                if stepped > Decimal::ZERO
                    && plan_cap_compliant_slices(step_req).is_ok_and(|p| p.complete)
                {
                    target_qty = stepped;
                }
            }
        }
        let out = self
            .dispatch_cap_compliant_slices(
                leg,
                OrderPurpose::Exit,
                is_buy,
                target_qty,
                leg_pos,
                limit_price,
                true,
                primary_price_scale,
                now_ms,
                &sample_now,
                "uncertain_timeout",
            )
            .await;
        let record_fill =
            |this: &mut Self, filled: Decimal, avg_px: Option<Decimal>, post_ms: u64| {
                let delta = if is_buy { filled } else { -filled };
                let (p_inv, h_inv) = match leg {
                    LegRole::Primary => (this.core.inv_primary() + delta, this.core.inv_hedge()),
                    LegRole::Hedge => (this.core.inv_primary(), this.core.inv_hedge() + delta),
                };
                let other_rx =
                    other_receipt_ms.map_or(0, |rx| metrics::bounded_receipt_ms(rx, now_ms));
                let traded_rx = metrics::bounded_receipt_ms(traded_book.receipt_ms, now_ms);
                let (mut p_rx, mut h_rx) = match leg {
                    LegRole::Primary => (traded_rx, other_rx),
                    LegRole::Hedge => (other_rx, traded_rx),
                };
                if filled > Decimal::ZERO {
                    this.book_order.record_traded_book(
                        leg,
                        traded_book,
                        traded_order,
                        now_ms,
                        &mut p_rx,
                        &mut h_rx,
                    );
                    this.book_order.constrain_hedge_valuation_from_fill(
                        this.core.config(),
                        leg,
                        traded_book,
                        traded_order,
                        now_ms,
                        post_ms,
                        avg_px,
                    );
                }
                let p_rx = p_rx.max(this.book_order.primary_quote.max_receipt_ms);
                let h_rx = h_rx.max(this.book_order.hedge_quote.max_receipt_ms);
                this.core
                    .reconcile_positions(p_inv, h_inv, p_rx, h_rx, post_ms);
            };
        match out {
            Ok(CappedDispatchOutcome::Done {
                filled,
                avg_px,
                post_ms,
            }) => {
                record_fill(self, filled, avg_px, post_ms);
                Ok(PairStepOutcome::SingleLegReduced { leg, filled })
            }
            Ok(CappedDispatchOutcome::HaltedUncertain {
                client_order_id,
                reason,
                filled,
                avg_px,
                post_ms,
            }) => {
                if filled > Decimal::ZERO {
                    record_fill(self, filled, avg_px, post_ms);
                } else {
                    self.clear_in_flight_no_fill(post_ms);
                }
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                Ok(PairStepOutcome::HaltedUncertain {
                    client_order_id,
                    leg,
                    reason,
                })
            }
            Ok(CappedDispatchOutcome::HaltedRisk {
                reason,
                filled,
                avg_px,
                post_ms,
            }) => {
                if filled > Decimal::ZERO {
                    record_fill(self, filled, avg_px, post_ms);
                } else {
                    self.core.clear_undispatched_in_flight();
                }
                if let Some(BasisCoreAction::HaltAndFlatten {
                    reason: adl_reason, ..
                }) = self.core.check_unplanned_residual_adl_halt(post_ms)
                {
                    self.halted = true;
                    return Ok(PairStepOutcome::HaltedRisk { reason: adl_reason });
                }
                if filled > Decimal::ZERO {
                    return Ok(PairStepOutcome::SingleLegReduced { leg, filled });
                }
                Ok(PairStepOutcome::Hold { reason })
            }
            Err((err, filled, avg_px, post_ms)) => {
                if filled > Decimal::ZERO {
                    record_fill(self, filled, avg_px, post_ms);
                } else {
                    self.clear_in_flight_no_fill(post_ms);
                }
                if self.journal.is_some() || filled > Decimal::ZERO {
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_leg2_tests.rs"]
mod tests;
