use super::{ArcusMakerOms, FILL_QTY_REL_TOLERANCE, TrackedMakerOrder};

impl TrackedMakerOrder {
    pub(crate) fn terminal_quantity_conflicts(&self, status: &str, reported: Option<f64>) -> bool {
        let tolerance = self.original_qty * FILL_QTY_REL_TOLERANCE;
        status.eq_ignore_ascii_case("filled")
            && reported
                .is_some_and(|qty| qty.is_finite() && (qty - self.original_qty).abs() > tolerance)
    }

    /// A confirmed FILLED status requires full coverage. Other terminal observations
    /// ratchet known fill quantities upward. When fills are left unapplied, the order is scheduled for REST reconciliation (`now_ms == 0`
    /// means immediately) unless a fills-lag retry is already scheduled.
    pub(super) fn record_venue_terminal(
        &mut self,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) {
        let reported = match venue_filled_qty {
            Some(qty) if qty.is_finite() => qty.clamp(0.0, self.original_qty),
            _ if status.eq_ignore_ascii_case("filled") => self.original_qty,
            _ => 0.0,
        };
        self.was_ever_open = true;
        self.terminal_status = Some(status.to_ascii_lowercase());
        self.venue_filled_qty = self.venue_filled_qty.max(reported);
        if self.has_unapplied_venue_fill() {
            self.venue_filled_at_ms =
                Some(self.venue_filled_at_ms.map_or(now_ms, |p| p.min(now_ms)));
            if now_ms == 0 && self.unapplied_fill_attempts == 0 {
                self.next_reconcile_at_ms = 0;
            }
        }
    }
}

impl ArcusMakerOms {
    pub(super) fn record_terminal(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) -> bool {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return false;
        };
        if ord.terminal_quantity_conflicts(status, venue_filled_qty) {
            self.mark_reconcile_conflict(order_seq);
            return false;
        }
        ord.record_venue_terminal(status, venue_filled_qty, now_ms);
        if venue_filled_qty.is_some_and(f64::is_finite) || status.eq_ignore_ascii_case("filled") {
            self.fill_total_known.insert(order_seq);
        }
        true
    }
}
