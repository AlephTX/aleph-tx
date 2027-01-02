//! Cap-compliant balanced order slicing and wire-price quantization for paired Leg-2 hedges and
//! orphan unwinds in [`super::PairBasisCoordinator`].

#[path = "pair_basis_backfill.rs"]
mod backfill;
#[path = "pair_basis_slices.rs"]
pub(super) mod slices;

use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueMarketSpec, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{
    BasisCoreAction, NormalizedLegBook, quantize_step_qty, shared_step_lcm,
};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::{PairStepOutcome, protective_unwind_price};
use aleph_domain::{Clock, MonotonicNs, SystemClock};
use anyhow::Result;
use rust_decimal::Decimal;

/// Fixed Unix-ms adapter backed by [`SystemClock`] monotonic elapsed time for legacy `step(now_ms)`.
#[derive(Clone, Copy)]
pub(super) struct FixedUnixClock(pub(super) u64);

impl Clock for FixedUnixClock {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        SystemClock.now_monotonic_ns()
    }
    fn now_unix_ns(&self) -> u64 {
        self.0.saturating_mul(1_000_000)
    }
}
#[cfg(test)]
use slices::{
    MAX_CAP_COMPLIANT_SLICES, SlicePlan, is_steps_completable, leg_min_step_floors,
    min_completable_steps_at_or_above,
};
use slices::{
    SlicePlanRequest, adjust_clipped_single_reduce_qty, build_pair_step_down_candidates,
    decimal_from_finite_f64, is_request_completable, is_slice_venue_legal, leg_usd_prices,
    plan_cap_compliant_slices,
};

pub(super) type FillSlice = (Option<String>, Decimal, Option<Decimal>);

