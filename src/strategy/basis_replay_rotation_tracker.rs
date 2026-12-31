//! Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
//! closed-loop structured per-pair attribution tracker (`M22A + M23B + M24B + M25A`).

use super::super::*;
use crate::strategy::basis_rotation::{
    ChallengerCaptureFill, PendingChallengerCapture, RotationAttributionAccumulator,
    RotationAttributionSummary, RotationDecision, RotationEvent,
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
    armed_ms: u64,
    until_ms: u64,
}

/// Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
/// closed-loop structured per-pair attribution tracker (`M22A + M23B + M24B + M25A`).
pub(in crate::strategy::basis_replay) struct ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) last_rotation_ms: Option<u64>,
    pub(in crate::strategy::basis_replay) reentry_until_ms: Vec<u64>,
    active_challenger: Option<(usize, usize, u64)>,
    pending_passive_preempt: Option<(usize, Option<RotationDecision>)>,
    pending_in_flight: BTreeMap<usize, PendingInFlightRotation>,
    active_capture: Option<PendingChallengerCapture>,
    in_flight_captures: BTreeMap<usize, PendingChallengerCapture>,
    attribution: RotationAttributionAccumulator,
}

impl ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) fn new(n: usize) -> Self {
        Self {
            last_rotation_ms: None,
            reentry_until_ms: vec![0_u64; n],
            active_challenger: None,
            pending_passive_preempt: None,
            pending_in_flight: BTreeMap::new(),
            active_capture: None,
            in_flight_captures: BTreeMap::new(),
            attribution: RotationAttributionAccumulator::default(),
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

    fn open_active_capture<'a, K: portfolio::PortfolioKernel<'a>>(
        &mut self,
        cap: PendingChallengerCapture,
        now_ms: u64,
        sessions: &[K],
    ) {
        if let Some(prev) = self.active_capture.take() {
            self.attribution.record_priority_window_expired(prev);
        }
        let chal = cap.challenger_slot_idx;
        let still_viable = cap.is_within_window(now_ms)
            && self.active_challenger == Some((cap.incumbent_slot_idx, chal, cap.until_ms))
            && !sessions[chal].is_open_or_active();
        if still_viable {
            self.active_capture = Some(cap);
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
        self.expire_stale_active_capture(batch_ms);
        if let Some((_, chal_i, until_ms)) = self.active_challenger
            && (batch_ms >= until_ms || sessions[chal_i].is_open_or_active())
        {
            self.active_challenger = None;
            if let Some(cap) = self.active_capture
                && cap.challenger_slot_idx == chal_i
                && sessions[chal_i].is_open_or_active()
            {
                self.active_capture = None;
                self.attribution.record_priority_window_expired(cap);
            }
        }
        self.active_challenger.map(|(_, c, _)| c)
    }

    pub(in crate::strategy::basis_replay) fn can_plan_batch<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &self,
        sessions: &[K],
    ) -> bool {
        !self.pending_passive_preempt.is_some_and(|(inc, _)| {
            sessions[inc].has_resting_passive_exit() || sessions[inc].has_latched_passive_rotation()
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
        self.active_challenger
            .and_then(|(_, c, u)| (now_ms < u && !sessions[c].is_open_or_active()).then_some(c))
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
        batch_rot_plan: Option<RotationDecision>,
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
        if let Some(cap) = self.in_flight_captures.get(&sym_idx).copied() {
            if let Some(fill) = sessions[sym_idx].pre_decision_entry_fill() {
                self.in_flight_captures.remove(&sym_idx);
                self.attribution.record_challenger_capture(
                    cap,
                    ChallengerCaptureFill {
                        captured_notional_usd: fill.one_side_notional_usd,
                        realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                    },
                );
            } else if sessions[sym_idx].pre_decision_entry_settled() {
                self.in_flight_captures.remove(&sym_idx);
                self.attribution.record_priority_window_expired(cap);
            } else if let Some(fill) = sessions[sym_idx].post_decision_entry_fill() {
                self.in_flight_captures.remove(&sym_idx);
                self.attribution.record_challenger_capture(
                    cap,
                    ChallengerCaptureFill {
                        captured_notional_usd: fill.one_side_notional_usd,
                        realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                    },
                );
            } else if !sessions[sym_idx].has_in_flight_entry() {
                self.in_flight_captures.remove(&sym_idx);
                self.attribution.record_priority_window_expired(cap);
            }
        }

        // Step B: Settle any delayed in-flight rotation exit on `sym_idx` before same-frame ops.
        if let Some(settled_abs_inv) = sessions[sym_idx].settled_exit_abs_inv()
            && let Some(pend) = self.pending_in_flight.remove(&sym_idx)
        {
            if let Some(cap) = self.settle_rotation_fill(
                sym_idx,
                pend.dec,
                pend.start_abs_inv,
                settled_abs_inv,
                pend.start_one_side_usd,
                (pend.armed_ms, pend.until_ms),
            ) {
                self.open_active_capture(cap, now_ms, sessions);
            }
        } else if !sessions[sym_idx].has_in_flight_exit()
            && let Some(pend) = self.pending_in_flight.remove(&sym_idx)
            && let Some(cap) = self.settle_rotation_fill(
                sym_idx,
                pend.dec,
                pend.start_abs_inv,
                new_abs_inv,
                pend.start_one_side_usd,
                (pend.armed_ms, pend.until_ms),
            )
        {
            self.open_active_capture(cap, now_ms, sessions);
        }

        let mut rot_dispatched = false;
        let inv_reduced = new_abs_inv < prev_abs_inv;
        let emitted = sessions[sym_idx].cap_rotation_exits_emitted() > before_rot_emitted;
        let preempted = sessions[sym_idx].cap_rotation_passive_preempts() > before_rot_preempts;
        let arm = |this: &mut Self, inc: usize, chal: usize| -> u64 {
            let until = now_ms.saturating_add(cooldown_ms);
            this.last_rotation_ms = Some(now_ms);
            this.reentry_until_ms[inc] = this.reentry_until_ms[inc].max(until);
            this.active_challenger = Some((inc, chal, until));
            until
        };
        let track_or_settle = |this: &mut Self, inc: usize, dec: RotationDecision, until: u64| {
            let one_side = 0.5 * prev_gross;
            if sessions[inc].has_in_flight_exit() {
                this.pending_in_flight.insert(
                    inc,
                    PendingInFlightRotation {
                        dec,
                        start_abs_inv: prev_abs_inv,
                        start_one_side_usd: one_side,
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
        } else if let Some(dec) = batch_rot_plan.filter(|d| d.incumbent_slot_idx == sym_idx) {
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
        self.expire_stale_active_capture(now_ms);
        if let Some(cap) = self.active_capture
            && sym_idx == cap.challenger_slot_idx
            && !sessions[cap.incumbent_slot_idx].has_in_flight_exit()
        {
            self.active_capture = None;
            if let Some(fill) = sessions[sym_idx].post_decision_entry_fill() {
                self.attribution.record_challenger_capture(
                    cap,
                    ChallengerCaptureFill {
                        captured_notional_usd: fill.one_side_notional_usd,
                        realized_net_entry_edge_bps: fill.realized_net_entry_edge_bps,
                    },
                );
            } else if sessions[sym_idx].has_in_flight_entry() {
                if let Some(prev) = self.in_flight_captures.insert(sym_idx, cap) {
                    self.attribution.record_priority_window_expired(prev);
                }
            } else {
                self.attribution.record_priority_window_expired(cap);
            }
        }

        if let Some((inc_i, chal_i, _)) = self.active_challenger
            && sym_idx == chal_i
            && !sessions[inc_i].has_in_flight_exit()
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
                self.attribution.record_priority_window_expired(cap);
            }
        }
    }

    pub(in crate::strategy::basis_replay) fn flush_pending_captures(&mut self) {
        if let Some(cap) = self.active_capture.take() {
            self.attribution.record_priority_window_expired(cap);
        }
        let pending = std::mem::take(&mut self.in_flight_captures);
        for (_, cap) in pending {
            self.attribution.record_priority_window_expired(cap);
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
