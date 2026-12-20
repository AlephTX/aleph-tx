//! Per-feed read outcomes. No shared-memory changes or per-read heap allocations.

use super::{FastPriceLevels, MAX_DEPTH_BBO_SKEW_NS};
use crate::shm_depth_reader::ShmDepthSnapshot;
use crate::shm_reader::ShmBboMessage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DepthOutcome {
    Valid,
    Detached,
    Unreadable,
    Identity,
    ZeroTime,
    Skew,
    Ladder,
    TouchPrice,
    TouchSize,
    Decimal,
}

/// Single-writer counters indexed by exchange within one symbol reader. Never
/// infer the number of fills, valid decisions or unique venue messages from them.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BookReadStats {
    pub(crate) l2: u64,
    pub(crate) failed: u64,
    pub(crate) peer_skipped: u64,
    pub(crate) detached: u64,
    pub(crate) unreadable: u64,
    pub(crate) identity: u64,
    pub(crate) zero_time: u64,
    pub(crate) skew: u64,
    pub(crate) ladder: u64,
    pub(crate) touch_price: u64,
    pub(crate) touch_size: u64,
    pub(crate) decimal: u64,
    pub(crate) bbo_frames_seen: u64,
    last_bbo: Option<(u32, u64)>,
    reported: u64,
}

impl BookReadStats {
    #[inline(always)]
    pub(super) fn observe(&mut self, msg: &ShmBboMessage, outcome: DepthOutcome) {
        // Consecutive polls of one publication count once, even when the depth
        // slot has changed. A seqlock reset cannot prove global uniqueness.
        let frame = (msg.seqlock, msg.timestamp_ns);
        if self.last_bbo != Some(frame) {
            self.bbo_frames_seen += 1;
            self.last_bbo = Some(frame);
        }
        let bucket = match outcome {
            DepthOutcome::Valid => &mut self.l2,
            DepthOutcome::Detached => &mut self.detached,
            DepthOutcome::Unreadable => &mut self.unreadable,
            DepthOutcome::Identity => &mut self.identity,
            DepthOutcome::ZeroTime => &mut self.zero_time,
            DepthOutcome::Skew => &mut self.skew,
            DepthOutcome::Ladder => &mut self.ladder,
            DepthOutcome::TouchPrice => &mut self.touch_price,
            DepthOutcome::TouchSize => &mut self.touch_size,
            DepthOutcome::Decimal => &mut self.decimal,
        };
        *bucket += 1;
    }

    pub(super) fn l1(&self) -> u64 {
        self.detached
            + self.unreadable
            + self.identity
            + self.zero_time
            + self.skew
            + self.ladder
            + self.touch_price
            + self.touch_size
            + self.decimal
    }

    pub(super) fn emit_if_changed(&mut self, symbol_id: u16, exchange_id: usize, reader: u64) {
        let l1 = self.l1();
        let failed = self.failed + self.peer_skipped;
        let reads = self.l2 + l1 + failed;
        if self.reported == reads {
            return;
        }
        self.reported = reads;
        tracing::info!(
            reader,
            symbol_id,
            exchange_id,
            reads,
            l2 = self.l2,
            l1,
            failed,
            peer_skipped = self.peer_skipped,
            bbo_frames_seen = self.bbo_frames_seen,
            detached = self.detached,
            unreadable = self.unreadable,
            identity = self.identity,
            zero_time = self.zero_time,
            skew = self.skew,
            ladder = self.ladder,
            touch_price = self.touch_price,
            touch_size = self.touch_size,
            decimal = self.decimal,
            "shm_book_read_totals"
        );
    }
}

