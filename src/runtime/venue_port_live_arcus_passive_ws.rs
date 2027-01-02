//! Strictly passive, zero-active-backfill Arcus Private WS order & fill witness.
//!
//! Tracks `orders` and `userFills` events on a single account-scoped (`address`, `account_index`)
//! connection configured with `passive_only = true` (zero outbound `get orders` RPCs, zero REST
//! calls). Any sequence gap, regression, reconnect, or channel loss immediately breaks continuity
//! so stale or partial observations can never masquerade as authoritative terminal proof.

use super::super::classify::{classify_arcus_status, is_arcus_open_status};
use crate::exchanges::arcus::{
    Side as ArcusSide,
    private_ws::{ArcusTimeInForce, ArcusWsFill, ArcusWsOrder, PrivateWsEvent},
};
use crate::runtime::venue_port::{
    OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus,
};
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

#[path = "venue_port_live_arcus_evidence.rs"]
mod evidence;
#[path = "venue_port_live_arcus_passive_witness.rs"]
mod witness;
pub use witness::ArcusPassiveWsWitness;

const MAX_TRACKED_ORDERS: usize = 4_096;
const MAX_TRACKED_FILL_ORDERS: usize = 4_096;
const MAX_FILLS_PER_ORDER: usize = 512;

/// Bound query parameters for a zero-HTTP passive Arcus WS order terminal lookup.
#[derive(Clone, Copy)]
pub struct PassiveOrderQuery<'a> {
    pub req: &'a VenueOrderReq,
    pub expected_order_id: Option<&'a str>,
    pub market_id: u16,
    pub qty: Decimal,
    pub price: Decimal,
    pub submitted_at: Instant,
    pub require_complete_fills: bool,
}

/// Independent local proof metadata attached to a verified passive WS terminal order observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassiveOrderProofMetadata {
    pub account_index: u8,
    pub market_id: u16,
    pub connection_epoch: u64,
    pub continuous_since_ms: u64,
    pub observed_at_ms: u64,
    pub order_seq: Option<u64>,
    pub max_fill_seq: Option<u64>,
    pub trade_count: usize,
}

/// Verified terminal order outcome produced strictly from passive WS frames (zero REST / WS `get`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassiveTerminalWitness {
    pub result: VenueOrderResult,
    pub proof: PassiveOrderProofMetadata,
}

/// Outcome of inspecting the passive Arcus WS witness for a submitted order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassiveTerminalOutcome {
    Terminal(PassiveTerminalWitness),
    Resting {
        exchange_order_id: String,
        observed_at_ms: u64,
    },
    NotReady,
    Discontinuous(&'static str),
}

#[derive(Debug, Clone)]
struct TrackedOrder {
    order: ArcusWsOrder,
    sequence_ambiguous: bool,
    first_observed_instant: Instant,
    last_observed_instant: Instant,
    last_observed_ms: u64,
    terminal_locked: Option<(VenueOrderStatus, Decimal)>,
}

use evidence::{FillCheck, TrackedOrderFills};

struct Submission {
    at: Instant,
    wire: VenueOrderReq,
    oid: Option<String>,
    terminal: Option<(VenueOrderStatus, Decimal)>,
}

/// Pure deterministic state machine validating passive Arcus `orders` + `userFills` frames.
pub(crate) struct ArcusPassiveWsLedger {
    account_address_lower: String,
    account_index: u8,
    connection_epoch: u64,
    orders_snapshot_seen: bool,
    fills_snapshot_seen: bool,
    continuous_since: Option<(u64, Instant)>,
    closed: bool,
    discontinuities: u64,
    conflicts: super::lineage::MarketConflicts,
    orders: HashMap<String, TrackedOrder>,
    order_fifo: VecDeque<String>,
    fills: HashMap<String, TrackedOrderFills>,
    fill_fifo: VecDeque<String>,
    submissions: HashMap<(u16, String), Submission>,
    submitted_fifo: VecDeque<(u16, String)>,
}

