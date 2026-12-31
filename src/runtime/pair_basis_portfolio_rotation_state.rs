//! Stateful per-portfolio rotation cooldown, challenger priority, passive preemption, and
//! closed-loop structured attribution tracking (`Milestone 22A + 23B + 24B + 25A`).

use super::super::budget::{slot_effective_imr, uses_per_leg_venue_open};
use super::super::ranking::estimate_fast_net_entry_edge_bp_with_policy;
use super::super::{PortfolioTelemetry, SiblingBudgetSnapshot, VirtualSweepOverlay};
use super::{ChallengerMeta, IncumbentReleaseRef};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_rotation::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator,
    RotationAttributionSummary, RotationDecision, RotationEvent, RotationPlan,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, PairStepOutcome,
    effective_equity_after_reserve,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Stateful per-portfolio rotation cooldown, rotated-incumbent re-entry churn guard, and
/// structured per-pair attribution accumulator.
pub(in crate::runtime::pair_basis_portfolio) struct PortfolioRotationState {
    pub(super) last_rotation_ms: Option<u64>,
    reentry_blocked_until_ms: Vec<u64>,
    pending_challenger: Option<(Vec<usize>, usize, u64)>,
    pub(super) pending_passive_preempt: Option<(usize, usize)>,
    pending_passive_rotation: Option<(usize, RotationDecision, f64, Decimal, u64, u64)>,
    active_captures: Vec<PendingChallengerCapture>,
    attribution: RotationAttributionAccumulator,
}

fn compute_live_or_shadow_rotation_fill<P: VenuePort, H: VenuePort>(
    dec: RotationDecision,
    coord: &PairBasisCoordinator<P, H>,
    outcome: Option<&PairStepOutcome>,
    before_open_ntl: f64,
    before_inv_abs: Decimal,
) -> Option<(f64, f64)> {
    if !before_open_ntl.is_finite() || before_open_ntl <= 0.0 || before_inv_abs <= Decimal::ZERO {
        return None;
    }
    match outcome? {
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            realized_edge_bps,
            ..
        } => {
            let after_inv_abs = coord
                .core()
                .inv_primary()
                .abs()
                .max(coord.core().inv_hedge().abs());
            let reduced = (before_inv_abs - after_inv_abs).max(Decimal::ZERO);
            if reduced <= Decimal::ZERO {
                return None;
            }
            let frac = (reduced / before_inv_abs).to_f64()?.clamp(0.0, 1.0);
            let rotated_usd = before_open_ntl * frac;
            let sac = realized_edge_bps
                .filter(|r| r.is_finite())
                .map_or(dec.planned_sacrifice_bps, |r| {
                    (dec.eff_voluntary_exit_bp - r).max(0.0)
                });
            (rotated_usd.is_finite() && rotated_usd > 0.0).then_some((rotated_usd, sac))
        }
        PairStepOutcome::ShadowSignal {
            action_kind: "exit_pair_ioc",
            qty: Some(q),
            ..
        } if *q > Decimal::ZERO => {
            let cfg = coord.config();
            let dust = cfg.primary.step_size.min(cfg.hedge.step_size) * Decimal::new(5, 1);
            let frac = if (before_inv_abs - *q).abs() <= dust {
                1.0
            } else {
                (*q / before_inv_abs).to_f64()?.clamp(0.0, 1.0)
            };
            let rotated_usd = before_open_ntl * frac;
            (rotated_usd.is_finite() && rotated_usd > 0.0)
                .then_some((rotated_usd, dec.planned_sacrifice_bps))
        }
        _ => None,
    }
}

