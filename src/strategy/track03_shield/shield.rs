//! Per-venue rolling anchor, causal L1 collapse detection, directional sweep buckets,
//! and Track 03 lead-venue adverse move cancel shield.

use serde::{Deserialize, Serialize};

const SWEEP_SLOTS_PER_SIDE: usize = 60;
const ANCHOR_DEQUE_CAP: usize = 48;
const TRACK03_MAX_WINDOW_MS: u64 = 1000;
const SWEEP_REBASE_THRESHOLD_MS: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
struct SweepSlot {
    dt_ms: i32,
    count: u32,
    notional_usd: f64,
}

impl SweepSlot {
    const EMPTY: Self = Self {
        dt_ms: 0,
        count: 0,
        notional_usd: 0.0,
    };
}

#[derive(Clone, Debug)]
struct DirectionalSweepSide {
    anchor_ts_ms: u64,
    slots: [SweepSlot; SWEEP_SLOTS_PER_SIDE],
}

impl DirectionalSweepSide {
    const fn new() -> Self {
        Self {
            anchor_ts_ms: 0,
            slots: [SweepSlot::EMPTY; SWEEP_SLOTS_PER_SIDE],
        }
    }

    fn record(&mut self, now_ms: u64, notional_usd: f64) {
        if self.anchor_ts_ms == 0 {
            self.anchor_ts_ms = now_ms;
        } else if now_ms.abs_diff(self.anchor_ts_ms) > SWEEP_REBASE_THRESHOLD_MS {
            let old = self.anchor_ts_ms;
            self.anchor_ts_ms = now_ms;
            for slot in &mut self.slots {
                if slot.count == 0 {
                    continue;
                }
                let slot_ts = old.wrapping_add_signed(i64::from(slot.dt_ms));
                if slot_ts.abs_diff(now_ms) <= TRACK03_MAX_WINDOW_MS {
                    slot.dt_ms = (slot_ts as i128 - now_ms as i128) as i32;
                } else {
                    *slot = SweepSlot::EMPTY;
                }
            }
        }

        let dt = (now_ms as i128 - self.anchor_ts_ms as i128) as i32;
        let mut empty_idx = None;
        let mut max_ts = now_ms;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.count == 0 {
                empty_idx.get_or_insert(idx);
                continue;
            }
            if slot.dt_ms == dt {
                slot.notional_usd += notional_usd;
                slot.count = slot.count.saturating_add(1);
                return;
            }
            let slot_ts = self.anchor_ts_ms.wrapping_add_signed(i64::from(slot.dt_ms));
            max_ts = max_ts.max(slot_ts);
        }

        let new_slot = SweepSlot {
            dt_ms: dt,
            count: 1,
            notional_usd,
        };
        if let Some(idx) = empty_idx {
            self.slots[idx] = new_slot;
            return;
        }

        let cutoff = max_ts.saturating_sub(TRACK03_MAX_WINDOW_MS);
        let mut victim_idx = 0;
        let mut victim_notional = f64::INFINITY;
        for (idx, slot) in self.slots.iter().enumerate() {
            let slot_ts = self.anchor_ts_ms.wrapping_add_signed(i64::from(slot.dt_ms));
            if slot_ts < cutoff {
                self.slots[idx] = new_slot;
                return;
            }
            if slot.notional_usd < victim_notional {
                victim_notional = slot.notional_usd;
                victim_idx = idx;
            }
        }

        // All 60 slots are active inside 1000ms: merge smallest into nearest neighbor,
        // conserving all notional and count while preserving the larger slot's timestamp.
        let victim = self.slots[victim_idx];
        let mut partner_idx = usize::from(victim_idx == 0);
        let mut best_dist = u32::MAX;
        for (idx, slot) in self.slots.iter().enumerate() {
            if idx == victim_idx {
                continue;
            }
            let dist = slot.dt_ms.abs_diff(victim.dt_ms);
            if dist < best_dist {
                best_dist = dist;
                partner_idx = idx;
            }
        }
        let partner = &mut self.slots[partner_idx];
        partner.notional_usd += victim.notional_usd;
        partner.count = partner.count.saturating_add(victim.count);
        self.slots[victim_idx] = new_slot;
    }

    fn burst_stats(&self, now_ms: u64, window_ms: u64) -> (f64, u32) {
        if now_ms == 0 || self.anchor_ts_ms == 0 {
            return (0.0, 0);
        }
        let eff_win = window_ms.min(TRACK03_MAX_WINDOW_MS);
        let mut notional = 0.0_f64;
        let mut count = 0_u32;
        for slot in &self.slots {
            if slot.count == 0 {
                continue;
            }
            let ts = self.anchor_ts_ms.wrapping_add_signed(i64::from(slot.dt_ms));
            if ts > 0 && ts <= now_ms && now_ms - ts <= eff_win {
                notional += slot.notional_usd;
                count = count.saturating_add(slot.count);
            }
        }
        (notional, count)
    }
}

