//! Data types, state enums, errors, and fill deduplication window for `UnifiedOms`.

use aleph_domain::{LatencyTrace, VenueId, VenueMarketId};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use thiserror::Error;

/// Default number of `(venue, market, trade_id)` keys retained for fill deduplication.
pub const DEFAULT_TRADE_DEDUP_CAPACITY: usize = 100_000;

/// Default number of terminal, fully covered orders retained to resolve late events.
pub const DEFAULT_RETIRED_ORDER_CAPACITY: usize = 10_000;

/// Relative tolerance (1e-9) when comparing applied fills with a venue-reported fill total.
pub(super) const FILL_COVERAGE_REL_TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 9);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OmsSide {
    Buy,
    Sell,
}

impl OmsSide {
    pub const fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OmsTimeInForce {
    Gtt,
    Fok,
    Ioc,
    Alo,
}

impl OmsTimeInForce {
    pub const fn is_post_only(self) -> bool {
        matches!(self, Self::Alo)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OmsOrderState {
    PendingCreate,
    GatewayAccepted202,
    Open,
    PartiallyFilled,
    PendingModify,
    PendingCancel,
    CancelledLocally,
    Filled,
    Canceled,
    Rejected,
}

impl OmsOrderState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::CancelledLocally | Self::Filled | Self::Canceled | Self::Rejected
        )
    }

    pub const fn is_active(self) -> bool {
        !self.is_terminal()
    }
}

/// Which request a venue rejection refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmsRejectedRequest {
    Place,
    Modify,
    Cancel,
}

/// Terminal order still waiting for fills to be applied before its reservation is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFillCoverage {
    pub venue_filled_qty: Option<Decimal>,
    pub max_fillable_qty: Decimal,
}

/// Order lookup key. Venue order ids are only unique per venue, so they always carry the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmsOrderIdRef<'a> {
    ClientId(&'a str),
    OrderId(VenueId, &'a str),
    Either {
        venue_id: VenueId,
        client_id: Option<&'a str>,
        order_id: Option<&'a str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingModifyDetails {
    pub old_price: Decimal,
    pub old_original_qty: Decimal,
    pub old_remaining_qty: Decimal,
    pub new_price: Decimal,
    pub new_total_qty: Decimal,
    pub new_remaining_qty: Decimal,
    pub modify_canceled_seen: bool,
    #[serde(default)]
    pub gateway_ack_seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCancelDetails {
    pub was_pre_open: bool,
    pub order_not_found_seen: bool,
    pub recancel_on_open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmsOrder {
    pub client_id: String,
    pub order_id: Option<String>,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub time_in_force: OmsTimeInForce,
    pub reduce_only: bool,
    pub price: Decimal,
    pub original_qty: Decimal,
    pub filled_qty: Decimal,
    pub remaining_qty: Decimal,
    pub reserved_qty: Decimal,
    pub state: OmsOrderState,
    pub exchange_open_seen: bool,
    #[serde(default)]
    pub gateway_ack_seen: bool,
    pub pending_modify: Option<PendingModifyDetails>,
    pub pending_cancel: Option<PendingCancelDetails>,
    #[serde(default)]
    pub pending_fill_coverage: Option<PendingFillCoverage>,
    pub rejection_reason: Option<String>,
    pub last_trace: LatencyTrace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmsFill {
    pub trade_id: String,
    pub order_id: Option<String>,
    pub client_id: Option<String>,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub fill_qty: Decimal,
    pub fill_price: Decimal,
    pub fee: Decimal,
    pub timestamp_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HedgeDemand {
    pub trade_id: String,
    pub client_id: Option<String>,
    pub order_id: Option<String>,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub hedge_side: OmsSide,
    pub qty: Decimal,
    pub fill_price: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmsEventOutcome {
    pub client_id: Option<String>,
    pub order_id: Option<String>,
    pub state: Option<OmsOrderState>,
    pub reserved_qty: Decimal,
    pub recancel_required: bool,
    pub duplicate_fill: bool,
    pub hedge_demand: Option<HedgeDemand>,
    pub reconcile_required: bool,
    pub overfill_qty: Option<Decimal>,
    pub fill_coverage_pending: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OmsError {
    #[error("duplicate client_id {0}")]
    DuplicateClientId(String),
    #[error("unknown order {0}")]
    UnknownOrder(String),
    #[error("invalid order parameters: {0}")]
    InvalidOrder(&'static str),
    #[error("invalid transition from {state:?} on {action}")]
    InvalidTransition {
        state: OmsOrderState,
        action: &'static str,
    },
    #[error("modify is forbidden in state {0:?}; only Open or PartiallyFilled may modify")]
    ModifyForbiddenInState(OmsOrderState),
    #[error("modify new_total_qty ({new_total_qty}) must exceed filled_qty ({filled_qty})")]
    ModifyQtyAlreadyFilled {
        new_total_qty: Decimal,
        filled_qty: Decimal,
    },
    #[error("ALO modify price {price} would cross BBO")]
    AloModifyWouldCross { price: Decimal },
    #[error(
        "fill {trade_id} identity mismatch for order {client_id}: \
         fill=({fill_venue:?},{fill_market:?},{fill_side:?}) \
         order=({order_venue:?},{order_market:?},{order_side:?})"
    )]
    FillIdentityMismatch {
        trade_id: String,
        client_id: String,
        fill_venue: VenueId,
        fill_market: VenueMarketId,
        fill_side: OmsSide,
        order_venue: VenueId,
        order_market: VenueMarketId,
        order_side: OmsSide,
    },
    #[error("order_id {order_id} is bound to {bound_client_id}, not {client_id}")]
    OrderIdConflict {
        client_id: String,
        order_id: String,
        bound_client_id: String,
    },
}

/// Input parameters for registering a new order intent in [`super::UnifiedOms::submit_create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmsCreateRequest {
    pub client_id: String,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub time_in_force: OmsTimeInForce,
    pub reduce_only: bool,
    pub price: Decimal,
    pub qty: Decimal,
    pub trace: LatencyTrace,
}

pub(super) type TradeKey = (VenueId, VenueMarketId, String);

/// Bounded FIFO set of fill keys.
#[derive(Debug)]
pub(super) struct TradeDedup {
    seen: HashSet<TradeKey>,
    order: VecDeque<TradeKey>,
    capacity: usize,
}

impl TradeDedup {
    pub(super) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            seen: HashSet::with_capacity(capacity.min(4096)),
            order: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
        }
    }

    pub(super) fn contains(&self, key: &TradeKey) -> bool {
        self.seen.contains(key)
    }

    pub(super) fn insert(&mut self, key: TradeKey) {
        if !self.seen.insert(key.clone()) {
            return;
        }
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.seen.len()
    }
}
