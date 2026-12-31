//! Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
//! structured per-pair attribution tracker (`M22A + M23B + M24B`).

use super::super::*;
use crate::strategy::basis_rotation::{
    RotationAttributionAccumulator, RotationAttributionSummary, RotationDecision, RotationEvent,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
struct PendingInFlightRotation {
    dec: RotationDecision,
    start_abs_inv: Decimal,
    start_one_side_usd: f64,
}

/// Stateful per-replay rotation cooldown, priority-challenger, resting passive preempt, and
/// structured per-pair attribution tracker (`M22A + M23B + M24B`).
pub(in crate::strategy::basis_replay) struct ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) last_rotation_ms: Option<u64>,
    pub(in crate::strategy::basis_replay) reentry_until_ms: Vec<u64>,
    active_challenger: Option<(usize, usize, u64)>,
    pending_passive_preempt: Option<(usize, Option<RotationDecision>)>,
    pending_in_flight: BTreeMap<usize, PendingInFlightRotation>,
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
            attribution: RotationAttributionAccumulator::default(),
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
        if let Some((_, chal_i, until_ms)) = self.active_challenger
            && (batch_ms >= until_ms || sessions[chal_i].is_open_or_active())
        {
            self.active_challenger = None;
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
    ) {
        let reduced = (start_abs_inv - end_abs_inv).max(Decimal::ZERO);
        if reduced <= Decimal::ZERO
            || start_abs_inv <= Decimal::ZERO
            || !start_one_side_usd.is_finite()
            || start_one_side_usd <= 0.0
        {
            return;
        }
        let Some(frac) = (reduced / start_abs_inv)
            .to_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f.clamp(0.0, 1.0))
        else {
            return;
        };
        self.attribution.record_rotation(RotationEvent {
            incumbent_slot_idx: inc,
            challenger_slot_idx: dec.challenger_slot_idx,
            is_partial: dec.max_close_qty.is_some(),
            downsized_challenger: dec.downsized_challenger,
            rotated_notional_usd: start_one_side_usd * frac,
            realized_sacrifice_bps: dec.planned_sacrifice_bps,
            expected_net_gain_bps: dec.net_rotation_gain_bps,
        });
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
        if let Some(settled_abs_inv) = sessions[sym_idx].settled_exit_abs_inv()
            && let Some(pend) = self.pending_in_flight.remove(&sym_idx)
        {
            self.settle_rotation_fill(
                sym_idx,
                pend.dec,
                pend.start_abs_inv,
                settled_abs_inv,
                pend.start_one_side_usd,
            );
        } else if !sessions[sym_idx].has_in_flight_exit()
            && let Some(pend) = self.pending_in_flight.remove(&sym_idx)
        {
            self.settle_rotation_fill(
                sym_idx,
                pend.dec,
                pend.start_abs_inv,
                new_abs_inv,
                pend.start_one_side_usd,
            );
        }

        let mut rot_dispatched = false;
        let inv_reduced = new_abs_inv < prev_abs_inv;
        let emitted = sessions[sym_idx].cap_rotation_exits_emitted() > before_rot_emitted;
        let preempted = sessions[sym_idx].cap_rotation_passive_preempts() > before_rot_preempts;
        let arm = |this: &mut Self, inc: usize, chal: usize| {
            let until = now_ms.saturating_add(cooldown_ms);
            this.last_rotation_ms = Some(now_ms);
            this.reentry_until_ms[inc] = this.reentry_until_ms[inc].max(until);
            this.active_challenger = Some((inc, chal, until));
        };
        let track_or_settle = |this: &mut Self, inc: usize, dec: RotationDecision| {
            let one_side = 0.5 * prev_gross;
            if sessions[inc].has_in_flight_exit() {
                this.pending_in_flight.insert(
                    inc,
                    PendingInFlightRotation {
                        dec,
                        start_abs_inv: prev_abs_inv,
                        start_one_side_usd: one_side,
                    },
                );
            } else {
                this.settle_rotation_fill(inc, dec, prev_abs_inv, new_abs_inv, one_side);
            }
        };

        if let Some((inc, pdec_opt)) = self.pending_passive_preempt
            && sym_idx == inc
            && !sessions[inc].has_resting_passive_exit()
            && !sessions[inc].has_latched_passive_rotation()
        {
            self.pending_passive_preempt = None;
            if emitted {
                if let Some(dec) = pdec_opt {
                    arm(self, inc, dec.challenger_slot_idx);
                    track_or_settle(self, inc, dec);
                    rot_dispatched = true;
                }
            } else if (inv_reduced || sessions[inc].has_in_flight_exit())
                && let Some(dec) = pdec_opt
            {
                arm(self, inc, dec.challenger_slot_idx);
                rot_dispatched = true;
            }
        } else if let Some(dec) = batch_rot_plan.filter(|d| d.incumbent_slot_idx == sym_idx) {
            if preempted {
                self.attribution
                    .record_passive_preempt(sym_idx, dec.challenger_slot_idx);
            }
            if emitted && (inv_reduced || sessions[sym_idx].has_in_flight_exit()) {
                self.pending_passive_preempt = None;
                arm(self, sym_idx, dec.challenger_slot_idx);
                track_or_settle(self, sym_idx, dec);
                rot_dispatched = true;
            } else if preempted {
                if sessions[sym_idx].has_resting_passive_exit()
                    || sessions[sym_idx].has_latched_passive_rotation()
                {
                    self.pending_passive_preempt = Some((sym_idx, Some(dec)));
                } else if inv_reduced || sessions[sym_idx].has_in_flight_exit() {
                    self.pending_passive_preempt = None;
                    arm(self, sym_idx, dec.challenger_slot_idx);
                    rot_dispatched = true;
                }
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
            self.settle_rotation_fill(
                inc,
                pend.dec,
                pend.start_abs_inv,
                cur,
                pend.start_one_side_usd,
            );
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