fn compute_live_or_shadow_challenger_fill<P: VenuePort, H: VenuePort>(
    coord: &PairBasisCoordinator<P, H>,
    outcome: Option<&PairStepOutcome>,
) -> Option<ChallengerCaptureFill> {
    let cfg = coord.config();
    match outcome? {
        PairStepOutcome::PairedExecuted {
            kind: "enter",
            first_leg,
            first_filled,
            second_filled,
            orphan_unwound,
            first_avg_px,
            second_avg_px,
            realized_edge_bps,
            est_cycle_fee_bps,
            ..
        } => {
            let matched_qty = (*first_filled - *orphan_unwound)
                .max(Decimal::ZERO)
                .min(*second_filled);
            if matched_qty <= Decimal::ZERO {
                return None;
            }
            let (p_px, h_px) = match first_leg {
                LegRole::Primary => (*first_avg_px, *second_avg_px),
                LegRole::Hedge => (*second_avg_px, *first_avg_px),
            };
            let px_usd = if coord.audit().requires_cross_stablecoin_peg {
                h_px.filter(|px| *px > Decimal::ZERO)
                    .and_then(|px| px.to_f64())
            } else {
                match (
                    p_px.filter(|px| *px > Decimal::ZERO),
                    h_px.filter(|px| *px > Decimal::ZERO),
                ) {
                    (Some(p), Some(h)) => ((p + h) * Decimal::new(5, 1)).to_f64(),
                    (Some(p), None) => p.to_f64(),
                    (None, Some(h)) => h.to_f64(),
                    (None, None) => None,
                }
            };
            let captured_notional_usd = px_usd
                .and_then(|px| matched_qty.to_f64().map(|q| q * px))
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or_else(|| coord.estimate_shadow_signal_notional_usd(Some(matched_qty)));
            if !captured_notional_usd.is_finite() || captured_notional_usd <= 0.0 {
                return None;
            }
            let exit_fee_bps = cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps;
            let rt_fee_bps = *est_cycle_fee_bps + exit_fee_bps;
            let realized_net_entry_edge_bps = realized_edge_bps
                .filter(|e| e.is_finite() && rt_fee_bps.is_finite())
                .map(|gross| gross - rt_fee_bps);
            Some(ChallengerCaptureFill {
                captured_notional_usd,
                realized_net_entry_edge_bps,
            })
        }
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            raw_edge_bp,
            qty: Some(q),
            ..
        } if *q > Decimal::ZERO => {
            let captured_notional_usd = coord.estimate_shadow_signal_notional_usd(Some(*q));
            if !captured_notional_usd.is_finite() || captured_notional_usd <= 0.0 {
                return None;
            }
            let rt_fee_bps = 2.0 * (cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps);
            let realized_net_entry_edge_bps = raw_edge_bp
                .filter(|e| e.is_finite() && rt_fee_bps.is_finite())
                .map(|raw| raw - rt_fee_bps);
            Some(ChallengerCaptureFill {
                captured_notional_usd,
                realized_net_entry_edge_bps,
            })
        }
        _ => None,
    }
}

