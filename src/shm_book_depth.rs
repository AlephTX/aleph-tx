//! Per-feed read outcomes. No shared-memory changes or per-read heap allocations.

use super::{FastPriceLevels, MAX_DEPTH_BBO_SKEW_NS};
use crate::shm_depth_reader::ShmDepthSnapshot;
use crate::shm_reader::ShmBboMessage;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering, fence};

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
    const fn to_tag(self) -> u8 {
        match self {
            Self::Valid => 1,
            Self::Detached => 2,
            Self::Unreadable => 3,
            Self::Identity => 4,
            Self::ZeroTime => 5,
            Self::Skew => 6,
            Self::Ladder => 7,
            Self::TouchPrice => 8,
            Self::TouchSize => 9,
            Self::Decimal => 10,
        }
    }

    const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Valid),
            2 => Some(Self::Detached),
            3 => Some(Self::Unreadable),
            4 => Some(Self::Identity),
            5 => Some(Self::ZeroTime),
            6 => Some(Self::Skew),
            7 => Some(Self::Ladder),
            8 => Some(Self::TouchPrice),
            9 => Some(Self::TouchSize),
            10 => Some(Self::Decimal),
            _ => None,
        }
    }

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

/// Lock-free seqlock container for diagnostic [`DepthProvenance`] telemetry.
#[derive(Debug, Default)]
pub(crate) struct AtomicDepthProvenance {
    /// Even = stable snapshot; odd = writer updating fields.
    seq: AtomicU64,
    /// Bits 0..=3: `0` = `None`, `1..=10` = `DepthOutcome`; bit 4 = has `depth_source_ms`;
    /// bit 5 = has `bbo_depth_skew_ms`.
    tag: AtomicU8,
    depth_source_ms: AtomicU64,
    bbo_depth_skew_ms: AtomicU64,
}

impl AtomicDepthProvenance {
    const HAS_DEPTH_SOURCE_MS: u8 = 1 << 4;
    const HAS_SKEW_MS: u8 = 1 << 5;
    const OUTCOME_MASK: u8 = 0x0F;
    const MAX_STORE_SPINS: usize = 64;
    const MAX_LOAD_RETRIES: usize = 16;

    #[inline(always)]
    pub(crate) fn store(&self, prov: Option<DepthProvenance>) {
        // Claim exclusive odd sequence so concurrent readers never observe torn tuples.
        let mut claimed = None;
        for _ in 0..Self::MAX_STORE_SPINS {
            let cur = self.seq.load(Ordering::Relaxed);
            if cur & 1 == 0
                && self
                    .seq
                    .compare_exchange_weak(
                        cur,
                        cur.wrapping_add(1),
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                claimed = Some(cur);
                break;
            }
            std::hint::spin_loop();
        }
        let Some(even) = claimed else {
            // Diagnostic-only telemetry: never block hot path under pathological contention.
            return;
        };
        // Publish odd `seq` before writing payload fields so concurrent readers retry.
        fence(Ordering::Release);
        match prov {
            None => {
                self.tag.store(0, Ordering::Relaxed);
                self.depth_source_ms.store(0, Ordering::Relaxed);
                self.bbo_depth_skew_ms.store(0, Ordering::Relaxed);
            }
            Some(p) => {
                self.depth_source_ms
                    .store(p.depth_source_ms.unwrap_or(0), Ordering::Relaxed);
                self.bbo_depth_skew_ms
                    .store(p.bbo_depth_skew_ms.unwrap_or(0), Ordering::Relaxed);
                let mut bits = p.outcome.to_tag();
                if p.depth_source_ms.is_some() {
                    bits |= Self::HAS_DEPTH_SOURCE_MS;
                }
                if p.bbo_depth_skew_ms.is_some() {
                    bits |= Self::HAS_SKEW_MS;
                }
                self.tag.store(bits, Ordering::Relaxed);
            }
        }
        self.seq.store(even.wrapping_add(2), Ordering::Release);
    }