/// Fixed-capacity zero-allocation L1-resident (`<= 2 KiB`) directional aggressive print
/// burst tracker supporting exact millisecond lookback up to `1000ms` without bucket aliasing.
#[derive(Clone, Debug)]
pub struct DirectionalSweepTracker {
    buy: DirectionalSweepSide,
    sell: DirectionalSweepSide,
}

impl Default for DirectionalSweepTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectionalSweepTracker {
    /// Construct an empty zero-allocation directional sweep tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buy: DirectionalSweepSide::new(),
            sell: DirectionalSweepSide::new(),
        }
    }

    /// Accumulate a public aggressive print into its directional slot ring.
    pub fn record(&mut self, now_ms: u64, is_buy_aggressor: bool, notional_usd: f64) {
        if now_ms == 0 || !notional_usd.is_finite() || notional_usd <= 0.0 {
            return;
        }
        if is_buy_aggressor {
            self.buy.record(now_ms, notional_usd);
        } else {
            self.sell.record(now_ms, notional_usd);
        }
    }

    /// Return `(burst_notional_usd, print_count)` over `[now_ms - window_ms, now_ms]`
    /// threatening resting bids (`sell_aggressor`) or resting asks (`buy_aggressor`).
    #[must_use]
    pub fn burst_stats(&self, now_ms: u64, window_ms: u64, is_bid_threat: bool) -> (f64, u32) {
        let side = if is_bid_threat { &self.sell } else { &self.buy };
        side.burst_stats(now_ms, window_ms)
    }
}

#[derive(Clone, Debug)]
struct AnchorDeque {
    entries: [(u64, f64); ANCHOR_DEQUE_CAP],
    head: u16,
    len: u16,
}

impl AnchorDeque {
    const fn new() -> Self {
        Self {
            entries: [(0, 0.0); ANCHOR_DEQUE_CAP],
            head: 0,
            len: 0,
        }
    }

    fn slot_idx(&self, offset: usize) -> usize {
        (usize::from(self.head) + offset) % ANCHOR_DEQUE_CAP
    }

    fn get(&self, offset: usize) -> (u64, f64) {
        self.entries[self.slot_idx(offset)]
    }

    fn set(&mut self, offset: usize, val: (u64, f64)) {
        let idx = self.slot_idx(offset);
        self.entries[idx] = val;
    }

    fn push_back(&mut self, val: (u64, f64)) {
        let idx = self.slot_idx(usize::from(self.len));
        self.entries[idx] = val;
        self.len += 1;
    }

    fn evict_older_than(&mut self, cutoff_ts: u64) {
        while self.len > 0 && self.get(0).0 < cutoff_ts {
            self.head = ((usize::from(self.head) + 1) % ANCHOR_DEQUE_CAP) as u16;
            self.len -= 1;
        }
    }

    fn drop_tightest_interior(&mut self) {
        let n = usize::from(self.len);
        let mut best_i = 1;
        let mut best_gap = u64::MAX;
        for i in 1..(n - 1) {
            let gap = self.get(i + 1).0.saturating_sub(self.get(i - 1).0);
            if gap < best_gap {
                best_gap = gap;
                best_i = i;
            }
        }
        for j in (best_i + 1)..n {
            let v = self.get(j);
            self.set(j - 1, v);
        }
        self.len -= 1;
    }