impl PortfolioRotationState {
    pub(in crate::runtime::pair_basis_portfolio) fn new(slot_count: usize) -> Self {
        Self {
            last_rotation_ms: None,
            reentry_blocked_until_ms: vec![0; slot_count],
            pending_challenger: None,
            pending_passive_preempt: None,
            pending_passive_rotation: None,
            active_captures: Vec::new(),
            attribution: RotationAttributionAccumulator::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_live_challenger_gate<P: VenuePort, H: VenuePort>(
        &self,
        chal_idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
    ) -> Option<(ChallengerMeta, EntryGateDecision)> {
        let coord = coords.get(chal_idx)?;
        if coord.has_open_position()
            || coord.is_halted()
            || coord.entry_cooldown_active(now_ms)
            || self.is_reentry_blocked(chal_idx, now_ms)
            || slot_retry_after_ms.get(chal_idx).copied().unwrap_or(0) > now_ms
            || coord
                .incomplete_cash_or_reserve_entry_block(now_ms, None)
                .is_some()
        {
            return None;
        }
        let eff_eq = effective_equity_after_reserve(
            telemetry.total_equity_usd(),
            telemetry.portfolio_equity_deduction_usd(coords),
        );
        if daily_loss.would_breach(eff_eq, utc_day_from_ms(now_ms)) {
            return None;
        }
        let cfg = coord.config();
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if telemetry.venue_in_cooldown(p_venue, now_ms)
            || telemetry.venue_in_cooldown(h_venue, now_ms)
        {
            return None;
        }
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut siblings =
            SiblingBudgetSnapshot::capture_with_mode(coords, chal_idx, p_venue, h_venue, per_leg);
        let mut extra_margin = (0.0_f64, 0.0_f64);
        if let Some(ov) = virtual_overlay {
            siblings.agg_notional = (siblings.agg_notional + ov.agg_one_side_usd).max(0.0);
            if let Some(vo) = ov.venue_open {
                siblings.primary_venue_open = (siblings.primary_venue_open
                    + vo.get(p_venue).copied().unwrap_or(0.0))
                .max(0.0);
                siblings.hedge_venue_open =
                    (siblings.hedge_venue_open + vo.get(h_venue).copied().unwrap_or(0.0)).max(0.0);
            }
            if let Some(vm) = ov.venue_margin {
                extra_margin = (
                    vm.get(p_venue).copied().unwrap_or(0.0),
                    vm.get(h_venue).copied().unwrap_or(0.0),
                );
            }
        }
        let min_entry_usd = cfg
            .primary
            .min_order_notional_usd
            .max(cfg.hedge.min_order_notional_usd);
        let eff_imr = slot_effective_imr(
            cfg,
            caps.max_venue_leverage,
            policy.flat_ranking_mode,
            now_ms,
        );
        let venue_deductions = telemetry.venue_equity_deductions_for_pair(coords, p_venue, h_venue);
        let slot_val = coord.slot_valuation();
        let dec = telemetry.resolve_entry_budget_with_policy_and_deductions(
            siblings,
            slot_val,
            now_ms,
            cfg.clip_usd,
            min_entry_usd,
            (p_venue, h_venue),
            extra_margin,
            venue_deductions,
            caps,
            policy,
            Some(eff_imr),
        );
        Some((
            ChallengerMeta {
                slot_idx: chal_idx,
                p_venue,
                h_venue,
                clip_usd: cfg.clip_usd,
                min_entry_usd,
                requested_usd: cfg.clip_usd,
                min_exec_usd: min_entry_usd,
                full_net_edge_bp: 0.0,
                eff_imr,
                siblings,
                slot_val,
                extra_margin,
                venue_deductions,
            },
            dec,
        ))
    }

    /// Verify that a previously preempted challenger is still flat, uncooled, budget-admissible,
    /// and actionable right after an incumbent's resting passive exit settled with a maker fill
    /// (`Round 8 P1-2`). Prevents vanished challengers from arming `cooldown_ms` or priority.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn is_challenger_actionable_now<P, H, F>(
        &self,
        chal_idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> bool
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let Some((meta, dec)) = self.capture_live_challenger_gate(
            chal_idx,
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay,
            now_ms,
        ) else {
            return false;
        };
        let cap_opt = match dec {
            EntryGateDecision::Allow => Some(meta.clip_usd),
            EntryGateDecision::AllowCapped(c) => Some(c),
            EntryGateDecision::Block(_) => return false,
        };
        let Some(score) = estimate_fast_net_entry_edge_bp_with_policy(
            &coords[chal_idx],
            now_ms,
            fx_provider,
            cap_opt.map(|c| c + 1e-6),
            policy.funding_carry_ranking,
        ) else {
            return false;
        };
        score.actionable && score.net_edge_bp.is_finite() && score.net_edge_bp > 0.0
    }

    /// Re-verify before firing leg 2 of a two-incumbent split-release rotation (`Milestone 26A`)
    /// that the promoted challenger is still flat, uncooled, cap-blocked (or under-funded vs its
    /// post-leg-2 headroom), and actionable once leg 2's planned tranche is released.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn is_second_leg_still_needed<P, H, F>(
        &self,
        leg_b: RotationDecision,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> bool
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let (inc_idx, chal_idx) = (leg_b.incumbent_slot_idx, leg_b.challenger_slot_idx);
        let Some(inc_coord) = coords.get(inc_idx) else {
            return false;
        };
        if !inc_coord.has_open_position()
            || inc_coord.is_halted()
            || inc_coord.has_active_passive_exit()
        {
            return false;
        }
        let Some((meta_chal, dec)) = self.capture_live_challenger_gate(
            chal_idx,
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay,
            now_ms,
        ) else {
            return false;
        };
        let cur_cap = match dec {
            EntryGateDecision::Allow => return false,
            EntryGateDecision::AllowCapped(c) => c,
            EntryGateDecision::Block("portfolio_notional_cap") => 0.0,
            EntryGateDecision::Block(_) => return false,
        };
        let inc_open = inc_coord.open_notional_usd();
        if !inc_open.is_finite() || inc_open <= 0.0 {
            return false;
        }
        let rel_frac = match leg_b.max_close_qty {
            Some(q) => {
                let inv_abs = inc_coord
                    .core()
                    .inv_primary()
                    .abs()
                    .min(inc_coord.core().inv_hedge().abs());
                if inv_abs <= Decimal::ZERO {
                    return false;
                }
                (q / inv_abs).to_f64().unwrap_or(1.0).clamp(0.0, 1.0)
            }
            None => 1.0,
        };
        let inc_cfg = inc_coord.config();
        let rel_ref = IncumbentReleaseRef {
            pair_id: &inc_cfg.pair_id,
            p_venue: inc_cfg.primary.venue.as_str(),
            h_venue: inc_cfg.hedge.venue.as_str(),
            open_notional_usd: inc_open,
        };
        let Some(post_cap) = telemetry.unlocked_cap_for_releases(
            &[(rel_ref, rel_frac)],
            &meta_chal,
            now_ms,
            caps,
            policy,
        ) else {
            return false;
        };
        if post_cap <= cur_cap + 1e-6 {
            return false;
        }
        let Some(score) = estimate_fast_net_entry_edge_bp_with_policy(
            &coords[chal_idx],
            now_ms,
            fx_provider,
            Some(post_cap + 1e-6),
            policy.funding_carry_ranking,
        ) else {
            return false;
        };
        score.actionable
            && score.net_edge_bp.is_finite()
            && score.net_edge_bp > 0.0
            && score.executable_notional_usd > cur_cap + 1e-6
    }

