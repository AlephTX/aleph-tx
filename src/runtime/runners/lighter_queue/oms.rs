//! Pure, deterministic Order Management System (OMS) and strategy coordinator for
//! `lighter_queue_mm` (zero I/O, 100% unit-testable).
//!
//! Safety invariants:
//!   1. At most ONE active order slot per side (`Empty | PlacePending | Resting | CancelPending`).
//!      `PlacePending` and `CancelPending` strictly block new opening `PlaceAlo` on that side,
//!      and both `PlacePending` and `Resting` are eligible for defensive cancellation.
//!   2. `on_fill` takes strict precedence over `CancelPending`, deduplicates by `trade_id`,
//!      tracks cumulative filled quantity and VWAP across maker slots and `InflightIoc`, and
//!      updates `pos_qty`, `avg_entry_price`, `realized_pnl_usd`, and engine markout state.
//!   3. Opening `PlaceAlo` is checked against worst-case directional exposure, non-crossing price,
//!      fat-finger price band, min base/quote thresholds, and `DefenseFsm` admission.
//!   4. `LeadVenueCancelShield` evaluates every fresh reference BBO update and immediately returns
//!      endangered opening orders (`PlacePending` or `Resting`) to cancel on the cancel lane.

#[path = "oms_types.rs"]
mod types;
pub use types::{
    FillApplyResult, InflightIoc, MaturedMarkoutEvent, OmsCommand, OmsCounters, SideSlot,
    TargetBookPoll,
};
use types::{PendingMarkoutSample, RefVenueSlot};

use super::config::LighterQueueArmConfig;
use crate::order_budget::OrderIntentClass;
use crate::strategy::defense_fsm::{
    DefenseFsm, DefenseFsmConfig, DefenseSide, DefenseState, DefenseTelemetrySnapshot,
};
use crate::strategy::queue_priority_mm::{
    InventoryState, MmAction, QueuePriorityMmEngine, QuoteSide, ReferenceBookUpdate, RestingQuote,
    VenueBookUpdate, quantize_down,
};
use crate::strategy::track03_shield::{
    DirectionalSweepTracker, LeadVenueCancelShield, RefWindowAnchor,
};
use anyhow::{Result, ensure};
use std::collections::{HashSet, VecDeque};

const MAX_SEEN_TRADE_IDS: usize = 4_096;
const MAX_PENDING_MARKOUTS: usize = 256;
const IOC_COOLDOWN_MS: u64 = 600;
const PRE_SUBMIT_REDUCE_ONLY_ALO_BACKOFF_MS: u64 = 250;
const SUB_MIN_REDUCE_ONLY_ALO_BACKOFF_MS: u64 = 5_000;

/// Complete single-market OMS + strategy coordinator for `lighter_queue_mm`.
pub struct LighterQueueOms {
    arm: LighterQueueArmConfig,
    max_price_band_bps: f64,
    max_venue_clock_skew_ms: u64,
    engine: QueuePriorityMmEngine,
    lead_shield: Option<LeadVenueCancelShield>,
    defense: DefenseFsm,
    empty_sweeps: DirectionalSweepTracker,
    ref_slots: Vec<RefVenueSlot>,
    last_target_book: Option<VenueBookUpdate>,
    first_tick_ms: Option<u64>,
    last_tick_ms: u64,
    last_target_recv_ms: u64,
    last_distinct_target_recv_ms: u64,

    bid_slot: SideSlot,
    ask_slot: SideSlot,
    inflight_ioc: Option<InflightIoc>,
    next_ioc_allowed_ms: u64,
    reduce_only_alo_blocked_until_ms: u64,
    pos_qty: f64,
    avg_entry_price: f64,
    realized_pnl_usd: f64,
    inventory_since_ms: Option<u64>,
    reconcile_drift_blocked: bool,
    halted_reason: Option<&'static str>,

    seen_trade_ids: HashSet<i64>,
    seen_trade_order: VecDeque<i64>,
    session_cois: HashSet<i64>,
    session_coi_order: VecDeque<i64>,
    session_start_ms: u64,
    last_bid_fill_ms: u64,
    last_ask_fill_ms: u64,
    pending_markouts: VecDeque<PendingMarkoutSample>,
    pub counters: OmsCounters,
}