    fn push_monotone(&mut self, now_ms: u64, val: f64, is_max: bool, eff_win_ms: u64) {
        self.evict_older_than(now_ms.saturating_sub(eff_win_ms));
        while self.len > 0 {
            let (_, bval) = self.get(usize::from(self.len) - 1);
            if (is_max && bval <= val) || (!is_max && bval >= val) {
                self.len -= 1;
            } else {
                break;
            }
        }
        if usize::from(self.len) == ANCHOR_DEQUE_CAP {
            self.drop_tightest_interior();
        }
        self.push_back((now_ms, val));
    }

    fn extremum_within(&self, now_ms: u64, eff_win: u64) -> Option<f64> {
        for i in 0..usize::from(self.len) {
            let (ts, val) = self.get(i);
            if ts <= now_ms && now_ms - ts <= eff_win {
                return Some(val);
            }
        }
        None
    }

    fn reset_clamp(&mut self, cur_mid: f64, is_max: bool) {
        let mut compacted = Self::new();
        for i in 0..usize::from(self.len) {
            let (ts, val) = self.get(i);
            let clamped = if is_max {
                val.min(cur_mid)
            } else {
                val.max(cur_mid)
            };
            compacted.push_monotone(ts, clamped, is_max, TRACK03_MAX_WINDOW_MS);
        }
        *self = compacted;
    }
}

/// Snapshot returned by [`RefWindowAnchor::observe`] or [`RefWindowAnchor::snapshot_at`]
/// for one isolated reference venue.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefAnchorObservation {
    /// Rolling high mid over `anchor_window_ms` for this specific reference venue (bid threat anchor).
    pub rolling_max_mid: f64,
    /// Rolling low mid over `anchor_window_ms` for this specific reference venue (ask threat anchor).
    pub rolling_min_mid: f64,
    /// Current valid mid price of this reference venue.
    pub cur_mid: f64,
    /// `true` when this lead venue's L1 book swept through or depleted >= `collapse_ratio` on the bid.
    pub bid_l1_collapsed: bool,
    /// `true` when this lead venue's L1 book swept through or depleted >= `collapse_ratio` on the ask.
    pub ask_l1_collapsed: bool,
}

/// Per-`ref_exchange_id` zero-allocation L1-resident (`<= 2 KiB`) monotonic deque anchor
/// and L1 collapse detector.
///
/// Isolates each reference venue so static basis between venues (e.g. Arcus vs TradeXYZ)
/// never triggers cross-venue ping-pong cancellations.
#[derive(Clone, Debug)]
pub struct RefWindowAnchor {
    max_deque: AnchorDeque,
    min_deque: AnchorDeque,
    prev_bid: f64,
    prev_ask: f64,
    prev_bid_sz: f64,
    prev_ask_sz: f64,
    last_ts_ms: u64,
    last_bid_collapse_ts: u64,
    last_ask_collapse_ts: u64,
    has_prev: bool,
}

impl Default for RefWindowAnchor {
    fn default() -> Self {
        Self::new()
    }
}

