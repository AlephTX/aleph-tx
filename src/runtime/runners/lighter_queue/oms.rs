//! Pure, deterministic Order Management System (OMS) and strategy coordinator for
//! `lighter_queue_mm` (zero I/O, 100% unit-testable).
//!
//! Safety invariants:
//!   1. At most ONE active order slot per side (`Empty | PlacePending | Resting | CancelPending`).
//!      `PlacePending` and `CancelPending` strictly block new opening `PlaceAlo` on that side.
//!   2. `on_fill` takes strict precedence over `CancelPending`, deduplicates by `trade_id`,
//!      and updates `confirmed_pos`, `avg_entry_price`, `realized_pnl_usd`, and engine markout state.
//!   3. Opening `PlaceAlo` is checked against worst-case directional exposure, non-crossing price,
//!      fat-finger price band, min base/quote thresholds, and `DefenseFsm` admission.
//!   4. `LeadVenueCancelShield` evaluates every fresh reference BBO update and immediately returns
//!      endangered resting orders to cancel without waiting for the target tick.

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
use serde::Serialize;
use std::collections::{HashSet, VecDeque};

const MAX_SEEN_TRADE_IDS: usize = 4_096;
const MAX_PENDING_MARKOUTS: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub enum SideSlot {
    Empty,
    PlacePending {
        coi: i64,
        price: f64,
        qty: f64,
        filled_qty: f64,
        reduce_only: bool,
        placed_at_ms: u64,
    },
    Resting {
        coi: i64,
        order_index: Option<i64>,
        price: f64,
        qty: f64,
        filled_qty: f64,
        reduce_only: bool,
        placed_at_ms: u64,
    },
    CancelPending {
        coi: i64,
        order_index: Option<i64>,
        price: f64,
        qty: f64,
        filled_qty: f64,
        reduce_only: bool,
        placed_at_ms: u64,
        cancel_sent_ms: u64,
    },
}

impl SideSlot {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub fn coi(&self) -> Option<i64> {
        match self {
            Self::Empty => None,
            Self::PlacePending { coi, .. }
            | Self::Resting { coi, .. }
            | Self::CancelPending { coi, .. } => Some(*coi),
        }
    }

    pub fn order_index(&self) -> Option<i64> {
        match self {
            Self::Empty | Self::PlacePending { .. } => None,
            Self::Resting { order_index, .. } | Self::CancelPending { order_index, .. } => {
                *order_index
            }
        }
    }

    pub fn remaining_qty(&self) -> f64 {
        match self {
            Self::Empty => 0.0,
            Self::PlacePending {
                qty, filled_qty, ..
            }
            | Self::Resting {
                qty, filled_qty, ..
            }
            | Self::CancelPending {
                qty, filled_qty, ..
            } => (qty - filled_qty).max(0.0),
        }
    }