impl ArcusPassiveWsLedger {
    pub(crate) fn new(address: &str, account_index: u8) -> Self {
        Self {
            account_address_lower: address.trim().to_ascii_lowercase(),
            account_index,
            connection_epoch: 0,
            orders_snapshot_seen: false,
            fills_snapshot_seen: false,
            continuous_since: None,
            closed: false,
            discontinuities: 0,
            conflicts: Default::default(),
            orders: HashMap::new(),
            order_fifo: VecDeque::new(),
            fills: HashMap::new(),
            fill_fifo: VecDeque::new(),
            submissions: HashMap::new(),
            submitted_fifo: VecDeque::new(),
        }
    }

    pub(crate) fn record_submission(
        &mut self,
        market_id: u16,
        wire: &VenueOrderReq,
        submitted_at: Instant,
    ) -> bool {
        if !self.allows_submission(market_id, wire) {
            return false;
        }
        let key = (market_id, wire.client_order_id.trim().to_owned());
        if self.submissions.len() >= MAX_TRACKED_ORDERS
            && let Some(evicted) = self.submitted_fifo.pop_front()
        {
            self.submissions.remove(&evicted);
        }
        self.submitted_fifo.push_back(key.clone());
        self.submissions.insert(
            key,
            Submission {
                at: submitted_at,
                wire: wire.clone(),
                oid: None,
                terminal: None,
            },
        );
        true
    }

    fn submission(&self, market_id: u16, cid: &str) -> Option<&Submission> {
        self.submissions.get(&(market_id, cid.trim().to_owned()))
    }

    pub(crate) fn recorded_submission(&self, market_id: u16, cid: &str) -> Option<Instant> {
        self.submission(market_id, cid).map(|s| s.at)
    }

    pub(crate) fn is_continuous(&self) -> bool {
        !self.closed && self.continuous_since.is_some()
    }

    pub(crate) fn discontinuities(&self) -> u64 {
        self.discontinuities
    }

    pub(crate) fn mark_closed(&mut self) {
        self.closed = true;
        self.break_continuity();
    }

    fn break_continuity(&mut self) {
        self.orders_snapshot_seen = false;
        self.fills_snapshot_seen = false;
        self.continuous_since = None;
        self.discontinuities = self.discontinuities.saturating_add(1);
    }

    fn maybe_mark_continuous(&mut self, now_ms: u64, now_instant: Instant) {
        if !self.closed
            && self.connection_epoch > 0
            && self.orders_snapshot_seen
            && self.fills_snapshot_seen
            && self.continuous_since.is_none()
        {
            self.continuous_since = Some((now_ms, now_instant));
        }
    }

    pub(crate) fn on_event(&mut self, ev: PrivateWsEvent, now_ms: u64, now_instant: Instant) {
        match ev {
            PrivateWsEvent::Connected { connection_epoch } => {
                self.connection_epoch = connection_epoch;
                self.orders_snapshot_seen = false;
                self.fills_snapshot_seen = false;
                self.continuous_since = None;
            }
            PrivateWsEvent::GracefulReconnect { .. }
            | PrivateWsEvent::StreamLost { .. }
            | PrivateWsEvent::OrdersReconciled { .. }
            | PrivateWsEvent::ReconciliationRequested { .. } => self.break_continuity(),
            PrivateWsEvent::OrdersSnapshot {
                open_orders,
                recent_closed_orders,
                ..
            } => {
                for ord in open_orders.into_iter().chain(recent_closed_orders) {
                    self.ingest_order(ord, now_ms, now_instant);
                }
                self.orders_snapshot_seen = true;
                self.maybe_mark_continuous(now_ms, now_instant);
            }
            PrivateWsEvent::OrderUpdates { orders, .. } => {
                for ord in orders {
                    self.ingest_order(ord, now_ms, now_instant);
                }
            }
            PrivateWsEvent::FillsSnapshot { fills, .. } => {
                for fill in fills {
                    self.ingest_fill_at(fill, now_instant);
                }
                self.fills_snapshot_seen = true;
                self.maybe_mark_continuous(now_ms, now_instant);
            }
            PrivateWsEvent::FillUpdates { fills, .. } => {
                for fill in fills {
                    self.ingest_fill_at(fill, now_instant);
                }
            }
            PrivateWsEvent::PositionsUpdate { .. }
            | PrivateWsEvent::AccountSnapshot(_)
            | PrivateWsEvent::AccountNoActivity { .. } => {}
        }
    }

