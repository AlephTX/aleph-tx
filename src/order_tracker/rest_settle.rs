//! Authoritative REST terminal settlement for [`OrderTracker`] when WebSocket
//! private fill/cancel events are absent (e.g., Lighter Core REST polling).

use super::{
    FILL_COMPLETION_EPS, OrderLifecycle, OrderSide, OrderTracker, POS_SCALE, TrackedOrder,
    scale_pos,
};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use tokio::time::Instant;

impl TrackedOrder {
    #[inline]
    pub fn pending_exposure(&self) -> f64 {
        if !self.lifecycle.has_pending_exposure() {
            return 0.0;
        }
        self.side.sign() * self.remaining_size()
    }

    pub(super) fn observed_fill_qty(&self) -> f64 {
        self.fills.iter().map(|(_, qty, _)| qty).sum()
    }

    pub fn average_fill_price(&self) -> Option<f64> {
        if self.filled_size < 1e-12 || (self.observed_fill_qty() - self.filled_size).abs() > 1e-12 {
            return None;
        }
        let total_value: f64 = self.fills.iter().map(|(_, qty, px)| qty * px).sum();
        Some(total_value / self.filled_size)
    }
}

impl OrderTracker {
    /// Orders registered before local dispatch, including completed orders with a late fill
    /// that still requires recovery. Private account events alone can describe foreign orders.
    pub(crate) fn locally_tracked_recovery_cois(&self) -> BTreeSet<i64> {
        let state = self.state.read();
        state
            .active_orders
            .values()
            .chain(
                state
                    .late_fill_orders
                    .iter()
                    .filter_map(|coi| state.completed_orders.get(coi)),
            )
            .filter(|order| order.locally_registered)
            .map(|order| order.client_order_id)
            .collect()
    }

    pub(crate) fn recovery_cois(&self) -> BTreeSet<i64> {
        let state = self.state.read();
        state
            .active_orders
            .keys()
            .chain(state.late_fill_orders.iter())
            .copied()
            .collect()
    }

    /// Settle a tracked order using authoritative REST terminal state and
    /// position watermark evidence, releasing any remaining pending exposure and
    /// updating `confirmed_position` atomically under the tracker write lock.
    pub fn confirm_rest_order_terminal(
        &self,
        client_order_id: i64,
        filled_qty: f64,
        authoritative_position: f64,
    ) -> bool {
        if client_order_id == 0
            || !filled_qty.is_finite()
            || filled_qty < 0.0
            || !authoritative_position.is_finite()
            || authoritative_position.abs() * POS_SCALE >= i64::MAX as f64
        {
            return false;
        }
        let _events = self.event_processing.lock();
        let mut state = self.state.write();
        if state.late_fill_orders.contains(&client_order_id) {
            return false;
        }
        let Some(order) = state.active_orders.get(&client_order_id) else {
            if let Some(completed) = state.completed_orders.get_mut(&client_order_id)
                && (completed.filled_size - filled_qty).abs() <= FILL_COMPLETION_EPS
            {
                completed.rest_terminal = true;
                return true;
            }
            self.require_reconciliation();
            return false;
        };
        if filled_qty > order.original_size + FILL_COMPLETION_EPS
            || filled_qty + FILL_COMPLETION_EPS < order.filled_size
        {
            self.require_reconciliation();
            return false;
        }
        let current = self.confirmed_position.load(Ordering::Acquire);
        let after = scale_pos(authoritative_position);
        let missing = scale_pos(order.side.sign() * (filled_qty - order.filled_size));
        // An intervening trade can make an otherwise valid single-order REST snapshot stale.
        if current != after
            && current
                .checked_add(missing)
                .is_none_or(|p| p.abs_diff(after) > 1)
        {
            self.require_reconciliation();
            return false;
        }
        let mut order = state
            .active_orders
            .remove(&client_order_id)
            .expect("checked under write lock");
        if order.lifecycle.has_pending_exposure() {
            let remaining_scaled = scale_pos(order.remaining_size());
            match order.side {
                OrderSide::Buy => self
                    .pending_buy_exposure
                    .fetch_sub(remaining_scaled, Ordering::AcqRel),
                OrderSide::Sell => self
                    .pending_sell_exposure
                    .fetch_sub(remaining_scaled, Ordering::AcqRel),
            };
        }
        order.filled_size = filled_qty.clamp(
            order.filled_size,
            order.original_size.max(order.filled_size),
        );
        order.lifecycle = if order.filled_size > 1e-12 {
            OrderLifecycle::Filled
        } else {
            OrderLifecycle::Canceled
        };
        order.rest_terminal = true;
        order.submission_uncertain = false;
        order.last_update = Instant::now();
        state.completed_orders.insert(client_order_id, order);
        self.confirmed_position.store(after, Ordering::Release);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{OrderFilledV2Params, ShmPrivateEventV2};

    fn fill(coi: i64, sequence: u64, qty: f64, fee: f64) -> ShmPrivateEventV2 {
        ShmPrivateEventV2::order_filled_with(OrderFilledV2Params {
            sequence,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 0,
            client_order_id: coi,
            order_index: 0,
            fill_price: 100.0,
            fill_size: qty,
            remaining_size: 0.0,
            fee_paid: fee,
            is_ask: false,
            timestamp_ns: 0,
            trade_id: sequence,
        })
    }

    #[test]
    fn repeated_rest_proof_preserves_newer_position_and_late_ws_adds_only_cash_and_fees() {
        let tracker = OrderTracker::new();
        assert!(tracker.start_tracking(1, OrderSide::Buy, 100.0, 1.0));
        assert!(tracker.confirm_rest_order_terminal(1, 0.4, 0.4));
        assert!(
            tracker.state.read().completed_orders[&1]
                .average_fill_price()
                .is_none()
        );
        assert!(tracker.start_tracking(2, OrderSide::Buy, 100.0, 0.1));
        tracker.apply_event(&fill(2, 1, 0.1, 0.01)).unwrap();
        assert!(tracker.confirm_rest_order_terminal(1, 0.4, 0.4));
        assert_eq!(tracker.confirmed_position(), 0.5);
        let delayed = fill(1, 2, 0.4, 0.04);
        tracker.apply_event(&delayed).unwrap();
        tracker.apply_event(&delayed).unwrap();
        assert_eq!(tracker.confirmed_position(), 0.5);
        assert_eq!(tracker.total_fill_stats(), (2, 0.05));
        assert_eq!(tracker.trade_cash_flow(), -50.05);
        assert_eq!(
            tracker.state.read().completed_orders[&1].average_fill_price(),
            Some(100.0)
        );
        tracker.apply_event(&fill(1, 3, 0.1, 0.01)).unwrap();
        assert!(tracker.needs_reconciliation());
        assert_eq!(tracker.confirmed_position(), 0.5);
    }

    #[test]
    fn contradictory_or_untracked_rest_proof_preserves_risk() {
        let tracker = OrderTracker::new();
        tracker.force_sync_position(0.2);
        assert!(tracker.start_tracking(11, OrderSide::Buy, 100.0, 1.0));
        tracker.apply_event(&fill(11, 1, 0.3, 0.0)).unwrap();
        for (id, qty) in [(11, 0.2), (11, 2.0), (123, 0.0), (11, 0.4)] {
            assert!(!tracker.confirm_rest_order_terminal(id, qty, 0.0));
            assert_eq!(tracker.active_order_count(), 1);
            assert_eq!(tracker.net_pending_exposure(), 0.7);
            assert_eq!(tracker.confirmed_position(), 0.5);
        }
        assert!(tracker.needs_reconciliation());
    }
}