    pub fn is_reduce_only(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::PlacePending { reduce_only, .. }
            | Self::Resting { reduce_only, .. }
            | Self::CancelPending { reduce_only, .. } => *reduce_only,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OmsCommand {
    CancelOrder {
        coi: i64,
        order_index: Option<i64>,
        side: QuoteSide,
        reason: &'static str,
    },
    PlaceAlo {
        side: QuoteSide,
        price: f64,
        qty: f64,
        reduce_only: bool,
    },
    PlaceReduceOnlyIoc {
        side: QuoteSide,
        limit_price: f64,
        qty: f64,
        reason: &'static str,
    },
    Halt {
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct MaturedMarkoutEvent {
    pub trade_id: i64,
    pub side: &'static str,
    pub fill_price: f64,
    pub fill_qty: f64,
    pub horizon_ms: u64,
    pub fill_ts_ms: u64,
    pub eval_ts_ms: u64,
    pub eval_mid: f64,
    pub markout_bps: f64,
}

#[derive(Debug, Clone)]
struct PendingMarkoutSample {
    trade_id: i64,
    side: QuoteSide,
    fill_price: f64,
    fill_qty: f64,
    fill_ts_ms: u64,
    horizon_ms: u64,
}

#[derive(Debug, Clone)]
struct RefVenueSlot {
    exchange_id: u8,
    venue_id: String,
    anchor: RefWindowAnchor,
    last_touch: Option<(u64, f64, f64, f64, f64)>,
    book: Option<ReferenceBookUpdate>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OmsCounters {
    pub ticks: u64,
    pub places_submitted: u64,
    pub cancels_submitted: u64,
    pub shield_cancels: u64,
    pub alo_rejects: u64,
    pub fills: u64,
    pub ioc_flattens: u64,
    pub defense_blocked_entries: u64,
    pub exposure_blocked_entries: u64,
    pub price_band_blocked_entries: u64,
    pub stale_book_cancels: u64,
    pub reconcile_drifts: u64,
    pub total_maker_notional_usd: f64,
    pub total_fees_usd: f64,
}

/// Complete single-market OMS + strategy coordinator for `lighter_queue_mm`.
pub struct LighterQueueOms {
    arm: LighterQueueArmConfig,
    max_price_band_bps: f64,
    engine: QueuePriorityMmEngine,
    lead_shield: Option<LeadVenueCancelShield>,
    defense: DefenseFsm,
    empty_sweeps: DirectionalSweepTracker,
    ref_slots: Vec<RefVenueSlot>,
    last_target_book: Option<VenueBookUpdate>,
    last_tick_ms: u64,
    last_target_recv_ms: u64,

    bid_slot: SideSlot,
    ask_slot: SideSlot,
    pos_qty: f64,
    avg_entry_price: f64,
    realized_pnl_usd: f64,
    inventory_since_ms: Option<u64>,
    reconcile_drift_blocked: bool,
    halted_reason: Option<&'static str>,

    seen_trade_ids: HashSet<i64>,
    seen_trade_order: VecDeque<i64>,
    pending_markouts: VecDeque<PendingMarkoutSample>,
    pub counters: OmsCounters,
}

impl LighterQueueOms {
    pub fn new(
        arm: LighterQueueArmConfig,
        max_price_band_bps: f64,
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
            engine,
            lead_shield,
            defense,
            empty_sweeps: DirectionalSweepTracker::new(),
            ref_slots,
            last_target_book: None,
            last_tick_ms: 0,
            last_target_recv_ms: 0,
            bid_slot: SideSlot::Empty,
            ask_slot: SideSlot::Empty,
            pos_qty: 0.0,
            avg_entry_price: 0.0,
            realized_pnl_usd: 0.0,
            inventory_since_ms: None,
            reconcile_drift_blocked: false,
            halted_reason: None,
            seen_trade_ids: HashSet::new(),
            seen_trade_order: VecDeque::new(),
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

    pub fn has_any_order(&self) -> bool {
        !self.bid_slot.is_empty() || !self.ask_slot.is_empty()
    }

    pub fn has_pending_inflight(&self) -> bool {
        matches!(
            self.bid_slot,
            SideSlot::PlacePending { .. } | SideSlot::CancelPending { .. }
        ) || matches!(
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

    /// Update a reference venue BBO and immediately evaluate `LeadVenueCancelShield`.
    /// Returns any immediate defensive cancels to send on the cancel lane.
    #[allow(clippy::too_many_arguments)]
    pub fn on_reference_bbo(
        &mut self,
        exchange_id: u8,
        bid: f64,
        bid_sz: f64,
        ask: f64,
        ask_sz: f64,
        recv_ms: u64,
        now_ms: u64,
    ) -> Vec<OmsCommand> {
        if !bid.is_finite()
            || !ask.is_finite()
            || !bid_sz.is_finite()
            || !ask_sz.is_finite()
            || bid <= 0.0
            || ask <= bid
            || bid_sz <= 0.0
            || ask_sz <= 0.0
        {
            return Vec::new();
        }
        let Some(slot_idx) = self
            .ref_slots
            .iter()
            .position(|s| s.exchange_id == exchange_id)
        else {
            return Vec::new();
        };
        let sample = (recv_ms, bid, ask, bid_sz, ask_sz);
        if self.ref_slots[slot_idx].last_touch == Some(sample) {
            return Vec::new();
        }
        self.ref_slots[slot_idx].last_touch = Some(sample);
        self.ref_slots[slot_idx].book = Some(ReferenceBookUpdate {
            venue_id: self.ref_slots[slot_idx].venue_id.clone(),
            bid,
            ask,
            received_at_ms: recv_ms,
        });

        let Some(shield) = self.lead_shield else {
            return Vec::new();
        };
        let scfg = shield.cfg();
        let Some(obs) = self.ref_slots[slot_idx]
            .anchor
            .observe(now_ms, bid, ask, bid_sz, ask_sz, &scfg)
        else {
            return Vec::new();
        };
        let Some(target_bbo) = self.last_target_bbo() else {
            return Vec::new();
        };
        let (drop_bid, rise_ask) = shield.evaluate_anchor_action(
            &mut self.ref_slots[slot_idx].anchor,
            &self.empty_sweeps,
            &self.empty_sweeps,
            target_bbo,
            now_ms,
            Some(obs),
        );
        let mut cmds = Vec::new();
        if drop_bid
            && let SideSlot::Resting {
                coi,
                order_index,
                reduce_only: false,
                ..
            } = self.bid_slot
        {
            self.counters.shield_cancels += 1;
            cmds.push(OmsCommand::CancelOrder {
                coi,
                order_index,
                side: QuoteSide::Bid,
                reason: "lead_cancel_shield_bid",
            });
        }
        if rise_ask
            && let SideSlot::Resting {
                coi,
                order_index,
                reduce_only: false,
                ..
            } = self.ask_slot
        {
            self.counters.shield_cancels += 1;
            cmds.push(OmsCommand::CancelOrder {
                coi,
                order_index,
                side: QuoteSide::Ask,
                reason: "lead_cancel_shield_ask",
            });
        }
        cmds
    }

    /// Record that a `PlaceAlo` order was signed and is being dispatched on `side`.
    pub fn record_place_pending(
        &mut self,
        side: QuoteSide,
        coi: i64,
        price: f64,
        qty: f64,
        reduce_only: bool,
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
            reduce_only,
            placed_at_ms: now_ms,
        };
        self.counters.places_submitted += 1;
        Ok(())
    }

    /// Confirm an order is resting on the exchange book (called on WS ack / active order snapshot).
    pub fn on_order_resting(&mut self, coi: i64, order_index: Option<i64>) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let matched = match self.slot_ref(side) {
                SideSlot::PlacePending {
                    coi: c,
                    price,
                    qty,
                    filled_qty,
                    reduce_only,
                    placed_at_ms,
                } if *c == coi => Some((*price, *qty, *filled_qty, *reduce_only, *placed_at_ms)),
                SideSlot::Resting {
                    coi: c,
                    order_index: None,
                    price,
                    qty,
                    filled_qty,
                    reduce_only,
                    placed_at_ms,
                } if *c == coi && order_index.is_some() => {
                    Some((*price, *qty, *filled_qty, *reduce_only, *placed_at_ms))
                }
                _ => None,
            };
            if let Some((price, qty, filled_qty, reduce_only, placed_at_ms)) = matched {
                *self.slot_mut(side) = SideSlot::Resting {
                    coi,
                    order_index,
                    price,
                    qty,
                    filled_qty,
                    reduce_only,
                    placed_at_ms,
                };
                self.engine.on_alo_accepted(side);
                return;
            }
        }
    }

    /// Record that a cancel request has been dispatched for `coi`.
    pub fn record_cancel_pending(&mut self, coi: i64, now_ms: u64) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let SideSlot::Resting {
                coi: c,
                order_index,
                price,
                qty,
                filled_qty,
                reduce_only,
                placed_at_ms,
            } = *self.slot_ref(side)
                && c == coi
            {
                *self.slot_mut(side) = SideSlot::CancelPending {
                    coi: c,
                    order_index,
                    price,
                    qty,
                    filled_qty,
                    reduce_only,
                    placed_at_ms,
                    cancel_sent_ms: now_ms,
                };
                self.counters.cancels_submitted += 1;
                return;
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
    ) -> bool {
        if trade_id > 0 && self.seen_trade_ids.contains(&trade_id) {
            return false;
        }
        if !fill_price.is_finite() || fill_price <= 0.0 || !fill_qty.is_finite() || fill_qty <= 0.0
        {
            return false;
        }
        if trade_id > 0 {
            self.seen_trade_ids.insert(trade_id);
            self.seen_trade_order.push_back(trade_id);
            while self.seen_trade_order.len() > MAX_SEEN_TRADE_IDS {
                if let Some(old) = self.seen_trade_order.pop_front() {
                    self.seen_trade_ids.remove(&old);
                }
            }
        }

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

        if let Some(target_coi) = coi {
            let slot = self.slot_mut(side);
            let clear = match slot {
                SideSlot::PlacePending {
                    coi: c,
                    qty,
                    filled_qty,
                    ..
                }
                | SideSlot::Resting {
                    coi: c,
                    qty,
                    filled_qty,
                    ..
                }
                | SideSlot::CancelPending {
                    coi: c,
                    qty,
                    filled_qty,
                    ..
                } if *c == target_coi => {
                    *filled_qty += fill_qty;
                    *filled_qty + dust >= *qty
                }
                _ => false,
            };
            if clear {
                *slot = SideSlot::Empty;
            }
        }
        true
    }

    /// Revert a failed, rate-limited, or stale `CancelPending` slot back to `Resting` so the next
    /// tick retries cancellation instead of leaving an untracked resting order on the exchange.
    pub fn revert_cancel_pending_to_resting(&mut self, coi: i64, order_index: Option<i64>) {
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let SideSlot::CancelPending {
                coi: c,
                order_index: existing_oi,
                price,
                qty,
                filled_qty,
                reduce_only,
                placed_at_ms,
                ..
            } = *self.slot_ref(side)
                && c == coi
            {
                *self.slot_mut(side) = SideSlot::Resting {
                    coi: c,
                    order_index: order_index.or(existing_oi),
                    price,
                    qty,
                    filled_qty,
                    reduce_only,
                    placed_at_ms,
                };
                return;
            }
        }
    }

    /// Clear a slot upon confirmed terminal order status (`canceled`, `filled`, `expired`,
    /// `rejected`, `canceled-post-only`). Returns cumulative `filled_qty` when matched and maps
    /// PostOnly crossing rejects to `engine.on_alo_reject`.
    pub fn on_order_terminal(&mut self, coi: i64, status: &str, now_ms: u64) -> Option<f64> {
        let lower = status.to_ascii_lowercase();
        let is_post_only_reject =
            lower.contains("post-only") || lower.contains("post_only") || lower.contains("alo");
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let matched_filled = match *self.slot_ref(side) {
                SideSlot::PlacePending {
                    coi: c, filled_qty, ..
                }
                | SideSlot::Resting {
                    coi: c, filled_qty, ..
                }
                | SideSlot::CancelPending {
                    coi: c, filled_qty, ..
                } if c == coi => Some(filled_qty),
                _ => None,
            };
            if let Some(cum_filled) = matched_filled {
                *self.slot_mut(side) = SideSlot::Empty;
                if is_post_only_reject {
                    self.counters.alo_rejects += 1;
                    self.engine.on_alo_reject(side, now_ms);
                }
                return Some(cum_filled);
            }
        }
        None
    }

    /// Record an immediate pre-resting ALO/PostOnly rejection from `sendtx` response.
    pub fn on_place_rejected(
        &mut self,
        side: QuoteSide,
        coi: Option<i64>,
        is_alo_reject: bool,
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
        }
    }

    /// Authoritative position reconciliation from Lighter WS/REST `PositionEvidence`.
    /// When no orders are in flight, checks for unaccounted drift and adopts venue truth.
    pub fn reconcile_venue_position(&mut self, venue_pos: f64, now_ms: u64) {
        if !venue_pos.is_finite() {
            return;
        }
        let dust = self.arm.dust_tolerance();
        let diff = (venue_pos - self.pos_qty).abs();
        if diff > dust * 2.0 && !self.has_pending_inflight() {
            self.counters.reconcile_drifts += 1;
            self.pos_qty = if venue_pos.abs() <= dust {
                0.0
            } else {
                venue_pos
            };
            if self.pos_qty == 0.0 {
                self.avg_entry_price = 0.0;
                self.inventory_since_ms = None;
            } else {
                if self.avg_entry_price <= 0.0
                    && let Some(mid) = self.last_target_mid()
                {
                    self.avg_entry_price = mid;
                }
                self.inventory_since_ms.get_or_insert(now_ms);
            }
            self.reconcile_drift_blocked = false;
        } else {
            self.reconcile_drift_blocked = diff > dust * 2.0;
        }
    }
}

#[path = "oms_eval.rs"]
mod eval;