impl RefWindowAnchor {
    /// Construct an empty per-venue rolling anchor.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_deque: AnchorDeque::new(),
            min_deque: AnchorDeque::new(),
            prev_bid: 0.0,
            prev_ask: 0.0,
            prev_bid_sz: 0.0,
            prev_ask_sz: 0.0,
            last_ts_ms: 0,
            last_bid_collapse_ts: 0,
            last_ask_collapse_ts: 0,
            has_prev: false,
        }
    }

    /// Observe a fresh BBO tick from THIS reference venue only.
    pub fn observe(
        &mut self,
        now_ms: u64,
        bid: f64,
        ask: f64,
        bid_sz: f64,
        ask_sz: f64,
        cfg: &LeadVenueCancelShieldConfig,
    ) -> Option<RefAnchorObservation> {
        if now_ms == 0 || !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask < bid {
            return None;
        }
        let cur_mid = 0.5 * (bid + ask);
        let eff_ratio = if cfg.lead_l1_collapse_ratio.is_finite() {
            cfg.lead_l1_collapse_ratio.clamp(0.05, 1.0)
        } else {
            0.40
        };
        let keep_frac = 1.0 - eff_ratio;
        let (bid_l1_collapsed, ask_l1_collapsed) = if self.has_prev {
            let bid_col = ask <= self.prev_bid
                || (bid <= self.prev_bid
                    && self.prev_bid_sz > 0.0
                    && bid_sz.is_finite()
                    && bid_sz <= self.prev_bid_sz * keep_frac);
            let ask_col = bid >= self.prev_ask
                || (ask >= self.prev_ask
                    && self.prev_ask_sz > 0.0
                    && ask_sz.is_finite()
                    && ask_sz <= self.prev_ask_sz * keep_frac);
            (bid_col, ask_col)
        } else {
            (false, false)
        };

        if bid_l1_collapsed {
            self.last_bid_collapse_ts = self.last_bid_collapse_ts.max(now_ms);
        }
        if ask_l1_collapsed {
            self.last_ask_collapse_ts = self.last_ask_collapse_ts.max(now_ms);
        }
        let eff_win = cfg
            .anchor_window_ms
            .clamp(1, TRACK03_MAX_WINDOW_MS)
            .min(now_ms);
        self.max_deque.push_monotone(now_ms, cur_mid, true, eff_win);
        self.min_deque
            .push_monotone(now_ms, cur_mid, false, eff_win);

        self.prev_bid = bid;
        self.prev_ask = ask;
        self.prev_bid_sz = bid_sz.max(0.0);
        self.prev_ask_sz = ask_sz.max(0.0);
        self.last_ts_ms = self.last_ts_ms.max(now_ms);
        self.has_prev = true;

        self.snapshot_at(now_ms, cfg)
    }

    /// Snapshot the rolling extremum over `[now_ms - eff_win, now_ms]` against the most
    /// recent valid mid (`cur_mid`), for evaluating trade-print shield triggers without a new BBO.
    #[must_use]
    pub fn snapshot_at(
        &self,
        now_ms: u64,
        cfg: &LeadVenueCancelShieldConfig,
    ) -> Option<RefAnchorObservation> {
        if !self.has_prev || now_ms == 0 || now_ms < self.last_ts_ms {
            return None;
        }
        let cur_mid = 0.5 * (self.prev_bid + self.prev_ask);
        if !cur_mid.is_finite() || cur_mid <= 0.0 {
            return None;
        }
        let eff_win = cfg
            .anchor_window_ms
            .clamp(1, TRACK03_MAX_WINDOW_MS)
            .min(now_ms);
        let rolling_max = self
            .max_deque
            .extremum_within(now_ms, eff_win)
            .map_or(cur_mid, |m| m.max(cur_mid));
        let rolling_min = self
            .min_deque
            .extremum_within(now_ms, eff_win)
            .map_or(cur_mid, |m| m.min(cur_mid));
        let rolling_bid_col = self.last_bid_collapse_ts > 0
            && self.last_bid_collapse_ts <= now_ms
            && now_ms - self.last_bid_collapse_ts <= eff_win;
        let rolling_ask_col = self.last_ask_collapse_ts > 0
            && self.last_ask_collapse_ts <= now_ms
            && now_ms - self.last_ask_collapse_ts <= eff_win;
        Some(RefAnchorObservation {
            rolling_max_mid: rolling_max,
            rolling_min_mid: rolling_min,
            cur_mid,
            bid_l1_collapsed: rolling_bid_col,
            ask_l1_collapsed: rolling_ask_col,
        })
    }

    /// Re-anchor the triggered side's rolling extremum and clear its collapse memory after a
    /// shield cancel fires so a single jump does not trigger repeated cancels on subsequent ticks.
    pub fn reset_side(&mut self, is_bid: bool, cur_mid: f64) {
        if !cur_mid.is_finite() || cur_mid <= 0.0 {
            return;
        }
        if is_bid {
            self.last_bid_collapse_ts = 0;
            self.max_deque.reset_clamp(cur_mid, true);
        } else {
            self.last_ask_collapse_ts = 0;
            self.min_deque.reset_clamp(cur_mid, false);
        }
    }
}

fn default_half_spread_mult() -> f64 {
    1.0
}

fn default_sweep_burst_window_ms() -> u64 {
    500
}

fn default_min_sweep_burst_prints() -> u32 {
    1
}

fn default_anchor_window_ms() -> u64 {
    250
}

fn default_lead_l1_collapse_ratio() -> f64 {
    0.40
}