    #[inline(always)]
    pub(crate) fn load(&self) -> Option<DepthProvenance> {
        for _ in 0..Self::MAX_LOAD_RETRIES {
            let seq1 = self.seq.load(Ordering::Acquire);
            if seq1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let bits = self.tag.load(Ordering::Relaxed);
            let raw_depth_source_ms = self.depth_source_ms.load(Ordering::Relaxed);
            let raw_bbo_depth_skew_ms = self.bbo_depth_skew_ms.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let seq2 = self.seq.load(Ordering::Relaxed);
            if seq1 == seq2 {
                let outcome = DepthOutcome::from_tag(bits & Self::OUTCOME_MASK)?;
                let depth_source_ms =
                    (bits & Self::HAS_DEPTH_SOURCE_MS != 0).then_some(raw_depth_source_ms);
                let bbo_depth_skew_ms =
                    (bits & Self::HAS_SKEW_MS != 0).then_some(raw_bbo_depth_skew_ms);
                return Some(DepthProvenance {
                    outcome,
                    depth_source_ms,
                    bbo_depth_skew_ms,
                });
            }
            std::hint::spin_loop();
        }
        None
    }
}

/// Lock-free atomic diagnostic counters indexed by exchange within one symbol reader. Never
/// infer the number of fills, valid decisions or unique venue messages from them.
#[derive(Debug, Default)]
pub(crate) struct BookReadStats {
    pub(crate) l2: AtomicU64,
    pub(crate) failed: AtomicU64,
    pub(crate) peer_skipped: AtomicU64,
    pub(crate) detached: AtomicU64,
    pub(crate) unreadable: AtomicU64,
    pub(crate) identity: AtomicU64,
    pub(crate) zero_time: AtomicU64,
    pub(crate) skew: AtomicU64,
    pub(crate) ladder: AtomicU64,
    pub(crate) touch_price: AtomicU64,
    pub(crate) touch_size: AtomicU64,
    pub(crate) decimal: AtomicU64,
    pub(crate) bbo_frames_seen: AtomicU64,
    last_bbo_seq: AtomicU32,
    last_bbo_ts_ns: AtomicU64,
    pub(super) last_provenance: AtomicDepthProvenance,
    reported: AtomicU64,
}

impl BookReadStats {
    #[inline(always)]
    pub(super) fn observe(
        &self,
        msg: &ShmBboMessage,
        outcome: DepthOutcome,
        depth_ts_ns: Option<u64>,
    ) -> DepthProvenance {
        let prov = DepthProvenance::from_timestamps(outcome, depth_ts_ns, msg.timestamp_ns);
        self.last_provenance.store(Some(prov));
        // Consecutive polls of one publication count once, even when the depth
        // slot has changed. A seqlock reset cannot prove global uniqueness.
        let prev_ts = self
            .last_bbo_ts_ns
            .swap(msg.timestamp_ns, Ordering::Relaxed);
        let prev_seq = self.last_bbo_seq.swap(msg.seqlock, Ordering::Relaxed);
        if prev_ts != msg.timestamp_ns || prev_seq != msg.seqlock {
            self.bbo_frames_seen.fetch_add(1, Ordering::Relaxed);
        }
        let bucket = match outcome {
            DepthOutcome::Valid => &self.l2,
            DepthOutcome::Detached => &self.detached,
            DepthOutcome::Unreadable => &self.unreadable,
            DepthOutcome::Identity => &self.identity,
            DepthOutcome::ZeroTime => &self.zero_time,
            DepthOutcome::Skew => &self.skew,
            DepthOutcome::Ladder => &self.ladder,
            DepthOutcome::TouchPrice => &self.touch_price,
            DepthOutcome::TouchSize => &self.touch_size,
            DepthOutcome::Decimal => &self.decimal,
        };
        bucket.fetch_add(1, Ordering::Relaxed);
        prov
    }

