//! Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
//! closed-loop structured per-pair attribution tracker (`M22A + M23B + M24B + M25A`).

use super::super::*;
use crate::strategy::basis_rotation::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator,
    RotationAttributionSummary, RotationDecision, RotationEvent, RotationPlan,
};
use std::collections::BTreeMap;

/// Completed paired entry fill snapshot emitted by either replay kernel (`Legacy` / `SameKernel`).
#[derive(Debug, Clone, Copy)]
pub(in crate::strategy::basis_replay) struct ReplayEntryFillSnapshot {
    pub(in crate::strategy::basis_replay) one_side_notional_usd: f64,
    pub(in crate::strategy::basis_replay) realized_net_entry_edge_bps: Option<f64>,
}

/// Shared leg-by-leg entry fill accumulator for `SameKernelSession` (`Milestone 25A`).
#[derive(Debug, Clone, Copy, Default)]
pub(in crate::strategy::basis_replay) struct ActiveEntryAccum {
    pub(in crate::strategy::basis_replay) primary_is_buy: bool,
    pub(in crate::strategy::basis_replay) leg1_was_maker: bool,
    pub(in crate::strategy::basis_replay) primary_filled: Decimal,
    pub(in crate::strategy::basis_replay) primary_notional_usd: Decimal,
    pub(in crate::strategy::basis_replay) hedge_filled: Decimal,
    pub(in crate::strategy::basis_replay) hedge_notional_usd: Decimal,
}

impl ActiveEntryAccum {
    pub(in crate::strategy::basis_replay) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Compute exact one-side USD notional and execution-realized net entry edge (`bps`) from
/// settlement-USD leg totals shared identically across `Legacy` and `SameKernel` replay.
#[must_use]
pub(in crate::strategy::basis_replay) fn compute_replay_entry_fill_snapshot(
    primary_is_buy: bool,
    primary_filled: Decimal,
    primary_notional_usd: Decimal,
    hedge_filled: Decimal,
    hedge_notional_usd: Decimal,
    rt_fee_bps: f64,
) -> Option<ReplayEntryFillSnapshot> {
    if primary_filled <= Decimal::ZERO
        || hedge_filled <= Decimal::ZERO
        || primary_notional_usd <= Decimal::ZERO
        || hedge_notional_usd <= Decimal::ZERO
    {
        return None;
    }
    let matched_qty = primary_filled.min(hedge_filled);
    if matched_qty <= Decimal::ZERO {
        return None;
    }
    let p_avg = (primary_notional_usd / primary_filled).to_f64()?;
    let h_avg = (hedge_notional_usd / hedge_filled).to_f64()?;
    let q = matched_qty.to_f64()?;
    if !(p_avg.is_finite()
        && h_avg.is_finite()
        && q.is_finite()
        && p_avg > 0.0
        && h_avg > 0.0
        && q > 0.0)
    {
        return None;
    }
    let one_side_notional_usd = 0.5 * (p_avg + h_avg) * q;
    if !one_side_notional_usd.is_finite() || one_side_notional_usd <= 0.0 {
        return None;
    }
    let gross_edge_bps = if primary_is_buy {
        (h_avg / p_avg - 1.0) * 1e4
    } else {
        (p_avg / h_avg - 1.0) * 1e4
    };
    let realized_net_entry_edge_bps = (gross_edge_bps.is_finite() && rt_fee_bps.is_finite())
        .then_some(gross_edge_bps - rt_fee_bps);
    Some(ReplayEntryFillSnapshot {
        one_side_notional_usd,
        realized_net_entry_edge_bps,
    })
}

#[derive(Debug, Clone, Copy)]
struct PendingInFlightRotation {
    dec: RotationDecision,
    start_abs_inv: Decimal,
    start_one_side_usd: f64,
    planned_frac: f64,
    armed_ms: u64,
    until_ms: u64,
}

/// Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
/// closed-loop structured per-pair attribution tracker (`M22A + M23B + M24B + M25A + M26A`).
pub(in crate::strategy::basis_replay) struct ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) last_rotation_ms: Option<u64>,
    pub(in crate::strategy::basis_replay) reentry_until_ms: Vec<u64>,
    active_challenger: Option<(Vec<usize>, usize, u64, u64)>,
    pending_passive_preempt: Option<(usize, Option<RotationDecision>)>,
    pending_in_flight: BTreeMap<usize, PendingInFlightRotation>,
    active_captures: Vec<PendingChallengerCapture>,
    in_flight_captures: BTreeMap<usize, Vec<PendingChallengerCapture>>,
    /// Challenger entry fills that settled while same-wave rotation exits on a binding venue were
    /// still finishing Leg 2 in `pending_in_flight` (flushed once the wave's last leg settles).
    pending_settled_challenger_fills:
        BTreeMap<usize, (ChallengerCaptureFill, Vec<PendingChallengerCapture>)>,
    attribution: RotationAttributionAccumulator,
}