/// Configuration for the Track 03 lead-venue adverse move cancel shield.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeadVenueCancelShieldConfig {
    /// Minimum adverse move on reference venue (bps) that triggers quote cancel.
    pub adverse_move_bps: f64,
    /// Minimum valid reference mid price required before computing relative bps.
    pub min_ref_mid: f64,
    /// Require the adverse lead move to also exceed `half_spread_mult * target_half_spread_bps`.
    #[serde(default)]
    pub require_exceed_target_half_spread: bool,
    /// Multiplier applied to target L1 half-spread when `require_exceed_target_half_spread` is enabled.
    #[serde(default = "default_half_spread_mult")]
    pub half_spread_mult: f64,
    /// Require an accompanying directional aggressive print burst on the lead (or legacy target) venue.
    #[serde(default)]
    pub require_sweep_surge: bool,
    /// Lookback window (ms) for directional sweep burst detection.
    #[serde(default = "default_sweep_burst_window_ms")]
    pub sweep_burst_window_ms: u64,
    /// Minimum directional sweep notional (USD) inside `sweep_burst_window_ms`.
    #[serde(default)]
    pub min_sweep_burst_notional_usd: f64,
    /// Minimum directional aggressive print count inside `sweep_burst_window_ms`.
    #[serde(default = "default_min_sweep_burst_prints")]
    pub min_sweep_burst_prints: u32,
    /// Per-reference-venue rolling lookback window (ms) for cumulative multi-tick adverse moves.
    #[serde(default = "default_anchor_window_ms")]
    pub anchor_window_ms: u64,
    /// Require causal `t = 0` L1 collapse/sweep-through on the lead venue itself before firing.
    #[serde(default)]
    pub require_lead_book_collapse: bool,
    /// Fraction of lead-venue best-level size depleted (`>= 0.40`) treated as L1 collapse.
    #[serde(default = "default_lead_l1_collapse_ratio")]
    pub lead_l1_collapse_ratio: f64,
}

impl Default for LeadVenueCancelShieldConfig {
    fn default() -> Self {
        Self {
            adverse_move_bps: 1.5,
            min_ref_mid: 1e-6,
            require_exceed_target_half_spread: false,
            half_spread_mult: default_half_spread_mult(),
            require_sweep_surge: false,
            sweep_burst_window_ms: default_sweep_burst_window_ms(),
            min_sweep_burst_notional_usd: 0.0,
            min_sweep_burst_prints: default_min_sweep_burst_prints(),
            anchor_window_ms: default_anchor_window_ms(),
            require_lead_book_collapse: false,
            lead_l1_collapse_ratio: default_lead_l1_collapse_ratio(),
        }
    }
}

/// Triggers defensive cancel when a faster lead venue reprices adversely against
/// resting Track 03 bid or ask quotes.
#[derive(Clone, Copy, Debug)]
pub struct LeadVenueCancelShield {
    cfg: LeadVenueCancelShieldConfig,
}

impl Default for LeadVenueCancelShield {
    fn default() -> Self {
        Self::new(LeadVenueCancelShieldConfig::default())
    }
}

impl LeadVenueCancelShield {
    #[must_use]
    pub fn new(cfg: LeadVenueCancelShieldConfig) -> Self {
        let thr = if cfg.adverse_move_bps.is_finite() && cfg.adverse_move_bps > 0.0 {
            cfg.adverse_move_bps
        } else {
            1.5
        };
        let min_mid = if cfg.min_ref_mid.is_finite() && cfg.min_ref_mid > 0.0 {
            cfg.min_ref_mid
        } else {
            1e-6
        };
        let hs_mult = if cfg.half_spread_mult.is_finite() && cfg.half_spread_mult > 0.0 {
            cfg.half_spread_mult
        } else {
            1.0
        };
        let sweep_notional = if cfg.min_sweep_burst_notional_usd.is_finite()
            && cfg.min_sweep_burst_notional_usd >= 0.0
        {
            cfg.min_sweep_burst_notional_usd
        } else {
            0.0
        };
        let l1_ratio = if cfg.lead_l1_collapse_ratio.is_finite() {
            cfg.lead_l1_collapse_ratio.clamp(0.05, 1.0)
        } else {
            0.40
        };
        Self {
            cfg: LeadVenueCancelShieldConfig {
                adverse_move_bps: thr,
                min_ref_mid: min_mid,
                require_exceed_target_half_spread: cfg.require_exceed_target_half_spread,
                half_spread_mult: hs_mult,
                require_sweep_surge: cfg.require_sweep_surge,
                sweep_burst_window_ms: cfg.sweep_burst_window_ms.clamp(1, TRACK03_MAX_WINDOW_MS),
                min_sweep_burst_notional_usd: sweep_notional,
                min_sweep_burst_prints: cfg.min_sweep_burst_prints.max(1),
                anchor_window_ms: cfg.anchor_window_ms.clamp(1, TRACK03_MAX_WINDOW_MS),
                require_lead_book_collapse: cfg.require_lead_book_collapse,
                lead_l1_collapse_ratio: l1_ratio,
            },
        }
    }