    fn ingest_order(&mut self, mut ord: ArcusWsOrder, now_ms: u64, now_instant: Instant) {
        let oid = ord.order_id.trim();
        if oid.is_empty() {
            return;
        }
        let key = oid.to_owned();
        let previous = self.orders.get(&key);
        // Dormant, unrelated triggers can carry a placeholder zero size. They
        // are not evidence about a submitted limit order.
        if ord.original_size.is_zero()
            && ord.status.eq_ignore_ascii_case("UNTRIGGERED")
            && previous.is_none()
            && !self.fills.contains_key(oid)
            && ord
                .client_id
                .as_deref()
                .is_none_or(|id| self.submission(ord.market_id, id).is_none())
        {
            return;
        }
        if let Some(prev) = previous {
            // Missing optional fields in a delta cannot erase what we already know.
            ord.client_id = ord.client_id.or_else(|| prev.order.client_id.clone());
            ord.reduce_only = ord.reduce_only.or(prev.order.reduce_only);
            ord.rejection_reason = ord
                .rejection_reason
                .or_else(|| prev.order.rejection_reason.clone());
            ord.created_at = ord.created_at.or(prev.order.created_at);
            if prev.terminal_locked.is_some() {
                ord.updated_at = ord.updated_at.or(prev.order.updated_at);
            }
            ord.time_in_force = ord
                .time_in_force
                .or_else(|| prev.order.time_in_force.clone());
        }
        if let Some(cid) = ord.client_id.as_deref() {
            self.bind_submission(ord.market_id, cid, oid);
        }
        let previous = self.orders.get(&key);
        let terminal = classify_ws_order_terminal(&ord);
        // Arcus emits `updated_at` from the matching engine and `created_at` from the
        // asynchronous persistence layer (+2..11 ms later on mainnet IOC orders), so
        // `created_at > updated_at` is normal. Same-clock invariants (`prev.created_at`
        // immutability, `updated_at` monotonicity, `fill.created_at <= updated_at`) are
        // still enforced in `TrackedOrder::accepts` and `TrackedOrderFills::agrees_with`.
        let invalid = !crate::exchanges::arcus::order_reason_consistent(
            &ord.status,
            ord.cancel_reason.as_deref(),
        ) || !rejection_consistent(&ord, previous)
            || ord.original_size <= Decimal::ZERO
            || ord.remaining_size < Decimal::ZERO
            || ord.remaining_size > ord.original_size
            || previous.is_some_and(|prev| !prev.accepts(&ord, terminal))
            || ord
                .client_id
                .as_deref()
                .and_then(|cid| self.submission(ord.market_id, cid))
                .is_some_and(|s| {
                    !matches_wire(&ord, &s.wire, s.wire.qty, s.wire.limit_price)
                        || s.terminal
                            .zip(terminal)
                            .is_some_and(|(prior, now)| prior != now)
                })
            || self
                .fills
                .get(oid)
                .is_some_and(|fills| !fills.agrees_with(&ord, terminal));
        if invalid {
            tracing::warn!(
                market_id = ord.market_id,
                order_id = %oid,
                client_id = ?ord.client_id,
                status = %ord.status,
                cancel_reason = ?ord.cancel_reason,
                rejection_reason = ?ord.rejection_reason,
                cause = "ws_ingest_order_invalid",
                "arcus_lineage_conflict_recorded"
            );
            self.conflicts
                .record(ord.market_id, oid, ord.client_id.as_deref());
            if let Some(prev) = previous {
                self.conflicts
                    .record(prev.order.market_id, oid, prev.order.client_id.as_deref());
                return;
            }
        }
        if let Some(existing) = self.orders.get_mut(&key) {
            // Replaying a terminal cannot supply a missing original
            // sequence, or change that sequence for a fenced observation.
            existing.sequence_ambiguous |= ord.sequence_number.is_none_or(|seq| seq == 0)
                || (existing.terminal_locked.is_some()
                    && existing.order.sequence_number != ord.sequence_number);
            existing.order = ord;
            existing.last_observed_instant = now_instant;
            existing.last_observed_ms = now_ms;
            existing.terminal_locked = terminal;
            return;
        }
        if self.orders.len() >= MAX_TRACKED_ORDERS
            && let Some(evicted) = self.order_fifo.pop_front()
        {
            self.orders.remove(&evicted);
        }
        self.order_fifo.push_back(key.clone());
        self.orders.insert(
            key,
            TrackedOrder {
                sequence_ambiguous: ord.sequence_number.is_none_or(|seq| seq == 0),
                order: ord,
                first_observed_instant: now_instant,
                last_observed_instant: now_instant,
                last_observed_ms: now_ms,
                terminal_locked: terminal,
            },
        );
    }

