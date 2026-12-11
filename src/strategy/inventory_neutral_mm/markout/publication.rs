use super::super::market_state;
use super::MarkoutTracker;
use crate::config::InventoryNeutralMMConfig;
use crate::shm_reader::{NUM_EXCHANGES, ShmBboMessage};
use std::time::Duration;
use tokio::time::Instant;

/// Track first evidence for each source version on this venue. Re-reading a
/// cached book after a wall-clock correction cannot advance its monotonic age.
#[derive(Clone, Copy, Default)]
pub(super) struct Publication {
    seen: (u64, u64),
    at: Option<Instant>,
    source: Option<(u64, Instant)>,
    receipt: Option<(u64, Instant)>,
}

impl Publication {
    fn observe(&mut self, book: &ShmBboMessage, wall_ns: u64, now: Instant) {
        let source = book.timestamp_ns;
        let receipt = book.feeder_receipt_ns();
        if self.seen == (source, receipt) {
            return;
        }
        // Empty and crossed books cannot publish a fair price or advance its
        // clocks. Both pricing branches independently require a valid book.
        if !market_state::valid_two_sided_book(book) {
            return;
        }
        self.seen = (source, receipt);
        self.at = None;
        if receipt != 0 && source > receipt {
            return;
        }
        let project = |stamp, previous: Option<(u64, Instant)>| {
            if stamp == 0 || stamp > wall_ns || previous.is_some_and(|(last, _)| stamp < last) {
                return None;
            }
            if let Some((last, at)) = previous
                && stamp == last
            {
                return Some(at);
            }
            now.checked_sub(Duration::from_nanos(wall_ns - stamp))
        };
        let Some(source_at) = project(source, self.source) else {
            return;
        };
        // A legacy slot has no receipt stamp. Its source clock and first read
        // still bound the window. A previously stamped slot cannot downgrade.
        let at = if receipt == 0 && self.receipt.is_none() {
            source_at
        } else {
            let Some(receipt_at) = project(receipt, self.receipt) else {
                return;
            };
            self.receipt = Some((receipt, receipt_at));
            source_at.min(receipt_at)
        };
        self.source = Some((source, source_at));
        self.at = Some(at);
    }
}

impl MarkoutTracker {
    pub(in crate::strategy::inventory_neutral_mm) fn book_observation(
        &mut self,
        config: &InventoryNeutralMMConfig,
        exchanges: &[(u8, ShmBboMessage); NUM_EXCHANGES],
        local: &ShmBboMessage,
        external: Option<(f64, u16)>,
        wall_ns: u64,
        now: Instant,
    ) -> Option<(f64, Instant)> {
        self.observe_publications(exchanges, config.exchange_id, local, wall_ns, now);
        if let Some((price, venues)) = external {
            return Some((price, self.external_publication_at(venues)?));
        }
        if !config
            .local_toxicity
            .is_some_and(|tox| tox.enable_local_markout)
            || market_state::is_stale_bbo(local.timestamp_ns, wall_ns, config.local_staleness_ms)
        {
            return None;
        }
        market_state::local_touch_micro_price(local, 2.0)
            .zip(self.publication_at(config.exchange_id))
    }

    fn observe_publications(
        &mut self,
        exchanges: &[(u8, ShmBboMessage); NUM_EXCHANGES],
        local_id: u8,
        local: &ShmBboMessage,
        wall_ns: u64,
        now: Instant,
    ) {
        for (id, book) in exchanges {
            if *id != 0
                && *id != local_id
                && let Some(slot) = self.publications.get_mut(*id as usize)
            {
                slot.observe(book, wall_ns, now);
            }
        }
        if let Some(slot) = self.publications.get_mut(local_id as usize) {
            slot.observe(local, wall_ns, now);
        }
    }

    fn publication_at(&self, id: u8) -> Option<Instant> {
        self.publications.get(id as usize)?.at
    }

    /// Every book used by the external median must have crossed the target.
    fn external_publication_at(&self, mut venues: u16) -> Option<Instant> {
        let mut oldest = None;
        while venues != 0 {
            let id = venues.trailing_zeros() as u8;
            venues &= venues - 1;
            let at = self.publication_at(id)?;
            oldest = Some(oldest.map_or(at, |prior: Instant| prior.min(at)));
        }
        oldest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_rewind_cannot_move_a_cached_source_clock_forward() {
        let mut clock = Publication::default();
        let mut book = ShmBboMessage {
            timestamp_ns: 500,
            bid_price: 99.0,
            ask_price: 101.0,
            ..Default::default()
        };
        book.set_feeder_receipt_ns(520);
        let first = Instant::now();
        clock.observe(&book, 600, first);
        let at = first - Duration::from_nanos(100);
        assert_eq!(clock.at, Some(at));
        let later = first + Duration::from_secs(1);
        clock.observe(&book, 550, later);
        assert_eq!(clock.at, Some(at));
        book.set_feeder_receipt_ns(540);
        clock.observe(&book, 550, later);
        assert_eq!(clock.at, Some(at));
    }
}
