//! Authoritative REST terminal settlement for [`OrderTracker`] when WebSocket
//! private fill/cancel events are absent (e.g., Lighter Core REST polling).

use super::{OrderLifecycle, OrderSide, OrderTracker, POS_SCALE, scale_pos};
use std::sync::atomic::Ordering;
use tokio::time::Instant;

impl OrderTracker {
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
        if let Some(mut order) = state.active_orders.remove(&client_order_id) {
            if order.lifecycle.has_pending_exposure() {
                let remaining_scaled = scale_pos(order.remaining_size());
                match order.side {
                    OrderSide::Buy => {
                        self.pending_buy_exposure
                            .fetch_sub(remaining_scaled, Ordering::AcqRel);
                    }
                    OrderSide::Sell => {
                        self.pending_sell_exposure
                            .fetch_sub(remaining_scaled, Ordering::AcqRel);
                    }
                }
            }
            order.filled_size = filled_qty
                .clamp(0.0, order.original_size)
                .max(order.filled_size);
            order.lifecycle = if order.filled_size > 1e-12 {
                OrderLifecycle::Filled
            } else {
                OrderLifecycle::Canceled
            };
            order.submission_uncertain = false;
            order.last_update = Instant::now();
            state.completed_orders.insert(client_order_id, order);
        }
        state.late_fill_orders.remove(&client_order_id);
        self.confirmed_position
            .store(scale_pos(authoritative_position), Ordering::Release);
        true
    }
}