impl LighterQueueOms {
    pub fn new(
        arm: LighterQueueArmConfig,
        max_price_band_bps: f64,
        max_venue_clock_skew_ms: u64,
        defense_cfg: Option<DefenseFsmConfig>,
    ) -> Result<Self> {
        let engine = QueuePriorityMmEngine::new(arm.strategy.clone())
            .map_err(|e| anyhow::anyhow!("QueuePriorityMmEngine init failed: {e}"))?;
        let defense = DefenseFsm::new(defense_cfg.unwrap_or_default())
            .map_err(|e| anyhow::anyhow!("DefenseFsm init failed: {e}"))?;
        let lead_shield = arm.lead_cancel_shield.map(LeadVenueCancelShield::new);
        let ref_slots = arm
            .ref_exchange_ids
            .iter()
            .map(|&exch| RefVenueSlot {
                exchange_id: exch,
                venue_id: format!("exch_{exch}"),
                anchor: RefWindowAnchor::default(),
                last_touch: None,
                book: None,
            })
            .collect();
        Ok(Self {
            arm,
            max_price_band_bps,
            max_venue_clock_skew_ms,
            engine,
            lead_shield,
            defense,
            empty_sweeps: DirectionalSweepTracker::new(),
            ref_slots,
            last_target_book: None,
            first_tick_ms: None,
            last_tick_ms: 0,
            last_target_recv_ms: 0,
            last_distinct_target_recv_ms: 0,
            bid_slot: SideSlot::Empty,
            ask_slot: SideSlot::Empty,
            inflight_ioc: None,
            next_ioc_allowed_ms: 0,
            reduce_only_alo_blocked_until_ms: 0,
            pos_qty: 0.0,
            avg_entry_price: 0.0,
            realized_pnl_usd: 0.0,
            inventory_since_ms: None,
            reconcile_drift_blocked: false,
            halted_reason: None,
            seen_trade_ids: HashSet::new(),
            seen_trade_order: VecDeque::new(),
            session_cois: HashSet::new(),
            session_coi_order: VecDeque::new(),
            session_start_ms: 0,
            last_bid_fill_ms: 0,
            last_ask_fill_ms: 0,
            pending_markouts: VecDeque::new(),
            counters: OmsCounters::default(),
        })
    }

    pub fn arm(&self) -> &LighterQueueArmConfig {
        &self.arm
    }

    pub fn engine(&self) -> &QueuePriorityMmEngine {
        &self.engine
    }

    pub fn defense_state(&self) -> DefenseState {
        self.defense.state()
    }

