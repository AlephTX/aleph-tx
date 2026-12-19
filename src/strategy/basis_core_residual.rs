//! Single-leg residual sizing, ADL timeout escalation, and flat-leg outage rescue for
//! [`BasisCoreEngine`].

use super::exit_sizing::is_exempt_full_close_sub_min_size;
use super::{
    BasisCoreAction, BasisCoreEngine, Decimal, NormalizedLegBook, PairedLeg,
    ResidualRecoveryPolicy, ToPrimitive, protective_limit, quantize_step_qty,
};
use crate::strategy::tail_risk::{AdlDeltaAction, NetDeltaSnapshot, evaluate_adl_delta_breaker};
use rust_decimal::RoundingStrategy;

fn ceil_step_for_notional(
    min_order_notional_usd: f64,
    cons_px: Decimal,
    step_size: Decimal,
) -> Option<Decimal> {
    if !min_order_notional_usd.is_finite()
        || min_order_notional_usd <= 0.0
        || cons_px <= Decimal::ZERO
        || step_size <= Decimal::ZERO
    {
        return Some(step_size);
    }
    let min_ntl = Decimal::try_from(min_order_notional_usd).ok()?;
    let step_ntl = cons_px
        .checked_mul(step_size)
        .filter(|v| *v > Decimal::ZERO)?;
    let mut units = min_ntl
        .checked_div(step_ntl)?
        .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
        .to_u128()?
        .max(1);
    for _ in 0..8 {
        let q = Decimal::from(units).checked_mul(step_size)?;
        if q.checked_mul(cons_px).is_some_and(|n| n >= min_ntl) {
            return Some(q.normalize());
        }
        units = units.checked_add(1)?;
    }
    None
}

