//! Priority 0 residual resolution, active ADL breach classification, opposite-sign sub-min stub
//! fallthrough, cross-leg fallback, and sequential full-leg close for [`BasisCoreEngine`].

use super::{
    BasisCoreAction, BasisCoreEngine, Decimal, NormalizedLegBook, PairedLeg,
    ResidualRecoveryPolicy, ToPrimitive, protective_limit, quantize_step_qty,
};
use crate::strategy::tail_risk::{AdlDeltaAction, NetDeltaSnapshot, evaluate_adl_delta_breaker};

const fn other_leg(leg: PairedLeg) -> PairedLeg {
    match leg {
        PairedLeg::Primary => PairedLeg::Hedge,
        PairedLeg::Hedge => PairedLeg::Primary,
    }
}

impl BasisCoreEngine {
    fn has_opposite_sign_dual_open(&self) -> bool {
        (self.inv_primary > self.dust_qty && self.inv_hedge < -self.dust_qty)
            || (self.inv_primary < -self.dust_qty && self.inv_hedge > self.dust_qty)
    }

    fn excess_leg_for_residual(&self, net_residual: Decimal) -> Option<PairedLeg> {
        let p_el = (net_residual > Decimal::ZERO && self.inv_primary > Decimal::ZERO)
            || (net_residual < Decimal::ZERO && self.inv_primary < Decimal::ZERO);
        let h_el = (net_residual > Decimal::ZERO && self.inv_hedge > Decimal::ZERO)
            || (net_residual < Decimal::ZERO && self.inv_hedge < Decimal::ZERO);
        match (p_el, h_el) {
            (true, true) => Some(if self.inv_primary.abs() >= self.inv_hedge.abs() {
                PairedLeg::Primary
            } else {
                PairedLeg::Hedge
            }),
            (true, false) => Some(PairedLeg::Primary),
            (false, true) => Some(PairedLeg::Hedge),
            (false, false) => None,
        }
    }

    pub(super) fn is_partial_trim_venue_impossible(
        &self,
        leg: PairedLeg,
        bbo: Option<(Decimal, Decimal)>,
        net_residual: Decimal,
    ) -> bool {
        let (step_size, min_order_size, min_order_notional_usd) = match leg {
            PairedLeg::Primary => (
                self.constraints.primary_step_size,
                self.constraints.primary_min_order_size,
                self.constraints.primary_min_order_notional_usd,
            ),
            PairedLeg::Hedge => (
                self.constraints.hedge_step_size,
                self.constraints.hedge_min_order_size,
                self.constraints.hedge_min_order_notional_usd,
            ),
        };
        let Ok(q_target) = quantize_step_qty(net_residual.abs(), step_size) else {
            return true;
        };
        if q_target <= Decimal::ZERO || q_target < min_order_size {
            return true;
        }
        let Some((bid_px, ask_px)) = bbo else {
            return false;
        };
        if bid_px <= Decimal::ZERO || ask_px <= Decimal::ZERO {
            return false;
        }
        let is_buy = net_residual < Decimal::ZERO;
        let touch = if is_buy { ask_px } else { bid_px };
        // Match `build_single_leg_residual`'s exact `self.residual_slippage_bps()` conservative price.
        let Some(limit_price) = protective_limit(touch, is_buy, self.residual_slippage_bps())
        else {
            return false;
        };
        let cons_px = touch.min(limit_price);
        q_target
            .checked_mul(cons_px)
            .and_then(|v| v.to_f64())
            .is_some_and(|n| n < min_order_notional_usd)
    }

