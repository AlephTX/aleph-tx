//! L2 multi-level order flow imbalance (MLOFI) helpers for Track 01 / Track 02 shadow sessions.
//!
//! Computes Cont-Kukanov-Stoikov 5-level geometrically decayed OFI ($\eta = 0.5$) with
//! per-level Winsorization at $3\times$ L1 touch size using zero heap allocations.

use super::{
    QuoteSide, Track01ShadowSession, Track02ShadowSession, Track03ArmRuntime,
    Track03CapacityTracker, Track03ShadowSession,
};
use crate::shm_book::{FastBookSnapshot, FastPriceLevels, MAX_SHM_DEPTH_LEVELS};
use crate::strategy::defense_fsm::DefenseState;
use crate::strategy::queue_priority_mm::QueuePriorityMmEngine;

const MLOFI_DECAY: f64 = 0.5;
const MLOFI_WINSOR_TOUCH_MULT: f64 = 3.0;
const PX_EPS: f64 = 1e-12;

#[derive(Debug, Clone, Default)]
pub(super) struct MlofiState {
    has_prev: bool,
    prev_bid_px: [f64; MAX_SHM_DEPTH_LEVELS],
    prev_bid_sz: [f64; MAX_SHM_DEPTH_LEVELS],
    prev_ask_px: [f64; MAX_SHM_DEPTH_LEVELS],
    prev_ask_sz: [f64; MAX_SHM_DEPTH_LEVELS],
    last_tox: Option<f64>,
    last_signed: Option<f64>,
}

/// Zero-alloc `L3` 0-DoF time-bounded skew signal: auto-zeros at `expiry_ms` or DefenseFsm halt.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AlphaSkewSignal {
    signed_norm: f64,
    expiry_ms: u64,
}

impl AlphaSkewSignal {
    pub(super) fn update(&mut self, signed_norm: f64, now_ms: u64, ttl_ms: u64) {
        if signed_norm.is_finite() {
            self.signed_norm = signed_norm.clamp(-1.0, 1.0);
            self.expiry_ms = now_ms.saturating_add(ttl_ms);
        }
    }

    pub(super) fn clear(&mut self) {
        self.signed_norm = 0.0;
        self.expiry_ms = 0;
    }

    pub(super) fn active_value(&self, now_ms: u64) -> f64 {
        if now_ms < self.expiry_ms && self.signed_norm.is_finite() {
            self.signed_norm
        } else {
            0.0
        }
    }
}

/// Immediately clear `AlphaSkewSignal` and `TFI` when `DefenseFsm` has escalated.
pub(super) fn clear_if_defense_escalated(
    signal: &mut AlphaSkewSignal,
    engine: &mut QueuePriorityMmEngine,
    defense_state: Option<DefenseState>,
) {
    if defense_state.is_some_and(|s| {
        matches!(
            s,
            DefenseState::SideDefense { .. } | DefenseState::ReduceOnly | DefenseState::Halt
        )
    }) {
        signal.clear();
        engine.reset_tfi();
    }
}

