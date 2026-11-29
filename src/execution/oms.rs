//! Unified Order Management System (`UnifiedOms`) implementing the §3.3 state machine.
//!
//! Enforces worst-case exposure conservation across `PendingCreate`, `GatewayAccepted202`,
//! `Open`, `PartiallyFilled`, `PendingModify`, and `PendingCancel`, unconditional highest-priority
//! `on_fill` handling with `trade_id` deduplication, and pre-OPEN `ORDER_NOT_FOUND` re-cancel
//! protection.
//!
//! Identity rules:
//! - `client_id` is allocated locally and is unique across ALL venues in one OMS;
//!   [`UnifiedOms::submit_create`] refuses a duplicate even when the venue differs.
//! - Venue `order_id`s are only unique per venue, so the order-id index is keyed by
//!   `(VenueId, order_id)` and every order-id lookup names its venue.
//! - `trade_id`s are only unique per venue market, so fill dedup is keyed by
//!   `(VenueId, VenueMarketId, trade_id)` in a bounded FIFO window.
//!
//! Risk release rules:
//! - A venue reject releases only when the venue says the order is gone
//!   ([`RejectEffect::OriginalRemoved`]) or a placement was definitively refused before it
//!   created an order. A rejected modify or cancel whose original survives returns the order
//!   to its prior live state; an [`RejectEffect::Unknown`] effect keeps the reservation.
//! - A venue terminal (`CANCELED` / `REJECTED`) releases only once applied fills cover the
//!   venue-reported cumulative fill ([`PendingFillCoverage`]). Until then the order stays
//!   terminal but keeps a reservation for the uncovered quantity, and late fills still apply.
//!
//! Retention: orders that are terminal and fully covered leave the live set immediately and
//! are kept in a bounded FIFO (`retired_order_capacity`) so late events still resolve. After
//! eviction a late fill is handled as an orphan fill and a reused `client_id` is no longer
//! detected here; client ids must come from the journal's session-scoped allocator.

use super::types::{LatencyTrace, VenueId, VenueMarketId};
use crate::transport::RejectEffect;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use thiserror::Error;

/// Default number of `(venue, market, trade_id)` keys retained for fill deduplication.
pub const DEFAULT_TRADE_DEDUP_CAPACITY: usize = 100_000;

/// Default number of terminal, fully covered orders retained to resolve late events.
pub const DEFAULT_RETIRED_ORDER_CAPACITY: usize = 10_000;

/// Relative tolerance (1e-9) when comparing applied fills with a venue-reported fill total.
const FILL_COVERAGE_REL_TOLERANCE: Decimal = Decimal::from_parts(1, 0, 0, false, 9);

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