    fn structural_paired_exit_clip(
        &self,
        primary_bbo: Option<(Decimal, Decimal)>,
        hedge_bbo: Option<(Decimal, Decimal)>,
        eff_slippage_bps: f64,
    ) -> Option<Decimal> {
        if !self.has_opposite_sign_dual_open() {
            return None;
        }
        let (Some((p_bid, p_ask)), Some((h_bid, h_ask))) = (primary_bbo, hedge_bbo) else {
            return None;
        };
        if p_bid <= Decimal::ZERO
            || p_ask <= Decimal::ZERO
            || h_bid <= Decimal::ZERO
            || h_ask <= Decimal::ZERO
        {
            return None;
        }
        let depth = self
            .inv_primary
            .abs()
            .max(self.inv_hedge.abs())
            .max(Decimal::ONE);
        let p_synth = NormalizedLegBook::from_l1(1, 1, p_bid, depth, p_ask, depth).ok()?;
        let h_synth = NormalizedLegBook::from_l1(1, 1, h_bid, depth, h_ask, depth).ok()?;
        let direction_primary_buy = self.inv_primary < Decimal::ZERO;
        let (p_touch, h_touch) = if direction_primary_buy {
            (p_ask, h_bid)
        } else {
            (p_bid, h_ask)
        };
        let p_lim = protective_limit(p_touch, direction_primary_buy, eff_slippage_bps)?;
        let h_lim = protective_limit(h_touch, !direction_primary_buy, eff_slippage_bps)?;
        let qty = self.size_paired_exit_qty(
            direction_primary_buy,
            &p_synth,
            &h_synth,
            p_lim,
            h_lim,
            (depth, depth),
            eff_slippage_bps,
            None,
            None,
        );
        self.validate_exit_qty(
            qty,
            (&p_synth, &h_synth),
            direction_primary_buy,
            (p_lim, h_lim),
        )
        .is_ok()
        .then_some(qty)
    }

    fn has_legal_paired_exit_structurally(
        &self,
        primary_bbo: Option<(Decimal, Decimal)>,
        hedge_bbo: Option<(Decimal, Decimal)>,
        eff_slippage_bps: f64,
    ) -> bool {
        if self.paired_exit_venue_unfeasible {
            return false;
        }
        self.structural_paired_exit_clip(primary_bbo, hedge_bbo, eff_slippage_bps)
            .is_some()
    }

    /// Latch that coordinator-level venue checks (`orphan_unwind_slippage_bps`, native FX wire
    /// notional, or wire-tick quantization) proved no full-structural paired exit clip is feasible
    /// for the current opposite-sign residual tail, arming Priority 0 sequential full-leg close
    /// until `(inv_primary, inv_hedge)` changes.
    pub fn mark_paired_exit_venue_unfeasible(
        &mut self,
        now_ms: u64,
        attempted_qty: Decimal,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
    ) {
        let net_residual = self.inv_primary + self.inv_hedge;
        if self.config.residual_policy != ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg
            || !self.has_opposite_sign_dual_open()
            || net_residual.abs() <= self.dust_qty
        {
            return;
        }
        let Some(leg) = self.excess_leg_for_residual(net_residual) else {
            return;
        };
        let leg_bbo = match leg {
            PairedLeg::Primary => (eval_primary.bid_px, eval_primary.ask_px),
            PairedLeg::Hedge => (hedge_book.bid_px, hedge_book.ask_px),
        };
        if !self.is_partial_trim_venue_impossible(leg, Some(leg_bbo), net_residual) {
            return;
        }
        let structural_qty = self
            .structural_paired_exit_clip(
                Some((eval_primary.bid_px, eval_primary.ask_px)),
                Some((hedge_book.bid_px, hedge_book.ask_px)),
                self.last_eff_slippage_bps,
            )
            .unwrap_or(Decimal::ZERO);
        if structural_qty > Decimal::ZERO && attempted_qty < structural_qty {
            return;
        }
        self.paired_exit_venue_unfeasible = true;
        if self.has_active_adl_delta_breach() && self.unplanned_residual_since_ms.is_none() {
            self.unplanned_residual_since_ms = Some(now_ms);
        }
    }