    pub fn halted_reason(&self) -> Option<&'static str> {
        self.halted_reason
    }

    pub fn is_halted(&self) -> bool {
        self.halted_reason.is_some() || self.engine.is_halted() || self.defense.state().is_halted()
    }

    pub fn position_qty(&self) -> f64 {
        self.pos_qty
    }

    pub fn realized_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd
    }

    pub fn unrealized_pnl_usd(&self) -> f64 {
        let Some(mid) = self
            .last_target_book
            .as_ref()
            .and_then(VenueBookUpdate::mid)
        else {
            return 0.0;
        };
        if self.pos_qty.abs() <= self.arm.dust_tolerance() || self.avg_entry_price <= 0.0 {
            0.0
        } else {
            self.pos_qty * (mid - self.avg_entry_price)
        }
    }

    pub fn total_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd + self.unrealized_pnl_usd()
    }

    pub fn bid_slot(&self) -> &SideSlot {
        &self.bid_slot
    }

    pub fn ask_slot(&self) -> &SideSlot {
        &self.ask_slot
    }

    pub fn inflight_ioc(&self) -> Option<&InflightIoc> {
        self.inflight_ioc.as_ref()
    }

    pub fn has_any_order(&self) -> bool {
        !self.bid_slot.is_empty() || !self.ask_slot.is_empty() || self.inflight_ioc.is_some()
    }

    pub fn has_pending_inflight(&self) -> bool {
        self.inflight_ioc.is_some()
            || matches!(
                self.bid_slot,
                SideSlot::PlacePending { .. } | SideSlot::CancelPending { .. }
            )
            || matches!(
                self.ask_slot,
                SideSlot::PlacePending { .. } | SideSlot::CancelPending { .. }
            )
    }

    pub fn last_target_mid(&self) -> Option<f64> {
        self.last_target_book
            .as_ref()
            .and_then(VenueBookUpdate::mid)
    }

    pub fn last_target_bbo(&self) -> Option<(f64, f64)> {
        let book = self.last_target_book.as_ref()?;
        let (b, _) = book.best_bid()?;
        let (a, _) = book.best_ask()?;
        Some((b, a))
    }

    /// Return cached target BBO only when its timestamp is within `max_book_age_ms` of `now_ms`.
    pub fn fresh_target_bbo(&self, now_ms: u64) -> Option<(f64, f64)> {
        let book = self.last_target_book.as_ref()?;
        if !book.is_valid()
            || now_ms.saturating_sub(book.received_at_ms) > self.arm.strategy.max_book_age_ms
        {
            return None;
        }
        let (b, _) = book.best_bid()?;
        let (a, _) = book.best_ask()?;
        Some((b, a))
    }

    fn slot_mut(&mut self, side: QuoteSide) -> &mut SideSlot {
        match side {
            QuoteSide::Bid => &mut self.bid_slot,
            QuoteSide::Ask => &mut self.ask_slot,
        }
    }

    fn slot_ref(&self, side: QuoteSide) -> &SideSlot {
        match side {
            QuoteSide::Bid => &self.bid_slot,
            QuoteSide::Ask => &self.ask_slot,
        }
    }

    /// Record that a `PlaceAlo` order was signed and is being dispatched on `side`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_place_pending(
        &mut self,
        side: QuoteSide,
        coi: i64,
        price: f64,
        qty: f64,
        reduce_only: bool,
        uncertain: bool,
        now_ms: u64,
    ) -> Result<()> {
        ensure!(
            self.slot_ref(side).is_empty(),
            "attempted PlacePending on occupied {side:?} slot"
        );
        *self.slot_mut(side) = SideSlot::PlacePending {
            coi,
            price,
            qty,
            filled_qty: 0.0,
            filled_notional: 0.0,
            reduce_only,
            uncertain,
            placed_at_ms: now_ms,
            next_cancel_retry_ms: 0,
        };
        self.record_session_coi(coi);
        self.counters.places_submitted += 1;
        Ok(())
    }

    /// Record an in-flight reduce-only IOC so the main loop suppresses duplicate IOCs across
    /// Lighter's taker speedbump and reconciles its terminal state cleanly.
    pub fn record_inflight_ioc(
        &mut self,
        coi: i64,
        side: QuoteSide,
        qty: f64,
        uncertain: bool,
        now_ms: u64,
    ) {
        self.inflight_ioc = Some(InflightIoc {
            coi,
            side,
            qty,
            filled_qty: 0.0,
            filled_notional: 0.0,
            sent_at_ms: now_ms,
            uncertain,
        });
        self.record_session_coi(coi);
        self.next_ioc_allowed_ms = now_ms.saturating_add(IOC_COOLDOWN_MS);
    }

    pub fn defer_ioc_retry(&mut self, next_allowed_ms: u64) {
        self.next_ioc_allowed_ms = self.next_ioc_allowed_ms.max(next_allowed_ms);
    }

    /// Confirm an order is resting on the exchange book (called on WS ack / active order snapshot).
    pub fn on_order_resting(&mut self, coi: i64, order_index: Option<i64>) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            match *self.slot_ref(side) {
                SideSlot::PlacePending {
                    coi: c,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    placed_at_ms,
                    next_cancel_retry_ms,
                    ..
                } if c == coi => {
                    *self.slot_mut(side) = SideSlot::Resting {
                        coi,
                        order_index,
                        price,
                        qty,
                        filled_qty,
                        filled_notional,
                        reduce_only,
                        placed_at_ms,
                        next_cancel_retry_ms,
                    };
                    self.engine.on_alo_accepted(side);
                    return;
                }
                SideSlot::Resting {
                    coi: c,
                    order_index: None,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    placed_at_ms,
                    next_cancel_retry_ms,
                } if c == coi && order_index.is_some() => {
                    *self.slot_mut(side) = SideSlot::Resting {
                        coi,
                        order_index,
                        price,
                        qty,
                        filled_qty,
                        filled_notional,
                        reduce_only,
                        placed_at_ms,
                        next_cancel_retry_ms,
                    };
                    return;
                }
                SideSlot::CancelPending {
                    coi: c,
                    order_index: None,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    uncertain,
                    placed_at_ms,
                    cancel_sent_ms,
                    ..
                } if c == coi && order_index.is_some() => {
                    *self.slot_mut(side) = SideSlot::CancelPending {
                        coi,
                        order_index,
                        price,
                        qty,
                        filled_qty,
                        filled_notional,
                        reduce_only,
                        was_place_pending: false,
                        uncertain,
                        placed_at_ms,
                        cancel_sent_ms,
                    };
                    return;
                }
                _ => {}
            }
        }
    }

    /// Record that a cancel request has been dispatched for a `Resting` or `PlacePending` `coi`.
    pub fn record_cancel_pending(&mut self, coi: i64, now_ms: u64) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let next = match *self.slot_ref(side) {
                SideSlot::Resting {
                    coi: c,
                    order_index,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    placed_at_ms,
                    ..
                } if c == coi => Some(SideSlot::CancelPending {
                    coi: c,
                    order_index,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    was_place_pending: false,
                    uncertain: false,
                    placed_at_ms,
                    cancel_sent_ms: now_ms,
                }),
                SideSlot::PlacePending {
                    coi: c,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    uncertain,
                    placed_at_ms,
                    ..
                } if c == coi => Some(SideSlot::CancelPending {
                    coi: c,
                    order_index: None,
                    price,
                    qty,
                    filled_qty,
                    filled_notional,
                    reduce_only,
                    was_place_pending: true,
                    uncertain,
                    placed_at_ms,
                    cancel_sent_ms: now_ms,
                }),
                _ => None,
            };
            if let Some(slot) = next {
                *self.slot_mut(side) = slot;
                self.counters.cancels_submitted += 1;
                return;
            }
        }
    }

    /// Defer cancel emission for an active slot until `next_retry_ms` (e.g. quota denied).
    pub fn defer_cancel_retry(&mut self, coi: i64, next_retry_ms: u64) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            match self.slot_mut(side) {
                SideSlot::PlacePending {
                    coi: c,
                    next_cancel_retry_ms,
                    ..
                }
                | SideSlot::Resting {
                    coi: c,
                    next_cancel_retry_ms,
                    ..
                } if *c == coi => {
                    *next_cancel_retry_ms = (*next_cancel_retry_ms).max(next_retry_ms);
                    return;
                }
                _ => {}
            }
        }
    }

    /// Apply a confirmed fill from Lighter private WS or REST trade recovery.
    /// Strictly idempotent on `trade_id` and takes precedence over `CancelPending`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_fill(
        &mut self,
        trade_id: i64,
        coi: Option<i64>,
        side: QuoteSide,
        fill_price: f64,
        fill_qty: f64,
        fee_usd: f64,
        fill_ts_ms: u64,
    ) -> FillApplyResult {
        if trade_id > 0 && self.seen_trade_ids.contains(&trade_id) {
            return FillApplyResult {
                applied: false,
                completed_order: None,
            };
        }
        if !fill_price.is_finite() || fill_price <= 0.0 || !fill_qty.is_finite() || fill_qty <= 0.0
        {
            return FillApplyResult {
                applied: false,
                completed_order: None,
            };
        }
        let is_session_coi = coi.is_some_and(|c| self.session_cois.contains(&c));
        if self.session_start_ms > 0
            && !is_session_coi
            && fill_ts_ms.saturating_add(self.max_venue_clock_skew_ms) < self.session_start_ms
        {
            self.record_seen_trade_id(trade_id);
            return FillApplyResult {
                applied: false,
                completed_order: None,
            };
        }
        self.record_seen_trade_id(trade_id);

        let signed_delta = match side {
            QuoteSide::Bid => fill_qty,
            QuoteSide::Ask => -fill_qty,
        };
        let dust = self.arm.dust_tolerance();
        let prev_pos = self.pos_qty;
        let new_pos = prev_pos + signed_delta;

        if prev_pos.abs() <= dust {
            self.pos_qty = new_pos;
            self.avg_entry_price = fill_price;
            self.inventory_since_ms = Some(fill_ts_ms);
        } else if prev_pos.signum() == signed_delta.signum() {
            let total_abs = prev_pos.abs() + fill_qty;
            self.avg_entry_price =
                (prev_pos.abs() * self.avg_entry_price + fill_qty * fill_price) / total_abs;
            self.pos_qty = new_pos;
        } else {
            let closed_qty = prev_pos.abs().min(fill_qty);
            let pnl_per_unit = if prev_pos > 0.0 {
                fill_price - self.avg_entry_price
            } else {
                self.avg_entry_price - fill_price
            };
            self.realized_pnl_usd += closed_qty * pnl_per_unit;
            self.pos_qty = if new_pos.abs() <= dust { 0.0 } else { new_pos };
            if self.pos_qty == 0.0 {
                self.avg_entry_price = 0.0;
                self.inventory_since_ms = None;
            } else if new_pos.signum() != prev_pos.signum() {
                self.avg_entry_price = fill_price;
                self.inventory_since_ms = Some(fill_ts_ms);
            }
        }

        if fee_usd.is_finite() {
            self.realized_pnl_usd -= fee_usd;
            self.counters.total_fees_usd += fee_usd;
        }
        self.counters.fills += 1;
        self.counters.total_maker_notional_usd += fill_price * fill_qty;
        match side {
            QuoteSide::Bid => self.last_bid_fill_ms = self.last_bid_fill_ms.max(fill_ts_ms),
            QuoteSide::Ask => self.last_ask_fill_ms = self.last_ask_fill_ms.max(fill_ts_ms),
        }
        self.engine.on_fill(side, fill_price, fill_qty, fill_ts_ms);

        for horizon_ms in [1_000_u64, 5_000_u64] {
            if self.pending_markouts.len() >= MAX_PENDING_MARKOUTS {
                self.pending_markouts.pop_front();
            }
            self.pending_markouts.push_back(PendingMarkoutSample {
                trade_id,
                side,
                fill_price,
                fill_qty,
                fill_ts_ms,
                horizon_ms,
            });
        }

        let mut completed_order = None;
        if let Some(target_coi) = coi {
            let slot = self.slot_mut(side);
            let slot_done = match slot {
                SideSlot::PlacePending {
                    coi: c,
                    qty,
                    filled_qty,
                    filled_notional,
                    ..
                }
                | SideSlot::Resting {
                    coi: c,
                    qty,
                    filled_qty,
                    filled_notional,
                    ..
                }
                | SideSlot::CancelPending {
                    coi: c,
                    qty,
                    filled_qty,
                    filled_notional,
                    ..
                } if *c == target_coi => {
                    *filled_qty += fill_qty;
                    *filled_notional += fill_price * fill_qty;
                    if *filled_qty + dust >= *qty {
                        Some((*filled_qty, *filled_notional / (*filled_qty).max(1e-12)))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((cum_qty, vwap)) = slot_done {
                *slot = SideSlot::Empty;
                completed_order = Some((target_coi, cum_qty, vwap));
            } else if let Some(ref mut ioc) = self.inflight_ioc
                && ioc.coi == target_coi
            {
                ioc.filled_qty += fill_qty;
                ioc.filled_notional += fill_price * fill_qty;
                if ioc.filled_qty + dust >= ioc.qty {
                    let cum_qty = ioc.filled_qty;
                    let vwap = ioc.vwap().unwrap_or(fill_price);
                    self.inflight_ioc = None;
                    completed_order = Some((target_coi, cum_qty, vwap));
                }
            }
        }
        FillApplyResult {
            applied: true,
            completed_order,
        }
    }

    /// Revert a failed, rate-limited, or stale `CancelPending` slot back to `PlacePending` or
    /// `Resting` with a bounded retry backoff so it retries cleanly without 500 Hz storms.
    pub fn revert_cancel_pending_to_active(
        &mut self,
        coi: i64,
        order_index: Option<i64>,
        next_retry_ms: u64,
    ) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let SideSlot::CancelPending {
                coi: c,
                order_index: existing_oi,
                price,
                qty,
                filled_qty,
                filled_notional,
                reduce_only,
                was_place_pending,
                uncertain,
                placed_at_ms,
                ..
            } = *self.slot_ref(side)
                && c == coi
            {
                let resolved_oi = order_index.or(existing_oi);
                *self.slot_mut(side) = if was_place_pending && resolved_oi.is_none() {
                    SideSlot::PlacePending {
                        coi: c,
                        price,
                        qty,
                        filled_qty,
                        filled_notional,
                        reduce_only,
                        uncertain,
                        placed_at_ms,
                        next_cancel_retry_ms: next_retry_ms,
                    }
                } else {
                    SideSlot::Resting {
                        coi: c,
                        order_index: resolved_oi,
                        price,
                        qty,
                        filled_qty,
                        filled_notional,
                        reduce_only,
                        placed_at_ms,
                        next_cancel_retry_ms: next_retry_ms,
                    }
                };
                return;
            }
        }
    }

    /// Clear a maker slot or `inflight_ioc` upon confirmed terminal order status. Returns
    /// `(cum_filled_qty, optional_vwap)` and maps PostOnly crossing rejects to `engine.on_alo_reject`.
    pub fn on_order_terminal(
        &mut self,
        coi: i64,
        status: &str,
        now_ms: u64,
    ) -> Option<(f64, Option<f64>)> {
        let lower = status.to_ascii_lowercase();
        let is_post_only_reject =
            lower.contains("post-only") || lower.contains("post_only") || lower.contains("alo");
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let matched = match *self.slot_ref(side) {
                SideSlot::PlacePending {
                    coi: c,
                    filled_qty,
                    filled_notional,
                    ..
                }
                | SideSlot::Resting {
                    coi: c,
                    filled_qty,
                    filled_notional,
                    ..
                }
                | SideSlot::CancelPending {
                    coi: c,
                    filled_qty,
                    filled_notional,
                    ..
                } if c == coi => Some((
                    filled_qty,
                    (filled_qty > 0.0 && filled_notional > 0.0)
                        .then_some(filled_notional / filled_qty),
                )),
                _ => None,
            };
            if let Some((cum_filled, vwap)) = matched {
                *self.slot_mut(side) = SideSlot::Empty;
                if is_post_only_reject {
                    self.counters.alo_rejects += 1;
                    self.engine.on_alo_reject(side, now_ms);
                }
                return Some((cum_filled, vwap));
            }
        }
        if let Some(ioc) = self.inflight_ioc.as_ref()
            && ioc.coi == coi
        {
            let out = (ioc.filled_qty, ioc.vwap());
            self.inflight_ioc = None;
            return Some(out);
        }
        None
    }

    /// Record an immediate pre-resting rejection from `sendtx` response.
    pub fn on_place_rejected(
        &mut self,
        side: QuoteSide,
        coi: Option<i64>,
        is_alo_reject: bool,
        reduce_only: bool,
        now_ms: u64,
    ) {
        if let Some(c) = coi
            && self.slot_ref(side).coi() == Some(c)
        {
            *self.slot_mut(side) = SideSlot::Empty;
        }
        if is_alo_reject {
            self.counters.alo_rejects += 1;
            self.engine.on_alo_reject(side, now_ms);
        } else if reduce_only {
            let backoff_ms = if coi.is_some() {
                SUB_MIN_REDUCE_ONLY_ALO_BACKOFF_MS
            } else {
                PRE_SUBMIT_REDUCE_ONLY_ALO_BACKOFF_MS
            };
            self.reduce_only_alo_blocked_until_ms = now_ms.saturating_add(backoff_ms);
        }
    }
}

#[path = "oms_eval.rs"]
mod eval;
#[path = "oms_public_trades.rs"]
mod public_trades;