impl From<crate::exchanges::arcus::Side> for OmsSide {
    fn from(side: crate::exchanges::arcus::Side) -> Self {
        match side {
            crate::exchanges::arcus::Side::Buy => Self::Buy,
            crate::exchanges::arcus::Side::Sell => Self::Sell,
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

impl From<crate::exchanges::arcus::TimeInForce> for OmsTimeInForce {
    fn from(tif: crate::exchanges::arcus::TimeInForce) -> Self {
        match tif {
            crate::exchanges::arcus::TimeInForce::Gtt => Self::Gtt,
            crate::exchanges::arcus::TimeInForce::Fok => Self::Fok,
            crate::exchanges::arcus::TimeInForce::Ioc => Self::Ioc,
            crate::exchanges::arcus::TimeInForce::Alo => Self::Alo,
        }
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

/// Which request a venue rejection refers to. The same `RejectEffect` means different
/// things for a placement, a modify, and a cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmsRejectedRequest {
    /// `placeOrder`. A definitive refusal never created an order.
    Place,
    /// `modifyOrder`. Arcus engine rejects such as `POST_ONLY_WOULD_CROSS` remove the
    /// original (`OriginalRemoved`); `ORDER_NOT_FOUND_FOR_MODIFY` is buffered and may still
    /// replace a late placement (`Unknown`).
    Modify,
    /// `cancelOrder`. A refused cancel normally leaves the order live.
    Cancel,
}

/// Terminal order still waiting for fills to be applied before its reservation is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFillCoverage {
    /// Venue-reported cumulative filled quantity; `None` when the terminal did not report it.
    pub venue_filled_qty: Option<Decimal>,
    /// Largest cumulative fill the order could have reached. Bounds the reservation while
    /// `venue_filled_qty` is unknown.
    pub max_fillable_qty: Decimal,
}

/// Order lookup key. Venue order ids are only unique per venue, so they always carry the venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmsOrderIdRef<'a> {
    /// Locally allocated client id (unique across venues).
    ClientId(&'a str),
    /// Venue-assigned order id, scoped to the venue that assigned it.
    OrderId(VenueId, &'a str),
    /// Client id if known to this OMS for `venue_id`, else the venue-scoped order id.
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
    /// Gateway `202 Accepted` for the `modifyOrder` request was observed.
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
    /// Gateway `202 Accepted` was observed: the placement reached the venue.
    #[serde(default)]
    pub gateway_ack_seen: bool,
    pub pending_modify: Option<PendingModifyDetails>,
    pub pending_cancel: Option<PendingCancelDetails>,
    /// Set while the order is terminal (`Canceled` / `Rejected`) but applied fills do not yet
    /// cover the venue's fill total; `reserved_qty` then holds the uncovered quantity.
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
    /// The event contradicts local state (late `MODIFY_CANCELED`, over-fill). The OMS kept
    /// the reservation; the caller must reconcile against the venue before releasing risk.
    pub reconcile_required: bool,
    /// Quantity filled beyond the largest size this order could legitimately fill.
    /// The fill is still applied and hedged; it is never clamped away.
    pub overfill_qty: Option<Decimal>,
    /// The order is terminal but keeps `reserved_qty` until fills cover the venue's fill
    /// total (see [`UnifiedOms::confirm_fill_coverage`]).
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
    /// A fill matched an order by id but disagrees on venue, market, or side. It was NOT
    /// applied and its `trade_id` was not recorded; freeze the market and reconcile.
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
    /// A venue `order_id` is already bound to another order. Nothing was bound; a fill that
    /// named both ids was NOT applied and its `trade_id` was not recorded. Reconcile.
    #[error("order_id {order_id} is bound to {bound_client_id}, not {client_id}")]
    OrderIdConflict {
        client_id: String,
        order_id: String,
        bound_client_id: String,
    },
}

type TradeKey = (VenueId, VenueMarketId, String);

/// Bounded FIFO set of fill keys.
///
/// Holds the most recent `capacity` keys. A duplicate delivered after its key was evicted
/// is applied again, so `capacity` must exceed the number of fills any venue can replay
/// (snapshot + reconnect backlog). Fill watermarks remain the authority for risk release.
#[derive(Debug)]
struct TradeDedup {
    seen: HashSet<TradeKey>,
    order: VecDeque<TradeKey>,
    capacity: usize,
}

impl TradeDedup {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            seen: HashSet::with_capacity(capacity.min(4096)),
            order: VecDeque::with_capacity(capacity.min(4096)),
            capacity,
        }
    }

    fn contains(&self, key: &TradeKey) -> bool {
        self.seen.contains(key)
    }

    fn insert(&mut self, key: TradeKey) {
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

    fn len(&self) -> usize {
        self.seen.len()
    }
}

/// Venue-agnostic single-ownership OMS state machine indexed by both `client_id` and
/// venue-scoped `order_id`.
///
/// `orders` holds live orders plus a bounded window of retired (terminal, fully covered)
/// ones. Reserved totals are maintained incrementally per `(venue, market, side)`, so
/// [`Self::total_reserved_qty`] never scans order history.
#[derive(Debug)]
pub struct UnifiedOms {
    orders: HashMap<String, OmsOrder>,
    order_id_to_client_id: HashMap<(VenueId, String), String>,
    seen_trades: TradeDedup,
    /// Orders that are not yet retired: non-terminal, or terminal with a reservation.
    live: HashSet<String>,
    /// Retired client ids, oldest first; evicted from `orders` beyond `retired_capacity`.
    retired: VecDeque<String>,
    retired_capacity: usize,
    reserved_totals: HashMap<(VenueId, VenueMarketId, OmsSide), Decimal>,
}

impl Default for UnifiedOms {
    fn default() -> Self {
        Self::with_capacities(DEFAULT_TRADE_DEDUP_CAPACITY, DEFAULT_RETIRED_ORDER_CAPACITY)
    }
}

/// `applied` covers the venue-reported cumulative fill `venue` within a 1e-9 relative tolerance.
fn fills_cover(applied: Decimal, venue: Decimal) -> bool {
    venue - applied <= venue.abs() * FILL_COVERAGE_REL_TOLERANCE
}

/// `applied` exceeds the venue-reported cumulative fill `venue` beyond tolerance.
fn fills_exceed(applied: Decimal, venue: Decimal) -> bool {
    applied - venue > venue.abs() * FILL_COVERAGE_REL_TOLERANCE
}

impl UnifiedOms {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build an OMS whose fill dedup window keeps `capacity` keys (see [`TradeDedup`]).
    pub fn with_trade_dedup_capacity(capacity: usize) -> Self {
        Self::with_capacities(capacity, DEFAULT_RETIRED_ORDER_CAPACITY)
    }

    /// Build an OMS with explicit fill-dedup and retired-order retention windows.
    ///
    /// `retired_order_capacity` bounds how many terminal, fully covered orders stay
    /// resolvable for late events (duplicate terminals, late `202`, late fills).
    pub fn with_capacities(trade_dedup_capacity: usize, retired_order_capacity: usize) -> Self {
        Self {
            orders: HashMap::new(),
            order_id_to_client_id: HashMap::new(),
            seen_trades: TradeDedup::new(trade_dedup_capacity),
            live: HashSet::new(),
            retired: VecDeque::new(),
            retired_capacity: retired_order_capacity,
            reserved_totals: HashMap::new(),
        }
    }

    pub fn get_by_client_id(&self, client_id: &str) -> Option<&OmsOrder> {
        self.orders.get(client_id)
    }

    pub fn get_by_order_id(&self, venue_id: VenueId, order_id: &str) -> Option<&OmsOrder> {
        self.order_id_to_client_id
            .get(&(venue_id, order_id.to_owned()))
            .and_then(|cid| self.orders.get(cid))
    }

    pub fn resolve_client_id(&self, id: OmsOrderIdRef<'_>) -> Option<String> {
        match id {
            OmsOrderIdRef::ClientId(cid) => self.orders.contains_key(cid).then(|| cid.to_owned()),
            OmsOrderIdRef::OrderId(venue_id, oid) => self
                .order_id_to_client_id
                .get(&(venue_id, oid.to_owned()))
                .cloned(),
            OmsOrderIdRef::Either {
                venue_id,
                client_id,
                order_id,
            } => client_id
                .filter(|cid| {
                    self.orders
                        .get(*cid)
                        .is_some_and(|o| o.venue_id == venue_id)
                })
                .map(str::to_owned)
                .or_else(|| {
                    order_id
                        .and_then(|oid| self.order_id_to_client_id.get(&(venue_id, oid.to_owned())))
                        .cloned()
                }),
        }
    }

    /// Total reserved worst-case quantity, including terminal orders still waiting for fill
    /// coverage. Reads the incremental per-`(venue, market, side)` totals.
    pub fn total_reserved_qty(
        &self,
        market_id: Option<VenueMarketId>,
        side: Option<OmsSide>,
    ) -> Decimal {
        self.reserved_totals
            .iter()
            .filter(|((_, m, s), _)| {
                market_id.is_none_or(|want| *m == want) && side.is_none_or(|want| *s == want)
            })
            .map(|(_, qty)| *qty)
            .sum()
    }

    /// Number of non-terminal orders.
    pub fn active_order_count(&self) -> usize {
        self.live
            .iter()
            .filter(|cid| self.orders.get(*cid).is_some_and(|o| o.state.is_active()))
            .count()
    }

    /// Number of terminal orders still holding a reservation for missing fill coverage.
    pub fn fill_coverage_pending_count(&self) -> usize {
        self.live
            .iter()
            .filter(|cid| {
                self.orders
                    .get(*cid)
                    .is_some_and(|o| o.pending_fill_coverage.is_some())
            })
            .count()
    }

    /// Orders currently held in memory (live plus the bounded retired window).
    pub fn retained_order_count(&self) -> usize {
        self.orders.len()
    }

    /// Number of fill keys currently held in the bounded dedup window.
    pub fn seen_trade_count(&self) -> usize {
        self.seen_trades.len()
    }

    /// Book-keeping after any mutation of order `cid` whose reservation was `prev_reserved`:
    /// applies the reservation delta to the incremental totals and retires the order once it
    /// is terminal with nothing reserved and no fill coverage pending.
    fn settle(&mut self, cid: &str, prev_reserved: Decimal) {
        let Some(order) = self.orders.get(cid) else {
            return;
        };
        let delta = order.reserved_qty - prev_reserved;
        if !delta.is_zero() {
            let key = (order.venue_id, order.market_id, order.side);
            let total = self.reserved_totals.entry(key).or_insert(Decimal::ZERO);
            *total += delta;
            if total.is_zero() {
                self.reserved_totals.remove(&key);
            }
        }
        let retire = order.state.is_terminal()
            && order.reserved_qty.is_zero()
            && order.pending_fill_coverage.is_none();
        if retire {
            if self.live.remove(cid) {
                self.retired.push_back(cid.to_owned());
                self.evict_retired();
            }
        } else if !self.live.contains(cid) {
            // New order, or a retired order that new evidence put back under reservation.
            self.live.insert(cid.to_owned());
        }
    }

    fn evict_retired(&mut self) {
        while self.retired.len() > self.retired_capacity {
            let Some(old) = self.retired.pop_front() else {
                break;
            };
            if self.live.contains(&old) {
                // Revived after retirement; it is retired again (and re-queued) later.
                continue;
            }
            if let Some(order) = self.orders.remove(&old)
                && let Some(oid) = order.order_id
            {
                let key = (order.venue_id, oid);
                if self.order_id_to_client_id.get(&key) == Some(&old) {
                    self.order_id_to_client_id.remove(&key);
                }
            }
        }
    }

    fn reserved_of(&self, cid: &str) -> Decimal {
        self.orders
            .get(cid)
            .map_or(Decimal::ZERO, |o| o.reserved_qty)
    }

    fn resolve(&self, id: OmsOrderIdRef<'_>) -> Result<String, OmsError> {
        self.resolve_client_id(id)
            .ok_or_else(|| OmsError::UnknownOrder(format!("{id:?}")))
    }

    /// Refuse to bind `order_id` to `client_id` when the venue-scoped index already maps it to
    /// a different order. Rebinding would let that order's later fills (matched by order id)
    /// shrink this order's reservation. Call before any mutation.
    fn check_order_id_free(
        order_id_index: &HashMap<(VenueId, String), String>,
        venue_id: VenueId,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<(), OmsError> {
        let Some(oid) = order_id.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        match order_id_index.get(&(venue_id, oid.to_owned())) {
            Some(bound) if bound != client_id => Err(OmsError::OrderIdConflict {
                client_id: client_id.to_owned(),
                order_id: oid.to_owned(),
                bound_client_id: bound.clone(),
            }),
            _ => Ok(()),
        }
    }

    fn bind_order_id(
        order: &mut OmsOrder,
        order_id_index: &mut HashMap<(VenueId, String), String>,
        order_id: Option<&str>,
    ) {
        if let Some(oid) = order_id.filter(|s| !s.is_empty()) {
            order.order_id = Some(oid.to_owned());
            order_id_index.insert((order.venue_id, oid.to_owned()), order.client_id.clone());
        }
    }

    /// Create a new order in `PendingCreate`, reserving full worst-case quantity.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_create(
        &mut self,
        client_id: impl Into<String>,
        venue_id: VenueId,
        market_id: VenueMarketId,
        side: OmsSide,
        time_in_force: OmsTimeInForce,
        reduce_only: bool,
        price: Decimal,
        qty: Decimal,
        trace: LatencyTrace,
    ) -> Result<&OmsOrder, OmsError> {
        let client_id = client_id.into();
        if client_id.is_empty() {
            return Err(OmsError::InvalidOrder("client_id must be non-empty"));
        }
        if price <= Decimal::ZERO || qty <= Decimal::ZERO {
            return Err(OmsError::InvalidOrder("price and qty must be positive"));
        }
        if self.orders.contains_key(&client_id) {
            return Err(OmsError::DuplicateClientId(client_id));
        }
        let order = OmsOrder {
            client_id: client_id.clone(),
            order_id: None,
            venue_id,
            market_id,
            side,
            time_in_force,
            reduce_only,
            price,
            original_qty: qty,
            filled_qty: Decimal::ZERO,
            remaining_qty: qty,
            reserved_qty: qty,
            state: OmsOrderState::PendingCreate,
            exchange_open_seen: false,
            gateway_ack_seen: false,
            pending_modify: None,
            pending_cancel: None,
            pending_fill_coverage: None,
            rejection_reason: None,
            last_trace: trace,
        };
        self.orders.insert(client_id.clone(), order);
        self.settle(&client_id, Decimal::ZERO);
        Ok(self.orders.get(&client_id).expect("just inserted"))
    }

    /// Local pre-socket eviction (`PendingCreate | PendingCancel -> CancelledLocally`), releasing
    /// reserve.
    ///
    /// Call only on transport proof that the placement was never written to the socket
    /// (`WsExecEvent::CancelledLocally`). From `PendingCancel` this is allowed only while the
    /// cancel was requested pre-open and NO venue evidence exists for the order: no gateway
    /// `202`, no `OPEN`, no fill, no order id and no in-flight modify. Any such evidence means
    /// the order reached the venue and the reservation must wait for a venue terminal.
    pub fn cancel_locally(&mut self, client_id: &str) -> Result<OmsEventOutcome, OmsError> {
        let prev = self.reserved_of(client_id);
        let order = self
            .orders
            .get_mut(client_id)
            .ok_or_else(|| OmsError::UnknownOrder(client_id.to_owned()))?;
        let never_reached_venue = !order.gateway_ack_seen
            && !order.exchange_open_seen
            && order.order_id.is_none()
            && order.filled_qty == Decimal::ZERO
            && order.pending_modify.is_none();
        let allowed = match order.state {
            OmsOrderState::PendingCreate => true,
            OmsOrderState::PendingCancel => {
                never_reached_venue && order.pending_cancel.is_some_and(|pc| pc.was_pre_open)
            }
            _ => false,
        };
        if !allowed {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "cancel_locally",
            });
        }
        order.pending_cancel = None;
        order.state = OmsOrderState::CancelledLocally;
        order.remaining_qty = Decimal::ZERO;
        order.reserved_qty = Decimal::ZERO;
        let out = outcome_from_order(order, false, false, None);
        self.settle(client_id, prev);
        Ok(out)
    }

    /// Gateway HTTP/WS `202 Accepted` receipt.
    ///
    /// - `PendingCreate -> GatewayAccepted202`: stores `order_id` without marking the order
    ///   `Open`; `modifyOrder` remains forbidden.
    /// - `PendingModify -> PendingModify`: a `modifyOrder` receipt. Records that the modify
    ///   reached the venue and keeps `max(old_remaining, new_remaining)` reserved; only an
    ///   engine `OPEN` / `REJECTED` resolves the modify.
    /// - `PendingCancel`, `Open`, `PartiallyFilled`, `GatewayAccepted202`, `Filled`: no state
    ///   change.
    ///
    /// Any other state is refused before anything is mutated.
    pub fn on_gateway_accepted_202(
        &mut self,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let order = self
            .orders
            .get_mut(client_id)
            .ok_or_else(|| OmsError::UnknownOrder(client_id.to_owned()))?;
        if !matches!(
            order.state,
            OmsOrderState::PendingCreate
                | OmsOrderState::GatewayAccepted202
                | OmsOrderState::Open
                | OmsOrderState::PartiallyFilled
                | OmsOrderState::PendingModify
                | OmsOrderState::PendingCancel
                | OmsOrderState::Filled
        ) {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_gateway_accepted_202",
            });
        }
        Self::check_order_id_free(
            &self.order_id_to_client_id,
            order.venue_id,
            client_id,
            order_id,
        )?;
        Self::bind_order_id(order, &mut self.order_id_to_client_id, order_id);
        if order.state.is_active() {
            order.gateway_ack_seen = true;
        }
        match order.state {
            OmsOrderState::PendingCreate => order.state = OmsOrderState::GatewayAccepted202,
            OmsOrderState::PendingModify => {
                if let Some(pm) = order.pending_modify.as_mut() {
                    pm.gateway_ack_seen = true;
                }
            }
            _ => {}
        }
        Ok(outcome_from_order(order, false, false, None))
    }

    /// Matching engine `OPEN` confirmation (for either new placement or modified order).
    ///
    /// Validates the state first: a terminal order is refused without binding the order id
    /// or recording `exchange_open_seen`.
    pub fn on_exchange_open(
        &mut self,
        id: OmsOrderIdRef<'_>,
        order_id: Option<&str>,
        price: Decimal,
        original_qty: Decimal,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state.is_terminal() {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_exchange_open",
            });
        }
        Self::check_order_id_free(&self.order_id_to_client_id, order.venue_id, &cid, order_id)?;
        Self::bind_order_id(order, &mut self.order_id_to_client_id, order_id);
        order.exchange_open_seen = true;

        let mut recancel_required = false;
        match order.state {
            OmsOrderState::PendingCreate
            | OmsOrderState::GatewayAccepted202
            | OmsOrderState::Open
            | OmsOrderState::PartiallyFilled => {
                order.price = price;
                order.original_qty = original_qty;
                Self::rest_at_current_size(order);
            }
            OmsOrderState::PendingModify => {
                let confirmed_modified = order.pending_modify.as_ref().is_some_and(|pm| {
                    pm.modify_canceled_seen
                        || (price == pm.new_price && original_qty == pm.new_total_qty)
                });
                if confirmed_modified {
                    let pm = order.pending_modify.take();
                    order.price = pm.as_ref().map_or(price, |d| d.new_price);
                    order.original_qty = pm.as_ref().map_or(original_qty, |d| d.new_total_qty);
                    Self::rest_at_current_size(order);
                }
                // Otherwise a stale pre-modify OPEN snapshot: keep PendingModify and the
                // max(old_rem, new_rem) reserve.
            }
            OmsOrderState::PendingCancel => {
                // Keep PendingCancel & full reserve; trigger re-cancel if ORDER_NOT_FOUND
                // previously raced past the unconfirmed placement.
                if let Some(ref mut pc) = order.pending_cancel
                    && pc.recancel_on_open
                {
                    pc.recancel_on_open = false;
                    recancel_required = true;
                }
            }
            OmsOrderState::CancelledLocally
            | OmsOrderState::Filled
            | OmsOrderState::Canceled
            | OmsOrderState::Rejected => unreachable!("terminal states refused above"),
        }
        let out = outcome_from_order(order, recancel_required, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    /// Derive `remaining`, `reserved`, and the resting state from `original_qty` and
    /// `filled_qty` for an order with no modify or cancel in flight.
    fn rest_at_current_size(order: &mut OmsOrder) {
        order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
        order.reserved_qty = order.remaining_qty;
        order.state = if order.remaining_qty == Decimal::ZERO {
            OmsOrderState::Filled
        } else if order.filled_qty > Decimal::ZERO {
            OmsOrderState::PartiallyFilled
        } else {
            OmsOrderState::Open
        };
    }

    /// Restore the pre-modify price and size after the venue refused a modify that left the
    /// original order untouched.
    fn restore_pre_modify(order: &mut OmsOrder, details: &PendingModifyDetails) {
        order.price = details.old_price;
        order.original_qty = details.old_original_qty;
        order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
    }

    /// The live state an order had before its cancel request, used when the venue refuses
    /// the cancel and the order survives.
    fn pre_cancel_state(order: &OmsOrder) -> OmsOrderState {
        if order.pending_modify.is_some() {
            OmsOrderState::PendingModify
        } else if order.filled_qty > Decimal::ZERO {
            OmsOrderState::PartiallyFilled
        } else if order.exchange_open_seen {
            OmsOrderState::Open
        } else if order.gateway_ack_seen || order.order_id.is_some() {
            OmsOrderState::GatewayAccepted202
        } else {
            OmsOrderState::PendingCreate
        }
    }

    /// Largest cumulative fill the order could legitimately reach given any in-flight
    /// modify. Fills beyond it are over-fills.
    fn max_fillable(order: &OmsOrder) -> Decimal {
        match (&order.pending_fill_coverage, &order.pending_modify) {
            (Some(cov), _) => cov.max_fillable_qty,
            (None, Some(pm)) => pm.old_original_qty.max(pm.new_total_qty),
            (None, None) => order.original_qty,
        }
    }

    /// Move an order to a venue terminal (`Canceled` / `Rejected`) and keep a reservation
    /// until applied fills cover `venue_filled_qty` (see [`Self::apply_fill_coverage`]).
    /// Returns `true` when applied fills exceed the venue's total (reconcile).
    fn enter_venue_terminal(
        order: &mut OmsOrder,
        state: OmsOrderState,
        venue_filled_qty: Option<Decimal>,
    ) -> bool {
        let max_fillable_qty = Self::max_fillable(order).max(order.filled_qty);
        order.pending_modify = None;
        order.pending_cancel = None;
        order.state = state;
        order.remaining_qty = Decimal::ZERO;
        order.pending_fill_coverage = Some(PendingFillCoverage {
            venue_filled_qty,
            max_fillable_qty,
        });
        Self::apply_fill_coverage(order)
    }

    /// Re-derive a terminal order's reservation from its fill coverage.
    ///
    /// - Venue total known: reserve `venue_filled - applied` until applied fills cover it
    ///   within a 1e-9 relative tolerance; an explicit zero fill releases at once.
    /// - Venue total unknown: reserve `max_fillable - applied`, i.e. the remaining quantity
    ///   that could still have filled, until [`Self::confirm_fill_coverage`] supplies it.
    ///
    /// Returns `true` when applied fills exceed the venue total (reconcile).
    fn apply_fill_coverage(order: &mut OmsOrder) -> bool {
        let Some(cov) = order.pending_fill_coverage else {
            return false;
        };
        match cov.venue_filled_qty {
            Some(venue) if fills_cover(order.filled_qty, venue) => {
                order.pending_fill_coverage = None;
                order.reserved_qty = Decimal::ZERO;
                fills_exceed(order.filled_qty, venue)
            }
            Some(venue) => {
                order.reserved_qty = venue - order.filled_qty;
                false
            }
            None => {
                let uncovered = (cov.max_fillable_qty - order.filled_qty).max(Decimal::ZERO);
                if uncovered.is_zero() {
                    order.pending_fill_coverage = None;
                }
                order.reserved_qty = uncovered;
                false
            }
        }
    }

    /// Initiate `Open | PartiallyFilled -> PendingModify`, reserving `max(old_rem, new_rem)`.
    ///
    /// Rejects locally (preserving original resting state) if:
    /// - order is in `PendingCreate`, `GatewayAccepted202`, `PendingModify`, `PendingCancel`, or terminal;
    /// - `new_total_qty <= filled_qty` (would trigger `MODIFY_SIZE_ALREADY_FILLED`);
    /// - `ALO` order would cross the provided BBO (`best_bid` / `best_ask`).
    pub fn request_modify(
        &mut self,
        id: OmsOrderIdRef<'_>,
        new_price: Decimal,
        new_total_qty: Decimal,
        best_bid: Option<Decimal>,
        best_ask: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        if new_price <= Decimal::ZERO || new_total_qty <= Decimal::ZERO {
            return Err(OmsError::InvalidOrder(
                "modify price and qty must be positive",
            ));
        }
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if !matches!(
            order.state,
            OmsOrderState::Open | OmsOrderState::PartiallyFilled
        ) {
            return Err(OmsError::ModifyForbiddenInState(order.state));
        }
        if new_total_qty <= order.filled_qty {
            return Err(OmsError::ModifyQtyAlreadyFilled {
                new_total_qty,
                filled_qty: order.filled_qty,
            });
        }
        if order.time_in_force.is_post_only() {
            let crosses = match order.side {
                OmsSide::Buy => best_ask.is_some_and(|ask| new_price >= ask),
                OmsSide::Sell => best_bid.is_some_and(|bid| new_price <= bid),
            };
            if crosses {
                return Err(OmsError::AloModifyWouldCross { price: new_price });
            }
        }

        let old_rem = order.remaining_qty;
        let new_rem = new_total_qty - order.filled_qty;
        order.reserved_qty = old_rem.max(new_rem);
        order.pending_modify = Some(PendingModifyDetails {
            old_price: order.price,
            old_original_qty: order.original_qty,
            old_remaining_qty: old_rem,
            new_price,
            new_total_qty,
            new_remaining_qty: new_rem,
            modify_canceled_seen: false,
            gateway_ack_seen: false,
        });
        order.state = OmsOrderState::PendingModify;
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    /// Record intermediate `MODIFY_CANCELED` (`PendingModify -> PendingModify`, or preserves
    /// `PendingCancel` if a cancel is already racing with the modify — NEVER releases reserve).
    pub fn on_modify_canceled(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state != OmsOrderState::PendingModify
            && !(order.state == OmsOrderState::PendingCancel && order.pending_modify.is_some())
        {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_modify_canceled",
            });
        }
        if let Some(ref mut pm) = order.pending_modify {
            pm.modify_canceled_seen = true;
            Self::refresh_modify_reserve(order);
        }
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    /// Re-derive `max(old_remaining, new_remaining)` from current fills for an order with a
    /// modify in flight. Never lowers the reserve below what either size could still fill.
    fn refresh_modify_reserve(order: &mut OmsOrder) {
        if let Some(pm) = order.pending_modify.as_mut() {
            let old_rem = (pm.old_original_qty - order.filled_qty).max(Decimal::ZERO);
            let new_rem = (pm.new_total_qty - order.filled_qty).max(Decimal::ZERO);
            pm.old_remaining_qty = old_rem;
            pm.new_remaining_qty = new_rem;
            order.remaining_qty = old_rem;
            order.reserved_qty = old_rem.max(new_rem);
        }
    }

    /// Record `MODIFY_SUPERSEDED_BY_CANCEL`.
    ///
    /// Not terminal: the modify was dropped because a cancel won the race, and the order ends
    /// through that cancel's own `CANCELED` (or fills). The order moves to (or stays in)
    /// `PendingCancel` and keeps the modify details, so the reservation stays
    /// `max(old_remaining, new_remaining)` until the cancel terminal and fill coverage arrive.
    pub fn on_modify_superseded_by_cancel(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state.is_terminal() {
            return Ok(outcome_from_order(order, false, false, None));
        }
        if !matches!(
            order.state,
            OmsOrderState::PendingModify | OmsOrderState::PendingCancel
        ) {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_modify_superseded_by_cancel",
            });
        }
        if order.pending_cancel.is_none() {
            // The superseding cancel did not come from this OMS (cancel-all, dead-man switch).
            order.pending_cancel = Some(PendingCancelDetails {
                was_pre_open: !order.exchange_open_seen,
                order_not_found_seen: false,
                recancel_on_open: false,
            });
        }
        order.state = OmsOrderState::PendingCancel;
        Self::refresh_modify_reserve(order);
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    /// Transition an active order into `PendingCancel` without releasing worst-case reserve.
    pub fn request_cancel(&mut self, id: OmsOrderIdRef<'_>) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state.is_terminal() {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "request_cancel",
            });
        }
        if order.state == OmsOrderState::PendingCancel {
            return Ok(outcome_from_order(order, false, false, None));
        }
        let was_pre_open = !order.exchange_open_seen;
        order.pending_cancel = Some(PendingCancelDetails {
            was_pre_open,
            order_not_found_seen: false,
            recancel_on_open: false,
        });
        order.state = OmsOrderState::PendingCancel;
        Ok(outcome_from_order(order, false, false, None))
    }

    /// Handle `ORDER_NOT_FOUND` on cancel: keeps `PendingCancel` & full reserve, and ensures
    /// re-cancel triggers when `OPEN` is observed (or immediately if `OPEN` already arrived).
    pub fn on_cancel_order_not_found(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state != OmsOrderState::PendingCancel {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_cancel_order_not_found",
            });
        }
        let mut recancel_required = false;
        let pc = order.pending_cancel.get_or_insert(PendingCancelDetails {
            was_pre_open: !order.exchange_open_seen,
            order_not_found_seen: false,
            recancel_on_open: false,
        });
        pc.order_not_found_seen = true;
        if pc.was_pre_open {
            if order.exchange_open_seen {
                recancel_required = true;
            } else {
                pc.recancel_on_open = true;
            }
        }
        Ok(outcome_from_order(order, recancel_required, false, None))
    }

    /// Authoritative `CANCELED` from the venue.
    ///
    /// `venue_filled_qty` is the venue-reported cumulative filled quantity carried by the
    /// terminal event, when present. The order turns `Canceled` at once, but its reservation
    /// is released only when applied fills cover that total; with `None` the uncovered
    /// remaining quantity stays reserved until [`Self::confirm_fill_coverage`].
    ///
    /// `MODIFY_CANCELED` is never a terminal cancel: it is the first half of an Arcus
    /// cancel-replace and the replacement may still rest or fill. While a modify is pending it
    /// routes to [`Self::on_modify_canceled`]. In any other state (duplicate, replayed, or
    /// out-of-order delivery) it changes nothing, keeps the reservation, and sets
    /// `reconcile_required` so the caller queries the venue. `MODIFY_SUPERSEDED_BY_CANCEL`
    /// routes to [`Self::on_modify_superseded_by_cancel`] and is not terminal either.
    pub fn on_exchange_canceled(
        &mut self,
        id: OmsOrderIdRef<'_>,
        cancel_reason: Option<&str>,
        venue_filled_qty: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(venue_filled_qty)?;
        let cid = self.resolve(id)?;
        let order_snap = self.orders.get(&cid).expect("resolved client_id");
        if cancel_reason == Some("MODIFY_CANCELED") {
            if order_snap.state == OmsOrderState::PendingModify
                || (order_snap.state == OmsOrderState::PendingCancel
                    && order_snap.pending_modify.is_some())
            {
                return self.on_modify_canceled(OmsOrderIdRef::ClientId(&cid));
            }
            let mut out = outcome_from_order(order_snap, false, false, None);
            out.reconcile_required = order_snap.state.is_active();
            return Ok(out);
        }
        if cancel_reason == Some("MODIFY_SUPERSEDED_BY_CANCEL") {
            return self.on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(&cid));
        }
        self.venue_terminal(&cid, OmsOrderState::Canceled, venue_filled_qty, None)
    }

    /// Venue rejection of a request this OMS sent for order `id`.
    ///
    /// `request` names the rejected request and `effect` is the transport's verdict on the
    /// original order (`PostOutcome::Rejected::effect`). Pass the venue reason code (for
    /// example `POST_ONLY_WOULD_CROSS`) as `reason`. Release happens only when the order is
    /// certainly gone:
    ///
    /// | request | `OriginalRemoved` | `OriginalSurvives` | `Unknown` |
    /// | --- | --- | --- | --- |
    /// | `Place` | `Rejected`, release* | `Rejected`, release* | keep, reconcile |
    /// | `Modify` | `Rejected`, release* | back to the pre-modify size | keep `max(old, new)`, reconcile |
    /// | `Cancel` | `Canceled`, release* | back to the pre-cancel state | keep `PendingCancel`, reconcile |
    ///
    /// \* subject to fill coverage, as for [`Self::on_exchange_canceled`]. A definitive
    /// placement reject without `venue_filled_qty` counts as zero fill, because the order was
    /// never created; if the order already shows `OPEN` or fills, that contradiction keeps
    /// the reservation and sets `reconcile_required`.
    ///
    /// A modify rejected with `MODIFY_SUPERSEDED_BY_CANCEL` is not terminal and routes to
    /// [`Self::on_modify_superseded_by_cancel`]. A modify reject with no modify in flight, or
    /// a cancel reject with no cancel in flight, changes nothing and sets
    /// `reconcile_required`. A reject for an already terminal order only merges
    /// `venue_filled_qty` into its fill coverage.
    pub fn on_exchange_rejected(
        &mut self,
        id: OmsOrderIdRef<'_>,
        request: OmsRejectedRequest,
        effect: RejectEffect,
        reason: impl Into<String>,
        venue_filled_qty: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(venue_filled_qty)?;
        let cid = self.resolve(id)?;
        let reason = reason.into();
        let snap = self.orders.get(&cid).expect("resolved client_id");
        if snap.state.is_terminal() {
            return self.venue_terminal(&cid, snap.state, venue_filled_qty, None);
        }
        let unchanged_reconcile = |order: &OmsOrder| {
            let mut out = outcome_from_order(order, false, false, None);
            out.reconcile_required = true;
            Ok(out)
        };
        match request {
            OmsRejectedRequest::Place => {
                let venue_evidence = snap.exchange_open_seen || snap.filled_qty > Decimal::ZERO;
                if effect == RejectEffect::Unknown || venue_evidence {
                    return unchanged_reconcile(snap);
                }
                let filled = venue_filled_qty.or(Some(Decimal::ZERO));
                self.venue_terminal(&cid, OmsOrderState::Rejected, filled, Some(reason))
            }
            OmsRejectedRequest::Modify => {
                if snap.pending_modify.is_none() {
                    return unchanged_reconcile(snap);
                }
                if reason == "MODIFY_SUPERSEDED_BY_CANCEL" {
                    return self.on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(&cid));
                }
                let prev = self.reserved_of(&cid);
                match effect {
                    RejectEffect::OriginalRemoved => self.venue_terminal(
                        &cid,
                        OmsOrderState::Rejected,
                        venue_filled_qty,
                        Some(reason),
                    ),
                    RejectEffect::OriginalSurvives => {
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        let details = order.pending_modify.take().expect("checked above");
                        Self::restore_pre_modify(order, &details);
                        if order.state == OmsOrderState::PendingCancel {
                            // The cancel is still in flight against the surviving original.
                            order.reserved_qty = order.remaining_qty;
                        } else {
                            Self::rest_at_current_size(order);
                        }
                        order.rejection_reason = Some(reason);
                        let out = outcome_from_order(order, false, false, None);
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                    RejectEffect::Unknown => {
                        // e.g. ORDER_NOT_FOUND_FOR_MODIFY: buffered, may still replace the
                        // order with the modify's parameters. Keep the modify in flight.
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        Self::refresh_modify_reserve(order);
                        order.rejection_reason = Some(reason);
                        let mut out = outcome_from_order(order, false, false, None);
                        out.reconcile_required = true;
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                }
            }
            OmsRejectedRequest::Cancel => {
                if snap.state != OmsOrderState::PendingCancel {
                    return unchanged_reconcile(snap);
                }
                let prev = self.reserved_of(&cid);
                match effect {
                    RejectEffect::OriginalRemoved => self.venue_terminal(
                        &cid,
                        OmsOrderState::Canceled,
                        venue_filled_qty,
                        Some(reason),
                    ),
                    RejectEffect::OriginalSurvives => {
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        order.pending_cancel = None;
                        order.state = Self::pre_cancel_state(order);
                        if order.pending_modify.is_some() {
                            Self::refresh_modify_reserve(order);
                        } else {
                            order.remaining_qty =
                                (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                            order.reserved_qty = order.remaining_qty;
                        }
                        order.rejection_reason = Some(reason);
                        let out = outcome_from_order(order, false, false, None);
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                    RejectEffect::Unknown => unchanged_reconcile(snap),
                }
            }
        }
    }

    /// Post-reconciliation proof that an order is absent from the venue's open orders and
    /// order-status endpoint, with `venue_filled_qty` read from the venue at a fill
    /// watermark past the order's lifetime.
    ///
    /// The order turns terminal (`Filled` when the venue total reaches its size, else
    /// `Canceled`) and its reservation follows the same fill-coverage rule as a venue
    /// terminal: release only once applied fills cover `venue_filled_qty`.
    pub fn on_reconciled_absent(
        &mut self,
        id: OmsOrderIdRef<'_>,
        venue_filled_qty: Decimal,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(Some(venue_filled_qty))?;
        let cid = self.resolve(id)?;
        let order = self.orders.get(&cid).expect("resolved client_id");
        let state = if order.state.is_terminal() {
            order.state
        } else if venue_filled_qty >= Self::max_fillable(order) {
            OmsOrderState::Filled
        } else {
            OmsOrderState::Canceled
        };
        self.venue_terminal(&cid, state, Some(venue_filled_qty), None)
    }

    /// Supply the venue-reported cumulative filled quantity for a terminal order whose
    /// terminal event did not carry it (or carried a smaller, stale total).
    ///
    /// Source it from an authoritative order-status query or a fill watermark past the
    /// terminal. The reservation is released once applied fills cover it; any uncovered
    /// remainder stays reserved and later fills release it. Totals only grow: a smaller value
    /// than one already recorded is ignored. Refused for non-terminal orders, which need a
    /// venue terminal first. For an order already covered it changes nothing, and reports
    /// `reconcile_required` if the venue total exceeds applied fills.
    pub fn confirm_fill_coverage(
        &mut self,
        id: OmsOrderIdRef<'_>,
        venue_filled_qty: Decimal,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(Some(venue_filled_qty))?;
        let cid = self.resolve(id)?;
        let order = self.orders.get(&cid).expect("resolved client_id");
        if order.state.is_active() {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "confirm_fill_coverage",
            });
        }
        let state = order.state;
        self.venue_terminal(&cid, state, Some(venue_filled_qty), None)
    }

    fn validate_venue_filled(venue_filled_qty: Option<Decimal>) -> Result<(), OmsError> {
        if venue_filled_qty.is_some_and(|q| q < Decimal::ZERO) {
            return Err(OmsError::InvalidOrder(
                "venue filled qty must be non-negative",
            ));
        }
        Ok(())
    }

    /// Shared venue-terminal path for `CANCELED`, definitive rejects, reconciliation, and
    /// coverage confirmation. Non-terminal orders enter `state`; terminal orders keep their
    /// state and only merge the new fill total (totals only grow).
    ///
    /// A terminal order whose risk was already released never regains a reservation here:
    /// a larger venue total then means fills are missing locally, reported as
    /// `reconcile_required`.
    fn venue_terminal(
        &mut self,
        cid: &str,
        state: OmsOrderState,
        venue_filled_qty: Option<Decimal>,
        reason: Option<String>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let prev = self.reserved_of(cid);
        let order = self.orders.get_mut(cid).expect("resolved client_id");
        let reconcile = if order.state.is_terminal() {
            let filled = order.filled_qty;
            match (order.pending_fill_coverage.as_mut(), venue_filled_qty) {
                (Some(cov), Some(venue)) => {
                    let merged = cov.venue_filled_qty.map_or(venue, |v| v.max(venue));
                    cov.venue_filled_qty = Some(merged);
                    cov.max_fillable_qty = cov.max_fillable_qty.max(merged);
                    Self::apply_fill_coverage(order)
                }
                (Some(_), None) => false,
                (None, venue) => venue.is_some_and(|v| fills_exceed(v, filled)),
            }
        } else {
            if let Some(reason) = reason {
                order.rejection_reason = Some(reason);
            }
            Self::enter_venue_terminal(order, state, venue_filled_qty)
        };
        let mut out = outcome_from_order(order, false, false, None);
        out.reconcile_required = reconcile;
        self.settle(cid, prev);
        Ok(out)
    }

    /// Unconditional highest-priority fill handler across ALL states, including terminal.
    ///
    /// Invariants enforced here:
    /// - Dedup key is `(venue_id, market_id, trade_id)`; equal trade ids on different venues
    ///   or markets are distinct fills. The window is bounded ([`TradeDedup`]).
    /// - A fill whose venue, market, or side contradicts the order it names is refused with
    ///   [`OmsError::FillIdentityMismatch`]: nothing is applied and the key is not recorded,
    ///   so a corrected replay is still processed after reconciliation.
    /// - `hedge_side` is the opposite of the matched ORDER's side; the fill's own side is used
    ///   only for orphan fills that match no local order.
    /// - With a modify in flight (`PendingModify`, or `PendingCancel` racing a modify) the
    ///   reserve stays `max(old_remaining, new_remaining)` and the order only turns `Filled`
    ///   when both are zero.
    /// - A fill on a terminal order waiting for fill coverage is applied and releases the
    ///   reservation once coverage is reached. A fill on a terminal order whose risk was
    ///   already released sets `reconcile_required`.
    /// - Filling beyond the largest legitimate size is applied (and hedged) but reported via
    ///   `overfill_qty` and `reconcile_required`; it is never silently clamped.
    ///
    /// Every novel, identity-consistent fill emits a [`HedgeDemand`].
    pub fn on_fill(&mut self, fill: OmsFill) -> Result<OmsEventOutcome, OmsError> {
        if fill.trade_id.is_empty() || fill.fill_qty <= Decimal::ZERO {
            return Err(OmsError::InvalidOrder(
                "fill trade_id must be non-empty and fill_qty must be positive",
            ));
        }
        let key: TradeKey = (fill.venue_id, fill.market_id, fill.trade_id.clone());

        // Match by client id first (unique across venues, so a venue mismatch is detectable),
        // then by the venue-scoped order id.
        let resolved_cid = fill
            .client_id
            .as_deref()
            .filter(|cid| self.orders.contains_key(*cid))
            .map(str::to_owned)
            .or_else(|| {
                fill.order_id.as_deref().and_then(|oid| {
                    self.order_id_to_client_id
                        .get(&(fill.venue_id, oid.to_owned()))
                        .cloned()
                })
            });

        if self.seen_trades.contains(&key) {
            let (state, reserved_qty, order_id, coverage_pending) = resolved_cid
                .as_deref()
                .and_then(|c| self.orders.get(c))
                .map_or((None, Decimal::ZERO, fill.order_id.clone(), false), |o| {
                    (
                        Some(o.state),
                        o.reserved_qty,
                        o.order_id.clone().or(fill.order_id.clone()),
                        o.pending_fill_coverage.is_some(),
                    )
                });
            return Ok(OmsEventOutcome {
                client_id: resolved_cid,
                order_id,
                state,
                reserved_qty,
                recancel_required: false,
                duplicate_fill: true,
                hedge_demand: None,
                reconcile_required: false,
                overfill_qty: None,
                fill_coverage_pending: coverage_pending,
            });
        }

        let Some(cid) = resolved_cid else {
            // Orphan fill: no local order to validate against; hedge from the fill itself.
            self.seen_trades.insert(key);
            let hedge_demand = HedgeDemand {
                trade_id: fill.trade_id.clone(),
                client_id: fill.client_id.clone(),
                order_id: fill.order_id.clone(),
                venue_id: fill.venue_id,
                market_id: fill.market_id,
                hedge_side: fill.side.opposite(),
                qty: fill.fill_qty,
                fill_price: fill.fill_price,
            };
            return Ok(OmsEventOutcome {
                client_id: fill.client_id,
                order_id: fill.order_id,
                state: None,
                reserved_qty: Decimal::ZERO,
                recancel_required: false,
                duplicate_fill: false,
                hedge_demand: Some(hedge_demand),
                reconcile_required: false,
                overfill_qty: None,
                fill_coverage_pending: false,
            });
        };

        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.venue_id != fill.venue_id
            || order.market_id != fill.market_id
            || order.side != fill.side
        {
            return Err(OmsError::FillIdentityMismatch {
                trade_id: fill.trade_id,
                client_id: cid,
                fill_venue: fill.venue_id,
                fill_market: fill.market_id,
                fill_side: fill.side,
                order_venue: order.venue_id,
                order_market: order.market_id,
                order_side: order.side,
            });
        }
        // A fill naming this order's client id but another order's venue id is ambiguous:
        // applying it would shrink one of the two slots on a guess. Refuse it unrecorded.
        Self::check_order_id_free(
            &self.order_id_to_client_id,
            order.venue_id,
            &cid,
            fill.order_id.as_deref(),
        )?;
        self.seen_trades.insert(key);
        Self::bind_order_id(
            order,
            &mut self.order_id_to_client_id,
            fill.order_id.as_deref(),
        );

        let hedge_demand = HedgeDemand {
            trade_id: fill.trade_id.clone(),
            client_id: Some(order.client_id.clone()),
            order_id: order.order_id.clone().or(fill.order_id.clone()),
            venue_id: order.venue_id,
            market_id: order.market_id,
            hedge_side: order.side.opposite(),
            qty: fill.fill_qty,
            fill_price: fill.fill_price,
        };

        // Largest size this order could legitimately fill: with a modify in flight either
        // the old or the new total may be live on the venue.
        let max_fillable = Self::max_fillable(order);
        order.filled_qty += fill.fill_qty;
        let overfill = order.filled_qty - max_fillable;
        let overfill_qty = (overfill > Decimal::ZERO).then_some(overfill);
        let mut reconcile = overfill_qty.is_some();

        match order.state {
            OmsOrderState::PendingCreate
            | OmsOrderState::GatewayAccepted202
            | OmsOrderState::Open
            | OmsOrderState::PartiallyFilled => {
                order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                order.reserved_qty = order.remaining_qty;
                order.state = if order.remaining_qty == Decimal::ZERO {
                    OmsOrderState::Filled
                } else {
                    OmsOrderState::PartiallyFilled
                };
            }
            OmsOrderState::PendingModify => {
                if Self::apply_fill_with_pending_modify(order) {
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::PendingCancel if order.pending_modify.is_some() => {
                // Cancel racing an in-flight modify: either size may still be live.
                if Self::apply_fill_with_pending_modify(order) {
                    order.pending_cancel = None;
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::PendingCancel => {
                order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                order.reserved_qty = order.remaining_qty;
                if order.remaining_qty == Decimal::ZERO {
                    order.pending_cancel = None;
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::CancelledLocally
            | OmsOrderState::Filled
            | OmsOrderState::Canceled
            | OmsOrderState::Rejected => {
                if order.pending_fill_coverage.is_some() {
                    // Terminal awaiting fill coverage: this fill may complete it.
                    reconcile |= Self::apply_fill_coverage(order);
                } else {
                    // Risk was already released (or the order never reached the venue):
                    // the hedge is still emitted, but local state contradicts the venue.
                    reconcile = true;
                }
            }
        }

        let mut out = outcome_from_order(order, false, false, Some(hedge_demand));
        out.overfill_qty = overfill_qty;
        out.reconcile_required = reconcile;
        self.settle(&cid, prev);
        Ok(out)
    }

    /// Re-derive remaining and reserve after a fill while a modify is in flight.
    ///
    /// Keeps `reserved_qty = max(old_remaining, new_remaining)`. Returns `true` only when
    /// both are zero, i.e. neither the old nor the replacement order can still fill; the
    /// pending modify is then cleared and the caller marks the order `Filled`.
    fn apply_fill_with_pending_modify(order: &mut OmsOrder) -> bool {
        if order.pending_modify.is_none() {
            return false;
        }
        Self::refresh_modify_reserve(order);
        if order.reserved_qty == Decimal::ZERO {
            order.pending_modify = None;
            true
        } else {
            false
        }
    }
}

fn outcome_from_order(
    order: &OmsOrder,
    recancel_required: bool,
    duplicate_fill: bool,
    hedge_demand: Option<HedgeDemand>,
) -> OmsEventOutcome {
    OmsEventOutcome {
        client_id: Some(order.client_id.clone()),
        order_id: order.order_id.clone(),
        state: Some(order.state),
        reserved_qty: order.reserved_qty,
        recancel_required,
        duplicate_fill,
        hedge_demand,
        reconcile_required: false,
        overfill_qty: None,
        fill_coverage_pending: order.pending_fill_coverage.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dec(v: i64, scale: u32) -> Decimal {
        Decimal::new(v, scale)
    }

    fn test_oms_with_open(cid: &str, oid: &str, qty: Decimal) -> UnifiedOms {
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            cid,
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            qty,
            LatencyTrace::new(),
        )
        .unwrap();
        let ack = oms.on_gateway_accepted_202(cid, Some(oid)).unwrap();
        assert_eq!(ack.state, Some(OmsOrderState::GatewayAccepted202));
        let open = oms
            .on_exchange_open(OmsOrderIdRef::ClientId(cid), Some(oid), dec(10000, 2), qty)
            .unwrap();
        assert_eq!(open.state, Some(OmsOrderState::Open));
        oms
    }

    #[test]
    fn pending_create_local_cancel_releases_reserve_and_202_forbids_modify() {
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            "a-0001-000000000001",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

        // Modify forbidden in PendingCreate
        assert!(matches!(
            oms.request_modify(
                OmsOrderIdRef::ClientId("a-0001-000000000001"),
                dec(10001, 2),
                dec(100, 2),
                Some(dec(9999, 2)),
                Some(dec(10005, 2)),
            ),
            Err(OmsError::ModifyForbiddenInState(
                OmsOrderState::PendingCreate
            ))
        ));

        let evicted = oms.cancel_locally("a-0001-000000000001").unwrap();
        assert_eq!(evicted.state, Some(OmsOrderState::CancelledLocally));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

        // Second order reaches GatewayAccepted202 -> modify MUST remain forbidden!
        oms.submit_create(
            "a-0001-000000000002",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(200, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_gateway_accepted_202("a-0001-000000000002", Some("oid-2"))
            .unwrap();
        assert!(matches!(
            oms.request_modify(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-2"),
                dec(10001, 2),
                dec(200, 2),
                Some(dec(9999, 2)),
                Some(dec(10005, 2)),
            ),
            Err(OmsError::ModifyForbiddenInState(
                OmsOrderState::GatewayAccepted202
            ))
        ));
        assert!(oms.cancel_locally("a-0001-000000000002").is_err());
    }

    #[test]
    fn post_202_cancel_order_not_found_stays_pending_until_open_and_triggers_recancel() {
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            "a-0001-000000000010",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(150, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_gateway_accepted_202("a-0001-000000000010", Some("oid-10"))
            .unwrap();

        let pc = oms
            .request_cancel(OmsOrderIdRef::ClientId("a-0001-000000000010"))
            .unwrap();
        assert_eq!(pc.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

        // High-priority cancel overtakes queued Place -> ORDER_NOT_FOUND must NOT release reserve!
        let onf = oms
            .on_cancel_order_not_found(OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"))
            .unwrap();
        assert_eq!(onf.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));
        assert!(!onf.recancel_required);

        // Once engine emits OPEN, OMS keeps PendingCancel & flags recancel_required!
        let open = oms
            .on_exchange_open(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"),
                None,
                dec(10000, 2),
                dec(150, 2),
            )
            .unwrap();
        assert_eq!(open.state, Some(OmsOrderState::PendingCancel));
        assert!(open.recancel_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

        // Authoritative CANCELED releases reserve.
        let done = oms
            .on_exchange_canceled(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"),
                None,
                Some(Decimal::ZERO),
            )
            .unwrap();
        assert_eq!(done.state, Some(OmsOrderState::Canceled));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn modify_sync_400_keeps_open_async_reject_removes_original() {
        // 1. MODIFY_CANCELED + sync HTTP 400 restores original order & reserve.
        let mut oms = test_oms_with_open("a-0001-000000000020", "oid-20", dec(100, 2));
        let pm = oms
            .request_modify(
                OmsOrderIdRef::ClientId("a-0001-000000000020"),
                dec(10002, 2),
                dec(200, 2),
                Some(dec(9999, 2)),
                Some(dec(10005, 2)),
            )
            .unwrap();
        assert_eq!(pm.state, Some(OmsOrderState::PendingModify));
        // Reserve = max(1.00, 2.00) = 2.00
        assert_eq!(oms.total_reserved_qty(None, None), dec(200, 2));

        // MODIFY_CANCELED is non-terminal and preserves max reserve.
        let mc = oms
            .on_exchange_canceled(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
                Some("MODIFY_CANCELED"),
                None,
            )
            .unwrap();
        assert_eq!(mc.state, Some(OmsOrderState::PendingModify));
        assert_eq!(oms.total_reserved_qty(None, None), dec(200, 2));

        // HTTP 400 (OriginalSurvives) -> back to Open with original price/qty/reserve.
        let rev = oms
            .on_exchange_rejected(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
                OmsRejectedRequest::Modify,
                RejectEffect::OriginalSurvives,
                "bad tick",
                None,
            )
            .unwrap();
        assert_eq!(rev.state, Some(OmsOrderState::Open));
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
        assert_eq!(
            oms.get_by_order_id(VenueId::ARCUS, "oid-20").unwrap().price,
            dec(10000, 2)
        );

        // 2. Engine POST_ONLY_WOULD_CROSS (OriginalRemoved) with zero venue fill -> Rejected
        // and released.
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000020"),
            dec(10003, 2),
            dec(150, 2),
            Some(dec(9999, 2)),
            Some(dec(10005, 2)),
        )
        .unwrap();
        let async_rej = oms
            .on_exchange_rejected(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
                OmsRejectedRequest::Modify,
                RejectEffect::OriginalRemoved,
                "POST_ONLY_WOULD_CROSS",
                Some(Decimal::ZERO),
            )
            .unwrap();
        assert_eq!(async_rej.state, Some(OmsOrderState::Rejected));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

        // 3. MODIFY_SUPERSEDED_BY_CANCEL is not terminal: PendingCancel keeps max(old, new)
        // until the cancel's own CANCELED arrives.
        let mut oms2 = test_oms_with_open("a-0001-000000000021", "oid-21", dec(100, 2));
        oms2.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000021"),
            dec(10002, 2),
            dec(150, 2),
            Some(dec(9999, 2)),
            Some(dec(10005, 2)),
        )
        .unwrap();
        let sup = oms2
            .on_exchange_canceled(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-21"),
                Some("MODIFY_SUPERSEDED_BY_CANCEL"),
                None,
            )
            .unwrap();
        assert_eq!(sup.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms2.total_reserved_qty(None, None), dec(150, 2));
        let done = oms2
            .on_exchange_canceled(
                OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-21"),
                None,
                Some(Decimal::ZERO),
            )
            .unwrap();
        assert_eq!(done.state, Some(OmsOrderState::Canceled));
        assert_eq!(oms2.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn crossing_or_underfilled_modify_rejected_locally_and_fills_have_priority_and_dedup() {
        let mut oms = test_oms_with_open("a-0001-000000000030", "oid-30", dec(100, 2));

        // ALO Buy crossing best_ask rejected locally
        assert!(matches!(
            oms.request_modify(
                OmsOrderIdRef::ClientId("a-0001-000000000030"),
                dec(10005, 2),
                dec(100, 2),
                Some(dec(10000, 2)),
                Some(dec(10005, 2)),
            ),
            Err(OmsError::AloModifyWouldCross { .. })
        ));

        // Partial fill of 0.40 while PendingCancel -> emits HedgeDemand and deduplicates by trade_id
        oms.request_cancel(OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-30"))
            .unwrap();
        let f1 = oms
            .on_fill(OmsFill {
                trade_id: "t-1".into(),
                order_id: Some("oid-30".into()),
                client_id: None,
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(15),
                side: OmsSide::Buy,
                fill_qty: dec(40, 2),
                fill_price: dec(10000, 2),
                fee: Decimal::ZERO,
                timestamp_ns: 1,
            })
            .unwrap();
        assert!(!f1.duplicate_fill);
        assert_eq!(f1.hedge_demand.as_ref().unwrap().qty, dec(40, 2));
        assert_eq!(f1.hedge_demand.as_ref().unwrap().hedge_side, OmsSide::Sell);
        assert_eq!(f1.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(60, 2));

        // Duplicate trade_id ignored
        let dup = oms
            .on_fill(OmsFill {
                trade_id: "t-1".into(),
                order_id: Some("oid-30".into()),
                client_id: None,
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(15),
                side: OmsSide::Buy,
                fill_qty: dec(40, 2),
                fill_price: dec(10000, 2),
                fee: Decimal::ZERO,
                timestamp_ns: 1,
            })
            .unwrap();
        assert!(dup.duplicate_fill);
        assert!(dup.hedge_demand.is_none());

        // Remaining fill completes order -> Filled & reserve 0
        let f2 = oms
            .on_fill(OmsFill {
                trade_id: "t-2".into(),
                order_id: Some("oid-30".into()),
                client_id: Some("a-0001-000000000030".into()),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(15),
                side: OmsSide::Buy,
                fill_qty: dec(60, 2),
                fill_price: dec(10000, 2),
                fee: Decimal::ZERO,
                timestamp_ns: 2,
            })
            .unwrap();
        assert_eq!(f2.state, Some(OmsOrderState::Filled));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn fill_during_pending_create_and_pending_modify_is_never_dropped() {
        // Fill arriving in PendingCreate
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            "a-0001-000000000040",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Sell,
            OmsTimeInForce::Alo,
            false,
            dec(10010, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        let f = oms
            .on_fill(OmsFill {
                trade_id: "t-pc-1".into(),
                order_id: Some("oid-40".into()),
                client_id: Some("a-0001-000000000040".into()),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(15),
                side: OmsSide::Sell,
                fill_qty: dec(30, 2),
                fill_price: dec(10010, 2),
                fee: Decimal::ZERO,
                timestamp_ns: 10,
            })
            .unwrap();
        assert_eq!(f.state, Some(OmsOrderState::PartiallyFilled));
        assert_eq!(f.hedge_demand.unwrap().hedge_side, OmsSide::Buy);

        // Underfilled modify (new_total_qty <= filled_qty=0.30) rejected locally
        assert!(matches!(
            oms.request_modify(
                OmsOrderIdRef::ClientId("a-0001-000000000040"),
                dec(10012, 2),
                dec(30, 2),
                Some(dec(10000, 2)),
                Some(dec(10015, 2)),
            ),
            Err(OmsError::ModifyQtyAlreadyFilled { .. })
        ));
    }

    #[test]
    fn pending_modify_then_cancel_keeps_pending_cancel_reserve_on_modify_canceled() {
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            "a-0001-000000000050",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(9990, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId("a-0001-000000000050"),
            Some("oid-50"),
            dec(9990, 2),
            dec(100, 2),
        )
        .unwrap();
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000050"),
            dec(9995, 2),
            dec(150, 2),
            None,
            None,
        )
        .unwrap();
        // Cancel requested while modify is still in flight -> PendingCancel holds max(1.00, 1.50) = 1.50.
        oms.request_cancel(OmsOrderIdRef::ClientId("a-0001-000000000050"))
            .unwrap();

        // Intermediate MODIFY_CANCELED arrives in PendingCancel: MUST remain PendingCancel and keep 1.50 reserve!
        let mod_cancel = oms
            .on_exchange_canceled(
                OmsOrderIdRef::ClientId("a-0001-000000000050"),
                Some("MODIFY_CANCELED"),
                None,
            )
            .unwrap();
        assert_eq!(mod_cancel.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(mod_cancel.reserved_qty, dec(150, 2));
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

        // MODIFY_SUPERSEDED_BY_CANCEL is not terminal: the reserve holds until the cancel's
        // own CANCELED with fill coverage.
        let sup = oms
            .on_exchange_canceled(
                OmsOrderIdRef::ClientId("a-0001-000000000050"),
                Some("MODIFY_SUPERSEDED_BY_CANCEL"),
                None,
            )
            .unwrap();
        assert_eq!(sup.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));
        let done = oms
            .on_exchange_canceled(
                OmsOrderIdRef::ClientId("a-0001-000000000050"),
                None,
                Some(Decimal::ZERO),
            )
            .unwrap();
        assert_eq!(done.state, Some(OmsOrderState::Canceled));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn pending_modify_ignores_stale_pre_modify_open_until_modify_confirmed() {
        let mut oms = UnifiedOms::new();
        oms.submit_create(
            "a-0001-000000000060",
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(9990, 2),
            dec(200, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId("a-0001-000000000060"),
            Some("oid-60"),
            dec(9990, 2),
            dec(200, 2),
        )
        .unwrap();
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000060"),
            dec(9995, 2),
            dec(100, 2),
            None,
            None,
        )
        .unwrap();

        // Stale snapshot OPEN carrying old (99.90, 2.00) BEFORE MODIFY_CANCELED must NOT clear PendingModify!
        let stale = oms
            .on_exchange_open(
                OmsOrderIdRef::ClientId("a-0001-000000000060"),
                Some("oid-60"),
                dec(9990, 2),
                dec(200, 2),
            )
            .unwrap();
        assert_eq!(stale.state, Some(OmsOrderState::PendingModify));
        assert_eq!(stale.reserved_qty, dec(200, 2));

        // Confirmed new OPEN (99.95, 1.00) completes PendingModify and narrows reserve to 1.00.
        let fresh = oms
            .on_exchange_open(
                OmsOrderIdRef::ClientId("a-0001-000000000060"),
                Some("oid-60"),
                dec(9995, 2),
                dec(100, 2),
            )
            .unwrap();
        assert_eq!(fresh.state, Some(OmsOrderState::Open));
        assert_eq!(fresh.reserved_qty, dec(100, 2));
    }

    fn fill(trade_id: &str, cid: Option<&str>, oid: Option<&str>, qty: Decimal) -> OmsFill {
        OmsFill {
            trade_id: trade_id.into(),
            order_id: oid.map(str::to_owned),
            client_id: cid.map(str::to_owned),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            fill_qty: qty,
            fill_price: dec(10000, 2),
            fee: Decimal::ZERO,
            timestamp_ns: 1,
        }
    }

    #[test]
    fn pending_cancel_with_pending_modify_fill_keeps_max_old_new_remaining() {
        // Open 1.00 -> modify to 1.50 -> cancel -> fill 0.20 must leave reserve 1.30.
        let cid = "a-0001-000000000070";
        let mut oms = test_oms_with_open(cid, "oid-70", dec(100, 2));
        oms.request_modify(
            OmsOrderIdRef::ClientId(cid),
            dec(9990, 2),
            dec(150, 2),
            None,
            None,
        )
        .unwrap();
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

        let f = oms
            .on_fill(fill("t-70-1", Some(cid), Some("oid-70"), dec(20, 2)))
            .unwrap();
        assert_eq!(f.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(f.reserved_qty, dec(130, 2));
        assert_eq!(oms.total_reserved_qty(None, None), dec(130, 2));

        // Filling the old size (1.00) must NOT go terminal: the 1.50 replacement may be live.
        let f2 = oms
            .on_fill(fill("t-70-2", Some(cid), Some("oid-70"), dec(80, 2)))
            .unwrap();
        assert_eq!(f2.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(f2.reserved_qty, dec(50, 2));
        assert!(f2.overfill_qty.is_none());

        // Only when the larger size is exhausted does the order turn Filled.
        let f3 = oms
            .on_fill(fill("t-70-3", Some(cid), Some("oid-70"), dec(50, 2)))
            .unwrap();
        assert_eq!(f3.state, Some(OmsOrderState::Filled));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn stray_modify_canceled_is_never_terminal_outside_pending_modify() {
        let cid = "a-0001-000000000071";
        // Open: a replayed MODIFY_CANCELED must not release the reservation.
        let mut oms = test_oms_with_open(cid, "oid-71", dec(100, 2));
        let out = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), Some("MODIFY_CANCELED"), None)
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::Open));
        assert!(out.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

        // PendingCancel without a modify: still not terminal.
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        let out = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), Some("MODIFY_CANCELED"), None)
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
        assert!(out.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

        // A real cancel still closes the order.
        let done = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(Decimal::ZERO))
            .unwrap();
        assert_eq!(done.state, Some(OmsOrderState::Canceled));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn same_trade_id_on_other_venue_or_market_is_a_distinct_fill() {
        let mut oms = UnifiedOms::new();
        for (cid, venue) in [
            ("a-0001-000000000080", VenueId::ARCUS),
            ("h-0001-000000000080", VenueId::HYPERLIQUID),
        ] {
            oms.submit_create(
                cid,
                venue,
                VenueMarketId(15),
                OmsSide::Buy,
                OmsTimeInForce::Gtt,
                false,
                dec(10000, 2),
                dec(100, 2),
                LatencyTrace::new(),
            )
            .unwrap();
            // Both venues assign the SAME order id: the index must not collide.
            oms.on_gateway_accepted_202(cid, Some("42")).unwrap();
        }
        assert_eq!(
            oms.get_by_order_id(VenueId::ARCUS, "42").unwrap().client_id,
            "a-0001-000000000080"
        );
        assert_eq!(
            oms.get_by_order_id(VenueId::HYPERLIQUID, "42")
                .unwrap()
                .client_id,
            "h-0001-000000000080"
        );

        let a = oms
            .on_fill(fill("777", None, Some("42"), dec(10, 2)))
            .unwrap();
        assert!(!a.duplicate_fill);
        assert_eq!(a.client_id.as_deref(), Some("a-0001-000000000080"));

        let mut hl = fill("777", None, Some("42"), dec(10, 2));
        hl.venue_id = VenueId::HYPERLIQUID;
        let h = oms.on_fill(hl).unwrap();
        assert!(
            !h.duplicate_fill,
            "same trade_id on another venue is a new fill"
        );
        assert_eq!(h.client_id.as_deref(), Some("h-0001-000000000080"));
        assert!(h.hedge_demand.is_some());

        // Orphan fill with the same trade_id on another market of the same venue is new too.
        let mut other_mkt = fill("777", None, None, dec(10, 2));
        other_mkt.market_id = VenueMarketId(16);
        assert!(!oms.on_fill(other_mkt).unwrap().duplicate_fill);

        // True duplicate is still suppressed.
        assert!(
            oms.on_fill(fill("777", None, Some("42"), dec(10, 2)))
                .unwrap()
                .duplicate_fill
        );
        assert_eq!(oms.seen_trade_count(), 3);
    }

    #[test]
    fn trade_dedup_window_is_bounded_fifo() {
        let mut oms = UnifiedOms::with_trade_dedup_capacity(2);
        for t in ["t-1", "t-2", "t-3"] {
            assert!(
                !oms.on_fill(fill(t, None, None, dec(1, 2)))
                    .unwrap()
                    .duplicate_fill
            );
        }
        assert_eq!(oms.seen_trade_count(), 2);
        // Newest keys retained; oldest evicted.
        assert!(
            oms.on_fill(fill("t-3", None, None, dec(1, 2)))
                .unwrap()
                .duplicate_fill
        );
        assert!(
            !oms.on_fill(fill("t-1", None, None, dec(1, 2)))
                .unwrap()
                .duplicate_fill
        );
    }

    #[test]
    fn fill_identity_mismatch_is_refused_and_hedge_side_follows_order() {
        let cid = "a-0001-000000000090";
        let mut oms = test_oms_with_open(cid, "oid-90", dec(100, 2));

        // Wrong side for a Buy order: refused, not applied, key not consumed.
        let mut wrong_side = fill("t-90", Some(cid), Some("oid-90"), dec(10, 2));
        wrong_side.side = OmsSide::Sell;
        assert!(matches!(
            oms.on_fill(wrong_side),
            Err(OmsError::FillIdentityMismatch { .. })
        ));
        // Wrong market.
        let mut wrong_mkt = fill("t-90", Some(cid), Some("oid-90"), dec(10, 2));
        wrong_mkt.market_id = VenueMarketId(99);
        assert!(matches!(
            oms.on_fill(wrong_mkt),
            Err(OmsError::FillIdentityMismatch { .. })
        ));
        // Wrong venue matched by client id.
        let mut wrong_venue = fill("t-90", Some(cid), None, dec(10, 2));
        wrong_venue.venue_id = VenueId::LIGHTER_CORE;
        assert!(matches!(
            oms.on_fill(wrong_venue),
            Err(OmsError::FillIdentityMismatch { .. })
        ));
        assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, Decimal::ZERO);
        assert_eq!(oms.seen_trade_count(), 0);

        // Correct replay of the same trade is processed; hedge side derives from the order.
        let ok = oms
            .on_fill(fill("t-90", Some(cid), Some("oid-90"), dec(10, 2)))
            .unwrap();
        assert_eq!(ok.hedge_demand.unwrap().hedge_side, OmsSide::Sell);
    }

    #[test]
    fn overfill_is_reported_not_silently_clamped() {
        let cid = "a-0001-000000000091";
        let mut oms = test_oms_with_open(cid, "oid-91", dec(100, 2));
        let out = oms
            .on_fill(fill("t-91", Some(cid), Some("oid-91"), dec(130, 2)))
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::Filled));
        assert_eq!(out.overfill_qty, Some(dec(30, 2)));
        assert!(out.reconcile_required);
        assert_eq!(out.hedge_demand.unwrap().qty, dec(130, 2));
        assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(130, 2));
    }

    #[test]
    fn cancel_locally_after_pre_open_request_cancel_releases_reserve_only_without_venue_evidence() {
        let mut oms = UnifiedOms::new();
        for cid in ["a-0001-0000000000a0", "a-0001-0000000000a1"] {
            oms.submit_create(
                cid,
                VenueId::ARCUS,
                VenueMarketId(15),
                OmsSide::Buy,
                OmsTimeInForce::Alo,
                false,
                dec(10000, 2),
                dec(100, 2),
                LatencyTrace::new(),
            )
            .unwrap();
            oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        }
        // Transport coalesced the unsent Place: local eviction releases the reserve.
        let ev = oms.cancel_locally("a-0001-0000000000a0").unwrap();
        assert_eq!(ev.state, Some(OmsOrderState::CancelledLocally));
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

        // A 202 proves the place reached the venue: local eviction is refused.
        oms.on_gateway_accepted_202("a-0001-0000000000a1", None)
            .unwrap();
        assert!(oms.cancel_locally("a-0001-0000000000a1").is_err());
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    }

    fn modify_to(oms: &mut UnifiedOms, cid: &str, total: Decimal) {
        oms.request_modify(
            OmsOrderIdRef::ClientId(cid),
            dec(9990, 2),
            total,
            None,
            None,
        )
        .unwrap();
    }

    fn reject(
        oms: &mut UnifiedOms,
        cid: &str,
        request: OmsRejectedRequest,
        effect: RejectEffect,
        reason: &str,
        venue_filled: Option<Decimal>,
    ) -> OmsEventOutcome {
        oms.on_exchange_rejected(
            OmsOrderIdRef::ClientId(cid),
            request,
            effect,
            reason,
            venue_filled,
        )
        .unwrap()
    }

    #[test]
    fn p0_modify_reject_unknown_keeps_max_old_new_reserved() {
        // ORDER_NOT_FOUND_FOR_MODIFY may still replace the order with the modify's size.
        let cid = "a-0001-000000000101";
        let mut oms = test_oms_with_open(cid, "oid-101", dec(100, 2));
        modify_to(&mut oms, cid, dec(250, 2));
        let out = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Modify,
            RejectEffect::Unknown,
            "ORDER_NOT_FOUND_FOR_MODIFY",
            None,
        );
        assert_eq!(out.state, Some(OmsOrderState::PendingModify));
        assert!(out.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(250, 2));
        // The buffered modify later lands: OPEN at the new size resolves it.
        let open = oms
            .on_exchange_open(
                OmsOrderIdRef::ClientId(cid),
                None,
                dec(9990, 2),
                dec(250, 2),
            )
            .unwrap();
        assert_eq!(open.state, Some(OmsOrderState::Open));
        assert_eq!(oms.total_reserved_qty(None, None), dec(250, 2));
    }

    #[test]
    fn p0_modify_reject_original_survives_restores_partially_filled_reserve() {
        let cid = "a-0001-000000000102";
        let mut oms = test_oms_with_open(cid, "oid-102", dec(100, 2));
        oms.on_fill(fill("t-102", Some(cid), Some("oid-102"), dec(30, 2)))
            .unwrap();
        modify_to(&mut oms, cid, dec(200, 2));
        assert_eq!(oms.total_reserved_qty(None, None), dec(170, 2));
        let out = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Modify,
            RejectEffect::OriginalSurvives,
            "MODIFY_TPSL_NOT_SUPPORTED",
            None,
        );
        assert_eq!(out.state, Some(OmsOrderState::PartiallyFilled));
        assert_eq!(oms.total_reserved_qty(None, None), dec(70, 2));
        assert_eq!(oms.get_by_client_id(cid).unwrap().original_qty, dec(100, 2));
    }

    #[test]
    fn p0_modify_reject_original_removed_waits_for_fill_coverage() {
        let cid = "a-0001-000000000103";
        let mut oms = test_oms_with_open(cid, "oid-103", dec(100, 2));
        modify_to(&mut oms, cid, dec(150, 2));
        // Engine removed the original but reports 0.40 filled that we have not seen yet.
        let out = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Modify,
            RejectEffect::OriginalRemoved,
            "MODIFY_SIZE_ALREADY_FILLED",
            Some(dec(40, 2)),
        );
        assert_eq!(out.state, Some(OmsOrderState::Rejected));
        assert!(out.fill_coverage_pending);
        assert_eq!(oms.total_reserved_qty(None, None), dec(40, 2));
        let f = oms
            .on_fill(fill("t-103", Some(cid), Some("oid-103"), dec(40, 2)))
            .unwrap();
        assert!(f.hedge_demand.is_some());
        assert!(!f.fill_coverage_pending);
        assert!(!f.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn p0_modify_superseded_reject_routes_to_pending_cancel() {
        let cid = "a-0001-000000000104";
        let mut oms = test_oms_with_open(cid, "oid-104", dec(100, 2));
        modify_to(&mut oms, cid, dec(180, 2));
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        let out = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Modify,
            RejectEffect::Unknown,
            "MODIFY_SUPERSEDED_BY_CANCEL",
            None,
        );
        assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(180, 2));
    }

    #[test]
    fn p0_cancel_reject_survives_returns_to_open_and_unknown_keeps_pending_cancel() {
        let cid = "a-0001-000000000105";
        let mut oms = test_oms_with_open(cid, "oid-105", dec(100, 2));
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        let unknown = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Cancel,
            RejectEffect::Unknown,
            "cancel refused",
            None,
        );
        assert_eq!(unknown.state, Some(OmsOrderState::PendingCancel));
        assert!(unknown.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

        let survives = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Cancel,
            RejectEffect::OriginalSurvives,
            "bad request",
            None,
        );
        assert_eq!(survives.state, Some(OmsOrderState::Open));
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
        // A cancel reject with no cancel in flight changes nothing.
        let stray = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Cancel,
            RejectEffect::OriginalRemoved,
            "stray",
            None,
        );
        assert_eq!(stray.state, Some(OmsOrderState::Open));
        assert!(stray.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    }

    #[test]
    fn p0_cancel_reject_survives_with_modify_in_flight_returns_to_pending_modify() {
        let cid = "a-0001-000000000106";
        let mut oms = test_oms_with_open(cid, "oid-106", dec(100, 2));
        modify_to(&mut oms, cid, dec(160, 2));
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        let out = reject(
            &mut oms,
            cid,
            OmsRejectedRequest::Cancel,
            RejectEffect::OriginalSurvives,
            "bad request",
            None,
        );
        assert_eq!(out.state, Some(OmsOrderState::PendingModify));
        assert_eq!(oms.total_reserved_qty(None, None), dec(160, 2));
    }

    #[test]
    fn p0_place_reject_releases_only_when_definitive_and_no_venue_evidence() {
        let mut oms = UnifiedOms::new();
        for cid in ["a-0001-000000000107", "a-0001-000000000108"] {
            oms.submit_create(
                cid,
                VenueId::ARCUS,
                VenueMarketId(15),
                OmsSide::Buy,
                OmsTimeInForce::Alo,
                false,
                dec(10000, 2),
                dec(100, 2),
                LatencyTrace::new(),
            )
            .unwrap();
        }
        // Unknown effect on a placement keeps the reservation.
        let unknown = reject(
            &mut oms,
            "a-0001-000000000107",
            OmsRejectedRequest::Place,
            RejectEffect::Unknown,
            "?",
            None,
        );
        assert_eq!(unknown.state, Some(OmsOrderState::PendingCreate));
        assert!(unknown.reconcile_required);
        // Definitive refusal releases.
        let definitive = reject(
            &mut oms,
            "a-0001-000000000107",
            OmsRejectedRequest::Place,
            RejectEffect::OriginalSurvives,
            "INVALID_SIGNATURE",
            None,
        );
        assert_eq!(definitive.state, Some(OmsOrderState::Rejected));
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
        // A placement reject contradicted by an OPEN keeps the reservation.
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId("a-0001-000000000108"),
            Some("oid-108"),
            dec(10000, 2),
            dec(100, 2),
        )
        .unwrap();
        let contradicted = reject(
            &mut oms,
            "a-0001-000000000108",
            OmsRejectedRequest::Place,
            RejectEffect::OriginalRemoved,
            "late",
            None,
        );
        assert_eq!(contradicted.state, Some(OmsOrderState::Open));
        assert!(contradicted.reconcile_required);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    }

    #[test]
    fn p0_superseded_by_cancel_without_local_cancel_keeps_reserve() {
        // Venue-side cancel (cancel-all / dead-man switch) superseded our modify.
        let cid = "a-0001-000000000109";
        let mut oms = test_oms_with_open(cid, "oid-109", dec(100, 2));
        modify_to(&mut oms, cid, dec(120, 2));
        let out = oms
            .on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(cid))
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
        assert_eq!(oms.total_reserved_qty(None, None), dec(120, 2));
    }

    #[test]
    fn p0_canceled_with_unapplied_venue_fill_keeps_reserve_until_fill_arrives() {
        let cid = "a-0001-000000000110";
        let mut oms = test_oms_with_open(cid, "oid-110", dec(100, 2));
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
        let out = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(dec(25, 2)))
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::Canceled));
        assert!(out.fill_coverage_pending);
        assert_eq!(out.reserved_qty, dec(25, 2));
        assert_eq!(oms.fill_coverage_pending_count(), 1);
        assert_eq!(oms.active_order_count(), 0);

        // Partial late fill narrows; the rest releases.
        let f1 = oms
            .on_fill(fill("t-110-1", Some(cid), Some("oid-110"), dec(10, 2)))
            .unwrap();
        assert_eq!(f1.state, Some(OmsOrderState::Canceled));
        assert_eq!(oms.total_reserved_qty(None, None), dec(15, 2));
        assert!(!f1.reconcile_required);
        let f2 = oms
            .on_fill(fill("t-110-2", Some(cid), Some("oid-110"), dec(15, 2)))
            .unwrap();
        assert!(!f2.fill_coverage_pending);
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
        assert_eq!(oms.fill_coverage_pending_count(), 0);
        assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(25, 2));
    }

    #[test]
    fn p0_canceled_with_unknown_fill_keeps_remaining_until_confirm_fill_coverage() {
        let cid = "a-0001-000000000111";
        let mut oms = test_oms_with_open(cid, "oid-111", dec(100, 2));
        oms.on_fill(fill("t-111-1", Some(cid), Some("oid-111"), dec(20, 2)))
            .unwrap();
        let out = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::Canceled));
        // Remaining 0.80 could still have filled before the cancel.
        assert_eq!(out.reserved_qty, dec(80, 2));
        // A duplicate terminal without a fill total changes nothing.
        let dup = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
            .unwrap();
        assert_eq!(dup.reserved_qty, dec(80, 2));
        // Confirming a venue total of 0.50 narrows to the 0.30 not yet applied.
        let conf = oms
            .confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(50, 2))
            .unwrap();
        assert_eq!(conf.reserved_qty, dec(30, 2));
        // A stale smaller total is ignored (totals only grow).
        let stale = oms
            .confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(20, 2))
            .unwrap();
        assert_eq!(stale.reserved_qty, dec(30, 2));
        oms.on_fill(fill("t-111-2", Some(cid), Some("oid-111"), dec(30, 2)))
            .unwrap();
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

        // Non-terminal orders cannot be "covered".
        let other = "a-0001-000000000112";
        oms.submit_create(
            other,
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        assert!(matches!(
            oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(other), Decimal::ZERO),
            Err(OmsError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn p0_canceled_zero_fill_releases_and_tolerance_and_late_fill_flags_reconcile() {
        let cid = "a-0001-000000000113";
        let mut oms = test_oms_with_open(cid, "oid-113", dec(100, 2));
        oms.on_fill(fill("t-113-1", Some(cid), Some("oid-113"), dec(30, 2)))
            .unwrap();
        // Venue total within 1e-9 relative of applied fills counts as covered.
        let venue = dec(30, 2) + Decimal::new(1, 12);
        let out = oms
            .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(venue))
            .unwrap();
        assert!(!out.fill_coverage_pending);
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
        // A fill after release still applies and hedges, but demands reconciliation.
        let late = oms
            .on_fill(fill("t-113-2", Some(cid), Some("oid-113"), dec(10, 2)))
            .unwrap();
        assert!(late.hedge_demand.is_some());
        assert!(late.reconcile_required);
        assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(40, 2));
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
        // Negative venue totals are refused.
        assert!(
            oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(-1, 2))
                .is_err()
        );
    }

    #[test]
    fn p0_reconciled_absent_requires_fill_coverage() {
        let cid = "a-0001-000000000114";
        let mut oms = test_oms_with_open(cid, "oid-114", dec(100, 2));
        let out = oms
            .on_reconciled_absent(OmsOrderIdRef::ClientId(cid), dec(100, 2))
            .unwrap();
        assert_eq!(out.state, Some(OmsOrderState::Filled));
        assert_eq!(out.reserved_qty, dec(100, 2));
        oms.on_fill(fill("t-114", Some(cid), Some("oid-114"), dec(100, 2)))
            .unwrap();
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    #[test]
    fn modify_202_receipt_is_accepted_and_keeps_max_reserve() {
        let cid = "a-0001-000000000115";
        let mut oms = test_oms_with_open(cid, "oid-115", dec(100, 2));
        modify_to(&mut oms, cid, dec(140, 2));
        let ack = oms.on_gateway_accepted_202(cid, Some("oid-115")).unwrap();
        assert_eq!(ack.state, Some(OmsOrderState::PendingModify));
        assert_eq!(ack.reserved_qty, dec(140, 2));
        let order = oms.get_by_client_id(cid).unwrap();
        assert!(order.pending_modify.as_ref().unwrap().gateway_ack_seen);
    }

    #[test]
    fn on_exchange_open_on_terminal_order_mutates_nothing() {
        let cid = "a-0001-000000000116";
        let mut oms = UnifiedOms::with_capacities(16, 16);
        oms.submit_create(
            cid,
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.cancel_locally(cid).unwrap();
        let before = oms.get_by_client_id(cid).unwrap().clone();
        assert!(matches!(
            oms.on_exchange_open(
                OmsOrderIdRef::ClientId(cid),
                Some("oid-116"),
                dec(10000, 2),
                dec(100, 2),
            ),
            Err(OmsError::InvalidTransition { .. })
        ));
        assert_eq!(oms.get_by_client_id(cid).unwrap(), &before);
        assert!(oms.get_by_order_id(VenueId::ARCUS, "oid-116").is_none());
        // Same for a 202 on a locally cancelled order.
        assert!(oms.on_gateway_accepted_202(cid, Some("oid-116")).is_err());
        assert!(oms.get_by_order_id(VenueId::ARCUS, "oid-116").is_none());
    }

    #[test]
    fn retired_orders_are_pruned_and_reserved_total_is_incremental() {
        let mut oms = UnifiedOms::with_capacities(1024, 2);
        let mut ids = Vec::new();
        for i in 0..5 {
            let cid = format!("a-0001-0000000002{i:02}");
            let oid = format!("oid-2{i:02}");
            oms.submit_create(
                cid.clone(),
                VenueId::ARCUS,
                VenueMarketId(15),
                if i % 2 == 0 {
                    OmsSide::Buy
                } else {
                    OmsSide::Sell
                },
                OmsTimeInForce::Gtt,
                false,
                dec(10000, 2),
                dec(100, 2),
                LatencyTrace::new(),
            )
            .unwrap();
            oms.on_exchange_open(
                OmsOrderIdRef::ClientId(&cid),
                Some(&oid),
                dec(10000, 2),
                dec(100, 2),
            )
            .unwrap();
            ids.push((cid, oid));
        }
        assert_eq!(oms.total_reserved_qty(None, None), dec(500, 2));
        assert_eq!(
            oms.total_reserved_qty(None, Some(OmsSide::Sell)),
            dec(200, 2)
        );
        assert_eq!(
            oms.total_reserved_qty(Some(VenueMarketId(16)), None),
            Decimal::ZERO
        );
        assert_eq!(oms.active_order_count(), 5);

        for (cid, _) in &ids {
            oms.on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(Decimal::ZERO))
                .unwrap();
        }
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
        assert_eq!(oms.active_order_count(), 0);
        // Only the newest two retired orders remain resolvable.
        assert_eq!(oms.retained_order_count(), 2);
        assert!(oms.get_by_client_id(&ids[0].0).is_none());
        assert!(oms.get_by_order_id(VenueId::ARCUS, &ids[0].1).is_none());
        assert!(oms.get_by_client_id(&ids[4].0).is_some());
        // A duplicate terminal for a retained order is still a no-op.
        let dup = oms
            .on_exchange_canceled(
                OmsOrderIdRef::ClientId(&ids[4].0),
                None,
                Some(Decimal::ZERO),
            )
            .unwrap();
        assert_eq!(dup.state, Some(OmsOrderState::Canceled));
        // A late fill for an evicted order is an orphan fill and is still hedged.
        let orphan = oms
            .on_fill(fill("t-late", None, Some(&ids[0].1), dec(10, 2)))
            .unwrap();
        assert_eq!(orphan.state, None);
        assert!(orphan.hedge_demand.is_some());
    }

    #[test]
    fn terminal_awaiting_coverage_is_not_pruned() {
        let mut oms = UnifiedOms::with_capacities(1024, 0);
        let cid = "a-0001-000000000300";
        oms.submit_create(
            cid,
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Gtt,
            false,
            dec(10000, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId(cid),
            Some("oid-300"),
            dec(10000, 2),
            dec(100, 2),
        )
        .unwrap();
        oms.on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
            .unwrap();
        assert_eq!(oms.retained_order_count(), 1);
        assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
        oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), Decimal::ZERO)
            .unwrap();
        assert_eq!(oms.retained_order_count(), 0);
        assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    }

    /// An unmatched or cross-matched fill never shrinks another order's slot: a venue order id
    /// already bound to order B is never rebound to order A, and a fill naming A's client id
    /// with B's order id is refused without being applied or recorded as seen.
    #[test]
    fn order_id_bound_to_another_order_is_never_rebound_and_cross_fill_is_refused() {
        let a = "a-0001-00000000000a";
        let b = "a-0001-00000000000b";
        let mut oms = test_oms_with_open(a, "oid-a", dec(100, 2));
        oms.submit_create(
            b,
            VenueId::ARCUS,
            VenueMarketId(15),
            OmsSide::Buy,
            OmsTimeInForce::Alo,
            false,
            dec(10000, 2),
            dec(100, 2),
            LatencyTrace::new(),
        )
        .unwrap();
        oms.on_gateway_accepted_202(b, Some("oid-b")).unwrap();
        let reserved_before = oms.total_reserved_qty(None, None);

        // 202 / OPEN naming A's order id for B: refused, index unchanged.
        assert!(matches!(
            oms.on_gateway_accepted_202(b, Some("oid-a")),
            Err(OmsError::OrderIdConflict { .. })
        ));
        assert!(matches!(
            oms.on_exchange_open(
                OmsOrderIdRef::ClientId(b),
                Some("oid-a"),
                dec(10000, 2),
                dec(100, 2)
            ),
            Err(OmsError::OrderIdConflict { .. })
        ));
        assert_eq!(
            oms.get_by_order_id(VenueId::ARCUS, "oid-a")
                .unwrap()
                .client_id,
            a
        );

        // Cross fill: A's client id with B's order id. Refused, nothing applied or recorded.
        let cross = fill("t-x", Some(a), Some("oid-b"), dec(40, 2));
        assert!(matches!(
            oms.on_fill(cross.clone()),
            Err(OmsError::OrderIdConflict { .. })
        ));
        assert_eq!(oms.seen_trade_count(), 0);
        assert_eq!(oms.total_reserved_qty(None, None), reserved_before);
        assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, Decimal::ZERO);
        assert_eq!(oms.get_by_client_id(b).unwrap().filled_qty, Decimal::ZERO);
        assert_eq!(
            oms.get_by_order_id(VenueId::ARCUS, "oid-b")
                .unwrap()
                .client_id,
            b
        );

        // B's own fill still lands on B, and a consistent fill on A still lands on A.
        oms.on_fill(fill("t-b", None, Some("oid-b"), dec(40, 2)))
            .unwrap();
        assert_eq!(oms.get_by_client_id(b).unwrap().filled_qty, dec(40, 2));
        assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, Decimal::ZERO);
        oms.on_fill(fill("t-a", Some(a), Some("oid-a"), dec(30, 2)))
            .unwrap();
        assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, dec(30, 2));
    }
}