impl BasisCoreEngine {
    pub(super) fn classify_residual_block_reason(
        &self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        target_delta: Decimal,
        strict_reduce: bool,
    ) -> &'static str {
        if strict_reduce {
            return "residual_recovery_blocked";
        }
        let (leg_pos, step_size, min_order_size, min_order_notional_usd, full_close_exempt) =
            match leg {
                PairedLeg::Primary => (
                    self.inv_primary,
                    self.constraints.primary_step_size,
                    self.constraints.primary_min_order_size,
                    self.constraints.primary_min_order_notional_usd,
                    self.constraints.primary_full_close_min_size_exempt,
                ),
                PairedLeg::Hedge => (
                    self.inv_hedge,
                    self.constraints.hedge_step_size,
                    self.constraints.hedge_min_order_size,
                    self.constraints.hedge_min_order_notional_usd,
                    self.constraints.hedge_full_close_min_size_exempt,
                ),
            };
        let is_buy = target_delta < Decimal::ZERO;
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        let Some(limit_price) = protective_limit(touch, is_buy, self.config.slippage_bps) else {
            return "invalid_hedge_limit";
        };
        let cons_px = touch.min(limit_price);
        let q_target = quantize_step_qty(target_delta.abs(), step_size).unwrap_or(Decimal::ZERO);
        let reduce_only_full = (is_buy && leg_pos < Decimal::ZERO && leg_pos.abs() >= q_target)
            || (!is_buy && leg_pos > Decimal::ZERO && leg_pos >= q_target);
        let exempt_sub_min = is_exempt_full_close_sub_min_size(
            full_close_exempt,
            reduce_only_full,
            is_buy,
            q_target,
            leg_pos,
            step_size,
        );
        if q_target <= Decimal::ZERO || (!exempt_sub_min && q_target < min_order_size) {
            return "residual_below_hl_min_lot";
        }
        if !self.residual_qty_ok(
            q_target,
            leg_pos,
            reduce_only_full,
            cons_px,
            min_order_notional_usd,
        ) {
            return "residual_below_hl_min_notional";
        }
        "thin_xyz_hedge_book"
    }

    pub(super) fn build_single_leg_residual(
        &self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        target_delta: Decimal,
        require_reduce_only: bool,
    ) -> Option<(bool, Decimal, Decimal, bool)> {
        let (leg_pos, step_size, min_order_size, min_order_notional_usd, full_close_exempt) =
            match leg {
                PairedLeg::Primary => (
                    self.inv_primary,
                    self.constraints.primary_step_size,
                    self.constraints.primary_min_order_size,
                    self.constraints.primary_min_order_notional_usd,
                    self.constraints.primary_full_close_min_size_exempt,
                ),
                PairedLeg::Hedge => (
                    self.inv_hedge,
                    self.constraints.hedge_step_size,
                    self.constraints.hedge_min_order_size,
                    self.constraints.hedge_min_order_notional_usd,
                    self.constraints.hedge_full_close_min_size_exempt,
                ),
            };
        let is_buy = target_delta < Decimal::ZERO;
        let reducible_qty = if is_buy {
            (-leg_pos).max(Decimal::ZERO)
        } else {
            leg_pos.max(Decimal::ZERO)
        };
        let eff_abs_delta = if require_reduce_only {
            target_delta.abs().min(reducible_qty)
        } else {
            target_delta.abs()
        };
        if eff_abs_delta <= Decimal::ZERO {
            return None;
        }
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        let limit_price = protective_limit(touch, is_buy, self.config.slippage_bps)?;
        let cons_px = touch.min(limit_price);
        let q_target = quantize_step_qty(eff_abs_delta, step_size).ok()?;
        let reduce_only_full = (is_buy && leg_pos < Decimal::ZERO && leg_pos.abs() >= q_target)
            || (!is_buy && leg_pos > Decimal::ZERO && leg_pos >= q_target);
        if require_reduce_only && !reduce_only_full {
            return None;
        }
        let target_exempt = is_exempt_full_close_sub_min_size(
            full_close_exempt,
            reduce_only_full,
            is_buy,
            q_target,
            leg_pos,
            step_size,
        );
        if q_target <= Decimal::ZERO || (!target_exempt && q_target < min_order_size) {
            return None;
        }
        if !self.residual_qty_ok(
            q_target,
            leg_pos,
            reduce_only_full,
            cons_px,
            min_order_notional_usd,
        ) {
            return None;
        }

        let visible = book.visible_size_within_limit(is_buy, limit_price);
        let cap_qty =
            self.config
                .leg_capacity(touch.max(limit_price), leg_pos, is_buy, reduce_only_full);
        let eff_and_vis = eff_abs_delta.min(visible);
        let raw_qty = eff_and_vis.min(cap_qty);
        if raw_qty <= Decimal::ZERO {
            return None;
        }
        let mut qty = quantize_step_qty(raw_qty, step_size).ok()?;
        // Whenever `qty` is clipped below `eff_abs_delta` (by either `max_order_usd` or visible
        // book depth) on a reduce-only recovery, evaluate the ACTUAL remaining net delta
        // `rem_delta = eff_abs_delta - qty` against the post-fill leg position so neither
        // single-leg nor dual-open partial-ADL residuals strand an unclosable stub on Tick 2.
        let rem_delta = (eff_abs_delta - qty).max(Decimal::ZERO);
        if qty > Decimal::ZERO && reduce_only_full && rem_delta > self.dust_qty {
            let rem_leg_abs = (leg_pos.abs() - qty).max(Decimal::ZERO);
            let rem_leg_pos = if leg_pos.is_sign_negative() {
                -rem_leg_abs
            } else {
                rem_leg_abs
            };
            let rem_q = quantize_step_qty(rem_delta, step_size).unwrap_or(Decimal::ZERO);
            let rem_exempt = is_exempt_full_close_sub_min_size(
                full_close_exempt,
                true,
                is_buy,
                rem_q,
                rem_leg_pos,
                step_size,
            );
            let rem_legal = rem_q > Decimal::ZERO
                && (rem_exempt || rem_q >= min_order_size)
                && self.residual_qty_ok(rem_q, rem_leg_pos, true, cons_px, min_order_notional_usd);
            if !rem_legal {
                let final_is_full_close = (leg_pos.abs() - eff_abs_delta) <= self.dust_qty;
                let size_floor = if full_close_exempt && final_is_full_close {
                    step_size
                } else {
                    min_order_size
                };
                let ntl_floor = if final_is_full_close {
                    step_size
                } else {
                    ceil_step_for_notional(min_order_notional_usd, cons_px, step_size)
                        .unwrap_or(eff_abs_delta)
                };
                let min_rem = size_floor.max(ntl_floor);
                if eff_abs_delta > min_rem {
                    let stepped = quantize_step_qty(eff_abs_delta - min_rem, step_size)
                        .unwrap_or(Decimal::ZERO);
                    let new_rem_abs = (leg_pos.abs() - stepped).max(Decimal::ZERO);
                    let new_rem_pos = if leg_pos.is_sign_negative() {
                        -new_rem_abs
                    } else {
                        new_rem_abs
                    };
                    let new_rem_q =
                        quantize_step_qty((eff_abs_delta - stepped).max(Decimal::ZERO), step_size)
                            .unwrap_or(Decimal::ZERO);
                    let new_rem_exempt = is_exempt_full_close_sub_min_size(
                        full_close_exempt,
                        true,
                        is_buy,
                        new_rem_q,
                        new_rem_pos,
                        step_size,
                    );
                    if stepped > Decimal::ZERO
                        && stepped < qty
                        && stepped >= min_order_size
                        && self.residual_qty_ok(
                            stepped,
                            leg_pos,
                            true,
                            cons_px,
                            min_order_notional_usd,
                        )
                        && new_rem_q > Decimal::ZERO
                        && (new_rem_exempt || new_rem_q >= min_order_size)
                        && self.residual_qty_ok(
                            new_rem_q,
                            new_rem_pos,
                            true,
                            cons_px,
                            min_order_notional_usd,
                        )
                    {
                        qty = stepped;
                    }
                }
            }
        }
        let reduce_only = (is_buy && leg_pos < Decimal::ZERO && leg_pos.abs() >= qty)
            || (!is_buy && leg_pos > Decimal::ZERO && leg_pos >= qty);
        if require_reduce_only && !reduce_only {
            return None;
        }
        let qty_exempt = is_exempt_full_close_sub_min_size(
            full_close_exempt,
            reduce_only,
            is_buy,
            qty,
            leg_pos,
            step_size,
        );
        if qty <= Decimal::ZERO
            || (!qty_exempt && qty < min_order_size)
            || !self.residual_qty_ok(qty, leg_pos, reduce_only, cons_px, min_order_notional_usd)
        {
            return None;
        }
        Some((is_buy, qty, limit_price, reduce_only))
    }

    /// True iff `is_emergency_adl_delta_breach()` holds AND the residual is NOT merely a benign
    /// single-lot (`<= shared_step`) rounding stub within `5x` the ADL tolerance on a paired-exitable
    /// position (e.g. `(-0.52, +0.53)` in `carbon_r5_p0_1` / `carbon_r6_p1_1`).
    pub fn is_material_paired_exit_adl_breach(&self) -> bool {
        if !self.is_emergency_adl_delta_breach() {
            return false;
        }
        let net_abs = (self.inv_primary + self.inv_hedge).abs();
        let gross = self.inv_primary.abs().max(self.inv_hedge.abs());
        let shared_step = super::shared_step_lcm(
            self.constraints.primary_step_size,
            self.constraints.hedge_step_size,
        )
        .unwrap_or_else(|_| {
            self.constraints
                .primary_step_size
                .max(self.constraints.hedge_step_size)
        });
        let single_lot_tail = shared_step > Decimal::ZERO && net_abs <= shared_step;
        let ratio = net_abs
            .to_f64()
            .zip(gross.to_f64())
            .filter(|&(_, g)| g > 0.0)
            .map_or(f64::INFINITY, |(n, g)| n / g);
        let benign_cap = (self.config.adl_delta_breaker.max_unplanned_delta_ratio * 5.0).max(0.05);
        !(single_lot_tail && ratio <= benign_cap)
    }

    pub fn has_blocked_forced_paired_exit(&self) -> bool {
        self.forced_paired_exit_blocked_since_ms.is_some()
            && self.is_material_paired_exit_adl_breach()
    }

    pub fn active_adl_sla_since_ms(&self) -> Option<u64> {
        let earliest = match (
            self.unplanned_residual_since_ms,
            self.forced_paired_exit_blocked_since_ms,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if self.has_active_adl_delta_breach() {
            earliest
        } else {
            self.is_material_paired_exit_adl_breach()
                .then_some(earliest)
                .flatten()
        }
    }

    pub fn record_blocked_forced_exit_if_breach(&mut self, now_ms: u64) -> Option<String> {
        if self.in_flight || now_ms == 0 {
            return None;
        }
        let net = self
            .is_material_paired_exit_adl_breach()
            .then(|| self.inv_primary + self.inv_hedge)?;
        match self.record_blocked_forced_paired_exit(now_ms, net) {
            Some(BasisCoreAction::HaltAndFlatten { reason, .. }) => Some(reason),
            _ => None,
        }
    }

    /// Evaluate the ADL delta breaker for an unplanned residual; returns `Some(HaltAndFlatten)`
    /// whenever the 200 ms SLA is breached or delta state is invalid, even when books are down.
    pub fn check_unplanned_residual_adl_halt(&mut self, now_ms: u64) -> Option<BasisCoreAction> {
        if self.in_flight || now_ms == 0 {
            return None;
        }
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return None;
        }
        if !self.has_active_adl_delta_breach() {
            return self
                .active_adl_sla_since_ms()
                .and_then(|since| self.check_since_sla_halt(since, now_ms, net_residual));
        }
        match self.evaluate_adl_delta(now_ms) {
            Err(err) => {
                self.reset_persist();
                self.counters.adl_halts_emitted += 1;
                Some(BasisCoreAction::HaltAndFlatten {
                    net_delta_base: net_residual.to_f64().unwrap_or(0.0),
                    elapsed_ms: 0,
                    reason: err.to_string(),
                })
            }
            Ok(AdlDeltaAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            }) => {
                self.reset_persist();
                self.counters.adl_halts_emitted += 1;
                Some(BasisCoreAction::HaltAndFlatten {
                    net_delta_base,
                    elapsed_ms,
                    reason,
                })
            }
            Ok(AdlDeltaAction::Balanced { .. }) => {
                self.check_active_breach_sla_halt(now_ms, net_residual)
            }
            Ok(_) => None,
        }
    }

    /// True iff strict reduce-only recovery is active and ONLY `leg` holds confirmed non-dust
    /// inventory while the opposite leg is flat (`<= dust_qty`).
    pub fn has_single_leg_residual_on(&self, leg: PairedLeg) -> bool {
        if self.in_flight
            || self.config.residual_policy != ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg
        {
            return false;
        }
        match leg {
            PairedLeg::Primary => {
                self.inv_primary.abs() > self.dust_qty && self.inv_hedge.abs() <= self.dust_qty
            }
            PairedLeg::Hedge => {
                self.inv_hedge.abs() > self.dust_qty && self.inv_primary.abs() <= self.dust_qty
            }
        }
    }

    /// Attempt strict single-leg `reduce_only` emergency reduction (or ADL SLA halt) using ONLY
    /// the surviving open leg's book when the flat leg's book is absent, stale, or invalid.
    pub fn on_single_leg_residual_book(
        &mut self,
        now_ms: u64,
        leg: PairedLeg,
        book: &NormalizedLegBook,
    ) -> Option<BasisCoreAction> {
        if self.in_flight || now_ms == 0 {
            return None;
        }
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return None;
        }
        let adl_snap = NetDeltaSnapshot {
            now_ms,
            unplanned_since_ms: self.unplanned_residual_since_ms,
            target_leg_base: self.inv_primary.to_f64().unwrap_or(f64::NAN),
            hedge_leg_base: self.inv_hedge.to_f64().unwrap_or(f64::NAN),
            reference_gross_base: self
                .inv_primary
                .abs()
                .max(self.inv_hedge.abs())
                .to_f64()
                .unwrap_or(f64::NAN),
        };
        match evaluate_adl_delta_breaker(&self.config.adl_delta_breaker, &adl_snap) {
            Err(err) => {
                self.reset_persist();
                self.counters.adl_halts_emitted += 1;
                return Some(BasisCoreAction::HaltAndFlatten {
                    net_delta_base: net_residual.to_f64().unwrap_or(0.0),
                    elapsed_ms: 0,
                    reason: err.to_string(),
                });
            }
            Ok(AdlDeltaAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            }) => {
                self.reset_persist();
                self.counters.adl_halts_emitted += 1;
                return Some(BasisCoreAction::HaltAndFlatten {
                    net_delta_base,
                    elapsed_ms,
                    reason,
                });
            }
            Ok(AdlDeltaAction::EmergencyReduceLeg {
                leg: target_leg, ..
            }) if target_leg == leg && self.has_single_leg_residual_on(leg) => {}
            Ok(_) => return None,
        }
        let open_leg_ok = match leg {
            PairedLeg::Primary => self.config.primary_book_problem(now_ms, book).is_none(),
            PairedLeg::Hedge => self.config.hedge_book_problem(now_ms, book).is_none(),
        };
        if !open_leg_ok {
            return None;
        }
        if let Some((is_buy, qty, limit_price, reduce_only)) =
            self.build_single_leg_residual(leg, book, net_residual, true)
        {
            self.residual_blocked_reason = None;
            self.reset_persist();
            self.in_flight = true;
            return Some(match leg {
                PairedLeg::Primary => {
                    self.counters.primary_residual_hedges += 1;
                    BasisCoreAction::EmergencyReducePrimary {
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                    }
                }
                PairedLeg::Hedge => {
                    self.counters.hedge_residual_hedges += 1;
                    BasisCoreAction::EmergencyReduceHedge {
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                    }
                }
            });
        }
        self.reset_persist();
        self.residual_blocked_reason = Some("residual_recovery_blocked");
        self.counters.residual_blocked += 1;
        Some(BasisCoreAction::Hold {
            reason: "residual_recovery_blocked",
        })
    }

    pub(super) fn try_single_leg_residual_on_book_err(
        &mut self,
        now_ms: u64,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
    ) -> Option<BasisCoreAction> {
        if self.has_single_leg_residual_on(PairedLeg::Primary) {
            self.on_single_leg_residual_book(now_ms, PairedLeg::Primary, primary)
        } else if self.has_single_leg_residual_on(PairedLeg::Hedge) {
            self.on_single_leg_residual_book(now_ms, PairedLeg::Hedge, hedge)
        } else {
            if let Some(halt) = self.check_unplanned_residual_adl_halt(now_ms) {
                return Some(halt);
            }
            if !self.has_active_adl_delta_breach()
                && !self.in_flight
                && now_ms > 0
                && self.is_material_paired_exit_adl_breach()
            {
                let net = self.inv_primary + self.inv_hedge;
                return self.record_blocked_forced_paired_exit(now_ms, net);
            }
            None
        }
    }
}