    /// Return sanitized shield configuration.
    #[must_use]
    pub const fn cfg(&self) -> LeadVenueCancelShieldConfig {
        self.cfg
    }

    /// Adverse move magnitude (bps >= 0) against a bid (drop) or ask (rise).
    #[must_use]
    pub fn adverse_move_bps(&self, is_bid: bool, prev_ref_mid: f64, cur_ref_mid: f64) -> f64 {
        if !prev_ref_mid.is_finite()
            || !cur_ref_mid.is_finite()
            || prev_ref_mid < self.cfg.min_ref_mid
            || cur_ref_mid < self.cfg.min_ref_mid
        {
            return 0.0;
        }
        let rel = if is_bid {
            (prev_ref_mid - cur_ref_mid) / prev_ref_mid
        } else {
            (cur_ref_mid - prev_ref_mid) / prev_ref_mid
        };
        (rel * 1e4).max(0.0)
    }

    /// Return `true` when reference venue fell far enough to threaten resting bids.
    #[must_use]
    pub fn should_cancel_bid(&self, prev_ref_mid: f64, cur_ref_mid: f64) -> bool {
        self.adverse_move_bps(true, prev_ref_mid, cur_ref_mid) >= self.cfg.adverse_move_bps
    }

    /// Return `true` when reference venue rallied far enough to threaten resting asks.
    #[must_use]
    pub fn should_cancel_ask(&self, prev_ref_mid: f64, cur_ref_mid: f64) -> bool {
        self.adverse_move_bps(false, prev_ref_mid, cur_ref_mid) >= self.cfg.adverse_move_bps
    }

    /// Evaluate the guarded dual-condition cancel check combining reference jump vs target
    /// half-spread and optional directional sweep surge confirmation.
    #[must_use]
    pub fn should_cancel_guarded(
        &self,
        is_bid: bool,
        prev_ref_mid: f64,
        cur_ref_mid: f64,
        target_half_spread_bps: Option<f64>,
        now_ms: u64,
        sweeps: &DirectionalSweepTracker,
    ) -> bool {
        let mut eff_threshold = self.cfg.adverse_move_bps;
        if self.cfg.require_exceed_target_half_spread
            && let Some(hs) = target_half_spread_bps
            && hs.is_finite()
            && hs > 0.0
        {
            eff_threshold = eff_threshold.max(hs * self.cfg.half_spread_mult);
        }
        if self.adverse_move_bps(is_bid, prev_ref_mid, cur_ref_mid) < eff_threshold {
            return false;
        }
        if !self.cfg.require_sweep_surge {
            return true;
        }
        let (burst_usd, count) = sweeps.burst_stats(now_ms, self.cfg.sweep_burst_window_ms, is_bid);
        burst_usd >= self.cfg.min_sweep_burst_notional_usd
            && count >= self.cfg.min_sweep_burst_prints.max(1)
    }