    pub(super) fn l1(&self) -> u64 {
        self.detached.load(Ordering::Relaxed)
            + self.unreadable.load(Ordering::Relaxed)
            + self.identity.load(Ordering::Relaxed)
            + self.zero_time.load(Ordering::Relaxed)
            + self.skew.load(Ordering::Relaxed)
            + self.ladder.load(Ordering::Relaxed)
            + self.touch_price.load(Ordering::Relaxed)
            + self.touch_size.load(Ordering::Relaxed)
            + self.decimal.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn touch_size_share_of_l1_pct(&self) -> f64 {
        let l1 = self.l1();
        if l1 == 0 {
            0.0
        } else {
            (self.touch_size.load(Ordering::Relaxed) as f64 / l1 as f64) * 100.0
        }
    }

    pub(super) fn emit_if_changed(&self, symbol_id: u16, exchange_id: usize, reader: u64) {
        let l2 = self.l2.load(Ordering::Relaxed);
        let l1 = self.l1();
        let peer_skipped = self.peer_skipped.load(Ordering::Relaxed);
        let failed = self.failed.load(Ordering::Relaxed) + peer_skipped;
        let reads = l2 + l1 + failed;
        if self.reported.swap(reads, Ordering::Relaxed) == reads {
            return;
        }
        let last_prov = self.last_provenance.load();
        tracing::info!(
            reader,
            symbol_id,
            exchange_id,
            reads,
            l2,
            l1,
            failed,
            peer_skipped,
            bbo_frames_seen = self.bbo_frames_seen.load(Ordering::Relaxed),
            detached = self.detached.load(Ordering::Relaxed),
            unreadable = self.unreadable.load(Ordering::Relaxed),
            identity = self.identity.load(Ordering::Relaxed),
            zero_time = self.zero_time.load(Ordering::Relaxed),
            skew = self.skew.load(Ordering::Relaxed),
            ladder = self.ladder.load(Ordering::Relaxed),
            touch_price = self.touch_price.load(Ordering::Relaxed),
            touch_size = self.touch_size.load(Ordering::Relaxed),
            decimal = self.decimal.load(Ordering::Relaxed),
            last_outcome = last_prov.map(|p| p.outcome.as_str()).unwrap_or("none"),
            last_depth_source_ms = last_prov.and_then(|p| p.depth_source_ms),
            last_bbo_depth_skew_ms = last_prov.and_then(|p| p.bbo_depth_skew_ms),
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
    depth_fallback_count: &AtomicU64,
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
            let count = depth_fallback_count.fetch_add(1, Ordering::Relaxed) + 1;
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
        let stats = BookReadStats::default();
        let observe = |snap: Option<&ShmDepthSnapshot>, expected| {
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
        assert_eq!(
            (
                stats.l1(),
                stats.l2.load(Ordering::Relaxed),
                stats.bbo_frames_seen.load(Ordering::Relaxed)
            ),
            (7, 1, 1)
        );
        bbo.seqlock = 2;
        stats.observe(&bbo, DepthOutcome::Decimal, Some(snap.timestamp_ns));
        stats.observe(&bbo, DepthOutcome::Detached, None);
        assert_eq!(
            (
                stats.l1(),
                stats.l2.load(Ordering::Relaxed),
                stats.bbo_frames_seen.load(Ordering::Relaxed)
            ),
            (9, 1, 2)
        );
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported.load(Ordering::Relaxed), 10);
        stats.emit_if_changed(0, 0, 1);
        assert_eq!(stats.reported.load(Ordering::Relaxed), 10);
        // A replacement feed starts a separate, zeroed set of cumulative counters.
        assert_eq!(BookReadStats::default().reported.load(Ordering::Relaxed), 0);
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
        let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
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

        let feed_det = GenericShmBookFeed::open(&ShmPairFeedConfig {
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

    #[test]
    fn atomic_depth_provenance_seqlock_never_returns_torn_tuple() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let cell = Arc::new(AtomicDepthProvenance::default());
        let done = Arc::new(AtomicBool::new(false));
        let a = DepthProvenance {
            outcome: DepthOutcome::Valid,
            depth_source_ms: Some(1_774_000_001_111),
            bbo_depth_skew_ms: Some(17),
        };
        let b = DepthProvenance {
            outcome: DepthOutcome::Skew,
            depth_source_ms: Some(1_774_000_002_222),
            bbo_depth_skew_ms: Some(612),
        };
        let c = DepthProvenance {
            outcome: DepthOutcome::Detached,
            depth_source_ms: None,
            bbo_depth_skew_ms: None,
        };

        let w_cell = Arc::clone(&cell);
        let w_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            for i in 0_u32..40_000 {
                match i % 4 {
                    0 => w_cell.store(Some(a)),
                    1 => w_cell.store(Some(b)),
                    2 => w_cell.store(Some(c)),
                    _ => w_cell.store(None),
                }
            }
            w_done.store(true, Ordering::Release);
        });

        let mut observed = 0_usize;
        while !done.load(Ordering::Acquire) {
            if let Some(p) = cell.load() {
                assert!(
                    p == a || p == b || p == c,
                    "observed torn AtomicDepthProvenance tuple: {p:?}"
                );
                observed += 1;
            }
        }
        writer.join().unwrap();
        cell.store(Some(a));
        assert_eq!(cell.load(), Some(a));
        cell.store(None);
        assert_eq!(cell.load(), None);
        assert!(observed > 0 || cell.load().is_none());
    }
}