    fn is_unpairable_sub_min_stub(
        &self,
        primary_bbo: Option<(Decimal, Decimal)>,
        hedge_bbo: Option<(Decimal, Decimal)>,
        eff_slippage_bps: f64,
    ) -> bool {
        if self.config.residual_policy != ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg
            || !self.has_opposite_sign_dual_open()
        {
            return false;
        }
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return false;
        }
        if self.paired_exit_venue_unfeasible {
            return true;
        }
        let Some(leg) = self.excess_leg_for_residual(net_residual) else {
            return false;
        };
        let leg_bbo = match leg {
            PairedLeg::Primary => primary_bbo,
            PairedLeg::Hedge => hedge_bbo,
        };
        primary_bbo.is_some()
            && hedge_bbo.is_some()
            && self.is_partial_trim_venue_impossible(leg, leg_bbo, net_residual)
            && !self.has_legal_paired_exit_structurally(primary_bbo, hedge_bbo, eff_slippage_bps)
    }

    pub(super) fn check_active_breach_sla_halt(
        &mut self,
        now_ms: u64,
        net_residual: Decimal,
    ) -> Option<BasisCoreAction> {
        self.check_since_sla_halt(self.unplanned_residual_since_ms?, now_ms, net_residual)
    }

    pub(super) fn check_since_sla_halt(
        &mut self,
        since_ms: u64,
        now_ms: u64,
        net_residual: Decimal,
    ) -> Option<BasisCoreAction> {
        if since_ms == 0 || since_ms > now_ms {
            self.reset_persist();
            self.counters.adl_halts_emitted += 1;
            return Some(BasisCoreAction::HaltAndFlatten {
                net_delta_base: net_residual.to_f64().unwrap_or(0.0),
                elapsed_ms: 0,
                reason: format!("invalid or future unplanned_since_ms ({since_ms} vs {now_ms})"),
            });
        }
        let elapsed_ms = now_ms.saturating_sub(since_ms);
        if elapsed_ms > self.config.adl_delta_breaker.halt_sla_ms {
            self.reset_persist();
            self.counters.adl_halts_emitted += 1;
            return Some(BasisCoreAction::HaltAndFlatten {
                net_delta_base: net_residual.to_f64().unwrap_or(0.0),
                elapsed_ms,
                reason: format!(
                    "adl_delta_sla_breached: unpairable residual elapsed={}ms > {}ms",
                    elapsed_ms, self.config.adl_delta_breaker.halt_sla_ms
                ),
            });
        }
        None
    }

    pub(super) fn record_blocked_forced_paired_exit(
        &mut self,
        now_ms: u64,
        net_residual: Decimal,
    ) -> Option<BasisCoreAction> {
        let since_ms = *self
            .forced_paired_exit_blocked_since_ms
            .get_or_insert(now_ms);
        self.check_since_sla_halt(since_ms, now_ms, net_residual)
    }

    /// True iff `|inv_primary + inv_hedge| > dust_qty` and [`evaluate_adl_delta_breaker`] exceeds
    /// the `Balanced` (`<= 1%`) tolerance (even if a sub-min stub falls through to forced IOC exit).
    pub fn is_emergency_adl_delta_breach(&self) -> bool {
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return false;
        }
        let snap = NetDeltaSnapshot {
            now_ms: 1,
            unplanned_since_ms: None,
            target_leg_base: self.inv_primary.to_f64().unwrap_or(f64::NAN),
            hedge_leg_base: self.inv_hedge.to_f64().unwrap_or(f64::NAN),
            reference_gross_base: self
                .inv_primary
                .abs()
                .max(self.inv_hedge.abs())
                .to_f64()
                .unwrap_or(f64::NAN),
        };
        !matches!(
            evaluate_adl_delta_breaker(&self.config.adl_delta_breaker, &snap),
            Ok(AdlDeltaAction::Balanced { .. })
        )
    }

    /// True iff a `> 1%` ADL breach fell through Priority 0 because partial single-leg trimming is
    /// venue-impossible while a paired exit is structurally legal; Priority 1 must exit via
    /// unconditional immediate IOC instead of waiting on basis edge or passive timers.
    pub(super) fn is_forced_paired_exit_for_adl_breach(
        &self,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        eff_slippage_bps: f64,
    ) -> bool {
        self.is_material_paired_exit_adl_breach()
            && self.is_paired_exitable_sub_min_stub(
                Some((primary.bid_px, primary.ask_px)),
                Some((hedge.bid_px, hedge.ask_px)),
                eff_slippage_bps,
            )
    }

    fn is_paired_exitable_sub_min_stub(
        &self,
        primary_bbo: Option<(Decimal, Decimal)>,
        hedge_bbo: Option<(Decimal, Decimal)>,
        eff_slippage_bps: f64,
    ) -> bool {
        if self.config.residual_policy != ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg
            || !self.has_opposite_sign_dual_open()
        {
            return false;
        }
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return false;
        }
        let Some(leg) = self.excess_leg_for_residual(net_residual) else {
            return false;
        };
        let leg_bbo = match leg {
            PairedLeg::Primary => primary_bbo,
            PairedLeg::Hedge => hedge_bbo,
        };
        self.is_partial_trim_venue_impossible(leg, leg_bbo, net_residual)
            && self.has_legal_paired_exit_structurally(primary_bbo, hedge_bbo, eff_slippage_bps)
    }

    fn try_emit_single_leg_residual(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        target_delta: Decimal,
        require_reduce_only: bool,
        require_full_close: bool,
    ) -> Option<BasisCoreAction> {
        let (is_buy, qty, limit_price, reduce_only) =
            self.build_single_leg_residual(leg, book, target_delta, require_reduce_only)?;
        if require_full_close {
            let leg_pos = match leg {
                PairedLeg::Primary => self.inv_primary,
                PairedLeg::Hedge => self.inv_hedge,
            };
            if leg_pos.abs() - qty > self.dust_qty {
                return None;
            }
        }
        self.residual_blocked_reason = None;
        self.reset_persist();
        self.in_flight = true;
        Some(match leg {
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
        })
    }

    fn try_emit_full_leg_close(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
    ) -> Option<BasisCoreAction> {
        let leg_pos = match leg {
            PairedLeg::Primary => self.inv_primary,
            PairedLeg::Hedge => self.inv_hedge,
        };
        if leg_pos.abs() <= self.dust_qty {
            return None;
        }
        self.try_emit_single_leg_residual(leg, book, leg_pos, true, true)
    }

    /// True iff `|inv_primary + inv_hedge| > dust_qty` AND [`evaluate_adl_delta_breaker`]
    /// classifies the position as an active ADL breach that is NOT a venue-irreducible sub-min
    /// stub on opposite-sign inventory with legal paired exit clips still available.
    ///
    /// Single source of truth for stamping `unplanned_residual_since_ms`, arming `200 ms` ADL
    /// halt checks, and granting exclusive portfolio-wide preemption.
    pub fn has_active_adl_delta_breach(&self) -> bool {
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() <= self.dust_qty {
            return false;
        }
        let snap = NetDeltaSnapshot {
            now_ms: 1,
            unplanned_since_ms: None,
            target_leg_base: self.inv_primary.to_f64().unwrap_or(f64::NAN),
            hedge_leg_base: self.inv_hedge.to_f64().unwrap_or(f64::NAN),
            reference_gross_base: self
                .inv_primary
                .abs()
                .max(self.inv_hedge.abs())
                .to_f64()
                .unwrap_or(f64::NAN),
        };
        match evaluate_adl_delta_breaker(&self.config.adl_delta_breaker, &snap) {
            Ok(AdlDeltaAction::Balanced { .. }) => self.is_unpairable_sub_min_stub(
                self.last_primary_bbo,
                self.last_hedge_bbo,
                self.last_eff_slippage_bps,
            ),
            Ok(AdlDeltaAction::EmergencyReduceLeg { .. }) => !self.is_paired_exitable_sub_min_stub(
                self.last_primary_bbo,
                self.last_hedge_bbo,
                self.last_eff_slippage_bps,
            ),
            Err(_) | Ok(AdlDeltaAction::HaltAndFlatten { .. }) => true,
        }
    }

    /// Priority 0 residual evaluator: enforces ADL halts, cross-leg `reduce_only` fallback,
    /// paired-exit fallthrough on venue-irreducible sub-min stubs, and sequential full-leg closes
    /// when a dual-open tail is too small for any legal paired exit.
    pub(super) fn resolve_priority0_residual(
        &mut self,
        now_ms: u64,
        primary: &NormalizedLegBook,
        hedge: &NormalizedLegBook,
        net_residual: Decimal,
        eff_slippage_bps: f64,
        corrupt_fx_fallback: bool,
    ) -> Option<BasisCoreAction> {
        let strict_reduce =
            self.config.residual_policy == ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
        let book_for = |leg: PairedLeg| match leg {
            PairedLeg::Primary => primary,
            PairedLeg::Hedge => hedge,
        };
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
                if strict_reduce {
                    let unpairable = self.is_unpairable_sub_min_stub(
                        Some((primary.bid_px, primary.ask_px)),
                        Some((hedge.bid_px, hedge.ask_px)),
                        eff_slippage_bps,
                    );
                    if unpairable {
                        if self.unplanned_residual_since_ms.is_none() {
                            self.unplanned_residual_since_ms = Some(now_ms);
                        }
                        if let Some(halt) = self.check_active_breach_sla_halt(now_ms, net_residual)
                        {
                            return Some(halt);
                        }
                    }
                    if let Some(pref) = self.excess_leg_for_residual(net_residual) {
                        let alt = other_leg(pref);
                        if let Some(action) = self
                            .try_emit_single_leg_residual(
                                pref,
                                book_for(pref),
                                net_residual,
                                true,
                                false,
                            )
                            .or_else(|| {
                                self.try_emit_single_leg_residual(
                                    alt,
                                    book_for(alt),
                                    net_residual,
                                    true,
                                    false,
                                )
                            })
                        {
                            return Some(action);
                        }
                        if unpairable {
                            if let Some(action) = self
                                .try_emit_full_leg_close(pref, book_for(pref))
                                .or_else(|| self.try_emit_full_leg_close(alt, book_for(alt)))
                            {
                                return Some(action);
                            }
                            self.reset_persist();
                            let reason = self.classify_residual_block_reason(
                                pref,
                                book_for(pref),
                                net_residual,
                                strict_reduce,
                            );
                            self.residual_blocked_reason = Some(reason);
                            self.counters.residual_blocked += 1;
                            return Some(BasisCoreAction::Hold { reason });
                        }
                    }
                } else if let Some(action) = self.try_emit_single_leg_residual(
                    PairedLeg::Hedge,
                    hedge,
                    net_residual,
                    false,
                    false,
                ) {
                    return Some(action);
                }
                None
            }
            Ok(AdlDeltaAction::EmergencyReduceLeg { leg, .. }) => {
                if strict_reduce {
                    let alt = other_leg(leg);
                    if let Some(action) = self
                        .try_emit_single_leg_residual(leg, book_for(leg), net_residual, true, false)
                        .or_else(|| {
                            self.try_emit_single_leg_residual(
                                alt,
                                book_for(alt),
                                net_residual,
                                true,
                                false,
                            )
                        })
                    {
                        return Some(action);
                    }
                    let pref_book = book_for(leg);
                    if self.has_opposite_sign_dual_open()
                        && self.is_partial_trim_venue_impossible(
                            leg,
                            Some((pref_book.bid_px, pref_book.ask_px)),
                            net_residual,
                        )
                    {
                        let paired_exit_legal = self.has_legal_paired_exit_structurally(
                            Some((primary.bid_px, primary.ask_px)),
                            Some((hedge.bid_px, hedge.ask_px)),
                            eff_slippage_bps,
                        );
                        if paired_exit_legal {
                            if !corrupt_fx_fallback {
                                return None;
                            }
                        } else if let Some(action) = self
                            .try_emit_full_leg_close(leg, pref_book)
                            .or_else(|| self.try_emit_full_leg_close(alt, book_for(alt)))
                        {
                            return Some(action);
                        }
                    }
                    if self.unplanned_residual_since_ms.is_none() {
                        self.unplanned_residual_since_ms = Some(now_ms);
                    }
                    if corrupt_fx_fallback && self.is_material_paired_exit_adl_breach() {
                        self.forced_paired_exit_blocked_since_ms
                            .get_or_insert(now_ms);
                    }
                    if let Some(halt) = self.check_active_breach_sla_halt(now_ms, net_residual) {
                        return Some(halt);
                    }
                    self.reset_persist();
                    let reason = self.classify_residual_block_reason(
                        leg,
                        pref_book,
                        net_residual,
                        strict_reduce,
                    );
                    self.residual_blocked_reason = Some(reason);
                    self.counters.residual_blocked += 1;
                    Some(BasisCoreAction::Hold { reason })
                } else {
                    if let Some(action) = self.try_emit_single_leg_residual(
                        PairedLeg::Hedge,
                        hedge,
                        net_residual,
                        false,
                        false,
                    ) {
                        return Some(action);
                    }
                    self.reset_persist();
                    let reason = self.classify_residual_block_reason(
                        PairedLeg::Hedge,
                        hedge,
                        net_residual,
                        false,
                    );
                    self.residual_blocked_reason = Some(reason);
                    self.counters.residual_blocked += 1;
                    Some(BasisCoreAction::Hold { reason })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::wp1_shared_fixtures::shared_basis_core_config;
    use super::super::{
        BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisLegConstraints,
        NormalizedLegBook, ResidualRecoveryPolicy,
    };
    use crate::daily_loss::DailyLossGuard;
    use crate::strategy::kalman_basis::SessionRegime;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn mk_engine() -> BasisCoreEngine {
        let mut cfg = shared_basis_core_config();
        cfg.residual_policy = ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg;
        cfg.max_order_usd = 50.0;
        cfg.slippage_bps = 8.0;
        cfg.persist_ms = 0;
        let constraints = BasisLegConstraints {
            primary_step_size: d("0.01"),
            hedge_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_min_order_notional_usd: 10.0,
            primary_full_close_min_size_exempt: false,
            hedge_full_close_min_size_exempt: false,
        };
        BasisCoreEngine::new(cfg, constraints).unwrap()
    }

    #[test]
    fn carbon_r7_p1_1_sub_1pct_unpairable_tail_closes_and_enforces_200ms_sla_halt() {
        let guard = DailyLossGuard::open(None, 0.05, 500.0, 1_000).unwrap();

        // 1. (-1.00, +1.01) at $9.00 (0.990% <= 1%, Balanced): $9.00 < $10.00 Hedge min notional
        // makes paired exit structurally illegal -> emits full-leg Hedge SELL 1.01 then Primary BUY 1.00.
        let mut eng = mk_engine();
        eng.reconcile_positions(d("-1.00"), d("1.01"), 1_000, 1_000, 1_000);
        let p = NormalizedLegBook::from_l1(2_000, 2_000, d("8.98"), d("50"), d("9.00"), d("50"))
            .unwrap();
        let h = NormalizedLegBook::from_l1(2_000, 2_000, d("9.00"), d("50"), d("9.02"), d("50"))
            .unwrap();
        let act1 = eng.on_books(BasisCoreBooksInput {
            now_ms: 2_000,
            primary: &p,
            hedge: &h,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        });
        assert!(matches!(
            act1,
            BasisCoreAction::EmergencyReduceHedge { is_buy: false, qty, reduce_only: true, .. } if qty == d("1.01")
        ));
        assert!(eng.has_active_adl_delta_breach());
        eng.reconcile_positions(d("-1.00"), Decimal::ZERO, 2_000, 2_000, 2_010);
        let act2 = eng.on_books(BasisCoreBooksInput {
            now_ms: 2_010,
            primary: &p,
            hedge: &h,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        });
        assert!(matches!(
            act2,
            BasisCoreAction::EmergencyReducePrimary { is_buy: true, qty, reduce_only: true, .. } if qty == d("1.00")
        ));

        // 2. Thin books on the same <= 1% active breach MUST hold within 200ms and HaltAndFlatten
        // at >200ms (both inside check_unplanned_residual_adl_halt and on_books) so sibling slots
        // can never be preempted past halt_sla_ms.
        let mut thin_eng = mk_engine();
        thin_eng.reconcile_positions(d("-1.00"), d("1.01"), 1_000, 1_000, 1_000);
        let p_thin =
            NormalizedLegBook::from_l1(2_000, 2_000, d("8.98"), d("0.10"), d("9.00"), d("0.10"))
                .unwrap();
        let h_thin =
            NormalizedLegBook::from_l1(2_000, 2_000, d("9.00"), d("0.10"), d("9.02"), d("0.10"))
                .unwrap();
        assert_eq!(
            thin_eng.on_books(BasisCoreBooksInput {
                now_ms: 2_000,
                primary: &p_thin,
                hedge: &h_thin,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            }),
            BasisCoreAction::Hold {
                reason: "residual_recovery_blocked"
            }
        );
        assert!(thin_eng.has_active_adl_delta_breach());
        assert_eq!(thin_eng.unplanned_residual_since_ms(), Some(2_000));
        assert!(thin_eng.check_unplanned_residual_adl_halt(2_150).is_none());
        assert!(matches!(
            thin_eng.check_unplanned_residual_adl_halt(2_201),
            Some(BasisCoreAction::HaltAndFlatten {
                elapsed_ms: 201,
                ..
            })
        ));
        let p_late =
            NormalizedLegBook::from_l1(2_201, 2_201, d("8.98"), d("0.10"), d("9.00"), d("0.10"))
                .unwrap();
        let h_late =
            NormalizedLegBook::from_l1(2_201, 2_201, d("9.00"), d("0.10"), d("9.02"), d("0.10"))
                .unwrap();
        assert!(matches!(
            thin_eng.on_books(BasisCoreBooksInput {
                now_ms: 2_201,
                primary: &p_late,
                hedge: &h_late,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            }),
            BasisCoreAction::HaltAndFlatten {
                elapsed_ms: 201,
                ..
            }
        ));
    }
}