    /// Check both `(cancel_bid, cancel_ask)` sides using target BBO half-spread when valid.
    #[must_use]
    pub fn check_guarded_sides(
        &self,
        prev_ref_mid: f64,
        cur_ref_mid: f64,
        target_bid: f64,
        target_ask: f64,
        now_ms: u64,
        sweeps: &DirectionalSweepTracker,
    ) -> (bool, bool) {
        let mid = 0.5 * (target_bid + target_ask);
        let hs = (target_bid > 0.0 && target_ask > target_bid && mid > 0.0)
            .then(|| 0.5 * (target_ask - target_bid) / mid * 1e4);
        (
            self.should_cancel_guarded(true, prev_ref_mid, cur_ref_mid, hs, now_ms, sweeps),
            self.should_cancel_guarded(false, prev_ref_mid, cur_ref_mid, hs, now_ms, sweeps),
        )
    }

    /// Check both `(cancel_bid, cancel_ask)` using isolated per-venue rolling 250ms anchors
    /// and causal `t = 0` lead-venue L1 collapse / lead sweep confirmation.
    #[must_use]
    pub fn check_ref_anchor_sides(
        &self,
        obs: &RefAnchorObservation,
        target_bid: f64,
        target_ask: f64,
        now_ms: u64,
        lead_sweeps: &DirectionalSweepTracker,
        target_sweeps: &DirectionalSweepTracker,
    ) -> (bool, bool) {
        let mid = 0.5 * (target_bid + target_ask);
        let hs = (target_bid > 0.0 && target_ask > target_bid && mid > 0.0)
            .then(|| 0.5 * (target_ask - target_bid) / mid * 1e4);
        let mut eff_threshold = self.cfg.adverse_move_bps;
        if self.cfg.require_exceed_target_half_spread
            && let Some(hs_bps) = hs
            && hs_bps.is_finite()
            && hs_bps > 0.0
        {
            eff_threshold = eff_threshold.max(hs_bps * self.cfg.half_spread_mult);
        }
        let check_side = |is_bid: bool| -> bool {
            let anchor_mid = if is_bid {
                obs.rolling_max_mid
            } else {
                obs.rolling_min_mid
            };
            if self.adverse_move_bps(is_bid, anchor_mid, obs.cur_mid) < eff_threshold {
                return false;
            }
            if !self.cfg.require_lead_book_collapse && !self.cfg.require_sweep_surge {
                return true;
            }
            let lead_collapsed = if is_bid {
                obs.bid_l1_collapsed
            } else {
                obs.ask_l1_collapsed
            };
            let req_prints = self.cfg.min_sweep_burst_prints.max(1);
            let (lead_usd, lead_cnt) =
                lead_sweeps.burst_stats(now_ms, self.cfg.sweep_burst_window_ms, is_bid);
            let lead_sweep_ok =
                lead_usd >= self.cfg.min_sweep_burst_notional_usd && lead_cnt >= req_prints;
            match (
                self.cfg.require_lead_book_collapse,
                self.cfg.require_sweep_surge,
            ) {
                (true, false) => lead_collapsed,
                (false, true) => {
                    if lead_sweep_ok {
                        return true;
                    }
                    let (tgt_usd, tgt_cnt) =
                        target_sweeps.burst_stats(now_ms, self.cfg.sweep_burst_window_ms, is_bid);
                    tgt_usd >= self.cfg.min_sweep_burst_notional_usd && tgt_cnt >= req_prints
                }
                (true, true) => lead_collapsed || lead_sweep_ok,
                (false, false) => true,
            }
        };
        (check_side(true), check_side(false))
    }

    /// Evaluate shield sides against `anchor`, resetting triggered side extremes cleanly.
    pub fn evaluate_anchor_action(
        &self,
        anchor: &mut RefWindowAnchor,
        lead_sweeps: &DirectionalSweepTracker,
        target_sweeps: &DirectionalSweepTracker,
        target_bbo: (f64, f64),
        now_ms: u64,
        obs_override: Option<RefAnchorObservation>,
    ) -> (bool, bool) {
        let Some(obs) = obs_override.or_else(|| anchor.snapshot_at(now_ms, &self.cfg)) else {
            return (false, false);
        };
        let (drop_bid, rise_ask) = self.check_ref_anchor_sides(
            &obs,
            target_bbo.0,
            target_bbo.1,
            now_ms,
            lead_sweeps,
            target_sweeps,
        );
        if drop_bid {
            anchor.reset_side(true, obs.cur_mid);
        }
        if rise_ask {
            anchor.reset_side(false, obs.cur_mid);
        }
        (drop_bid, rise_ask)
    }
}