    fn ingest_fill_at(&mut self, fill: ArcusWsFill, observed_at: Instant) {
        let oid = fill.order_id.trim();
        if oid.is_empty() {
            return;
        }
        if let Some(cid) = fill.client_id.as_deref() {
            self.bind_submission(fill.market_id, cid, oid);
        }
        if !self.fills.contains_key(oid) {
            if self.fills.len() >= MAX_TRACKED_FILL_ORDERS
                && let Some(evicted) = self.fill_fifo.pop_front()
            {
                self.fills.remove(&evicted);
            }
            self.fill_fifo.push_back(oid.to_owned());
        }
        let entry = self.fills.entry(oid.to_owned()).or_default();
        let tracked = self.orders.get(oid);
        let cid = fill
            .client_id
            .as_deref()
            .or_else(|| tracked.and_then(|t| t.order.client_id.as_deref()));
        let submission = cid.and_then(|id| {
            self.submissions
                .get(&(fill.market_id, id.trim().to_owned()))
        });
        if !entry.ingest(&fill, observed_at)
            || submission.is_some_and(|s| !entry.agrees_with_submission(s))
            || tracked.is_some_and(|t| !entry.agrees_with(&t.order, t.terminal_locked))
        {
            tracing::warn!(
                market_id = fill.market_id,
                order_id = %oid,
                client_id = ?cid,
                trade_id = %fill.trade_id,
                cause = "ws_ingest_fill_mismatch",
                "arcus_lineage_conflict_recorded"
            );
            entry.tainted = true;
            self.conflicts
                .record(fill.market_id, oid, fill.client_id.as_deref());
            if let Some(order) = tracked {
                self.conflicts
                    .record(order.order.market_id, oid, order.order.client_id.as_deref());
            }
        }
    }

    pub(crate) fn lookup_order(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        q: PassiveOrderQuery<'_>,
    ) -> PassiveTerminalOutcome {
        if q.qty <= Decimal::ZERO || q.price <= Decimal::ZERO {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_invalid_intent");
        }
        self.lookup_order_inner(expected_address, expected_account_index, q)
    }

