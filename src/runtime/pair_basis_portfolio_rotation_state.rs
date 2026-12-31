//! Stateful per-portfolio rotation cooldown, challenger priority, passive preemption, and
//! closed-loop structured attribution tracking (`Milestone 22A + 23B + 24B + 25A`).

use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_rotation::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator,
    RotationAttributionSummary, RotationDecision, RotationEvent,
};
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Stateful per-portfolio rotation cooldown, rotated-incumbent re-entry churn guard, and
/// structured per-pair attribution accumulator.
pub(in crate::runtime::pair_basis_portfolio) struct PortfolioRotationState {
    pub(super) last_rotation_ms: Option<u64>,
    reentry_blocked_until_ms: Vec<u64>,
    pending_challenger: Option<(usize, usize, u64)>,
    pub(super) pending_passive_preempt: Option<(usize, usize)>,
    pending_passive_rotation: Option<(usize, RotationDecision, f64, Decimal, u64, u64)>,
    active_capture: Option<PendingChallengerCapture>,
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
            active_capture: None,
            attribution: RotationAttributionAccumulator::default(),
        }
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
        self.pending_challenger = Some((incumbent_idx, challenger_idx, until));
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
            .and_then(|(_, chal, until)| (now_ms < until).then_some(chal))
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

    fn expire_stale_active_capture(&mut self, now_ms: u64) {
        if let Some(cap) = self.active_capture
            && !cap.is_within_window(now_ms)
        {
            self.active_capture = None;
            self.attribution.record_priority_window_expired(cap);
        }
    }

    fn open_active_capture(&mut self, cap: PendingChallengerCapture, now_ms: u64) {
        if let Some(prev) = self.active_capture.take() {
            self.attribution.record_priority_window_expired(prev);
        }
        if cap.is_within_window(now_ms) {
            self.active_capture = Some(cap);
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
        rot_plan: Option<RotationDecision>,
        coord: &PairBasisCoordinator<P, H>,
        outcome: Option<&PairStepOutcome>,
        before_rot_emitted: u64,
        before_rot_preempts: u64,
        before_open_ntl: f64,
        before_inv_abs: Decimal,
        preempt_chal_still_actionable: bool,
        now_ms: u64,
        cooldown_ms: u64,
    ) {
        self.expire_stale_active_capture(now_ms);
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
                if self.pending_challenger == Some((inc, pdec.challenger_slot_idx, p_until_ms)) {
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
            }
            return;
        }
        let Some(dec) = rot_plan.filter(|d| d.incumbent_slot_idx == idx) else {
            return;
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
        } else if emitted && coord.has_active_passive_exit() {
            self.pending_passive_preempt = None;
            let until_ms = now_ms.saturating_add(cooldown_ms);
            self.pending_passive_rotation =
                Some((idx, dec, before_open_ntl, before_inv_abs, now_ms, until_ms));
            self.record_rotation_for_challenger(idx, dec.challenger_slot_idx, now_ms, cooldown_ms);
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
            }
        }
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
        self.expire_stale_active_capture(now_ms);
        if matches!(outcome, Some(PairStepOutcome::Hold { reason }) if reason == "reconcile_due") {
            return;
        }
        if let Some(cap) = self.active_capture
            && idx == cap.challenger_slot_idx
            && (shadow_virtual
                || coords
                    .get(cap.incumbent_slot_idx)
                    .is_none_or(|c| !c.has_active_passive_exit()))
        {
            self.active_capture = None;
            if let Some(fill) = compute_live_or_shadow_challenger_fill(&coords[idx], outcome) {
                self.attribution.record_challenger_capture(cap, fill);
            } else {
                self.attribution.record_priority_window_expired(cap);
            }
        }
        if let Some((inc, chal, _)) = self.pending_challenger
            && idx == chal
            && (shadow_virtual || coords.get(inc).is_none_or(|c| !c.has_active_passive_exit()))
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
            .finalize_with_unresolved(&names, self.active_capture.as_slice())
    }
}