#[inline(always)]
pub(super) fn validated_fast_depth_levels(
    snap: Option<&ShmDepthSnapshot>,
    bbo: &ShmBboMessage,
) -> Result<(FastPriceLevels, FastPriceLevels), DepthOutcome> {
    // The ABI reader currently returns None for a torn/missing slot, ID
    // mismatch or zero timestamp. Never guess a cause hidden by that reader.
    let snap = snap.ok_or(DepthOutcome::Unreadable)?;
    if snap.symbol_id != bbo.symbol_id || snap.exchange_id != bbo.exchange_id {
        return Err(DepthOutcome::Identity);
    }
    if snap.timestamp_ns == 0 {
        return Err(DepthOutcome::ZeroTime);
    }
    if snap.timestamp_ns.abs_diff(bbo.timestamp_ns) > MAX_DEPTH_BBO_SKEW_NS {
        return Err(DepthOutcome::Skew);
    }
    let bids = parse_fast_depth_side(&snap.bids, true).ok_or(DepthOutcome::Ladder)?;
    let asks = parse_fast_depth_side(&snap.asks, false).ok_or(DepthOutcome::Ladder)?;
    if bids[0].price != bbo.bid_price || asks[0].price != bbo.ask_price {
        return Err(DepthOutcome::TouchPrice);
    }
    if bids[0].size != bbo.bid_size || asks[0].size != bbo.ask_size {
        return Err(DepthOutcome::TouchSize);
    }
    Ok((bids, asks))
}

fn parse_fast_depth_side(
    levels: &[crate::shm_depth_reader::PriceLevel],
    descending: bool,
) -> Option<FastPriceLevels> {
    let mut out = FastPriceLevels::default();
    let mut saw_zero_tail = false;
    for lvl in levels {
        if lvl.price == 0.0 && lvl.size == 0.0 {
            saw_zero_tail = true;
            continue;
        }
        if saw_zero_tail {
            return None;
        }
        if !lvl.price.is_finite() || !lvl.size.is_finite() || lvl.price <= 0.0 || lvl.size <= 0.0 {
            return None;
        }
        if let Some(prev) = out.last() {
            let monotonic = if descending {
                prev.price > lvl.price
            } else {
                prev.price < lvl.price
            };
            if !monotonic {
                return None;
            }
        }
        out.push(lvl.price, lvl.size)?;
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shm_depth_reader::PriceLevel;

    #[test]
    fn depth_outcomes_report_first_rejection_and_do_not_count_repolls_as_new_frames() {
        let mut bbo = ShmBboMessage {
            timestamp_ns: 1_000_000_000,
            bid_price: 10.0,
            bid_size: 1.0,
            ask_price: 11.0,
            ask_size: 2.0,
            ..Default::default()
        };
        let mut snap = ShmDepthSnapshot::default();
        let mut stats = BookReadStats::default();
        let mut observe = |snap: Option<&ShmDepthSnapshot>, expected| {
            let result = validated_fast_depth_levels(snap, &bbo)
                .err()
                .unwrap_or(DepthOutcome::Valid);
            assert_eq!(result, expected);
            stats.observe(&bbo, result);
        };
        observe(None, DepthOutcome::Unreadable);
        snap.exchange_id = 1;
        observe(Some(&snap), DepthOutcome::Identity);
        snap.exchange_id = 0;
        observe(Some(&snap), DepthOutcome::ZeroTime);
        snap.timestamp_ns = bbo.timestamp_ns + MAX_DEPTH_BBO_SKEW_NS + 1;
        observe(Some(&snap), DepthOutcome::Skew);
        snap.timestamp_ns -= 1;
        observe(Some(&snap), DepthOutcome::Ladder);
        snap.bids[0] = PriceLevel {
            price: 9.,
            size: 2.,
        };
        snap.asks[0] = PriceLevel {
            price: 11.,
            size: 2.,
        };
        observe(Some(&snap), DepthOutcome::TouchPrice);
        snap.bids[0].price = 10.;
        observe(Some(&snap), DepthOutcome::TouchSize);
        snap.bids[0].size = 1.;
        observe(Some(&snap), DepthOutcome::Valid);
        assert_eq!((stats.l1(), stats.l2, stats.bbo_frames_seen), (7, 1, 1));
        bbo.seqlock = 2;
        stats.observe(&bbo, DepthOutcome::Decimal);
        stats.observe(&bbo, DepthOutcome::Detached);
        assert_eq!((stats.l1(), stats.l2, stats.bbo_frames_seen), (9, 1, 2));
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported, 10);
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported, 10);
        // A replacement feed starts a separate, zeroed set of cumulative counters.
        assert_eq!(BookReadStats::default().reported, 0);
    }
}
