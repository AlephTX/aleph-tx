use crate::strategy::queue_priority_mm::{QuoteSide, ReferenceBookUpdate, VenueBookUpdate};
use crate::strategy::track03_shield::RefWindowAnchor;
use serde::Serialize;

/// Target SHM book poll result distinguishing missing/empty slots from invalid/crossed books.
#[derive(Debug, Clone)]
pub enum TargetBookPoll {
    Valid(VenueBookUpdate),
    Empty,
    InvalidOrCrossed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SideSlot {
    Empty,
    PlacePending {
        coi: i64,
        price: f64,
        qty: f64,
        filled_qty: f64,
        filled_notional: f64,
        reduce_only: bool,
        uncertain: bool,
        placed_at_ms: u64,
        next_cancel_retry_ms: u64,
    },
    Resting {
        coi: i64,
        order_index: Option<i64>,
        price: f64,
        qty: f64,
        filled_qty: f64,
        filled_notional: f64,
        reduce_only: bool,
        placed_at_ms: u64,
        next_cancel_retry_ms: u64,
    },
    CancelPending {
        coi: i64,
        order_index: Option<i64>,
        price: f64,
        qty: f64,
        filled_qty: f64,
        filled_notional: f64,
        reduce_only: bool,
        was_place_pending: bool,
        uncertain: bool,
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

    /// Return `(coi, order_index, reduce_only)` if this slot holds a cancellable order
    /// (`PlacePending` or `Resting`) whose retry backoff has expired at `now_ms`.
    pub fn active_order_for_cancel(&self, now_ms: u64) -> Option<(i64, Option<i64>, bool)> {
        match *self {
            Self::PlacePending {
                coi,
                reduce_only,
                next_cancel_retry_ms,
                ..
            } if now_ms >= next_cancel_retry_ms => Some((coi, None, reduce_only)),
            Self::Resting {
                coi,
                order_index,
                reduce_only,
                next_cancel_retry_ms,
                ..
            } if now_ms >= next_cancel_retry_ms => Some((coi, order_index, reduce_only)),
            _ => None,
        }
    }
}

/// Active reduce-only IOC tracked across Lighter's taker speedbump until venue terminal evidence.
#[derive(Debug, Clone, PartialEq)]
pub struct InflightIoc {
    pub coi: i64,
    pub side: QuoteSide,
    pub qty: f64,
    pub filled_qty: f64,
    pub filled_notional: f64,
    pub sent_at_ms: u64,
    pub uncertain: bool,
}

impl InflightIoc {
    pub fn vwap(&self) -> Option<f64> {
        (self.filled_qty > 0.0 && self.filled_notional.is_finite() && self.filled_notional > 0.0)
            .then_some(self.filled_notional / self.filled_qty)
    }
}

/// Result of applying a private fill event to `LighterQueueOms`.
#[derive(Debug, Clone, PartialEq)]
pub struct FillApplyResult {
    pub applied: bool,
    /// Set when this fill completed a tracked maker or IOC order: `(coi, cum_filled_qty, vwap)`.
    pub completed_order: Option<(i64, f64, f64)>,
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
pub(super) struct PendingMarkoutSample {
    pub trade_id: i64,
    pub side: QuoteSide,
    pub fill_price: f64,
    pub fill_qty: f64,
    pub fill_ts_ms: u64,
    pub horizon_ms: u64,
}

#[derive(Debug, Clone)]
pub(super) struct RefVenueSlot {
    pub exchange_id: u8,
    pub venue_id: String,
    pub anchor: RefWindowAnchor,
    pub last_touch: Option<(u64, f64, f64, f64, f64)>,
    pub book: Option<ReferenceBookUpdate>,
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
    pub public_trade_prints: u64,
    pub public_trade_barriers: u64,
    pub total_maker_notional_usd: f64,
    pub total_fees_usd: f64,
}
