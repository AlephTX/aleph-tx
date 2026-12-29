//! Target-venue public trade ingestion and fail-closed stream-barrier handling for
//! [`LighterQueueOms`].
//!
//! Strictly enforces `[P0-4A-1]`: Lighter public prints feed ONLY target `QueuePriorityMmEngine`
//! signed TFI EWMA and target sweep cooldowns — NEVER `LeadVenueCancelShield` or `empty_sweeps`.

use super::*;
use crate::strategy::queue_priority_mm::FastTradePrint;

impl LighterQueueOms {
    /// Feed a validated Lighter target-venue public trade print into `QueuePriorityMmEngine`
    /// target TFI and sweep protection (never into lead-venue cancel shields).
    ///
    /// Sweep comparison only runs against a fresh, valid, non-crossed target book; `InvalidOrCrossed`
    /// and stale books pass `None` so stale BBOs can never arm false sweep-pull cooldowns.
    pub fn on_target_trade_print(
        &mut self,
        price: f64,
        size: f64,
        is_buy_aggressor: bool,
        recv_ms: u64,
        now_ms: u64,
        target_poll: &TargetBookPoll,
    ) -> bool {
        if !(price.is_finite() && price > 0.0 && size.is_finite() && size > 0.0)
            || recv_ms == 0
            || recv_ms > now_ms.saturating_add(self.max_venue_clock_skew_ms)
            || now_ms.saturating_sub(recv_ms) > self.arm.strategy.max_book_age_ms
        {
            return false;
        }
        let taker_side = if is_buy_aggressor {
            QuoteSide::Bid
        } else {
            QuoteSide::Ask
        };
        let is_fresh_book = |b: &VenueBookUpdate| {
            b.is_valid()
                && b.received_at_ms <= now_ms.saturating_add(self.max_venue_clock_skew_ms)
                && now_ms.saturating_sub(b.received_at_ms) <= self.arm.strategy.max_book_age_ms
        };
        let book_ref = match target_poll {
            TargetBookPoll::InvalidOrCrossed => None,
            TargetBookPoll::Valid(b) => is_fresh_book(b).then_some(b),
            TargetBookPoll::Empty => self.last_target_book.as_ref().filter(|b| is_fresh_book(b)),
        };
        self.engine.on_trade_print(
            FastTradePrint {
                taker_side,
                price,
                size,
                received_at_ms: recv_ms.min(now_ms),
            },
            book_ref,
        );
        self.counters.public_trade_prints += 1;
        true
    }

    /// Fail-closed response to a public trade stream barrier (disconnect, stale timeout, lag, or
    /// protocol error): reset stale TFI EWMA and cancel active **opening** quotes while leaving
    /// reduce-only exits strictly untouched.
    pub fn on_target_trade_stream_barrier(&mut self, now_ms: u64) -> Vec<OmsCommand> {
        self.engine.reset_tfi();
        self.counters.public_trade_barriers += 1;
        let mut cmds = Vec::new();
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let Some((coi, order_index, false)) =
                self.slot_ref(side).active_order_for_cancel(now_ms)
            {
                cmds.push(OmsCommand::CancelOrder {
                    coi,
                    order_index,
                    side,
                    reason: "public_trade_stream_barrier",
                });
            }
        }
        cmds
    }
}