    pub(in crate::runtime::pair_basis_portfolio) fn reentry_blocked_until_ms(&self) -> &[u64] {
        &self.reentry_blocked_until_ms
    }

    pub(in crate::runtime::pair_basis_portfolio) fn is_reentry_blocked(
        &self,
        slot_idx: usize,
        now_ms: u64,
    ) -> bool {
        self.reentry_blocked_until_ms
            .get(slot_idx)
            .is_some_and(|&until| now_ms < until)
    }

    pub(in crate::runtime::pair_basis_portfolio) fn record_rotation_for_challenger(
        &mut self,
        incumbent_idx: usize,
        challenger_idx: usize,
        now_ms: u64,
        cooldown_ms: u64,
    ) {
        self.last_rotation_ms = Some(now_ms);
        let until = now_ms.saturating_add(cooldown_ms);
        if let Some(slot) = self.reentry_blocked_until_ms.get_mut(incumbent_idx) {
            *slot = (*slot).max(until);
        }
        match &mut self.pending_challenger {
            Some((incs, chal, prev_until)) if *chal == challenger_idx => {
                if !incs.contains(&incumbent_idx) {
                    incs.push(incumbent_idx);
                }
                *prev_until = (*prev_until).max(until);
            }
            slot => {
                *slot = Some((vec![incumbent_idx], challenger_idx, until));
            }
        }
    }