    pub(crate) fn lookup_recorded_order_fast(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        market_id: u16,
        client_order_id: &str,
        expected_order_id: Option<&str>,
        require_complete_fills: bool,
    ) -> PassiveTerminalOutcome {
        let Some(submission) = self.submission(market_id, client_order_id) else {
            return PassiveTerminalOutcome::NotReady;
        };
        let wire = &submission.wire;
        self.lookup_order(
            expected_address,
            expected_account_index,
            PassiveOrderQuery {
                req: wire,
                expected_order_id,
                market_id,
                qty: wire.qty,
                price: wire.limit_price,
                submitted_at: submission.at,
                require_complete_fills,
            },
        )
    }

    fn lookup_order_inner(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        intent: PassiveOrderQuery<'_>,
    ) -> PassiveTerminalOutcome {
        if !expected_address
            .trim()
            .eq_ignore_ascii_case(&self.account_address_lower)
            || expected_account_index != self.account_index
        {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_account_mismatch");
        }
        let Some((continuous_since_ms, continuous_since_instant)) = self.continuous_since else {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_not_continuous");
        };
        if self.closed {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_closed");
        }
        if continuous_since_instant > intent.submitted_at {
            return PassiveTerminalOutcome::Discontinuous(
                "arcus_passive_ws_discontinuous_since_submit",
            );
        }

        let bound = self
            .submission(intent.market_id, &intent.req.client_order_id)
            .and_then(|s| s.oid.as_deref());
        let tracked = if let Some(oid) = intent
            .expected_order_id
            .filter(|s| !s.trim().is_empty())
            .or(bound)
        {
            let Some(t) = self.orders.get(oid) else {
                return PassiveTerminalOutcome::NotReady;
            };
            t
        } else {
            let mut matched = self.orders.values().filter(|t| {
                t.order.client_id.as_deref() == Some(intent.req.client_order_id.as_str())
                    && t.order.market_id == intent.market_id
            });
            let Some(first) = matched.next() else {
                return PassiveTerminalOutcome::NotReady;
            };
            if matched.next().is_some() {
                return PassiveTerminalOutcome::Discontinuous(
                    "arcus_passive_ws_ambiguous_client_id",
                );
            }
            first
        };

        if self
            .fills
            .get(&tracked.order.order_id)
            .is_some_and(|fills| {
                !fills.fits_execution(intent.req, intent.price, intent.submitted_at)
            })
        {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_fills_tainted");
        }
        if self.conflicts.blocks(
            intent.market_id,
            Some(&tracked.order.order_id),
            Some(&intent.req.client_order_id),
        ) {
            return PassiveTerminalOutcome::Discontinuous(super::lineage::CONFLICT);
        }
        if tracked.first_observed_instant < intent.submitted_at {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_predates_submit");
        }
        let ord = &tracked.order;
        let ord_side: ArcusSide = ord.side.into();
        let base_ok = ord.market_id == intent.market_id
            && ord.client_id.as_deref() == Some(intent.req.client_order_id.as_str())
            && intent
                .expected_order_id
                .is_none_or(|oid| ord.order_id == oid)
            && ord.original_size > Decimal::ZERO
            && ord.remaining_size >= Decimal::ZERO
            && ord.remaining_size <= ord.original_size;
        let strict_ok = matches_wire(ord, intent.req, intent.qty, intent.price);
        if !base_ok || !strict_ok {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_intent_mismatch");
        }

        let status_upper = ord.status.to_ascii_uppercase();
        if is_arcus_open_status(&status_upper) {
            return if intent.req.tif == OrderTimeInForce::PostOnly
                && ord.remaining_size > Decimal::ZERO
            {
                PassiveTerminalOutcome::Resting {
                    exchange_order_id: ord.order_id.clone(),
                    observed_at_ms: tracked.last_observed_ms,
                }
            } else {
                PassiveTerminalOutcome::NotReady
            };
        }

        let filled = ord.original_size - ord.remaining_size;
        let Ok(Some((status, include_reason))) =
            classify_arcus_status(&status_upper, ord.original_size, filled)
        else {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_unhandled_status");
        };

        let (avg_fill_price, trade_count, max_fill_seq) =
            match self.resolve_fills_for_order(&ord.order_id, intent.market_id, ord_side, filled) {
                FillCheck::Complete {
                    vwap,
                    trade_count,
                    max_fill_seq,
                } => (vwap, trade_count, max_fill_seq),
                FillCheck::Incomplete {
                    trade_count,
                    max_fill_seq,
                } => {
                    if intent.require_complete_fills {
                        return PassiveTerminalOutcome::NotReady;
                    }
                    (None, trade_count, max_fill_seq)
                }
                FillCheck::Contradiction(reason) => {
                    return PassiveTerminalOutcome::Discontinuous(reason);
                }
            };

        PassiveTerminalOutcome::Terminal(PassiveTerminalWitness {
            result: VenueOrderResult {
                client_order_id: intent.req.client_order_id.clone(),
                exchange_order_id: Some(ord.order_id.clone()),
                status,
                filled_qty: if filled.is_zero() {
                    Decimal::ZERO
                } else {
                    filled
                },
                avg_fill_price,
                reason: include_reason.then(|| ord.status.clone()),
            },
            proof: PassiveOrderProofMetadata {
                account_index: self.account_index,
                market_id: intent.market_id,
                connection_epoch: self.connection_epoch,
                continuous_since_ms,
                observed_at_ms: tracked.last_observed_ms,
                order_seq: ord.sequence_number,
                max_fill_seq,
                trade_count,
            },
        })
    }