fn chal_window_open(now_ms: u64, armed_ms: u64, until_ms: u64) -> bool {
    now_ms < until_ms || (until_ms == armed_ms && now_ms == armed_ms)
}

impl ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) fn new(n: usize) -> Self {
        Self {
            last_rotation_ms: None,
            reentry_until_ms: vec![0_u64; n],
            active_challenger: None,
            pending_passive_preempt: None,
            pending_in_flight: BTreeMap::new(),
            active_captures: Vec::new(),
            in_flight_captures: BTreeMap::new(),
            pending_settled_challenger_fills: BTreeMap::new(),
            attribution: RotationAttributionAccumulator::default(),
        }
    }

    fn flush_settled_challenger_fill_if_ready(&mut self, chal_idx: usize) {
        if !self.has_in_flight_rotation_for(chal_idx)
            && let Some((fill, caps)) = self.pending_settled_challenger_fills.remove(&chal_idx)
            && !caps.is_empty()
        {
            self.attribution.record_challenger_captures(&caps, fill);
        }
    }

    fn record_or_defer_challenger_fill(
        &mut self,
        chal_idx: usize,
        caps: Vec<PendingChallengerCapture>,
        fill: ChallengerCaptureFill,
    ) {
        if self.has_in_flight_rotation_for(chal_idx) {
            match self.pending_settled_challenger_fills.get_mut(&chal_idx) {
                Some((prev_fill, prev_caps)) => {
                    *prev_fill = fill;
                    for cap in caps {
                        if !prev_caps
                            .iter()
                            .any(|c| c.incumbent_slot_idx == cap.incumbent_slot_idx)
                        {
                            prev_caps.push(cap);
                        }
                    }
                }
                None => {
                    self.pending_settled_challenger_fills
                        .insert(chal_idx, (fill, caps));
                }
            }
        } else if !caps.is_empty() {
            self.attribution.record_challenger_captures(&caps, fill);
        }
    }

    fn has_in_flight_rotation_for(&self, chal_idx: usize) -> bool {
        self.pending_in_flight
            .values()
            .any(|p| p.dec.challenger_slot_idx == chal_idx)
    }

    pub(in crate::strategy::basis_replay) fn second_leg_prior_for_plan(
        &self,
        plan: Option<&RotationPlan>,
        sym_idx: usize,
    ) -> (Vec<(usize, f64)>, Option<f64>) {
        let Some(p) = plan.filter(|p| p.first_leg_fired) else {
            return (Vec::new(), None);
        };
        let Some(leg_b) = p.leg_for_slot(sym_idx) else {
            return (Vec::new(), None);
        };
        let chal_idx = leg_b.challenger_slot_idx;
        let prior_in_flight: Vec<(usize, f64)> = self
            .pending_in_flight
            .iter()
            .filter(|(_, pend)| pend.dec.challenger_slot_idx == chal_idx)
            .map(|(&inc, pend)| (inc, pend.planned_frac))
            .collect();
        let first_settled_sac = p
            .release_hurdle
            .and_then(|h| h.first_slot_for_second(sym_idx))
            .filter(|first_slot| !self.pending_in_flight.contains_key(first_slot))
            .and_then(|first_slot| {
                self.active_captures
                    .iter()
                    .rev()
                    .find(|c| {
                        c.incumbent_slot_idx == first_slot && c.challenger_slot_idx == chal_idx
                    })
                    .map(|c| c.realized_sacrifice_bps)
            });
        (prior_in_flight, first_settled_sac)
    }

    fn expire_stale_active_captures(&mut self, now_ms: u64) {
        let mut kept = Vec::with_capacity(self.active_captures.len());
        let in_flight_chals: Vec<usize> = self
            .pending_in_flight
            .values()
            .map(|p| p.dec.challenger_slot_idx)
            .collect();
        for cap in self.active_captures.drain(..) {
            if cap.is_within_window(now_ms) || in_flight_chals.contains(&cap.challenger_slot_idx) {
                kept.push(cap);
            } else {
                self.attribution.record_priority_window_expired(cap);
            }
        }
        self.active_captures = kept;
    }

    fn refresh_wave_window(
        &mut self,
        chal_idx: usize,
        now_ms: u64,
        cooldown_ms: u64,
    ) -> (u64, u64) {
        let until_ms = now_ms.saturating_add(cooldown_ms);
        if let Some((_, c, a, u)) = &mut self.active_challenger
            && *c == chal_idx
        {
            *a = now_ms;
            *u = (*u).max(until_ms);
        }
        for cap in &mut self.active_captures {
            if cap.challenger_slot_idx == chal_idx {
                cap.armed_ms = now_ms;
                cap.until_ms = cap.until_ms.max(until_ms);
            }
        }
        (now_ms, until_ms)
    }

    fn open_active_capture<'a, K: portfolio::PortfolioKernel<'a>>(
        &mut self,
        cap: PendingChallengerCapture,
        now_ms: u64,
        sessions: &[K],
    ) {
        let chal = cap.challenger_slot_idx;
        if let Some((_, settled_caps)) = self.pending_settled_challenger_fills.get_mut(&chal) {
            if !settled_caps
                .iter()
                .any(|c| c.incumbent_slot_idx == cap.incumbent_slot_idx)
            {
                settled_caps.push(cap);
            }
            self.flush_settled_challenger_fill_if_ready(chal);
            return;
        }
        if let Some(in_flight_vec) = self.in_flight_captures.get_mut(&chal)
            && !in_flight_vec
                .iter()
                .any(|c| c.incumbent_slot_idx == cap.incumbent_slot_idx)
        {
            in_flight_vec.push(cap);
            return;
        }
        let mut kept = Vec::with_capacity(self.active_captures.len() + 1);
        let has_in_flight_for_cap = self.has_in_flight_rotation_for(chal);
        for mut prev in self.active_captures.drain(..) {
            let same_wave = prev.challenger_slot_idx == chal
                && prev.incumbent_slot_idx != cap.incumbent_slot_idx;
            if same_wave {
                prev.until_ms = prev.until_ms.max(cap.until_ms);
                if cap.until_ms == cap.armed_ms {
                    prev.armed_ms = prev.armed_ms.max(cap.armed_ms);
                }
                if prev.is_within_window(now_ms) || has_in_flight_for_cap {
                    kept.push(prev);
                } else {
                    self.attribution.record_priority_window_expired(prev);
                }
            } else {
                self.attribution.record_priority_window_expired(prev);
            }
        }
        self.active_captures = kept;
        let still_viable = (cap.is_within_window(now_ms) || has_in_flight_for_cap)
            && self
                .active_challenger
                .as_ref()
                .is_some_and(|(incs, c, _, u)| {
                    *c == chal && incs.contains(&cap.incumbent_slot_idx) && *u >= cap.until_ms
                })
            && !sessions[chal].is_open_or_active();
        if still_viable {
            self.active_captures.push(cap);
        } else {
            self.attribution.record_priority_window_expired(cap);
        }
    }

    pub(in crate::strategy::basis_replay) fn batch_active_challenger<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &mut self,
        batch_ms: u64,
        sessions: &[K],
    ) -> Option<usize> {
        self.expire_stale_active_captures(batch_ms);
        if let Some((_, chal_i, armed_ms, until_ms)) = self.active_challenger.as_ref() {
            let (chal_i, armed_ms, until_ms) = (*chal_i, *armed_ms, *until_ms);
            let keep_for_in_flight =
                self.has_in_flight_rotation_for(chal_i) && !sessions[chal_i].is_open_or_active();
            if !keep_for_in_flight
                && (!chal_window_open(batch_ms, armed_ms, until_ms)
                    || sessions[chal_i].is_open_or_active())
            {
                self.active_challenger = None;
                if sessions[chal_i].is_open_or_active() {
                    let mut kept = Vec::with_capacity(self.active_captures.len());
                    for cap in self.active_captures.drain(..) {
                        if cap.challenger_slot_idx == chal_i {
                            self.attribution.record_priority_window_expired(cap);
                        } else {
                            kept.push(cap);
                        }
                    }
                    self.active_captures = kept;
                }
            }
        }
        self.active_challenger.as_ref().map(|(_, c, _, _)| *c)
    }

    pub(in crate::strategy::basis_replay) fn can_plan_batch<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &self,
        sessions: &[K],
    ) -> bool {
        self.pending_in_flight.is_empty()
            && !self.pending_passive_preempt.is_some_and(|(inc, _)| {
                sessions[inc].has_resting_passive_exit()
                    || sessions[inc].has_latched_passive_rotation()
            })
    }

    pub(in crate::strategy::basis_replay) fn is_pending_passive_preempt_target(
        &self,
        sym_idx: usize,
    ) -> bool {
        self.pending_passive_preempt
            .is_some_and(|(inc, _)| inc == sym_idx)
    }

    pub(in crate::strategy::basis_replay) fn update_pending_passive_preempt_decision(
        &mut self,
        inc: usize,
        fresh_dec: Option<RotationDecision>,
    ) {
        if self.pending_passive_preempt.is_some_and(|(i, _)| i == inc) {
            self.pending_passive_preempt = Some((inc, fresh_dec));
        }
    }

    pub(in crate::strategy::basis_replay) fn active_challenger_for_step<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &self,
        now_ms: u64,
        sessions: &[K],
    ) -> Option<usize> {
        self.active_challenger.as_ref().and_then(|(_, c, a, u)| {
            let open = chal_window_open(now_ms, *a, *u) || self.has_in_flight_rotation_for(*c);
            (open && !sessions[*c].is_open_or_active()).then_some(*c)
        })
    }

    fn settle_rotation_fill(
        &mut self,
        inc: usize,
        dec: RotationDecision,
        start_abs_inv: Decimal,
        end_abs_inv: Decimal,
        start_one_side_usd: f64,
        (armed_ms, until_ms): (u64, u64),
    ) -> Option<PendingChallengerCapture> {
        let reduced = (start_abs_inv - end_abs_inv).max(Decimal::ZERO);
        if reduced <= Decimal::ZERO
            || start_abs_inv <= Decimal::ZERO
            || !start_one_side_usd.is_finite()
            || start_one_side_usd <= 0.0
        {
            return None;
        }
        let frac = (reduced / start_abs_inv)
            .to_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f.clamp(0.0, 1.0))?;
        let rotated_notional_usd = start_one_side_usd * frac;
        self.attribution.record_rotation(RotationEvent {
            incumbent_slot_idx: inc,
            challenger_slot_idx: dec.challenger_slot_idx,
            is_partial: dec.max_close_qty.is_some(),
            downsized_challenger: dec.downsized_challenger,
            rotated_notional_usd,
            realized_sacrifice_bps: dec.planned_sacrifice_bps,
            expected_net_gain_bps: dec.net_rotation_gain_bps,
        });
        Some(PendingChallengerCapture {
            incumbent_slot_idx: inc,
            challenger_slot_idx: dec.challenger_slot_idx,
            rotated_notional_usd,
            realized_sacrifice_bps: dec.planned_sacrifice_bps,
            expected_exit_bp_floor: dec.expected_exit_bp_floor,
            armed_ms,
            until_ms,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::strategy::basis_replay) fn on_symbol_stepped<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &mut self,
        sym_idx: usize,
        now_ms: u64,
        cooldown_ms: u64,
        batch_rot_plan: Option<&RotationPlan>,
        sessions: &[K],
        before_rot_emitted: u64,
        before_rot_preempts: u64,
        prev_abs_inv: Decimal,
        new_abs_inv: Decimal,
        prev_gross: f64,
    ) -> bool {
        // Step A: Settle any previously dispatched in-flight challenger entry on `sym_idx`:
        // check `pre_decision_entry_settled()` strictly before `post_decision_entry_fill()` so
        // same-frame delayed misses stay immune to opposite re-entries while `delay == 0`
        // `awaiting_hedge_recovery` completions still convert cleanly (`Round 10 P1-2`).
        if self.in_flight_captures.contains_key(&sym_idx) {
            if let Some(fill) = sessions[sym_idx].pre_decision_entry_fill() {
                if let Some(caps) = self.in_flight_captures.remove(&sym_idx) {
                    self.record_or_defer_challenger_fill(
                        sym_idx,
                        caps,
                        ChallengerCaptureFill {
                            captured_notional_usd: fill.one_side_notional_usd,
                            realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                        },
                    );
                }
            } else if sessions[sym_idx].pre_decision_entry_settled() {
                if let Some(caps) = self.in_flight_captures.remove(&sym_idx) {
                    for cap in caps {
                        self.attribution.record_priority_window_expired(cap);
                    }
                }
            } else if let Some(fill) = sessions[sym_idx].post_decision_entry_fill() {
                if let Some(caps) = self.in_flight_captures.remove(&sym_idx) {
                    self.record_or_defer_challenger_fill(
                        sym_idx,
                        caps,
                        ChallengerCaptureFill {
                            captured_notional_usd: fill.one_side_notional_usd,
                            realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                        },
                    );
                }
            } else if !sessions[sym_idx].has_in_flight_entry()
                && let Some(caps) = self.in_flight_captures.remove(&sym_idx)
            {
                for cap in caps {
                    self.attribution.record_priority_window_expired(cap);
                }
            }
        }

        // Step B: Settle any delayed in-flight rotation exit on `sym_idx` before same-frame ops.
        let settled_opt = if let Some(settled_abs_inv) = sessions[sym_idx].settled_exit_abs_inv() {
            self.pending_in_flight
                .remove(&sym_idx)
                .map(|p| (p, settled_abs_inv))
        } else if !sessions[sym_idx].has_in_flight_exit() {
            self.pending_in_flight
                .remove(&sym_idx)
                .map(|p| (p, new_abs_inv))
        } else {
            None
        };
        if let Some((pend, end_abs_inv)) = settled_opt {
            let chal = pend.dec.challenger_slot_idx;
            let (eff_armed, eff_until) = self.refresh_wave_window(chal, now_ms, cooldown_ms);
            if let Some(cap) = self.settle_rotation_fill(
                sym_idx,
                pend.dec,
                pend.start_abs_inv,
                end_abs_inv,
                pend.start_one_side_usd,
                (eff_armed, eff_until.max(pend.until_ms)),
            ) {
                self.open_active_capture(cap, now_ms, sessions);
            }
            self.flush_settled_challenger_fill_if_ready(chal);
        }

        let mut rot_dispatched = false;
        let inv_reduced = new_abs_inv < prev_abs_inv;
        let emitted = sessions[sym_idx].cap_rotation_exits_emitted() > before_rot_emitted;
        let preempted = sessions[sym_idx].cap_rotation_passive_preempts() > before_rot_preempts;
        let arm = |this: &mut Self, inc: usize, chal: usize| -> u64 {
            let until = now_ms.saturating_add(cooldown_ms);
            this.last_rotation_ms = Some(now_ms);
            this.reentry_until_ms[inc] = this.reentry_until_ms[inc].max(until);
            let same_wave_active = this.has_in_flight_rotation_for(chal)
                || this
                    .active_captures
                    .iter()
                    .any(|c| c.challenger_slot_idx == chal && c.is_within_window(now_ms));
            match &mut this.active_challenger {
                Some((incs, c, prev_a, prev_u))
                    if *c == chal
                        && (chal_window_open(now_ms, *prev_a, *prev_u) || same_wave_active) =>
                {
                    if !incs.contains(&inc) {
                        incs.push(inc);
                    }
                    *prev_a = now_ms;
                    *prev_u = (*prev_u).max(until);
                }
                slot => {
                    *slot = Some((vec![inc], chal, now_ms, until));
                }
            }
            until
        };
        let track_or_settle = |this: &mut Self, inc: usize, dec: RotationDecision, until: u64| {
            let one_side = 0.5 * prev_gross;
            if sessions[inc].has_in_flight_exit() {
                let planned_frac = if one_side.is_finite() && one_side > 0.0 {
                    (dec.planned_tranche_notional_usd / one_side).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                this.pending_in_flight.insert(
                    inc,
                    PendingInFlightRotation {
                        dec,
                        start_abs_inv: prev_abs_inv,
                        start_one_side_usd: one_side,
                        planned_frac,
                        armed_ms: now_ms,
                        until_ms: until,
                    },
                );
            } else if let Some(cap) = this.settle_rotation_fill(
                inc,
                dec,
                prev_abs_inv,
                new_abs_inv,
                one_side,
                (now_ms, until),
            ) {
                this.open_active_capture(cap, now_ms, sessions);
            }
        };

        // Step C: Record newly emitted rotation exits / passive preempts on `sym_idx`.
        if let Some((inc, pdec_opt)) = self.pending_passive_preempt
            && sym_idx == inc
            && !sessions[inc].has_resting_passive_exit()
            && !sessions[inc].has_latched_passive_rotation()
        {
            self.pending_passive_preempt = None;
            if emitted {
                if let Some(dec) = pdec_opt {
                    let until = arm(self, inc, dec.challenger_slot_idx);
                    track_or_settle(self, inc, dec, until);
                    rot_dispatched = true;
                }
            } else if (inv_reduced || sessions[inc].has_in_flight_exit())
                && let Some(dec) = pdec_opt
            {
                let _ = arm(self, inc, dec.challenger_slot_idx);
                rot_dispatched = true;
            }
        } else if let Some(dec) = batch_rot_plan.and_then(|p| p.leg_for_slot(sym_idx)) {
            if preempted {
                self.attribution
                    .record_passive_preempt(sym_idx, dec.challenger_slot_idx);
            }
            if emitted && (inv_reduced || sessions[sym_idx].has_in_flight_exit()) {
                self.pending_passive_preempt = None;
                let until = arm(self, sym_idx, dec.challenger_slot_idx);
                track_or_settle(self, sym_idx, dec, until);
                rot_dispatched = true;
            } else if preempted {
                if sessions[sym_idx].has_resting_passive_exit()
                    || sessions[sym_idx].has_latched_passive_rotation()
                {
                    self.pending_passive_preempt = Some((sym_idx, Some(dec)));
                } else if inv_reduced || sessions[sym_idx].has_in_flight_exit() {
                    self.pending_passive_preempt = None;
                    let _ = arm(self, sym_idx, dec.challenger_slot_idx);
                    rot_dispatched = true;
                }
            }
        }

        // Step D: Observe promoted challenger step for immediate fill, in-flight dispatch, or miss.
        self.expire_stale_active_captures(now_ms);
        let any_pending_for_sym = self
            .pending_in_flight
            .values()
            .any(|p| p.dec.challenger_slot_idx == sym_idx);
        let has_active_for_sym = !self.active_captures.is_empty()
            && self.active_captures[0].challenger_slot_idx == sym_idx;
        if has_active_for_sym || any_pending_for_sym {
            let all_incs_settled = !any_pending_for_sym
                && self
                    .active_captures
                    .iter()
                    .all(|c| !sessions[c.incumbent_slot_idx].has_in_flight_exit());
            if let Some(fill) = sessions[sym_idx].post_decision_entry_fill() {
                let caps = if has_active_for_sym {
                    std::mem::take(&mut self.active_captures)
                } else {
                    Vec::new()
                };
                self.record_or_defer_challenger_fill(
                    sym_idx,
                    caps,
                    ChallengerCaptureFill {
                        captured_notional_usd: fill.one_side_notional_usd,
                        realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                    },
                );
            } else if sessions[sym_idx].has_in_flight_entry() {
                let caps = if has_active_for_sym {
                    std::mem::take(&mut self.active_captures)
                } else {
                    Vec::new()
                };
                let entry = self.in_flight_captures.entry(sym_idx).or_default();
                for cap in caps {
                    if !entry
                        .iter()
                        .any(|c| c.incumbent_slot_idx == cap.incumbent_slot_idx)
                    {
                        entry.push(cap);
                    }
                }
            } else if has_active_for_sym && all_incs_settled {
                let caps = std::mem::take(&mut self.active_captures);
                for cap in caps {
                    self.attribution.record_priority_window_expired(cap);
                }
            }
        }

        if self
            .active_challenger
            .as_ref()
            .is_some_and(|(incs, chal_i, _, _)| {
                *chal_i == sym_idx
                    && (sessions[sym_idx].is_open_or_active()
                        || (!any_pending_for_sym
                            && incs.iter().all(|&i| !sessions[i].has_in_flight_exit())))
            })
        {
            self.active_challenger = None;
        }
        rot_dispatched
    }

    pub(in crate::strategy::basis_replay) fn flush_pending_in_flight(
        &mut self,
        sym_abs_inv: &[Decimal],
    ) {
        let pending = std::mem::take(&mut self.pending_in_flight);
        for (inc, pend) in pending {
            let cur = sym_abs_inv.get(inc).copied().unwrap_or(pend.start_abs_inv);
            if let Some(cap) = self.settle_rotation_fill(
                inc,
                pend.dec,
                pend.start_abs_inv,
                cur,
                pend.start_one_side_usd,
                (pend.armed_ms, pend.until_ms),
            ) {
                let chal = cap.challenger_slot_idx;
                if let Some((_, caps)) = self.pending_settled_challenger_fills.get_mut(&chal) {
                    if !caps
                        .iter()
                        .any(|c| c.incumbent_slot_idx == cap.incumbent_slot_idx)
                    {
                        caps.push(cap);
                    }
                } else {
                    self.attribution.record_priority_window_expired(cap);
                }
            }
        }
        let deferred = std::mem::take(&mut self.pending_settled_challenger_fills);
        for (_, (fill, caps)) in deferred {
            if !caps.is_empty() {
                self.attribution.record_challenger_captures(&caps, fill);
            }
        }
    }

    pub(in crate::strategy::basis_replay) fn flush_pending_captures(&mut self) {
        let deferred = std::mem::take(&mut self.pending_settled_challenger_fills);
        for (_, (fill, caps)) in deferred {
            if !caps.is_empty() {
                self.attribution.record_challenger_captures(&caps, fill);
            }
        }
        for cap in self.active_captures.drain(..) {
            self.attribution.record_priority_window_expired(cap);
        }
        let pending = std::mem::take(&mut self.in_flight_captures);
        for (_, caps) in pending {
            for cap in caps {
                self.attribution.record_priority_window_expired(cap);
            }
        }
    }

    #[must_use]
    pub(in crate::strategy::basis_replay) fn finalize_attribution(
        &self,
        symbols: &[&str],
    ) -> Option<RotationAttributionSummary> {
        self.attribution.finalize(symbols)
    }
}