    #[cfg(test)]
    pub(in crate::runtime::pair_basis_portfolio) fn record_rotation(
        &mut self,
        incumbent_idx: usize,
        now_ms: u64,
        cooldown_ms: u64,
    ) {
        self.last_rotation_ms = Some(now_ms);
        if let Some(slot) = self.reentry_blocked_until_ms.get_mut(incumbent_idx) {
            *slot = (*slot).max(now_ms.saturating_add(cooldown_ms));
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn active_challenger(
        &self,
        now_ms: u64,
    ) -> Option<usize> {
        self.pending_challenger
            .as_ref()
            .and_then(|(_, chal, until)| (now_ms < *until).then_some(*chal))
    }

    pub(in crate::runtime::pair_basis_portfolio) fn pending_passive_preempt_challenger(
        &self,
        idx: usize,
    ) -> Option<usize> {
        match self.pending_passive_preempt {
            Some((inc, chal)) if inc == idx => Some(chal),
            _ => None,
        }
    }

    fn expire_stale_active_captures(&mut self, now_ms: u64) {
        let mut kept = Vec::with_capacity(self.active_captures.len());
        for cap in self.active_captures.drain(..) {
            if cap.is_within_window(now_ms) {
                kept.push(cap);
            } else {
                self.attribution.record_priority_window_expired(cap);
            }
        }
        self.active_captures = kept;
    }

    fn open_active_capture(&mut self, cap: PendingChallengerCapture, now_ms: u64) {
        let mut kept = Vec::with_capacity(self.active_captures.len() + 1);
        for mut prev in self.active_captures.drain(..) {
            let same_wave = prev.challenger_slot_idx == cap.challenger_slot_idx
                && prev.incumbent_slot_idx != cap.incumbent_slot_idx;
            if same_wave {
                prev.until_ms = prev.until_ms.max(cap.until_ms);
                if cap.until_ms == cap.armed_ms {
                    prev.armed_ms = prev.armed_ms.max(cap.armed_ms);
                }
                if prev.is_within_window(now_ms) {
                    kept.push(prev);
                } else {
                    self.attribution.record_priority_window_expired(prev);
                }
            } else {
                self.attribution.record_priority_window_expired(prev);
            }
        }
        self.active_captures = kept;
        if cap.is_within_window(now_ms) {
            self.active_captures.push(cap);
        } else {
            self.attribution.record_priority_window_expired(cap);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn record_step_rotation_outcome<
        P: VenuePort,
        H: VenuePort,
    >(
        &mut self,
        idx: usize,
        rot_plan: Option<&RotationPlan>,
        coord: &PairBasisCoordinator<P, H>,
        outcome: Option<&PairStepOutcome>,
        before_rot_emitted: u64,
        before_rot_preempts: u64,
        before_open_ntl: f64,
        before_inv_abs: Decimal,
        preempt_chal_still_actionable: bool,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> bool {
        self.expire_stale_active_captures(now_ms);
        let is_exit_outcome = matches!(
            outcome,
            Some(
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
                    | PairStepOutcome::ShadowSignal {
                        action_kind: "exit_pair_ioc",
                        ..
                    }
            )
        );
        if let Some((inc, pdec, p_open_ntl, p_inv_abs, p_armed_ms, p_until_ms)) =
            self.pending_passive_rotation
            && idx == inc
            && !coord.has_active_passive_exit()
        {
            self.pending_passive_rotation = None;
            if !coord.retried_after_zero_fill_passive_preempt()
                && let Some((rotated_usd, sac)) = compute_live_or_shadow_rotation_fill(
                    pdec, coord, outcome, p_open_ntl, p_inv_abs,
                )
            {
                self.attribution.record_rotation(RotationEvent {
                    incumbent_slot_idx: inc,
                    challenger_slot_idx: pdec.challenger_slot_idx,
                    is_partial: pdec.max_close_qty.is_some(),
                    downsized_challenger: pdec.downsized_challenger,
                    rotated_notional_usd: rotated_usd,
                    realized_sacrifice_bps: sac,
                    expected_net_gain_bps: pdec.net_rotation_gain_bps,
                });
                let cap = PendingChallengerCapture {
                    incumbent_slot_idx: inc,
                    challenger_slot_idx: pdec.challenger_slot_idx,
                    rotated_notional_usd: rotated_usd,
                    realized_sacrifice_bps: sac,
                    expected_exit_bp_floor: pdec.expected_exit_bp_floor,
                    armed_ms: p_armed_ms,
                    until_ms: p_until_ms,
                };
                if self
                    .pending_challenger
                    .as_ref()
                    .is_some_and(|(incs, chal, u)| {
                        incs.contains(&inc) && *chal == pdec.challenger_slot_idx && *u == p_until_ms
                    })
                {
                    self.open_active_capture(cap, now_ms);
                } else {
                    self.attribution.record_priority_window_expired(cap);
                }
            }
        }
        if let Some((inc, chal)) = self.pending_passive_preempt
            && idx == inc
            && !coord.has_active_passive_exit()
        {
            self.pending_passive_preempt = None;
            if is_exit_outcome
                && !coord.retried_after_zero_fill_passive_preempt()
                && preempt_chal_still_actionable
            {
                self.record_rotation_for_challenger(inc, chal, now_ms, cooldown_ms);
                return true;
            }
            return false;
        }
        let Some(dec) = rot_plan.and_then(|p| p.leg_for_slot(idx)) else {
            return false;
        };
        let m = coord.metrics();
        let emitted = m.cap_rotation_exits_emitted > before_rot_emitted;
        let preempted = m.cap_rotation_passive_preempts > before_rot_preempts;
        if preempted {
            self.attribution
                .record_passive_preempt(idx, dec.challenger_slot_idx);
        }
        if emitted && is_exit_outcome {
            self.pending_passive_preempt = None;
            self.pending_passive_rotation = None;
            self.record_rotation_for_challenger(idx, dec.challenger_slot_idx, now_ms, cooldown_ms);
            if let Some((rotated_usd, sac)) = compute_live_or_shadow_rotation_fill(
                dec,
                coord,
                outcome,
                before_open_ntl,
                before_inv_abs,
            ) {
                self.attribution.record_rotation(RotationEvent {
                    incumbent_slot_idx: idx,
                    challenger_slot_idx: dec.challenger_slot_idx,
                    is_partial: dec.max_close_qty.is_some(),
                    downsized_challenger: dec.downsized_challenger,
                    rotated_notional_usd: rotated_usd,
                    realized_sacrifice_bps: sac,
                    expected_net_gain_bps: dec.net_rotation_gain_bps,
                });
                let until_ms = now_ms.saturating_add(cooldown_ms);
                self.open_active_capture(
                    PendingChallengerCapture {
                        incumbent_slot_idx: idx,
                        challenger_slot_idx: dec.challenger_slot_idx,
                        rotated_notional_usd: rotated_usd,
                        realized_sacrifice_bps: sac,
                        expected_exit_bp_floor: dec.expected_exit_bp_floor,
                        armed_ms: now_ms,
                        until_ms,
                    },
                    now_ms,
                );
            }
            return true;
        } else if emitted && coord.has_active_passive_exit() {
            self.pending_passive_preempt = None;
            let until_ms = now_ms.saturating_add(cooldown_ms);
            self.pending_passive_rotation =
                Some((idx, dec, before_open_ntl, before_inv_abs, now_ms, until_ms));
            self.record_rotation_for_challenger(idx, dec.challenger_slot_idx, now_ms, cooldown_ms);
            return true;
        } else if preempted {
            if coord.has_active_passive_exit() {
                self.pending_passive_preempt = Some((idx, dec.challenger_slot_idx));
            } else if is_exit_outcome {
                self.pending_passive_preempt = None;
                self.record_rotation_for_challenger(
                    idx,
                    dec.challenger_slot_idx,
                    now_ms,
                    cooldown_ms,
                );
                return true;
            }
        }
        false
    }

    pub(in crate::runtime::pair_basis_portfolio) fn take_pending_passive_preempt(
        &mut self,
        idx: usize,
    ) -> Option<usize> {
        match self.pending_passive_preempt {
            Some((inc, chal)) if inc == idx => {
                self.pending_passive_preempt = None;
                Some(chal)
            }
            _ => None,
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn on_shadow_slot_stepped<
        P: VenuePort,
        H: VenuePort,
    >(
        &mut self,
        idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        outcome: &PairStepOutcome,
        now_ms: u64,
    ) {
        self.on_slot_stepped(
            idx,
            coords,
            Some(outcome),
            coords[idx].config().dry_run,
            now_ms,
        );
    }

    pub(in crate::runtime::pair_basis_portfolio) fn on_slot_stepped<P: VenuePort, H: VenuePort>(
        &mut self,
        idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        outcome: Option<&PairStepOutcome>,
        shadow_virtual: bool,
        now_ms: u64,
    ) {
        self.expire_stale_active_captures(now_ms);
        if matches!(outcome, Some(PairStepOutcome::Hold { reason }) if reason == "reconcile_due") {
            return;
        }
        if !self.active_captures.is_empty()
            && self.active_captures[0].challenger_slot_idx == idx
            && self.active_captures.iter().all(|c| {
                shadow_virtual
                    || coords
                        .get(c.incumbent_slot_idx)
                        .is_none_or(|coord| !coord.has_active_passive_exit())
            })
        {
            let caps = std::mem::take(&mut self.active_captures);
            if let Some(fill) = compute_live_or_shadow_challenger_fill(&coords[idx], outcome) {
                self.attribution.record_challenger_captures(&caps, fill);
            } else {
                for cap in caps {
                    self.attribution.record_priority_window_expired(cap);
                }
            }
        }
        if self
            .pending_challenger
            .as_ref()
            .is_some_and(|(incs, chal, _)| {
                *chal == idx
                    && incs.iter().all(|&inc| {
                        shadow_virtual
                            || coords.get(inc).is_none_or(|c| !c.has_active_passive_exit())
                    })
            })
        {
            self.pending_challenger = None;
        }
    }

    #[must_use]
    pub(in crate::runtime::pair_basis_portfolio) fn finalize_attribution<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> Option<RotationAttributionSummary> {
        let names: Vec<&str> = coords.iter().map(|c| c.config().pair_id.as_str()).collect();
        self.attribution
            .finalize_with_unresolved(&names, &self.active_captures)
    }
}