    pub(crate) fn lookup_recorded_fill_vwap(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        market_id: u16,
        order_id: &str,
        expected_filled: Decimal,
    ) -> Option<Decimal> {
        if self.closed
            || expected_filled <= Decimal::ZERO
            || order_id.trim().is_empty()
            || !expected_address
                .trim()
                .eq_ignore_ascii_case(&self.account_address_lower)
            || expected_account_index != self.account_index
        {
            return None;
        }
        let (_, continuous_since_instant) = self.continuous_since?;
        let tracked = self.orders.get(order_id)?;
        if tracked.order.market_id != market_id
            || self.conflicts.blocks(
                market_id,
                Some(order_id),
                tracked.order.client_id.as_deref(),
            )
        {
            return None;
        }
        let cid = tracked.order.client_id.as_deref()?;
        let submitted_at = self.recorded_submission(market_id, cid)?;
        if continuous_since_instant > submitted_at || tracked.first_observed_instant < submitted_at
        {
            return None;
        }
        let (_, terminal_filled) = classify_ws_order_terminal(&tracked.order)?;
        if terminal_filled != expected_filled {
            return None;
        }
        match self.resolve_fills_for_order(
            order_id,
            market_id,
            tracked.order.side.into(),
            expected_filled,
        ) {
            FillCheck::Complete { vwap: Some(v), .. } => Some(v),
            _ => None,
        }
    }

    fn resolve_fills_for_order(
        &self,
        order_id: &str,
        market_id: u16,
        expected_side: ArcusSide,
        expected_filled: Decimal,
    ) -> FillCheck {
        match self.fills.get(order_id) {
            Some(entry) => entry.check(market_id, expected_side, expected_filled),
            None => TrackedOrderFills::default().check(market_id, expected_side, expected_filled),
        }
    }
}

impl TrackedOrder {
    fn accepts(&self, next: &ArcusWsOrder, terminal: Option<(VenueOrderStatus, Decimal)>) -> bool {
        let prev = &self.order;
        prev.market_id == next.market_id
            && prev.side == next.side
            && prev.original_size == next.original_size
            && prev.price == next.price
            && prev.created_at.is_none_or(|at| next.created_at == Some(at))
            && prev
                .updated_at
                .zip(next.updated_at)
                .is_none_or(|(a, b)| a <= b)
            && prev.remaining_size >= next.remaining_size
            && prev
                .client_id
                .as_ref()
                .is_none_or(|v| next.client_id.as_ref() == Some(v))
            && prev
                .time_in_force
                .as_ref()
                .is_none_or(|v| next.time_in_force.as_ref() == Some(v))
            && prev.reduce_only.is_none_or(|v| next.reduce_only == Some(v))
            && (self.terminal_locked.is_none() || self.terminal_locked == terminal)
    }
}

