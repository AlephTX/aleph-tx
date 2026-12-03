//! Generic [`VenueGateway<C: Clock>`] trait and deterministic [`SimVenueGateway<C>`] for
//! replay and DST fault-injection testing.

use crate::oms::{OmsFill, OmsSide, OmsTimeInForce};
use aleph_domain::{Clock, MonotonicNs, RejectEffect, VenueId, VenueMarketId, VirtualClock};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderSubmitRequest {
    pub client_id: String,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub time_in_force: OmsTimeInForce,
    pub reduce_only: bool,
    pub price: Decimal,
    pub qty: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderSubmitAck {
    pub client_id: String,
    pub order_id: String,
    pub ack_mono_ns: MonotonicNs,
    pub ack_unix_ns: u64,
    pub fills: Vec<OmsFill>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelAck {
    pub client_id: String,
    pub order_id: Option<String>,
    pub cancel_mono_ns: MonotonicNs,
    pub venue_filled_qty: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRestingOrder {
    pub client_id: String,
    pub order_id: String,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub price: Decimal,
    pub original_qty: Decimal,
    pub filled_qty: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileSnapshot {
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub observed_unix_ns: u64,
    pub open_orders: Vec<SimRestingOrder>,
    pub fill_watermark_unix_ns: u64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GatewayError {
    #[error("gateway rejected request ({effect:?}): {reason}")]
    Rejected {
        effect: RejectEffect,
        reason: String,
    },
    #[error("gateway rate limited (retry_after_ms={retry_after_ms})")]
    RateLimited { retry_after_ms: u64 },
    #[error("gateway submission outcome uncertain; reconcile before release")]
    UncertainTimeout,
    #[error("order not found: {0}")]
    OrderNotFound(String),
}

/// Venue-agnostic synchronous/deterministic execution gateway interface parameterized over [`Clock`].
pub trait VenueGateway<C: Clock> {
    fn venue_id(&self) -> VenueId;
    fn clock(&self) -> &C;

    fn submit_quote(&mut self, req: &OrderSubmitRequest) -> Result<OrderSubmitAck, GatewayError>;

    fn cancel_order(
        &mut self,
        market_id: VenueMarketId,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<CancelAck, GatewayError>;

    fn reconcile_open_orders(
        &mut self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError>;
}

/// Fault-injection hook for [`SimVenueGateway`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SimFaultHook {
    #[default]
    None,
    RejectSubmit {
        effect: RejectEffect,
        reason: String,
    },
    RateLimited {
        retry_after_ms: u64,
    },
    UncertainTimeout,
    CancelReject {
        effect: RejectEffect,
        reason: String,
    },
}

/// Deterministic simulated venue gateway with configurable latencies, fills, and fault injection.
#[derive(Debug)]
pub struct SimVenueGateway<C: Clock> {
    venue_id: VenueId,
    clock: C,
    next_order_seq: u64,
    next_trade_seq: u64,
    ack_delay_ms: u64,
    cancel_delay_ms: u64,
    fault_hook: SimFaultHook,
    open_orders: BTreeMap<String, SimRestingOrder>,
    fill_history: Vec<OmsFill>,
}

impl SimVenueGateway<VirtualClock> {
    pub fn with_virtual_clock(venue_id: VenueId, initial_unix_ms: u64) -> Self {
        Self::new(venue_id, VirtualClock::new(initial_unix_ms))
    }

    /// Advance the underlying [`VirtualClock`] by `delay_ms` during simulated venue roundtrips.
    pub fn advance_virtual_ms(&self, delay_ms: u64) {
        self.clock.advance_ms(delay_ms);
    }
}

impl<C: Clock> SimVenueGateway<C> {
    pub fn new(venue_id: VenueId, clock: C) -> Self {
        Self {
            venue_id,
            clock,
            next_order_seq: 1,
            next_trade_seq: 1,
            ack_delay_ms: 0,
            cancel_delay_ms: 0,
            fault_hook: SimFaultHook::None,
            open_orders: BTreeMap::new(),
            fill_history: Vec::new(),
        }
    }

    pub fn set_ack_delay_ms(&mut self, delay_ms: u64) {
        self.ack_delay_ms = delay_ms;
    }

    pub fn set_cancel_delay_ms(&mut self, delay_ms: u64) {
        self.cancel_delay_ms = delay_ms;
    }

    pub fn set_fault_hook(&mut self, hook: SimFaultHook) {
        self.fault_hook = hook;
    }

    pub fn open_order_count(&self) -> usize {
        self.open_orders.len()
    }

    pub fn fill_history(&self) -> &[OmsFill] {
        &self.fill_history
    }

    /// Deterministically fill a resting simulated order by `fill_qty` at `fill_price`.
    pub fn simulate_fill(
        &mut self,
        client_id: &str,
        fill_qty: Decimal,
        fill_price: Decimal,
    ) -> Result<OmsFill, GatewayError> {
        let Some(order) = self.open_orders.get_mut(client_id) else {
            return Err(GatewayError::OrderNotFound(client_id.to_owned()));
        };
        let remaining = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
        let applied = fill_qty.min(remaining);
        order.filled_qty += applied;
        let trade_seq = self.next_trade_seq;
        self.next_trade_seq += 1;

        let fill = OmsFill {
            trade_id: format!("sim-trade-{trade_seq}"),
            order_id: Some(order.order_id.clone()),
            client_id: Some(order.client_id.clone()),
            venue_id: self.venue_id,
            market_id: order.market_id,
            side: order.side,
            fill_qty: applied,
            fill_price,
            fee: Decimal::ZERO,
            timestamp_ns: self.clock.now_unix_ns(),
        };
        self.fill_history.push(fill.clone());
        if order.filled_qty >= order.original_qty {
            self.open_orders.remove(client_id);
        }
        Ok(fill)
    }
}

impl SimVenueGateway<VirtualClock> {
    fn maybe_advance(&self, ms: u64) {
        if ms > 0 {
            self.clock.advance_ms(ms);
        }
    }
}

impl VenueGateway<VirtualClock> for SimVenueGateway<VirtualClock> {
    fn venue_id(&self) -> VenueId {
        self.venue_id
    }

    fn clock(&self) -> &VirtualClock {
        &self.clock
    }

    fn submit_quote(&mut self, req: &OrderSubmitRequest) -> Result<OrderSubmitAck, GatewayError> {
        self.maybe_advance(self.ack_delay_ms);
        let oid = format!("sim-oid-{}", self.next_order_seq);
        let resting = SimRestingOrder {
            client_id: req.client_id.clone(),
            order_id: oid.clone(),
            market_id: req.market_id,
            side: req.side,
            price: req.price,
            original_qty: req.qty,
            filled_qty: Decimal::ZERO,
        };
        match &self.fault_hook {
            SimFaultHook::RejectSubmit { effect, reason } => {
                return Err(GatewayError::Rejected {
                    effect: *effect,
                    reason: reason.clone(),
                });
            }
            SimFaultHook::RateLimited { retry_after_ms } => {
                return Err(GatewayError::RateLimited {
                    retry_after_ms: *retry_after_ms,
                });
            }
            SimFaultHook::UncertainTimeout => {
                // Simulate venue acceptance prior to lost client ACK so reconcile must recover it.
                if req.time_in_force == OmsTimeInForce::Alo
                    || req.time_in_force == OmsTimeInForce::Gtt
                {
                    self.next_order_seq += 1;
                    self.open_orders.insert(req.client_id.clone(), resting);
                }
                return Err(GatewayError::UncertainTimeout);
            }
            SimFaultHook::None | SimFaultHook::CancelReject { .. } => {}
        }

        self.next_order_seq += 1;
        let mut fills = Vec::new();
        if req.time_in_force == OmsTimeInForce::Ioc || req.time_in_force == OmsTimeInForce::Fok {
            let trade_seq = self.next_trade_seq;
            self.next_trade_seq += 1;
            let fill = OmsFill {
                trade_id: format!("sim-trade-{trade_seq}"),
                order_id: Some(oid.clone()),
                client_id: Some(req.client_id.clone()),
                venue_id: self.venue_id,
                market_id: req.market_id,
                side: req.side,
                fill_qty: req.qty,
                fill_price: req.price,
                fee: Decimal::ZERO,
                timestamp_ns: self.clock.now_unix_ns(),
            };
            self.fill_history.push(fill.clone());
            fills.push(fill);
        } else {
            self.open_orders.insert(req.client_id.clone(), resting);
        }

        Ok(OrderSubmitAck {
            client_id: req.client_id.clone(),
            order_id: oid,
            ack_mono_ns: self.clock.now_monotonic_ns(),
            ack_unix_ns: self.clock.now_unix_ns(),
            fills,
        })
    }

    fn cancel_order(
        &mut self,
        _market_id: VenueMarketId,
        client_id: &str,
        _order_id: Option<&str>,
    ) -> Result<CancelAck, GatewayError> {
        self.maybe_advance(self.cancel_delay_ms);
        if let SimFaultHook::CancelReject { effect, reason } = &self.fault_hook {
            return Err(GatewayError::Rejected {
                effect: *effect,
                reason: reason.clone(),
            });
        }
        let Some(removed) = self.open_orders.remove(client_id) else {
            return Err(GatewayError::OrderNotFound(client_id.to_owned()));
        };
        Ok(CancelAck {
            client_id: client_id.to_owned(),
            order_id: Some(removed.order_id),
            cancel_mono_ns: self.clock.now_monotonic_ns(),
            venue_filled_qty: removed.filled_qty,
        })
    }

    fn reconcile_open_orders(
        &mut self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let open_orders = self
            .open_orders
            .values()
            .filter(|o| o.market_id == market_id)
            .cloned()
            .collect();
        Ok(ReconcileSnapshot {
            venue_id: self.venue_id,
            market_id,
            observed_unix_ns: self.clock.now_unix_ns(),
            open_orders,
            fill_watermark_unix_ns: self.clock.now_unix_ns(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_gateway_handles_submit_fill_cancel_delay_and_fault_hooks() {
        let mut gw = SimVenueGateway::with_virtual_clock(VenueId::ARCUS, 1_700_000_000_000);
        gw.set_ack_delay_ms(5);
        gw.set_cancel_delay_ms(3);

        let req = OrderSubmitRequest {
            client_id: "a-0001-000000000001".into(),
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: Decimal::new(10_000, 2),
            qty: Decimal::new(10, 0),
        };
        let ack = gw.submit_quote(&req).unwrap();
        assert_eq!(ack.ack_unix_ns, 1_700_000_000_005 * 1_000_000);
        assert_eq!(gw.open_order_count(), 1);

        let fill = gw
            .simulate_fill("a-0001-000000000001", Decimal::new(4, 0), req.price)
            .unwrap();
        assert_eq!(fill.fill_qty, Decimal::new(4, 0));

        let snap = gw.reconcile_open_orders(VenueMarketId(15)).unwrap();
        assert_eq!(snap.open_orders.len(), 1);
        assert_eq!(snap.open_orders[0].filled_qty, Decimal::new(4, 0));

        let cancel = gw
            .cancel_order(
                VenueMarketId(15),
                "a-0001-000000000001",
                Some(&ack.order_id),
            )
            .unwrap();
        assert_eq!(cancel.venue_filled_qty, Decimal::new(4, 0));
        assert_eq!(gw.clock().now_unix_ms(), 1_700_000_000_008);
        assert_eq!(gw.open_order_count(), 0);

        gw.set_fault_hook(SimFaultHook::RateLimited { retry_after_ms: 50 });
        assert_eq!(
            gw.submit_quote(&req),
            Err(GatewayError::RateLimited { retry_after_ms: 50 })
        );
    }
}
