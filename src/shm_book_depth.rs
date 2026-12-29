//! Per-feed read outcomes. No shared-memory changes or per-read heap allocations.

use super::{FastPriceLevels, MAX_DEPTH_BBO_SKEW_NS};
use crate::shm_depth_reader::ShmDepthSnapshot;
use crate::shm_reader::ShmBboMessage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthOutcome {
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

impl DepthOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Detached => "detached",
            Self::Unreadable => "unreadable",
            Self::Identity => "identity",
            Self::ZeroTime => "zero_time",
            Self::Skew => "skew",
            Self::Ladder => "ladder",
            Self::TouchPrice => "touch_price",
            Self::TouchSize => "touch_size",
            Self::Decimal => "decimal",
        }
    }

    #[must_use]
    pub const fn is_aligned_l2(self) -> bool {
        matches!(self, Self::Valid)
    }
}

/// Per-read L2 depth alignment provenance recorded alongside strict fail-closed SHM decoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DepthProvenance {
    pub outcome: DepthOutcome,
    pub depth_source_ms: Option<u64>,
    pub bbo_depth_skew_ms: Option<u64>,
}

impl DepthProvenance {
    #[inline(always)]
    pub(super) fn from_timestamps(
        outcome: DepthOutcome,
        depth_ts_ns: Option<u64>,
        bbo_ts_ns: u64,
    ) -> Self {
        let depth_source_ms = depth_ts_ns.filter(|&ns| ns > 0).map(|ns| ns / 1_000_000);
        let bbo_depth_skew_ms = depth_ts_ns
            .filter(|&ns| ns > 0 && bbo_ts_ns > 0)
            .map(|ns| ns.abs_diff(bbo_ts_ns) / 1_000_000);
        Self {
            outcome,
            depth_source_ms,
            bbo_depth_skew_ms,
        }
    }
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
    pub(super) last_provenance: Option<DepthProvenance>,
    reported: u64,
}

impl BookReadStats {
    #[inline(always)]
    pub(super) fn observe(
        &mut self,
        msg: &ShmBboMessage,
        outcome: DepthOutcome,
        depth_ts_ns: Option<u64>,
    ) {
        self.last_provenance = Some(DepthProvenance::from_timestamps(
            outcome,
            depth_ts_ns,
            msg.timestamp_ns,
        ));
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

    #[cfg(test)]
    pub(crate) fn touch_size_share_of_l1_pct(&self) -> f64 {
        let l1 = self.l1();
        if l1 == 0 {
            0.0
        } else {
            (self.touch_size as f64 / l1 as f64) * 100.0
        }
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
            last_outcome = self
                .last_provenance
                .map(|p| p.outcome.as_str())
                .unwrap_or("none"),
            last_depth_source_ms = self.last_provenance.and_then(|p| p.depth_source_ms),
            last_bbo_depth_skew_ms = self.last_provenance.and_then(|p| p.bbo_depth_skew_ms),
            "shm_book_read_totals"
        );
    }
}

