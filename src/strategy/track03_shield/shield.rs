//! Per-venue rolling anchor, causal L1 collapse detection, directional sweep buckets,
//! and Track 03 lead-venue adverse move cancel shield.

use serde::{Deserialize, Serialize};

const TRACK03_WINDOW_CAPACITY_MS: usize = 1024;
const TRACK03_WINDOW_MASK: usize = TRACK03_WINDOW_CAPACITY_MS - 1;
const TRACK03_MAX_WINDOW_MS: u64 = 1000;

/// Fixed-capacity zero-allocation `1ms × 1024` rolling directional aggressive print
/// burst tracker (`<= 1000ms` exact lookback without bucket-boundary smearing).
#[derive(Clone, Copy, Debug)]
pub struct DirectionalSweepTracker {
    /// `(ts_ms, notional_usd, print_count)` per exact millisecond slot.
    buy_slots: [(u64, f64, u32); TRACK03_WINDOW_CAPACITY_MS],
    sell_slots: [(u64, f64, u32); TRACK03_WINDOW_CAPACITY_MS],
}

impl Default for DirectionalSweepTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectionalSweepTracker {
    /// Construct an empty zero-allocation `1ms` ring sweep tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buy_slots: [(0, 0.0, 0); TRACK03_WINDOW_CAPACITY_MS],
            sell_slots: [(0, 0.0, 0); TRACK03_WINDOW_CAPACITY_MS],
        }
    }

    /// Accumulate a public aggressive print into its exact `1ms` directional slot.
    pub fn record(&mut self, now_ms: u64, is_buy_aggressor: bool, notional_usd: f64) {
        if now_ms == 0 || !notional_usd.is_finite() || notional_usd <= 0.0 {
            return;
        }
        let idx = (now_ms as usize) & TRACK03_WINDOW_MASK;
        let slot = if is_buy_aggressor {
            &mut self.buy_slots[idx]
        } else {
            &mut self.sell_slots[idx]
        };
        if slot.0 == now_ms {
            slot.1 += notional_usd;
            slot.2 = slot.2.saturating_add(1);
        } else {
            *slot = (now_ms, notional_usd, 1);
        }
    }

    /// Return `(burst_notional_usd, print_count)` over `[now_ms - window_ms, now_ms]`
    /// threatening resting bids (`sell_aggressor`) or resting asks (`buy_aggressor`).
    #[must_use]
    pub fn burst_stats(&self, now_ms: u64, window_ms: u64, is_bid_threat: bool) -> (f64, u32) {
        if now_ms == 0 {
            return (0.0, 0);
        }
        let slots = if is_bid_threat {
            &self.sell_slots
        } else {
            &self.buy_slots
        };
        let eff_win = window_ms.min(TRACK03_MAX_WINDOW_MS).min(now_ms);
        let mut notional = 0.0_f64;
        let mut count = 0_u32;
        for delta in 0..=eff_win {
            let ts = now_ms - delta;
            let slot = slots[(ts as usize) & TRACK03_WINDOW_MASK];
            if slot.0 == ts && slot.2 > 0 {
                notional += slot.1;
                count = count.saturating_add(slot.2);
            }
        }
        (notional, count)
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

/// Per-`ref_exchange_id` zero-allocation `1ms × 1024` rolling anchor and L1 collapse detector.
///
/// Isolates each reference venue so static basis between venues (e.g. Arcus vs TradeXYZ)
/// never triggers cross-venue ping-pong cancellations.
#[derive(Clone, Copy, Debug)]
pub struct RefWindowAnchor {
    /// `(ts_ms, min_mid, max_mid, bid_collapsed, ask_collapsed)` per exact millisecond slot.
    slots: [(u64, f64, f64, bool, bool); TRACK03_WINDOW_CAPACITY_MS],
    prev_bid: f64,
    prev_ask: f64,
    prev_bid_sz: f64,
    prev_ask_sz: f64,
    last_ts_ms: u64,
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
            slots: [(0, f64::INFINITY, 0.0, false, false); TRACK03_WINDOW_CAPACITY_MS],
            prev_bid: 0.0,
            prev_ask: 0.0,
            prev_bid_sz: 0.0,
            prev_ask_sz: 0.0,
            last_ts_ms: 0,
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

        let idx = (now_ms as usize) & TRACK03_WINDOW_MASK;
        let slot = &mut self.slots[idx];
        if slot.0 == now_ms {
            slot.1 = slot.1.min(cur_mid);
            slot.2 = slot.2.max(cur_mid);
            slot.3 |= bid_l1_collapsed;
            slot.4 |= ask_l1_collapsed;
        } else {
            *slot = (now_ms, cur_mid, cur_mid, bid_l1_collapsed, ask_l1_collapsed);
        }

        self.prev_bid = bid;
        self.prev_ask = ask;
        self.prev_bid_sz = bid_sz.max(0.0);
        self.prev_ask_sz = ask_sz.max(0.0);
        self.last_ts_ms = now_ms;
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
        let mut rolling_min = cur_mid;
        let mut rolling_max = cur_mid;
        let mut rolling_bid_col = false;
        let mut rolling_ask_col = false;
        for delta in 0..=eff_win {
            let ts = now_ms - delta;
            let slot = self.slots[(ts as usize) & TRACK03_WINDOW_MASK];
            if slot.0 == ts {
                rolling_min = rolling_min.min(slot.1);
                rolling_max = rolling_max.max(slot.2);
                rolling_bid_col |= slot.3;
                rolling_ask_col |= slot.4;
            }
        }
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
        for slot in &mut self.slots {
            if slot.0 == 0 {
                continue;
            }
            if is_bid {
                slot.2 = slot.2.min(cur_mid);
                slot.3 = false;
            } else {
                slot.1 = slot.1.max(cur_mid);
                slot.4 = false;
            }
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
