//! Stateful per-portfolio rotation cooldown, challenger priority, passive preemption, and
//! closed-loop structured attribution tracking (`Milestone 22A + 23B + 24B + 25A`).

use super::IncumbentReleaseRef;
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_rotation::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator,
    RotationAttributionSummary, RotationDecision, RotationEvent, RotationPlan,
};
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingPassiveRotation {
    pub(super) dec: RotationDecision,
    pub(super) open_ntl: f64,
    pub(super) inv_abs: Decimal,
    pub(super) planned_frac: f64,
    pub(super) armed_ms: u64,
    pub(super) until_ms: u64,
}

/// Stateful per-portfolio rotation cooldown, rotated-incumbent re-entry churn guard, and
/// structured per-pair attribution accumulator.
pub(in crate::runtime::pair_basis_portfolio) struct PortfolioRotationState {
    pub(super) last_rotation_ms: Option<u64>,
    reentry_blocked_until_ms: Vec<u64>,
    pending_challenger: Option<(Vec<usize>, usize, u64)>,
    pub(super) pending_passive_preempt: Option<(usize, usize)>,
    pub(super) pending_passive_rotations: BTreeMap<usize, PendingPassiveRotation>,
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
            pending_passive_rotations: BTreeMap::new(),
            active_captures: Vec::new(),
            attribution: RotationAttributionAccumulator::default(),
        }
    }

    pub(super) fn has_pending_passive_rotations_for(&self, chal_idx: usize) -> bool {
        self.pending_passive_rotations
            .values()
            .any(|p| p.dec.challenger_slot_idx == chal_idx)
    }

    pub(super) fn settled_first_leg_sacrifice_for(
        &self,
        first_slot: usize,
        chal_idx: usize,
    ) -> Option<f64> {
        if self.pending_passive_rotations.contains_key(&first_slot) {
            return None;
        }
        self.active_captures
            .iter()
            .rev()
            .find(|c| c.incumbent_slot_idx == first_slot && c.challenger_slot_idx == chal_idx)
            .map(|c| c.realized_sacrifice_bps)
    }

    pub(super) fn prior_pending_passive_releases_for<'a, P: VenuePort, H: VenuePort>(
        &self,
        chal_idx: usize,
        coords: &'a [PairBasisCoordinator<P, H>],
    ) -> Vec<(IncumbentReleaseRef<'a>, f64)> {
        self.pending_passive_rotations
            .iter()
            .filter(|(_, p)| p.dec.challenger_slot_idx == chal_idx)
            .filter_map(|(&inc_idx, p)| {
                let c = coords.get(inc_idx)?;
                let open_ntl = c.open_notional_usd();
                if !open_ntl.is_finite() || open_ntl <= 0.0 {
                    return None;
                }
                let cfg = c.config();
                Some((
                    IncumbentReleaseRef {
                        pair_id: &cfg.pair_id,
                        p_venue: cfg.primary.venue.as_str(),
                        h_venue: cfg.hedge.venue.as_str(),
                        open_notional_usd: open_ntl,
                    },
                    p.planned_frac,
                ))
            })
            .collect()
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
        let active_wave_for_chal = self.has_pending_passive_rotations_for(challenger_idx)
            || self
                .active_captures
                .iter()
                .any(|c| c.challenger_slot_idx == challenger_idx && c.is_within_window(now_ms));
        match &mut self.pending_challenger {
            Some((incs, chal, prev_until))
                if *chal == challenger_idx && (now_ms < *prev_until || active_wave_for_chal) =>
            {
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
        let pending_chals: Vec<usize> = self
            .pending_passive_rotations
            .values()
            .map(|p| p.dec.challenger_slot_idx)
            .collect();
        for cap in self.active_captures.drain(..) {
            if cap.is_within_window(now_ms) || pending_chals.contains(&cap.challenger_slot_idx) {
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
        if !coord.has_active_passive_exit()
            && let Some(pend) = self.pending_passive_rotations.remove(&idx)
            && !coord.retried_after_zero_fill_passive_preempt()
            && let Some((rotated_usd, sac)) = compute_live_or_shadow_rotation_fill(
                pend.dec,
                coord,
                outcome,
                pend.open_ntl,
                pend.inv_abs,
            )
        {
            self.attribution.record_rotation(RotationEvent {
                incumbent_slot_idx: idx,
                challenger_slot_idx: pend.dec.challenger_slot_idx,
                is_partial: pend.dec.max_close_qty.is_some(),
                downsized_challenger: pend.dec.downsized_challenger,
                rotated_notional_usd: rotated_usd,
                realized_sacrifice_bps: sac,
                expected_net_gain_bps: pend.dec.net_rotation_gain_bps,
            });
            let eff_until = self
                .pending_challenger
                .as_ref()
                .filter(|(incs, chal, u)| {
                    incs.contains(&idx)
                        && *chal == pend.dec.challenger_slot_idx
                        && *u >= pend.until_ms
                })
                .map(|(_, _, u)| *u);
            let cap = PendingChallengerCapture {
                incumbent_slot_idx: idx,
                challenger_slot_idx: pend.dec.challenger_slot_idx,
                rotated_notional_usd: rotated_usd,
                realized_sacrifice_bps: sac,
                expected_exit_bp_floor: pend.dec.expected_exit_bp_floor,
                armed_ms: pend.armed_ms,
                until_ms: eff_until.unwrap_or(pend.until_ms),
            };
            if eff_until.is_some() {
                self.open_active_capture(cap, now_ms);
            } else {
                self.attribution.record_priority_window_expired(cap);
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
            self.pending_passive_rotations.remove(&idx);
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
            let planned_frac = if before_open_ntl.is_finite() && before_open_ntl > 0.0 {
                (dec.planned_tranche_notional_usd / before_open_ntl).clamp(0.0, 1.0)
            } else {
                1.0
            };
            self.pending_passive_rotations.insert(
                idx,
                PendingPassiveRotation {
                    dec,
                    open_ntl: before_open_ntl,
                    inv_abs: before_inv_abs,
                    planned_frac,
                    armed_ms: now_ms,
                    until_ms,
                },
            );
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
        let any_pending_passive_for_idx =
            !shadow_virtual && self.has_pending_passive_rotations_for(idx);
        let all_wave_incs_settled = !any_pending_passive_for_idx
            && self.active_captures.iter().all(|c| {
                shadow_virtual
                    || coords
                        .get(c.incumbent_slot_idx)
                        .is_none_or(|coord| !coord.has_active_passive_exit())
            })
            && self
                .pending_challenger
                .as_ref()
                .is_none_or(|(incs, chal, _)| {
                    *chal != idx
                        || incs.iter().all(|&inc| {
                            shadow_virtual
                                || coords.get(inc).is_none_or(|c| !c.has_active_passive_exit())
                        })
                });
        let fill_opt = if !self.active_captures.is_empty()
            && self.active_captures[0].challenger_slot_idx == idx
        {
            compute_live_or_shadow_challenger_fill(&coords[idx], outcome)
        } else {
            None
        };
        if let Some(fill) = fill_opt {
            let caps = std::mem::take(&mut self.active_captures);
            self.attribution.record_challenger_captures(&caps, fill);
        } else if !self.active_captures.is_empty()
            && self.active_captures[0].challenger_slot_idx == idx
            && all_wave_incs_settled
        {
            let caps = std::mem::take(&mut self.active_captures);
            for cap in caps {
                self.attribution.record_priority_window_expired(cap);
            }
        }
        if self
            .pending_challenger
            .as_ref()
            .is_some_and(|(_, chal, _)| {
                *chal == idx && (fill_opt.is_some() || all_wave_incs_settled)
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