#[inline(always)]
pub(super) fn resolve_fast_depth(
    depth: Option<&crate::shm_depth_reader::ShmDepthReader>,
    symbol_id: u16,
    exchange_id: u8,
    msg: &ShmBboMessage,
    depth_fallback_count: &mut u64,
    outcome: &mut DepthOutcome,
    out_depth_ts_ns: &mut Option<u64>,
) -> (FastPriceLevels, FastPriceLevels) {
    let l1 = || {
        (
            FastPriceLevels::from_l1(msg.bid_price, msg.bid_size),
            FastPriceLevels::from_l1(msg.ask_price, msg.ask_size),
        )
    };
    let Some(reader) = depth else {
        *outcome = DepthOutcome::Detached;
        return l1();
    };
    let snap = reader.read_depth(symbol_id, exchange_id);
    let depth_ts_ns = snap.as_ref().map(|s| s.timestamp_ns);
    *out_depth_ts_ns = depth_ts_ns;
    match validated_fast_depth_levels(snap.as_ref(), msg) {
        Ok(levels) => levels,
        Err(reason) => {
            *outcome = reason;
            *depth_fallback_count += 1;
            let count = *depth_fallback_count;
            if count == 1 || count.is_multiple_of(50_000) {
                tracing::warn!(
                    symbol_id,
                    exchange_id,
                    bbo_ts_ns = msg.timestamp_ns,
                    ?depth_ts_ns,
                    ?reason,
                    depth_fallback_count = count,
                    "SHM L2 depth degraded to L1 BBO fallback"
                );
            }
            l1()
        }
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
            stats.observe(&bbo, result, snap.map(|s| s.timestamp_ns));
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
        stats.observe(&bbo, DepthOutcome::Decimal, Some(snap.timestamp_ns));
        stats.observe(&bbo, DepthOutcome::Detached, None);
        assert_eq!((stats.l1(), stats.l2, stats.bbo_frames_seen), (9, 1, 2));
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported, 10);
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported, 10);
        // A replacement feed starts a separate, zeroed set of cumulative counters.
        assert_eq!(BookReadStats::default().reported, 0);
    }

    #[test]
    fn shm_depth_provenance_tracks_valid_touch_size_price_skew_and_detached() {
        use super::super::{GenericShmBookFeed, ShmPairFeedConfig};
        use crate::shm_depth_reader::DEPTH_MAGIC_V12;
        use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
        use std::fs;

        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("prov_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("prov_depth_{uid}.shm"));
        let missing_depth = dir.join(format!("missing_depth_{uid}.shm"));

        let version_hdr = NUM_SYMBOLS * 8;
        let mut bbo_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
        let mut depth_buf = vec![0_u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);

        let ts_ms: u64 = 1_790_000_000_000;
        let b_off = version_hdr + 7 * 64;
        bbo_buf[b_off..b_off + 4].copy_from_slice(&2_u32.to_le_bytes());
        bbo_buf[b_off + 4] = 1;
        bbo_buf[b_off + 5] = 7;
        bbo_buf[b_off + 8..b_off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
        bbo_buf[b_off + 16..b_off + 24].copy_from_slice(&100.0_f64.to_le_bytes());
        bbo_buf[b_off + 24..b_off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
        bbo_buf[b_off + 32..b_off + 40].copy_from_slice(&100.1_f64.to_le_bytes());
        bbo_buf[b_off + 40..b_off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
        bbo_buf[b_off + 48..b_off + 56].copy_from_slice(&(ts_ms * 1_000_000).to_ne_bytes());

        let write_depth = |buf: &mut [u8], d_ts: u64, b0_sz: f64| {
            let d_off = version_hdr + 7 * 256;
            buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
            buf[d_off + 4] = 7;
            buf[d_off + 16..d_off + 24].copy_from_slice(&(d_ts * 1_000_000).to_le_bytes());
            for (i, (px, sz)) in [(100.0_f64, b0_sz), (99.9, 10.0)].into_iter().enumerate() {
                let p = d_off + 24 + i * 16;
                buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
                buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
            }
            for (i, (px, sz)) in [(100.1_f64, 4.0_f64), (100.2, 8.0)].into_iter().enumerate() {
                let p = d_off + 104 + i * 16;
                buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
                buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
            }
        };
        write_depth(&mut depth_buf, ts_ms - 120, 5.0);
        fs::write(&bbo_path, &bbo_buf).unwrap();
        fs::write(&depth_path, &depth_buf).unwrap();

        let cfg = ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: bbo_path.display().to_string(),
            depth_shm_path: depth_path.display().to_string(),
            symbol_id: 0,
            primary_exchange_id: 7,
            hedge_exchange_id: 10,
        };
        let mut feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
        assert_eq!(feed.read_exchange(7).unwrap().bids.len(), 2);
        let prov = feed.last_depth_provenance(7).unwrap();
        assert_eq!(prov.outcome, DepthOutcome::Valid);
        assert!(prov.outcome.is_aligned_l2());
        assert_eq!(prov.outcome.as_str(), "valid");
        assert_eq!(prov.depth_source_ms, Some(ts_ms - 120));
        assert_eq!(prov.bbo_depth_skew_ms, Some(120));

        write_depth(&mut depth_buf, ts_ms - 80, 6.0);
        fs::write(&depth_path, &depth_buf).unwrap();
        assert_eq!(feed.read_exchange(7).unwrap().bids.len(), 1);
        let prov_sz = feed.last_depth_provenance(7).unwrap();
        assert_eq!(prov_sz.outcome, DepthOutcome::TouchSize);
        assert!(!prov_sz.outcome.is_aligned_l2());
        assert_eq!(prov_sz.bbo_depth_skew_ms, Some(80));
        assert!((feed.reads[7].touch_size_share_of_l1_pct() - 100.0).abs() < 1e-9);

        write_depth(&mut depth_buf, ts_ms - 550, 5.0);
        fs::write(&depth_path, &depth_buf).unwrap();
        assert_eq!(feed.read_exchange(7).unwrap().bids.len(), 1);
        assert_eq!(
            feed.last_depth_provenance(7).unwrap().outcome,
            DepthOutcome::Skew
        );

        let mut feed_det = GenericShmBookFeed::open(&ShmPairFeedConfig {
            depth_shm_path: missing_depth.display().to_string(),
            ..cfg
        })
        .unwrap()
        .unwrap();
        let _ = feed_det.read_exchange(7).unwrap();
        assert_eq!(
            feed_det.last_depth_provenance(7).unwrap(),
            DepthProvenance {
                outcome: DepthOutcome::Detached,
                depth_source_ms: None,
                bbo_depth_skew_ms: None,
            }
        );

        let _ = fs::remove_file(&bbo_path);
        let _ = fs::remove_file(&depth_path);
    }
}