pub(super) enum CappedDispatchOutcome {
    Done {
        filled: Decimal,
        avg_px: Option<Decimal>,
        post_ms: u64,
        slices: Vec<FillSlice>,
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
    pub(super) fn into_parts_with_slices(
        self,
        leg: LegRole,
    ) -> (
        u64,
        Decimal,
        Option<Decimal>,
        Vec<FillSlice>,
        Option<PairStepOutcome>,
    ) {
        match self {
            Self::Done {
                filled,
                avg_px,
                post_ms,
                slices,
            } => (post_ms, filled, avg_px, slices, None),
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
                Vec::new(),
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
                Vec::new(),
                Some(PairStepOutcome::HaltedRisk { reason }),
            ),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ForeseeablePairArgs<'a> {
    pub(super) first_leg: LegRole,
    pub(super) first_buy: bool,
    pub(super) second_buy: bool,
    pub(super) qty: Decimal,
    pub(super) first_wire_px: Decimal,
    pub(super) second_px: Decimal,
    pub(super) first_book: &'a NormalizedLegBook,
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

    pub(crate) fn quantize_leg_limit_price(
        &self,
        leg: LegRole,
        raw_px: Decimal,
        is_buy: bool,
    ) -> Option<Decimal> {
        if raw_px <= Decimal::ZERO {
            return None;
        }
        let (has_q, quantized) = match leg {
            LegRole::Primary => (
                self.primary.has_price_quantizer(),
                self.primary.quantize_limit_price(raw_px, is_buy),
            ),
            LegRole::Hedge => (
                self.hedge.has_price_quantizer(),
                self.hedge.quantize_limit_price(raw_px, is_buy),
            ),
        };
        if has_q {
            quantized.filter(|p| *p > Decimal::ZERO)
        } else {
            quantized.filter(|p| *p > Decimal::ZERO).or(Some(raw_px))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_slice_plan_request(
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

    /// Pre-Leg-1 check verifying that Leg-1 (IOC or passive `PostOnly`), the foreseeable Leg-2
    /// hedge, and the foreseeable orphan-unwind order (on `second_leg` for exits, or `first_leg`
    /// for entries/scale-ins) are all completely legal under quantized wire prices, `max_order_usd`,
    /// venue minimums, and live leg positions.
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
            let Some(wire_px) = self.quantize_leg_limit_price(second_leg, raw_px, args.second_buy)
            else {
                return false;
            };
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
            let Ok(unwind_px) = protective_unwind_price(
                args.second_book,
                args.second_buy,
                self.cfg.orphan_unwind_slippage_bps,
            ) else {
                return false;
            };
            if !check_second(unwind_px) {
                return false;
            }
        } else {
            let Ok(unwind_px) = protective_unwind_price(
                args.first_book,
                !args.first_buy,
                self.cfg.orphan_unwind_slippage_bps,
            ) else {
                return false;
            };
            let Some(unwind_wire_px) =
                self.quantize_leg_limit_price(args.first_leg, unwind_px, !args.first_buy)
            else {
                return false;
            };
            let post_leg1_pos = self.leg_position(args.first_leg)
                + if args.first_buy { args.qty } else { -args.qty };
            let unwind_req = self.build_slice_plan_request(
                args.first_leg,
                args.qty,
                post_leg1_pos,
                !args.first_buy,
                true,
                unwind_wire_px,
                args.primary_price_scale,
            );
            if !plan_cap_compliant_slices(unwind_req).is_ok_and(|plan| plan.complete) {
                return false;
            }
        }
        true
    }

    /// Resolve the largest `shared_step`-aligned quantity `<= args.qty` that satisfies BOTH
    /// `BasisCoreEngine` pair constraints AND [`Self::foreseeable_pair_legs_feasible`], preventing
    /// wire tick rounding or edge-bound limit widening from deadlocking hard time-stop exits or
    /// needlessly dropping profitable entries.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_feasible_pair_qty(
        &self,
        args: ForeseeablePairArgs<'_>,
        direction_primary_buy: bool,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        eval_primary_limit: Decimal,
        hedge_limit: Decimal,
    ) -> Option<Decimal> {
        if self.foreseeable_pair_legs_feasible(args) {
            return Some(args.qty);
        }
        let shared_step =
            shared_step_lcm(self.cfg.primary.step_size, self.cfg.hedge.step_size).ok()?;
        let cap = decimal_from_finite_f64(self.cfg.max_order_usd).filter(|c| *c > Decimal::ZERO)?;
        let mut cap_bound = args.qty.checked_sub(shared_step)?;
        let tighten = |bound: &mut Decimal, leg: LegRole, wire_px: Decimal| {
            let (cap_px_usd, _) = leg_usd_prices(leg, wire_px, args.primary_price_scale);
            if cap_px_usd > Decimal::ZERO
                && let Some(raw) = cap.checked_div(cap_px_usd)
                && let Ok(q) = quantize_step_qty(raw, shared_step)
                && q < *bound
            {
                *bound = q;
            }
        };
        tighten(&mut cap_bound, args.first_leg, args.first_wire_px);
        let second_leg = args.first_leg.other();
        if let Some(sec_wire) =
            self.quantize_leg_limit_price(second_leg, args.second_px, args.second_buy)
        {
            tighten(&mut cap_bound, second_leg, sec_wire);
        }
        if args.reduce_only
            && let Ok(u_px) = protective_unwind_price(
                args.second_book,
                args.second_buy,
                self.cfg.orphan_unwind_slippage_bps,
            )
            && let Some(u_wire) = self.quantize_leg_limit_price(second_leg, u_px, args.second_buy)
        {
            tighten(&mut cap_bound, second_leg, u_wire);
        } else if !args.reduce_only
            && let Ok(u_px) = protective_unwind_price(
                args.first_book,
                !args.first_buy,
                self.cfg.orphan_unwind_slippage_bps,
            )
            && let Some(u_wire) =
                self.quantize_leg_limit_price(args.first_leg, u_px, !args.first_buy)
        {
            tighten(&mut cap_bound, args.first_leg, u_wire);
        }

        let core_ok = |cand: Decimal| -> bool {
            if args.reduce_only {
                self.core
                    .validate_exit_qty(
                        cand,
                        (eval_primary, hedge_book),
                        direction_primary_buy,
                        (eval_primary_limit, hedge_limit),
                    )
                    .is_ok()
            } else {
                self.core.entry_qty_ok(
                    cand,
                    (eval_primary, hedge_book),
                    direction_primary_buy,
                    (eval_primary_limit, hedge_limit),
                )
            }
        };
        let exit_rem_target = if args.reduce_only {
            let rem_min = |s: &VenueMarketSpec| {
                if s.venue.supports_reduce_only_sub_min_size_full_close() {
                    s.step_size
                } else {
                    s.min_order_size
                }
            };
            let min_rem = rem_min(&self.cfg.primary).max(rem_min(&self.cfg.hedge));
            let inv_min = self
                .core
                .inv_primary()
                .abs()
                .min(self.core.inv_hedge().abs());
            (inv_min > min_rem)
                .then(|| quantize_step_qty(inv_min - min_rem, shared_step).ok())
                .flatten()
        } else {
            None
        };
        let candidates =
            build_pair_step_down_candidates(args.qty, shared_step, cap_bound, exit_rem_target);
        for cand in candidates {
            let cand_args = ForeseeablePairArgs { qty: cand, ..args };
            if core_ok(cand) && self.foreseeable_pair_legs_feasible(cand_args) {
                return Some(cand);
            }
        }
        None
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
        let Some(wire_px) = self.quantize_leg_limit_price(leg, raw_limit_px, is_buy) else {
            if matches!(purpose, OrderPurpose::Hedge) {
                return Ok(CappedDispatchOutcome::Done {
                    filled: Decimal::ZERO,
                    avg_px: None,
                    post_ms: initial_dispatch_ms,
                    slices: Vec::new(),
                });
            }
            return Ok(CappedDispatchOutcome::HaltedRisk {
                reason: format!("{}:limit_price_quantize_failed", leg.as_str()),
                filled: Decimal::ZERO,
                avg_px: None,
                post_ms: initial_dispatch_ms,
            });
        };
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
                        slices: Vec::new(),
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
        let mut slices = Vec::with_capacity(plan.slices.len());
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
            let slice_started = std::time::Instant::now();
            let res = self
                .dispatch_leg_with_urgency(
                    leg,
                    purpose,
                    is_buy,
                    slice_qty,
                    wire_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    slice_dispatch_ms,
                    true,
                    super::entry::DispatchGate::None,
                )
                .await;
            let slice_mono_ms = slice_started.elapsed().as_secs_f64() * 1_000.0;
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
            self.record_hedge_slice_arrival(
                leg,
                purpose,
                &fill,
                slice_mono_ms,
                post_ms.saturating_sub(slice_dispatch_ms),
            );
            if fill.filled_qty > Decimal::ZERO {
                slices.push((
                    fill.exchange_order_id.clone(),
                    fill.filled_qty,
                    fill.avg_fill_price,
                ));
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
        if matches!(purpose, OrderPurpose::Unwind) && (total_qty - acc_filled) > self.dust_qty {
            let rem_req = SlicePlanRequest {
                total_qty: total_qty - acc_filled,
                leg_pos: remaining_leg_pos,
                ..plan_req
            };
            if !is_request_completable(rem_req) {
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
            slices,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_reduce(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        mut fx: super::cash::SingleReduceFx<'_, '_>,
        traded_book: &NormalizedLegBook,
        traded_order: metrics::LegQuoteOrder,
        other_receipt_ms: Option<u64>,
        now_ms: u64,
        clock: &impl Clock,
    ) -> Result<PairStepOutcome> {
        let primary_price_scale = self.single_reduce_fx_scale(leg, &fx);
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
        let start_mono_ns = clock.now_monotonic_ns().0;
        let sample_now = || {
            let elapsed = clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) / 1_000_000;
            clock.now_unix_ms().max(now_ms.saturating_add(elapsed))
        };
        let leg_pos = self.leg_position(leg);
        let Some(wire_px) = self.quantize_leg_limit_price(leg, limit_price, is_buy) else {
            self.core.clear_undispatched_in_flight();
            if let Some(BasisCoreAction::HaltAndFlatten { reason, .. }) =
                self.core.check_unplanned_residual_adl_halt(now_ms)
            {
                self.halt_risk_flatten_allowed();
                return Ok(PairStepOutcome::HaltedRisk { reason });
            }
            return Ok(PairStepOutcome::Hold {
                reason: format!("{}:limit_price_quantize_failed", leg.as_str()),
            });
        };
        let reducible_abs = (self.core.inv_primary() + self.core.inv_hedge())
            .abs()
            .min(leg_pos.abs());
        let base_req = self.build_slice_plan_request(
            leg,
            qty,
            leg_pos,
            is_buy,
            true,
            wire_px,
            primary_price_scale,
        );
        let target_qty =
            adjust_clipped_single_reduce_qty(qty, reducible_abs, self.dust_qty, base_req);
        let confirmed_ms = self.confirmed_unplanned_residual_since_ms();
        let start = std::time::Instant::now();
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
        if let Some(since) = confirmed_ms {
            tracing::info!(pair_id=%self.cfg.pair_id,leg=leg.as_str(),confirmed_ms=since,
                decision_ms=now_ms,confirm_to_decision_ms=now_ms.saturating_sub(since),
                dispatch_elapsed_us=start.elapsed().as_micros() as u64,
                "pair_basis_residual_dispatch_timing");
        }
        let record_fill = |this: &mut Self,
                           fx: &mut super::cash::SingleReduceFx<'_, '_>,
                           filled: Decimal,
                           avg_px: Option<Decimal>,
                           post_ms: u64| {
            let delta = if is_buy { filled } else { -filled };
            let (p_inv, h_inv) = match leg {
                LegRole::Primary => (this.core.inv_primary() + delta, this.core.inv_hedge()),
                LegRole::Hedge => (this.core.inv_primary(), this.core.inv_hedge() + delta),
            };
            let other_rx = other_receipt_ms.map_or(0, |rx| metrics::bounded_receipt_ms(rx, now_ms));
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
            if filled > Decimal::ZERO {
                let (d_fx, s_fx) = (fx.decision_fx, fx.sample.as_deref_mut());
                this.record_single_reduce_settlement_fx(
                    leg,
                    is_buy,
                    filled,
                    avg_px,
                    limit_price,
                    d_fx,
                    post_ms,
                    s_fx,
                );
            }
        };
        match out {
            Ok(CappedDispatchOutcome::Done {
                filled,
                mut avg_px,
                mut post_ms,
                slices,
            }) => {
                if filled > Decimal::ZERO && avg_px.is_none() {
                    let d = if is_buy { filled } else { -filled };
                    if (self.core.inv_primary() + self.core.inv_hedge() + d).abs() <= self.dust_qty
                    {
                        avg_px = self
                            .backfill_slice_vwaps(leg, &slices, filled, avg_px)
                            .await;
                        post_ms = sample_now().max(post_ms);
                    }
                }
                let prev_gross = self.core.inv_primary().abs() + self.core.inv_hedge().abs();
                record_fill(self, &mut fx, filled, avg_px, post_ms);
                if filled > Decimal::ZERO {
                    self.core
                        .record_residual_recovery_progress(prev_gross, post_ms);
                }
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
                    record_fill(self, &mut fx, filled, avg_px, post_ms);
                } else {
                    self.clear_in_flight_no_fill(post_ms);
                }
                self.halt_uncertain();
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
                    record_fill(self, &mut fx, filled, avg_px, post_ms);
                } else {
                    self.core.clear_undispatched_in_flight();
                }
                if let Some(BasisCoreAction::HaltAndFlatten {
                    reason: adl_reason, ..
                }) = self.core.check_unplanned_residual_adl_halt(post_ms)
                {
                    self.halt_risk_flatten_allowed();
                    return Ok(PairStepOutcome::HaltedRisk { reason: adl_reason });
                }
                if filled > Decimal::ZERO {
                    return Ok(PairStepOutcome::SingleLegReduced { leg, filled });
                }
                Ok(PairStepOutcome::Hold { reason })
            }
            Err((err, filled, avg_px, post_ms)) => {
                if filled > Decimal::ZERO {
                    record_fill(self, &mut fx, filled, avg_px, post_ms);
                } else {
                    self.clear_in_flight_no_fill(post_ms);
                }
                if self.journal.is_some() || filled > Decimal::ZERO {
                    self.halt_uncertain();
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