/// Zero-alloc `sync` helper feeding Track 03 MLOFI skew and cancelling on DefenseFsm escalation.
#[allow(clippy::too_many_arguments)]
pub(super) fn sync_track03_alpha_skew(
    mlofi: &mut MlofiState,
    signal: &mut AlphaSkewSignal,
    engine: &mut QueuePriorityMmEngine,
    bids: &[(f64, f64)],
    asks: &[(f64, f64)],
    now_ms: u64,
    defense_state: Option<DefenseState>,
    tfi_skew_enabled: bool,
) {
    mlofi.observe_slices(bids, asks);
    if defense_state.is_some_and(|s| {
        matches!(
            s,
            DefenseState::SideDefense { .. } | DefenseState::ReduceOnly | DefenseState::Halt
        )
    }) {
        signal.clear();
        engine.reset_tfi();
        return;
    }
    if !tfi_skew_enabled {
        return;
    }
    if let Some(signed) = mlofi.last_signed() {
        signal.update(signed, now_ms, 5_000);
    }
    let val = signal.active_value(now_ms);
    if val.abs() > 0.0 {
        engine.observe_signed_flow(val, now_ms);
    } else if signal.expiry_ms > 0 && now_ms >= signal.expiry_ms {
        signal.clear();
        engine.reset_tfi();
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PendingMarkoutSlot {
    is_buy: bool,
    fill_px: f64,
    eval_ts_ms: u64,
}

/// Zero-alloc fixed circular buffer (`32` slots) estimating side-specific 10s markout EWMA bps.
#[derive(Debug, Clone)]
pub(super) struct SideMarkoutTracker {
    slots: [PendingMarkoutSlot; 32],
    head: usize,
    len: usize,
    bid_ewma_bps: f64,
    ask_ewma_bps: f64,
    last_relax_ms: u64,
}

impl Default for SideMarkoutTracker {
    fn default() -> Self {
        Self {
            slots: [PendingMarkoutSlot::default(); 32],
            head: 0,
            len: 0,
            bid_ewma_bps: 0.0,
            ask_ewma_bps: 0.0,
            last_relax_ms: 0,
        }
    }
}

impl SideMarkoutTracker {
    pub(super) fn record_fill(&mut self, is_buy: bool, fill_px: f64, now_ms: u64) {
        if !(fill_px.is_finite() && fill_px > 0.0) {
            return;
        }
        let idx = (self.head + self.len) % self.slots.len();
        if self.len == self.slots.len() {
            self.head = (self.head + 1) % self.slots.len();
        } else {
            self.len += 1;
        }
        self.slots[idx] = PendingMarkoutSlot {
            is_buy,
            fill_px,
            eval_ts_ms: now_ms.saturating_add(10_000),
        };
    }

    pub(super) fn mature(&mut self, mid_now: f64, now_ms: u64) {
        if self.last_relax_ms > 0 && now_ms > self.last_relax_ms {
            let decay = (-((now_ms - self.last_relax_ms) as f64) / 60_000.0).exp();
            self.bid_ewma_bps *= decay;
            self.ask_ewma_bps *= decay;
        }
        self.last_relax_ms = self.last_relax_ms.max(now_ms);
        if !(mid_now.is_finite() && mid_now > 0.0) {
            return;
        }
        while self.len > 0 {
            let slot = self.slots[self.head];
            if now_ms < slot.eval_ts_ms {
                break;
            }
            self.head = (self.head + 1) % self.slots.len();
            self.len -= 1;
            let sgn = if slot.is_buy { 1.0 } else { -1.0 };
            let mk = sgn * (mid_now - slot.fill_px) / slot.fill_px * 1e4;
            if mk.is_finite() {
                if slot.is_buy {
                    self.bid_ewma_bps = 0.75 * self.bid_ewma_bps + 0.25 * mk;
                } else {
                    self.ask_ewma_bps = 0.75 * self.ask_ewma_bps + 0.25 * mk;
                }
            }
        }
    }

    #[inline]
    pub(super) fn ewmas(&self) -> (f64, f64) {
        (self.bid_ewma_bps, self.ask_ewma_bps)
    }
}

#[inline]
fn l1_imbalance_fallback(bid_sz: f64, ask_sz: f64) -> f64 {
    let denom = bid_sz + ask_sz;
    if denom.is_finite() && denom > 0.0 {
        ((bid_sz - ask_sz).abs() / denom).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitized_level(levels: &[crate::shm_book::FastPriceLevel], idx: usize) -> (f64, f64) {
    match levels.get(idx) {
        Some(lvl)
            if lvl.price.is_finite()
                && lvl.price > 0.0
                && lvl.size.is_finite()
                && lvl.size >= 0.0 =>
        {
            (lvl.price, lvl.size)
        }
        _ => (0.0, 0.0),
    }
}

#[inline]
fn winsor_cap(touch_sz: f64, l0_sz: f64) -> f64 {
    if touch_sz.is_finite() && touch_sz > 0.0 {
        MLOFI_WINSOR_TOUCH_MULT * touch_sz
    } else if l0_sz.is_finite() && l0_sz > 0.0 {
        MLOFI_WINSOR_TOUCH_MULT * l0_sz
    } else {
        f64::INFINITY
    }
}

impl MlofiState {
    /// Observe a 5-level L2 book snapshot with zero heap allocations.
    pub(super) fn observe(
        &mut self,
        bids: &FastPriceLevels,
        asks: &FastPriceLevels,
        touch_bid_sz: f64,
        touch_ask_sz: f64,
    ) {
        let bids_s = bids.as_slice();
        let asks_s = asks.as_slice();
        let (l0_bid_px, l0_bid_sz) = sanitized_level(bids_s, 0);
        let (l0_ask_px, l0_ask_sz) = sanitized_level(asks_s, 0);
        if l0_bid_px <= 0.0 || l0_ask_px <= l0_bid_px {
            return;
        }
        let l0_sym = l0_bid_sz.max(l0_ask_sz);
        let touch_sym = match (
            touch_bid_sz.is_finite() && touch_bid_sz > 0.0,
            touch_ask_sz.is_finite() && touch_ask_sz > 0.0,
        ) {
            (true, true) => touch_bid_sz.max(touch_ask_sz),
            (true, false) => touch_bid_sz,
            (false, true) => touch_ask_sz,
            (false, false) => 0.0,
        };
        let sym_cap = winsor_cap(touch_sym, l0_sym);

        let mut net = 0.0_f64;
        let mut denom = 0.0_f64;
        let mut weight = 1.0_f64;
        for k in 0..MAX_SHM_DEPTH_LEVELS {
            let (cur_b_px, cur_b_sz) = sanitized_level(bids_s, k);
            let (cur_a_px, cur_a_sz) = sanitized_level(asks_s, k);
            let cur_b_w = cur_b_sz.min(sym_cap);
            let cur_a_w = cur_a_sz.min(sym_cap);

            if self.has_prev {
                let prev_b_px = self.prev_bid_px[k];
                let prev_b_w = self.prev_bid_sz[k].min(sym_cap);
                let e_bid = if cur_b_px > 0.0 && prev_b_px > 0.0 {
                    if cur_b_px > prev_b_px + PX_EPS {
                        cur_b_w
                    } else if (cur_b_px - prev_b_px).abs() <= PX_EPS {
                        cur_b_w - prev_b_w
                    } else {
                        -prev_b_w
                    }
                } else if cur_b_px > 0.0 {
                    cur_b_w
                } else if prev_b_px > 0.0 {
                    -prev_b_w
                } else {
                    0.0
                };

                let prev_a_px = self.prev_ask_px[k];
                let prev_a_w = self.prev_ask_sz[k].min(sym_cap);
                let e_ask = if cur_a_px > 0.0 && prev_a_px > 0.0 {
                    if cur_a_px + PX_EPS < prev_a_px {
                        cur_a_w
                    } else if (cur_a_px - prev_a_px).abs() <= PX_EPS {
                        cur_a_w - prev_a_w
                    } else {
                        -prev_a_w
                    }
                } else if cur_a_px > 0.0 {
                    cur_a_w
                } else if prev_a_px > 0.0 {
                    -prev_a_w
                } else {
                    0.0
                };

                net += weight * (e_bid - e_ask);
                denom += weight * (cur_b_w + cur_a_w).max(prev_b_w + prev_a_w);
            }

            self.prev_bid_px[k] = cur_b_px;
            self.prev_bid_sz[k] = cur_b_sz;
            self.prev_ask_px[k] = cur_a_px;
            self.prev_ask_sz[k] = cur_a_sz;
            weight *= MLOFI_DECAY;
        }

        let had_prev = self.has_prev;
        self.has_prev = true;
        if had_prev {
            let (tox, signed) = if denom > 1e-12 {
                (
                    (net.abs() / denom).clamp(0.0, 1.0),
                    (net / denom).clamp(-1.0, 1.0),
                )
            } else {
                (0.0, 0.0)
            };
            self.last_tox = Some(tox);
            self.last_signed = Some(signed);
        }
    }

    /// Observe raw L2 slice levels (`&[(px, sz)]`) without heap allocation.
    pub(super) fn observe_slices(&mut self, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        let mut fb = FastPriceLevels::default();
        let mut fa = FastPriceLevels::default();
        for &(p, s) in bids.iter().take(MAX_SHM_DEPTH_LEVELS) {
            fb.push(p, s);
        }
        for &(p, s) in asks.iter().take(MAX_SHM_DEPTH_LEVELS) {
            fa.push(p, s);
        }
        let tb = bids.first().map_or(0.0, |x| x.1);
        let ta = asks.first().map_or(0.0, |x| x.1);
        self.observe(&fb, &fa, tb, ta);
    }

    #[inline]
    pub(super) fn last_signed(&self) -> Option<f64> {
        self.last_signed
    }

    /// Return the latest normalized MLOFI magnitude, or fall back to L1 imbalance when absent.
    #[inline]
    pub(super) fn latest_tox_or_l1(&self, bid_sz: f64, ask_sz: f64) -> f64 {
        self.last_tox
            .unwrap_or_else(|| l1_imbalance_fallback(bid_sz, ask_sz))
    }
}

impl Track01ShadowSession {
    /// Feed a 5-level L2 depth snapshot into the target arm's zero-alloc MLOFI tracker.
    pub fn on_target_l2_snapshot(&mut self, symbol_id: u16, snap: &FastBookSnapshot) {
        if !snap.bid_px.is_finite()
            || !snap.ask_px.is_finite()
            || snap.bid_px <= 0.0
            || snap.ask_px <= snap.bid_px
        {
            return;
        }
        let Some(&arm_idx) = self.arm_by_symbol_id.get(&symbol_id) else {
            return;
        };
        self.arms[arm_idx]
            .mlofi
            .observe(&snap.bids, &snap.asks, snap.bid_sz, snap.ask_sz);
    }
}

impl Track02ShadowSession {
    /// Feed a 5-level L2 depth snapshot into the maker leg's zero-alloc MLOFI tracker.
    pub fn on_maker_l2_snapshot(&mut self, symbol_id: u16, snap: &FastBookSnapshot) {
        if !snap.bid_px.is_finite()
            || !snap.ask_px.is_finite()
            || snap.bid_px <= 0.0
            || snap.ask_px <= snap.bid_px
        {
            return;
        }
        let Some(&idx) = self.pair_by_symbol_id.get(&symbol_id) else {
            return;
        };
        self.pairs[idx]
            .mlofi
            .observe(&snap.bids, &snap.asks, snap.bid_sz, snap.ask_sz);
    }
}

impl Track03ShadowSession {
    /// Wall-clock housekeeping for quiet SHM books: drains pending/deferred cancels and retires
    /// resting opening quotes on session, NYSE RTH open guard, terminal drain, or halt boundaries
    /// without advancing `target_feed.last_now_ms`.
    pub fn on_wall_clock_housekeeping(&mut self, now_ms: u64, utc_day: i32) -> u32 {
        use crate::strategy::rwa_calendar::{
            classify_track03_utc_session, is_in_nyse_rth_open_guard,
        };
        if self.past_declared_end(now_ms) {
            return 0;
        }
        self.check_equity_and_drawdown(now_ms, utc_day);
        let in_drain = self.in_terminal_drain(now_ms);
        let mut total_cancels = 0_u32;
        for idx in 0..self.arms.len() {
            let ms = now_ms.max(self.arms[idx].target_feed.last_now_ms.unwrap_or(now_ms));
            self.arms[idx].drain_pending_cancels(ms);
            let flushed = self.flush_deferred_cancels(idx, ms);
            let sess = classify_track03_utc_session(ms, self.cfg.session_calendar_mode);
            let rth_guard = is_in_nyse_rth_open_guard(
                ms,
                self.cfg.pre_rth_open_cancel_lead_ms,
                self.cfg.rth_open_blackout_ms,
            );
            let blocked = !self.arms[idx].session_allows(sess)
                || rth_guard
                || in_drain
                || self.halted
                || self.arms[idx].halted;
            let mut sent = 0_u32;
            if blocked {
                for pos in (0..self.arms[idx].scratch_resting.len()).rev() {
                    let ord = &self.arms[idx].scratch_resting[pos];
                    let (side, qty, cid_pending) = (
                        ord.side,
                        ord.qty,
                        self.arms[idx].pending_cancels.is_pending(&ord.client_id),
                    );
                    let meta = self.arms[idx].resting_meta[pos];
                    if cid_pending || self.arms[idx].is_pure_reducing_order(side, qty, meta) {
                        continue;
                    }
                    if self.capacity.admit_cancel_or_exit(ms) {
                        sent += u32::from(self.arms[idx].apply_cancel_at(pos, ms));
                    } else {
                        self.arms[idx].resting_meta[pos].cancel_deferred = true;
                    }
                }
                if let Some(sched) = self.opportunity.as_mut() {
                    sched.mark_arm_ineligible(idx, ms);
                }
            }
            let arm_cancels = flushed.saturating_add(sent);
            if arm_cancels > 0 {
                let exp = self.portfolio_exposure();
                self.capacity.record_step_exp(ms, 0, arm_cancels, 0, 0, exp);
                total_cancels = total_cancels.saturating_add(arm_cancels);
            }
        }
        total_cancels
    }

    pub(super) fn flush_deferred_cancels(&mut self, idx: usize, now_ms: u64) -> u32 {
        if self.capacity.is_in_hard_429_cooldown(now_ms) {
            return 0;
        }
        let mut flushed = 0_u32;
        for pos in (0..self.arms[idx].scratch_resting.len()).rev() {
            if !self.arms[idx].resting_meta[pos].cancel_deferred {
                continue;
            }
            let pending = self.arms[idx]
                .pending_cancels
                .is_pending(&self.arms[idx].scratch_resting[pos].client_id);
            if pending {
                self.arms[idx].resting_meta[pos].cancel_deferred = false;
                self.arms[idx].resting_meta[pos].cancel_deferred_lead_shield = false;
                continue;
            }
            if !self.capacity.admit_cancel_or_exit(now_ms) {
                break;
            }
            let was_shield = self.arms[idx].resting_meta[pos].cancel_deferred_lead_shield;
            let n_before = self.arms[idx].scratch_resting.len();
            if self.arms[idx].apply_cancel_at(pos, now_ms) {
                if self.arms[idx].scratch_resting.len() == n_before {
                    self.arms[idx].resting_meta[pos].cancel_deferred = false;
                    self.arms[idx].resting_meta[pos].cancel_deferred_lead_shield = false;
                }
                if was_shield {
                    self.arms[idx].lead_shield_cancels += 1;
                }
                flushed += 1;
            }
        }
        flushed
    }

    pub(super) fn evaluate_lead_shield_slot(
        arm: &mut Track03ArmRuntime,
        slot_idx: usize,
        now_ms: u64,
        obs_override: Option<crate::strategy::track03_shield::RefAnchorObservation>,
        capacity: &mut Track03CapacityTracker,
    ) -> u32 {
        let Some(shield) = arm.lead_shield else {
            return 0;
        };
        let max_age = arm.cfg.strategy.max_book_age_ms;
        if obs_override.is_none()
            && !arm.ref_slots[slot_idx]
                .last_sample
                .is_some_and(|(r_ms, ..)| now_ms >= r_ms && now_ms - r_ms <= max_age)
        {
            return 0;
        }
        let tb_ta = arm
            .last_valid_target_touch
            .map_or((0.0, 0.0), |t| (t.bid, t.ask));
        let (slot, target_sweeps) = (&mut arm.ref_slots[slot_idx], &arm.sweep_tracker);
        let (drop_bid, rise_ask) = shield.evaluate_anchor_action(
            &mut slot.shield_anchor,
            &slot.lead_sweep_tracker,
            target_sweeps,
            tb_ta,
            now_ms,
            obs_override,
        );
        if !(drop_bid || rise_ask) {
            return 0;
        }
        arm.drain_pending_cancels(now_ms);
        let mut fired = 0_u32;
        for pos in (0..arm.scratch_resting.len()).rev() {
            let q = &arm.scratch_resting[pos];
            let hit =
                (drop_bid && q.side == QuoteSide::Bid) || (rise_ask && q.side == QuoteSide::Ask);
            let meta = arm.resting_meta[pos];
            if hit
                && !arm.is_pure_reducing_order(q.side, q.qty, meta)
                && !arm.pending_cancels.is_pending(&q.client_id)
            {
                if capacity.admit_cancel_or_exit(now_ms) {
                    if arm.apply_cancel_at(pos, now_ms) {
                        arm.lead_shield_cancels += 1;
                        fired += 1;
                    }
                } else {
                    arm.resting_meta[pos].cancel_deferred = true;
                    arm.resting_meta[pos].cancel_deferred_lead_shield = true;
                }
            }
        }
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{t3_cfg, t3_touch};
    use super::*;
    use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig};
    use crate::strategy::track_shadow::{Track03ShadowSession, utc_day_from_ms};
    use crate::strategy::track03_shield::Track03CapacityConfig;

    fn make_l2_snap(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> FastBookSnapshot {
        let mut b = FastPriceLevels::default();
        for &(p, s) in bids {
            b.push(p, s);
        }
        let mut a = FastPriceLevels::default();
        for &(p, s) in asks {
            a.push(p, s);
        }
        FastBookSnapshot {
            source_ms: 1_000,
            feeder_receipt_ms: Some(1_000),
            bid_px: bids.first().map_or(0.0, |x| x.0),
            bid_sz: bids.first().map_or(0.0, |x| x.1),
            ask_px: asks.first().map_or(0.0, |x| x.0),
            ask_sz: asks.first().map_or(0.0, |x| x.1),
            bids: b,
            asks: a,
        }
    }

    #[test]
    fn mlofi_uses_five_level_decay_winsorizes_spoof_walls_and_falls_back_to_l1() {
        let mut st = MlofiState::default();
        // Before second L2 update, falls back smoothly to L1 imbalance.
        assert!((st.latest_tox_or_l1(8.0, 2.0) - 0.6).abs() < 1e-12);

        let snap1 = make_l2_snap(
            &[(99.99, 10.0), (99.98, 10.0), (99.97, 10.0)],
            &[(100.01, 10.0), (100.02, 10.0), (100.03, 10.0)],
        );
        st.observe(&snap1.bids, &snap1.asks, 10.0, 10.0);
        // Only 1 observation -> still uses L1 fallback.
        assert!((st.latest_tox_or_l1(8.0, 2.0) - 0.6).abs() < 1e-12);

        // Huge deep spoof wall at level 2 (10_000.0) MUST be winsorized to 3 * 10 = 30.0.
        // Level 0 unchanged; level 1 bid +20 -> delta = 0.5*20 = 10, level 2 spoof winsorized +20 -> 0.25*20 = 5.
        let snap2 = make_l2_snap(
            &[(99.99, 10.0), (99.98, 30.0), (99.97, 10_000.0)],
            &[(100.01, 10.0), (100.02, 10.0), (100.03, 10.0)],
        );
        st.observe(&snap2.bids, &snap2.asks, 10.0, 10.0);
        let tox = st.latest_tox_or_l1(10.0, 10.0);
        assert!(tox > 0.1 && tox < 0.6, "unexpected winsorized tox: {tox}");

        // Single-side dust depletion (bid_sz=0.001, ask_sz=10.0) uses symmetric max(bid_l1, ask_l1)
        // cap rather than crushing bid L2..L5 down to 0.003 while leaving ask unclipped.
        let mut dust_st = MlofiState::default();
        let sym1 = make_l2_snap(
            &[(99.99, 10.0), (99.98, 20.0)],
            &[(100.01, 10.0), (100.02, 20.0)],
        );
        let sym2 = make_l2_snap(
            &[(99.99, 0.001), (99.98, 20.0)],
            &[(100.01, 10.0), (100.02, 20.0)],
        );
        dust_st.observe(&sym1.bids, &sym1.asks, 10.0, 10.0);
        dust_st.observe(&sym2.bids, &sym2.asks, 0.001, 10.0);
        let dust_tox = dust_st.latest_tox_or_l1(0.001, 10.0);
        // Only L0 bid changed (-9.999); L1 bid & ask stayed matched instead of false L1..L5 crush.
        assert!(
            dust_tox > 0.1 && dust_tox < 0.5,
            "dust asymmetry distorted tox: {dust_tox}"
        );
    }

    #[test]
    fn track03_session_hard_429_cooldown_blocks_shield_and_strategy_cancels() {
        let t0 = 1_795_564_800_000_u64;
        let day = utc_day_from_ms(t0);
        let mut cfg = t3_cfg();
        cfg.arms[0].strategy.submit_rtt_ms = 0.0;
        cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
        cfg.arms[0].cancel_delay_ms = 0;
        cfg.allowlisted_symbols = vec!["AAPL".to_string(), "META".to_string()];
        let mut arm2 = cfg.arms[0].clone();
        arm2.symbol = "META".to_string();
        arm2.symbol_id = 1007;
        cfg.arms.push(arm2);
        cfg.capacity = Some(Track03CapacityConfig {
            order_budget: Some(OrderBudgetConfig {
                window_ms: 60_000,
                max_weight_per_window: 5,
                entry_soft_cap_pct: 80, // soft cap = 4
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            reserve_cancel_headroom: false,
            enforce_hard_429_cooldown_ms: Some(15_000),
            ..Track03CapacityConfig::default()
        });
        let mut s = Track03ShadowSession::new(cfg, day).unwrap();

        // Place Bid+Ask on both arms (weight 4 <= soft cap 4) cleanly at t0.
        let o1 = s
            .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
            .unwrap()
            .unwrap();
        let o2 = s
            .on_target_bbo(1007, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
            .unwrap()
            .unwrap();
        assert_eq!(o1.placed, 2);
        assert_eq!(o2.placed, 2);

        // Shift 1006 BBO at t0 + 100 -> 2 cancels push rolling weight to 6 > 5, tripping 429 cooldown.
        let _ = s
            .on_target_bbo(1006, t0 + 100, t3_touch(99.50, 99.54, 50.0, t0 + 100), day)
            .unwrap();
        let rep_mid = s.report();
        assert!(rep_mid.capacity.hard_429_triggers >= 1);

        // Inside cooldown:
        // - Shifting 1007 attempts to cancel its 2 resting quotes -> blocked_cancels >= 2.
        // - Calling 1006 (whose quotes already cancelled) attempts new entries -> blocked_entries >= 1.
        let _ = s
            .on_target_bbo(
                1007,
                t0 + 500,
                t3_touch(101.00, 101.04, 50.0, t0 + 500),
                day,
            )
            .unwrap();
        let _ = s
            .on_target_bbo(
                1006,
                t0 + 500,
                t3_touch(101.00, 101.04, 50.0, t0 + 500),
                day,
            )
            .unwrap();
        let rep_cd = s.report();
        assert!(rep_cd.capacity.hard_429_blocked_cancels >= 2);
        assert!(rep_cd.capacity.hard_429_blocked_entries >= 1);

        // After 15_000ms cooldown and 60_000ms rolling window expire, entries recover cleanly.
        let _ = s
            .on_target_bbo(
                1006,
                t0 + 61_000,
                t3_touch(101.00, 101.04, 50.0, t0 + 61_000),
                day,
            )
            .unwrap();
        assert!(s.report().orders_placed >= 6);
    }

    #[test]
    fn track03_hard_429_deferred_cancel_flushes_on_first_post_cooldown_tick() {
        let t0 = 1_795_564_800_000_u64;
        let day = utc_day_from_ms(t0);
        let mut cfg = t3_cfg();
        cfg.arms[0].strategy.submit_rtt_ms = 0.0;
        cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
        cfg.arms[0].cancel_delay_ms = 0;
        cfg.arms[0].lead_cancel_shield = Some(
            crate::strategy::track03_shield::LeadVenueCancelShieldConfig {
                adverse_move_bps: 1.5,
                min_ref_mid: 1e-6,
                require_exceed_target_half_spread: false,
                half_spread_mult: 1.0,
                require_sweep_surge: false,
                sweep_burst_window_ms: 250,
                min_sweep_burst_notional_usd: 0.0,
                min_sweep_burst_prints: 0,
                anchor_window_ms: 250,
                require_lead_book_collapse: false,
                lead_l1_collapse_ratio: 0.40,
            },
        );
        cfg.arms[0].strategy.max_book_age_ms = 5_000;
        cfg.allowlisted_symbols = vec!["AAPL".to_string(), "META".to_string()];
        let mut arm2 = cfg.arms[0].clone();
        arm2.symbol = "META".to_string();
        arm2.symbol_id = 1007;
        cfg.arms.push(arm2);
        cfg.capacity = Some(Track03CapacityConfig {
            order_budget: Some(OrderBudgetConfig {
                window_ms: 1_000,
                max_weight_per_window: 5,
                entry_soft_cap_pct: 80,
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            reserve_cancel_headroom: false,
            enforce_hard_429_cooldown_ms: Some(1_000),
            ..Track03CapacityConfig::default()
        });
        let mut s = Track03ShadowSession::new(cfg, day).unwrap();

        let _ = s
            .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
            .unwrap();
        let _ = s
            .on_target_bbo(1007, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
            .unwrap();
        assert_eq!(s.arms[1].scratch_resting.len(), 2);

        // Arm 1006 shifts and trips 429 cooldown at t0 + 100.
        let _ = s
            .on_target_bbo(1006, t0 + 100, t3_touch(99.50, 99.54, 50.0, t0 + 100), day)
            .unwrap();
        assert!(s.report().capacity.hard_429_triggers >= 1);

        // During cooldown, reference drop on exchange 7 triggers lead shield on 1007 bid -> deferred.
        let _ = s.on_reference_touch(1007, 7, t0 + 200, t3_touch(99.98, 100.02, 50.0, t0 + 200));
        let _ = s.on_reference_touch(1007, 7, t0 + 300, t3_touch(99.70, 99.74, 50.0, t0 + 300));
        assert_eq!(s.arms[1].lead_shield_cancels, 0);

        // First post-cooldown print tick (at t0 + 1_500 > 1_100 cooldown & 1_000 window)
        // with NO second adverse move must flush the deferred shield cancel BEFORE fill!
        let filled = s
            .on_trade_print(crate::strategy::track_shadow::Track03TradePrintInput {
                symbol_id: 1007,
                now_ms: t0 + 1_500,
                price: 99.97,
                size: 1.0,
                is_buy_aggressor: false,
                recv_ms: t0 + 1_500,
                utc_day: day,
            })
            .unwrap();
        assert!(
            !filled,
            "deferred shield cancel must flush before print fill"
        );
        assert_eq!(s.arms[1].lead_shield_cancels, 1);
    }
}

#[cfg(test)]
#[path = "track_shadow_e4_tests.rs"]
mod e4_tests;
