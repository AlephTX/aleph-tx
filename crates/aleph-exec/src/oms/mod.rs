//! Unified Order Management System (`UnifiedOms`) implementing worst-case exposure conservation.

mod modify_fill;
pub mod types;

#[cfg(test)]
mod tests_core;
#[cfg(test)]
mod tests_p0;

use aleph_domain::{LatencyTrace, VenueId, VenueMarketId};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet, VecDeque};
pub use types::{
    DEFAULT_RETIRED_ORDER_CAPACITY, DEFAULT_TRADE_DEDUP_CAPACITY, HedgeDemand, OmsError,
    OmsEventOutcome, OmsFill, OmsOrder, OmsOrderIdRef, OmsOrderState, OmsRejectedRequest, OmsSide,
    OmsTimeInForce, PendingCancelDetails, PendingFillCoverage, PendingModifyDetails,
};
use types::{FILL_COVERAGE_REL_TOLERANCE, TradeDedup};

#[derive(Debug)]
pub struct UnifiedOms {
    orders: HashMap<String, OmsOrder>,
    order_id_to_client_id: HashMap<(VenueId, String), String>,
    seen_trades: TradeDedup,
    live: HashSet<String>,
    retired: VecDeque<String>,
    retired_capacity: usize,
    reserved_totals: HashMap<(VenueId, VenueMarketId, OmsSide), Decimal>,
}

impl Default for UnifiedOms {
    fn default() -> Self {
        Self::with_capacities(DEFAULT_TRADE_DEDUP_CAPACITY, DEFAULT_RETIRED_ORDER_CAPACITY)
    }
}

pub(super) fn fills_cover(applied: Decimal, venue: Decimal) -> bool {
    venue - applied <= venue.abs() * FILL_COVERAGE_REL_TOLERANCE
}

pub(super) fn fills_exceed(applied: Decimal, venue: Decimal) -> bool {
    applied - venue > venue.abs() * FILL_COVERAGE_REL_TOLERANCE
}

pub(super) fn outcome_from_order(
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

impl UnifiedOms {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_trade_dedup_capacity(capacity: usize) -> Self {
        Self::with_capacities(capacity, DEFAULT_RETIRED_ORDER_CAPACITY)
    }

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

    pub fn active_order_count(&self) -> usize {
        self.live
            .iter()
            .filter(|cid| self.orders.get(*cid).is_some_and(|o| o.state.is_active()))
            .count()
    }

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

    pub fn retained_order_count(&self) -> usize {
        self.orders.len()
    }

    pub fn seen_trade_count(&self) -> usize {
        self.seen_trades.len()
    }

    pub(super) fn settle(&mut self, cid: &str, prev_reserved: Decimal) {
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
            self.live.insert(cid.to_owned());
        }
    }

    fn evict_retired(&mut self) {
        while self.retired.len() > self.retired_capacity {
            let Some(old) = self.retired.pop_front() else {
                break;
            };
            if self.live.contains(&old) {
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

    pub(super) fn reserved_of(&self, cid: &str) -> Decimal {
        self.orders
            .get(cid)
            .map_or(Decimal::ZERO, |o| o.reserved_qty)
    }

    pub(super) fn resolve(&self, id: OmsOrderIdRef<'_>) -> Result<String, OmsError> {
        self.resolve_client_id(id)
            .ok_or_else(|| OmsError::UnknownOrder(format!("{id:?}")))
    }

    pub(super) fn check_order_id_free(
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

    pub(super) fn bind_order_id(
        order: &mut OmsOrder,
        order_id_index: &mut HashMap<(VenueId, String), String>,
        order_id: Option<&str>,
    ) {
        if let Some(oid) = order_id.filter(|s| !s.is_empty()) {
            order.order_id = Some(oid.to_owned());
            order_id_index.insert((order.venue_id, oid.to_owned()), order.client_id.clone());
        }
    }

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
            }
            OmsOrderState::PendingCancel => {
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

    pub(super) fn rest_at_current_size(order: &mut OmsOrder) {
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

    pub(super) fn max_fillable(order: &OmsOrder) -> Decimal {
        match (&order.pending_fill_coverage, &order.pending_modify) {
            (Some(cov), _) => cov.max_fillable_qty,
            (None, Some(pm)) => pm.old_original_qty.max(pm.new_total_qty),
            (None, None) => order.original_qty,
        }
    }

    pub(super) fn enter_venue_terminal(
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

    pub(super) fn apply_fill_coverage(order: &mut OmsOrder) -> bool {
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
}