fn rejection_consistent(ord: &ArcusWsOrder, previous: Option<&TrackedOrder>) -> bool {
    if !ord.status.eq_ignore_ascii_case("REJECTED") {
        return ord.rejection_reason.is_none();
    }
    // A rejected cancel or modification says nothing about the original order.
    // Preserve legacy snapshots without a reason, never override an open order.
    previous.is_none_or(|prior| {
        prior.order.status.eq_ignore_ascii_case("REJECTED")
            && prior
                .order
                .rejection_reason
                .as_ref()
                .is_none_or(|old| ord.rejection_reason.as_ref() == Some(old))
    }) && ord.remaining_size == ord.original_size
        && rejection_matches_intent(
            ord.rejection_reason.as_deref(),
            ord.time_in_force.as_ref(),
            ord.reduce_only,
        )
}

// A rejection or cancel can arrive before a sparse order is bound to its submitted
// wire. Check the stream's own fields now and the wire again at binding.
fn rejection_matches_intent(
    reason: Option<&str>,
    tif: Option<&ArcusTimeInForce>,
    reduce_only: Option<bool>,
) -> bool {
    crate::exchanges::arcus::arcus_terminal_reason_matches_intent(
        "REJECTED",
        reason,
        tif.map(|v| *v == ArcusTimeInForce::Ioc),
        tif.map(|v| *v == ArcusTimeInForce::Alo),
        reduce_only,
    )
}

fn matches_wire(ord: &ArcusWsOrder, req: &VenueOrderReq, qty: Decimal, price: Decimal) -> bool {
    let expected = match req.tif {
        OrderTimeInForce::PostOnly => ArcusTimeInForce::Alo,
        OrderTimeInForce::Ioc => ArcusTimeInForce::Ioc,
        OrderTimeInForce::Gtc => ArcusTimeInForce::Gtt,
    };
    let side = if req.is_buy {
        ArcusSide::Buy
    } else {
        ArcusSide::Sell
    };
    let is_ioc = Some(req.tif == OrderTimeInForce::Ioc);
    let is_post_only = Some(req.tif == OrderTimeInForce::PostOnly);
    ArcusSide::from(ord.side) == side
        && crate::exchanges::arcus::arcus_terminal_reason_matches_intent(
            &ord.status,
            ord.cancel_reason.as_deref(),
            is_ioc,
            is_post_only,
            Some(req.reduce_only),
        )
        && rejection_matches_intent(
            ord.rejection_reason.as_deref(),
            Some(&expected),
            Some(req.reduce_only),
        )
        && ord.original_size == qty
        && ord.price == price
        && ord
            .time_in_force
            .as_ref()
            .is_none_or(|tif| *tif == expected)
        && ord
            .reduce_only
            .is_none_or(|reduce| reduce == req.reduce_only)
}

fn classify_ws_order_terminal(ord: &ArcusWsOrder) -> Option<(VenueOrderStatus, Decimal)> {
    if !crate::exchanges::arcus::order_reason_consistent(&ord.status, ord.cancel_reason.as_deref())
        || ord.original_size <= Decimal::ZERO
        || ord.remaining_size < Decimal::ZERO
        || ord.remaining_size > ord.original_size
    {
        return None;
    }
    let filled = ord.original_size - ord.remaining_size;
    let status_upper = ord.status.to_ascii_uppercase();
    let (status, _) = classify_arcus_status(&status_upper, ord.original_size, filled).ok()??;
    Some((status, filled))
}

#[cfg(test)]
#[path = "venue_port_live_arcus_passive_ws_tests.rs"]
mod tests;
