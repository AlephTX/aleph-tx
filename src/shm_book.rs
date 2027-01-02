//! Venue-agnostic shared-memory book & depth normalization layer.
//!
//! Wraps [`ShmReader`] (`/dev/shm/aleph-matrix`) and [`ShmDepthReader`]
//! (`/dev/shm/aleph-depth`) into neutral [`NormalizedBookSnapshot`] structs with
//! zero dependencies on any specific exchange client (`crate::exchanges::*`).

#[path = "shm_book_depth.rs"]
mod depth;
use crate::shm_depth_reader::ShmDepthReader;
use crate::shm_reader::ShmBboMessage;
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, ShmReader};
use anyhow::{Result, ensure};
pub(crate) use depth::AtomicDepthProvenance;
use depth::{BookReadStats, resolve_fast_depth};
pub use depth::{DepthOutcome, DepthProvenance};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum L2 depth levels decoded per side on the stack (matches [`ShmDepthSnapshot`]).
pub const MAX_SHM_DEPTH_LEVELS: usize = 5;

/// Maximum timestamp skew tolerated between async BBO and L2 depth slots when both price and size match at the touch.
pub const MAX_DEPTH_BBO_SKEW_NS: u64 = 500_000_000;

/// Fixed-capacity stack-allocated `(price, size)` ladder eliminating heap allocations on SHM reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedPriceLevels {
    levels: [(Decimal, Decimal); MAX_SHM_DEPTH_LEVELS],
    len: u8,
}

impl Default for FixedPriceLevels {
    fn default() -> Self {
        Self {
            levels: [(Decimal::ZERO, Decimal::ZERO); MAX_SHM_DEPTH_LEVELS],
            len: 0,
        }
    }
}

impl FixedPriceLevels {
    #[inline]
    pub fn from_l1(px: Decimal, sz: Decimal) -> Self {
        let mut levels = [(Decimal::ZERO, Decimal::ZERO); MAX_SHM_DEPTH_LEVELS];
        levels[0] = (px, sz);
        Self { levels, len: 1 }
    }

    pub fn from_slice(src: &[(Decimal, Decimal)]) -> Option<Self> {
        if src.is_empty() || src.len() > MAX_SHM_DEPTH_LEVELS {
            return None;
        }
        let mut out = Self::default();
        for &(px, sz) in src {
            out.push(px, sz)?;
        }
        Some(out)
    }

    #[inline]
    pub fn push(&mut self, px: Decimal, sz: Decimal) -> Option<()> {
        let idx = usize::from(self.len);
        if idx >= MAX_SHM_DEPTH_LEVELS {
            return None;
        }
        self.levels[idx] = (px, sz);
        self.len += 1;
        Some(())
    }

    #[inline]
    pub fn as_slice(&self) -> &[(Decimal, Decimal)] {
        &self.levels[..usize::from(self.len)]
    }

    #[inline]
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn to_vec(&self) -> Vec<(Decimal, Decimal)> {
        self.as_slice().to_vec()
    }
}

impl Deref for FixedPriceLevels {
    type Target = [(Decimal, Decimal)];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Zero-allocation floating-point L2 price level for low-latency `f64` strategy pipelines.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FastPriceLevel {
    pub price: f64,
    pub size: f64,
}

/// Stack-allocated `f64` L2 price ladder with ZERO `Vec` heap allocation and ZERO `Decimal` conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FastPriceLevels {
    levels: [FastPriceLevel; MAX_SHM_DEPTH_LEVELS],
    len: u8,
}

impl Default for FastPriceLevels {
    fn default() -> Self {
        Self {
            levels: [FastPriceLevel {
                price: 0.0,
                size: 0.0,
            }; MAX_SHM_DEPTH_LEVELS],
            len: 0,
        }
    }
}

impl FastPriceLevels {
    #[inline]
    pub fn from_l1(price: f64, size: f64) -> Self {
        let mut levels = [FastPriceLevel {
            price: 0.0,
            size: 0.0,
        }; MAX_SHM_DEPTH_LEVELS];
        levels[0] = FastPriceLevel { price, size };
        Self { levels, len: 1 }
    }

    #[inline]
    pub fn push(&mut self, price: f64, size: f64) -> Option<()> {
        let idx = usize::from(self.len);
        if idx >= MAX_SHM_DEPTH_LEVELS {
            return None;
        }
        self.levels[idx] = FastPriceLevel { price, size };
        self.len += 1;
        Some(())
    }

    #[inline]
    pub fn as_slice(&self) -> &[FastPriceLevel] {
        &self.levels[..usize::from(self.len)]
    }

    #[inline]
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Deref for FastPriceLevels {
    type Target = [FastPriceLevel];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Zero-allocation, `Decimal`-free L1/L2 book snapshot for hot `f64` strategy evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FastBookSnapshot {
    pub source_ms: u64,
    pub feeder_receipt_ms: Option<u64>,
    pub bid_px: f64,
    pub bid_sz: f64,
    pub ask_px: f64,
    pub ask_sz: f64,
    pub bids: FastPriceLevels,
    pub asks: FastPriceLevels,
}

impl FastBookSnapshot {
    /// Zero-allocation mid-price in quote currency.
    #[inline]
    pub fn mid_f64(&self) -> f64 {
        0.5 * (self.bid_px + self.ask_px)
    }

    /// Zero-allocation top-of-book bid-ask spread in basis points (`0.0` if non-positive/non-finite mid).
    #[inline]
    pub fn spread_bps(&self) -> f64 {
        let mid = self.mid_f64();
        if !mid.is_finite() || mid <= 0.0 {
            return 0.0;
        }
        let spread = ((self.ask_px - self.bid_px) / mid) * 10_000.0;
        if spread.is_finite() {
            spread.max(0.0)
        } else {
            0.0
        }
    }

    /// Normalized L1 order-book imbalance `(bid_sz - ask_sz) / (bid_sz + ask_sz)` in `[-1.0, 1.0]`.
    #[inline]
    pub fn top_depth_imbalance(&self) -> f64 {
        let denom = self.bid_sz + self.ask_sz;
        if !denom.is_finite()
            || denom <= 0.0
            || !self.bid_sz.is_finite()
            || !self.ask_sz.is_finite()
        {
            return 0.0;
        }
        ((self.bid_sz - self.ask_sz) / denom).clamp(-1.0, 1.0)
    }
}

fn default_bbo_shm_path() -> String {
    "/dev/shm/aleph-matrix".to_owned()
}
fn default_depth_shm_path() -> String {
    "/dev/shm/aleph-depth".to_owned()
}
fn default_primary_exchange_id() -> u8 {
    7
}
fn default_hedge_exchange_id() -> u8 {
    10
}

/// Venue-agnostic normalized L1/L2 book snapshot decoded from shared memory.
///
/// 64B `ShmBboMessage` ABI v2 carries both venue source timestamps (`source_ms`) and the
/// independent feeder local receipt clock (`feeder_receipt_ns` at byte offset 48..56). When
/// `feeder_receipt_ns` is `0` (legacy V12 or unpopulated slots), `feeder_receipt_ms` remains
/// `None` so callers fail closed without ever aliasing `source_ms` as local receipt time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedBookSnapshot {
    pub source_ms: u64,
    pub feeder_receipt_ms: Option<u64>,
    pub bid_px: Decimal,
    pub bid_sz: Decimal,
    pub ask_px: Decimal,
    pub ask_sz: Decimal,
    pub bids: FixedPriceLevels,
    pub asks: FixedPriceLevels,
}

/// Configuration for [`GenericShmBookFeed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShmPairFeedConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bbo_shm_path")]
    pub bbo_shm_path: String,
    #[serde(default = "default_depth_shm_path")]
    pub depth_shm_path: String,
    #[serde(default)]
    pub symbol_id: usize,
    #[serde(default = "default_primary_exchange_id")]
    pub primary_exchange_id: u8,
    #[serde(default = "default_hedge_exchange_id")]
    pub hedge_exchange_id: u8,
}

impl Default for ShmPairFeedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bbo_shm_path: default_bbo_shm_path(),
            depth_shm_path: default_depth_shm_path(),
            symbol_id: 0,
            primary_exchange_id: default_primary_exchange_id(),
            hedge_exchange_id: default_hedge_exchange_id(),
        }
    }
}

impl ShmPairFeedConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.symbol_id < NUM_SYMBOLS,
            "shm_book_feed.symbol_id ({}) must be < {NUM_SYMBOLS}",
            self.symbol_id
        );
        ensure!(
            usize::from(self.primary_exchange_id) < NUM_EXCHANGES
                && usize::from(self.hedge_exchange_id) < NUM_EXCHANGES
                && self.primary_exchange_id != self.hedge_exchange_id,
            "shm_book_feed exchange IDs must be distinct and < {NUM_EXCHANGES}"
        );
        if self.enabled {
            ensure!(
                !self.bbo_shm_path.trim().is_empty() && !self.depth_shm_path.trim().is_empty(),
                "shm_book_feed paths must be non-empty when enabled"
            );
        }
        Ok(())
    }
}

/// Observable outcome of attempting to attach the optional L2 depth reader.
///
/// Distinguishes a depth stream that is live from one that is present-but-unreadable
/// (bad magic, short mmap, wrong size) so operators can tell WHY the feed degraded to
/// L1-only instead of a silently-dropped error. A depth failure never kills the BBO/L1
/// path; it only records why L2 is dark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepthStatus {
    /// L2 depth reader attached and will be consulted on each read.
    Attached,
    /// Depth mmap open failed (e.g. wrong magic or short/corrupt file); L1 BBO still serves.
    /// The string is the underlying open error for logging; never reproduces payload bytes.
    Unavailable(String),
}

/// Lock-free `Send + Sync` shared-memory BBO + optional L2 depth reader shared across venue adapters.
pub struct GenericShmBookFeed {
    bbo: ShmReader,
    depth: Option<ShmDepthReader>,
    depth_status: DepthStatus,
    depth_fallback_count: AtomicU64,
    pub(super) reads: [BookReadStats; NUM_EXCHANGES],
    symbol_id: u16,
    primary_exchange_id: u8,
    hedge_exchange_id: u8,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<GenericShmBookFeed>();
};

impl GenericShmBookFeed {
    /// Open BBO shared memory (and optional L2 depth) when configured; returns `Ok(None)`
    /// when disabled or returns `Err` on validation/mmap failure so callers can log and fall back to REST.
    ///
    /// A failure to attach the L2 depth reader is NOT fatal: the BBO/L1 path still opens and
    /// the reason is recorded in [`GenericShmBookFeed::depth_status`] so the degradation to
    /// L1-only is observable rather than silently swallowed.
    pub fn open(cfg: &ShmPairFeedConfig) -> Result<Option<Self>> {
        cfg.validate()?;
        if !cfg.enabled {
            return Ok(None);
        }
        let symbol_id = u16::try_from(cfg.symbol_id)?;
        let bbo = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)?;
        let (depth, depth_status) = match ShmDepthReader::open(&cfg.depth_shm_path, NUM_SYMBOLS) {
            Ok(reader) => (Some(reader), DepthStatus::Attached),
            Err(err) => (None, DepthStatus::Unavailable(err.to_string())),
        };
        Ok(Some(Self {
            bbo,
            depth,
            depth_status,
            depth_fallback_count: AtomicU64::new(0),
            reads: std::array::from_fn(|_| BookReadStats::default()),
            symbol_id,
            primary_exchange_id: cfg.primary_exchange_id,
            hedge_exchange_id: cfg.hedge_exchange_id,
        }))
    }

    /// Why L2 depth is (or is not) available, so a caller can log the degradation reason.
    pub fn depth_status(&self) -> &DepthStatus {
        &self.depth_status
    }

    /// Count of reads where depth was attached yet degraded to L1 BBO.
    pub fn depth_fallback_count(&self) -> u64 {
        self.depth_fallback_count.load(Ordering::Relaxed)
    }

    /// Last observed L2 depth alignment provenance for `exchange_id`.
    #[must_use]
    pub fn last_depth_provenance(&self, exchange_id: u8) -> Option<DepthProvenance> {
        self.reads
            .get(usize::from(exchange_id))
            .and_then(|s| s.last_provenance.load())
    }

    pub(crate) fn emit_read_totals(&self, reader: u64) {
        for (exchange_id, stats) in self.reads.iter().enumerate() {
            stats.emit_if_changed(self.symbol_id, exchange_id, reader);
        }
    }

    /// The reader reports missing, empty, and torn BBO slots as unavailable.
    fn read_bbo(&self, exchange_id: u8) -> Option<ShmBboMessage> {
        let stats = self.reads.get(usize::from(exchange_id))?;
        let msg = self.bbo.read_slot(self.symbol_id, exchange_id);
        if msg.is_none() {
            stats.failed.fetch_add(1, Ordering::Relaxed);
            stats.last_provenance.store(None);
        }
        msg
    }

    /// Capture both BBOs before decoding depth. Do not attribute a skipped
    /// decode to bad data in the slot whose peer failed.
    fn read_both<T>(
        &self,
        convert: impl Fn(FastBookSnapshot, &mut DepthOutcome) -> Option<T>,
    ) -> Option<(T, T)> {
        let (p, h) = (self.primary_exchange_id, self.hedge_exchange_id);
        let primary = self.read_bbo(p)?;
        let Some(hedge) = self.read_bbo(h) else {
            self.reads[usize::from(p)]
                .peer_skipped
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let Some(first) = self.decode(primary, p, &convert).0 else {
            self.reads[usize::from(h)]
                .peer_skipped
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };
        Some((first, self.decode(hedge, h, convert).0?))
    }

    /// Read both slots without holding the reader across an await.
    pub fn read_pair(&self) -> Option<(NormalizedBookSnapshot, NormalizedBookSnapshot)> {
        self.read_both(Self::normalize)
    }

    pub fn read_exchange(&self, exchange_id: u8) -> Option<NormalizedBookSnapshot> {
        self.read_exchange_with_provenance(exchange_id).0
    }

    /// Lock-free single-exchange read returning both the normalized book and its exact
    /// per-read L2 depth alignment provenance on the stack (zero allocation, race-free).
    pub fn read_exchange_with_provenance(
        &self,
        exchange_id: u8,
    ) -> (Option<NormalizedBookSnapshot>, Option<DepthProvenance>) {
        let Some(msg) = self.read_bbo(exchange_id) else {
            return (None, None);
        };
        self.decode(msg, exchange_id, Self::normalize)
    }

    pub fn read_pair_fast(&self) -> Option<(FastBookSnapshot, FastBookSnapshot)> {
        self.read_both(|fast, _| Some(fast))
    }

    pub fn read_exchange_fast(&self, exchange_id: u8) -> Option<FastBookSnapshot> {
        let msg = self.read_bbo(exchange_id)?;
        self.decode(msg, exchange_id, |fast, _| Some(fast)).0
    }

    #[inline(always)]
    fn decode<T>(
        &self,
        msg: ShmBboMessage,
        exchange_id: u8,
        convert: impl FnOnce(FastBookSnapshot, &mut DepthOutcome) -> Option<T>,
    ) -> (Option<T>, Option<DepthProvenance>) {
        let mut outcome = DepthOutcome::Valid;
        let mut depth_ts_ns = None;
        let book = self
            .decode_msg_fast(msg, exchange_id, &mut outcome, &mut depth_ts_ns)
            .and_then(|fast| convert(fast, &mut outcome));
        let stats = &self.reads[usize::from(exchange_id)];
        if book.is_some() {
            let prov = stats.observe(&msg, outcome, depth_ts_ns);
            (book, Some(prov))
        } else {
            stats.failed.fetch_add(1, Ordering::Relaxed);
            stats.last_provenance.store(None);
            (None, None)
        }
    }

    fn normalize(
        fast: FastBookSnapshot,
        outcome: &mut DepthOutcome,
    ) -> Option<NormalizedBookSnapshot> {
        let bid_px = decimal_from_pos_f64(fast.bid_px)?;
        let bid_sz = decimal_from_pos_f64(fast.bid_sz)?;
        let ask_px = decimal_from_pos_f64(fast.ask_px)?;
        let ask_sz = decimal_from_pos_f64(fast.ask_sz)?;
        if ask_px <= bid_px {
            return None;
        }

        let mut bids = FixedPriceLevels::default();
        let mut asks = FixedPriceLevels::default();
        let mut depth_valid = true;
        for lvl in fast.bids.as_slice() {
            let (Some(px), Some(sz)) = (
                decimal_from_pos_f64(lvl.price),
                decimal_from_pos_f64(lvl.size),
            ) else {
                depth_valid = false;
                break;
            };
            if let Some(&(prev_px, _)) = bids.last()
                && prev_px <= px
            {
                depth_valid = false;
                break;
            }
            if bids.push(px, sz).is_none() {
                depth_valid = false;
                break;
            }
        }
        if depth_valid {
            for lvl in fast.asks.as_slice() {
                let (Some(px), Some(sz)) = (
                    decimal_from_pos_f64(lvl.price),
                    decimal_from_pos_f64(lvl.size),
                ) else {
                    depth_valid = false;
                    break;
                };
                if let Some(&(prev_px, _)) = asks.last()
                    && prev_px >= px
                {
                    depth_valid = false;
                    break;
                }
                if asks.push(px, sz).is_none() {
                    depth_valid = false;
                    break;
                }
            }
        }
        if !depth_valid
            || bids.is_empty()
            || asks.is_empty()
            || bids[0].0 != bid_px
            || asks[0].0 != ask_px
            || bids[0].0 >= asks[0].0
        {
            *outcome = DepthOutcome::Decimal;
            bids = FixedPriceLevels::from_l1(bid_px, bid_sz);
            asks = FixedPriceLevels::from_l1(ask_px, ask_sz);
        }

        Some(NormalizedBookSnapshot {
            source_ms: fast.source_ms,
            feeder_receipt_ms: fast.feeder_receipt_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids,
            asks,
        })
    }

    #[inline(always)]
    fn decode_msg_fast(
        &self,
        msg: ShmBboMessage,
        exchange_id: u8,
        outcome: &mut DepthOutcome,
        out_depth_ts_ns: &mut Option<u64>,
    ) -> Option<FastBookSnapshot> {
        if msg.timestamp_ns == 0
            || msg.msg_type != 1
            || msg.exchange_id != exchange_id
            || msg.symbol_id != self.symbol_id
        {
            return None;
        }
        let slot_ms = msg.timestamp_ns / 1_000_000;
        if slot_ms == 0 {
            return None;
        }
        if !msg.bid_price.is_finite()
            || !msg.bid_size.is_finite()
            || !msg.ask_price.is_finite()
            || !msg.ask_size.is_finite()
            || msg.bid_price <= 0.0
            || msg.bid_size <= 0.0
            || msg.ask_price <= msg.bid_price
            || msg.ask_size <= 0.0
        {
            return None;
        }

        let (bids, asks) = resolve_fast_depth(
            self.depth.as_ref(),
            self.symbol_id,
            exchange_id,
            &msg,
            &self.depth_fallback_count,
            outcome,
            out_depth_ts_ns,
        );

        Some(FastBookSnapshot {
            source_ms: slot_ms,
            feeder_receipt_ms: msg.feeder_receipt_ms(),
            bid_px: msg.bid_price,
            bid_sz: msg.bid_size,
            ask_px: msg.ask_price,
            ask_sz: msg.ask_size,
            bids,
            asks,
        })
    }
}

fn decimal_from_pos_f64(val: f64) -> Option<Decimal> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    Decimal::from_f64_retain(val).filter(|d| *d > Decimal::ZERO)
}

#[cfg(test)]
#[path = "shm_book_slot_isolation_tests.rs"]
mod slot_isolation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shm_depth_reader::DEPTH_MAGIC_V12;
    use crate::shm_reader::SHM_MAGIC_V12;
    use std::fs;
    use std::path::PathBuf;

    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn write_test_bbo_slot(
        buf: &mut [u8],
        version_hdr: usize,
        exch: u8,
        ts_ms: u64,
        bid: f64,
        ask: f64,
        receipt_ns: u64,
    ) {
        let off = version_hdr + usize::from(exch) * 64;
        buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
        buf[off + 4] = 1;
        buf[off + 5] = exch;
        buf[off + 6..off + 8].copy_from_slice(&0_u16.to_le_bytes());
        buf[off + 8..off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
        buf[off + 16..off + 24].copy_from_slice(&bid.to_le_bytes());
        buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
        buf[off + 32..off + 40].copy_from_slice(&ask.to_le_bytes());
        buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
        buf[off + 48..off + 56].copy_from_slice(&receipt_ns.to_ne_bytes());
    }

    fn write_test_depth_slot(
        buf: &mut [u8],
        version_hdr: usize,
        exch: u8,
        ts_ms: u64,
        bids: [(f64, f64); 2],
        asks: [(f64, f64); 2],
    ) {
        let d_off = version_hdr + usize::from(exch) * 256;
        buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
        buf[d_off + 4] = exch;
        buf[d_off + 6..d_off + 8].copy_from_slice(&0_u16.to_le_bytes());
        buf[d_off + 16..d_off + 24].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
        for (i, (px, sz)) in bids.into_iter().enumerate() {
            let p_off = d_off + 24 + i * 16;
            buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
            buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
        }
        for (i, (px, sz)) in asks.into_iter().enumerate() {
            let p_off = d_off + 104 + i * 16;
            buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
            buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
        }
    }

    fn test_pair_cfg(bbo: &std::path::Path, depth: &std::path::Path) -> ShmPairFeedConfig {
        ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: bbo.display().to_string(),
            depth_shm_path: depth.display().to_string(),
            symbol_id: 0,
            primary_exchange_id: 7,
            hedge_exchange_id: 10,
        }
    }

    #[test]
    fn generic_shm_book_feed_decodes_bbo_depth_and_rejects_crossed_or_zero_slots() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("generic_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("generic_depth_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let now_ms: u64 = 1_700_000_000_000;
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 7, now_ms, 100.0, 100.1, 0);
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 10, now_ms, 100.2, 100.3, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
        let mut depth_buf = vec![0_u8; depth_total];
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
        write_test_depth_slot(
            &mut depth_buf,
            version_hdr,
            10,
            now_ms,
            [(100.2, 5.0), (100.1, 10.0)],
            [(100.3, 4.0), (100.4, 8.0)],
        );
        fs::write(&depth_path, &depth_buf).unwrap();

        let cfg = test_pair_cfg(&bbo_path, &depth_path);
        let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
        let (p, h) = feed.read_pair().expect("pair read should succeed");
        assert_eq!(p.source_ms, now_ms);
        assert!(p.feeder_receipt_ms.is_none());
        assert!(h.feeder_receipt_ms.is_none());
        assert_eq!(h.bids.len(), 2);
        assert_eq!(h.asks.len(), 2);

        // Crossed slot (bid >= ask) must return None fail-closed.
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 7, now_ms + 1, 100.5, 100.1, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();
        let feed2 = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
        assert!(feed2.read_pair().is_none());
    }

    #[test]
    fn generic_shm_book_feed_rejects_corrupted_crossed_or_mismatched_depth_falling_back_to_bbo() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("generic_bbo_depth_fb_{uid}.shm"));
        let depth_path = dir.join(format!("generic_depth_fb_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let now_ms: u64 = 1_700_000_000_000;
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 7, now_ms, 100.0, 100.1, 0);
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 10, now_ms, 100.2, 100.3, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
        let mut depth_buf = vec![0_u8; depth_total];
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
        let d_off = version_hdr + 10 * 256;
        // Case 1: unsorted bid ladder ([100.1, 100.2]) -> falls back safely to L1 BBO [(100.2, 5.0)].
        write_test_depth_slot(
            &mut depth_buf,
            version_hdr,
            10,
            now_ms,
            [(100.1, 5.0), (100.2, 10.0)],
            [(100.3, 4.0), (100.4, 8.0)],
        );
        fs::write(&depth_path, &depth_buf).unwrap();

        let cfg = test_pair_cfg(&bbo_path, &depth_path);
        let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
        let (_, h) = feed.read_pair().expect("pair should fall back to valid L1");
        assert_eq!(h.bids.len(), 1);
        assert_eq!(h.asks.len(), 1);
        assert_eq!(h.bids[0].0, Decimal::from_f64_retain(100.2).unwrap());

        // Case 2: NaN at bid level 0 must NOT silently promote level 1 into bids[0].
        depth_buf[d_off + 24..d_off + 32].copy_from_slice(&f64::NAN.to_le_bytes());
        depth_buf[d_off + 40..d_off + 48].copy_from_slice(&100.2_f64.to_le_bytes());
        fs::write(&depth_path, &depth_buf).unwrap();
        let (_, h2) = feed.read_pair().expect("NaN L0 depth falls back to L1");
        assert_eq!(h2.bids.len(), 1);
        assert_eq!(h2.bids[0].0, Decimal::from_f64_retain(100.2).unwrap());

        // Case 3: Async depth within MAX_DEPTH_BBO_SKEW_NS (50ms) stays L2 when top prices match;
        // skew beyond MAX_DEPTH_BBO_SKEW_NS (600ms) falls back to L1 and bumps fallback counter.
        write_test_depth_slot(
            &mut depth_buf,
            version_hdr,
            10,
            now_ms + 50,
            [(100.2, 5.0), (100.1, 10.0)],
            [(100.3, 4.0), (100.4, 8.0)],
        );
        fs::write(&depth_path, &depth_buf).unwrap();
        let before_fb = feed.depth_fallback_count();
        let h_skew_ok = feed
            .read_exchange(10)
            .expect("bounded async depth skew should stay L2");
        assert_eq!(h_skew_ok.bids.len(), 2);
        assert_eq!(h_skew_ok.asks.len(), 2);
        assert_eq!(feed.depth_fallback_count(), before_fb);

        depth_buf[d_off + 16..d_off + 24]
            .copy_from_slice(&((now_ms + 600) * 1_000_000).to_le_bytes());
        fs::write(&depth_path, &depth_buf).unwrap();
        let h3 = feed
            .read_exchange(10)
            .expect("excessive-skew L2 falls back to L1");
        assert_eq!(h3.bids.len(), 1);
        assert_eq!(h3.asks.len(), 1);
        assert_eq!(feed.depth_fallback_count(), before_fb + 1);

        // A previous large queue at the same price cannot supply liquidity after a touch update.
        let px_start = d_off + 24;
        depth_buf[d_off + 16..d_off + 24]
            .copy_from_slice(&((now_ms - 50) * 1_000_000).to_le_bytes());
        depth_buf[px_start + 8..px_start + 16].copy_from_slice(&500.0_f64.to_le_bytes());
        fs::write(&depth_path, &depth_buf).unwrap();
        let current = feed.read_exchange_fast(10).unwrap();
        assert_eq!(current.bids.len(), 1);
        assert_eq!(current.bids[0].size, 5.0);
        assert_eq!(feed.depth_fallback_count(), before_fb + 2);
        let h = &feed.reads[10];
        assert_eq!(
            (
                h.l2.load(Ordering::Relaxed),
                h.l1(),
                h.failed.load(Ordering::Relaxed),
                h.bbo_frames_seen.load(Ordering::Relaxed)
            ),
            (1, 4, 0, 1)
        );
        assert_eq!(
            (
                h.ladder.load(Ordering::Relaxed),
                h.skew.load(Ordering::Relaxed),
                h.touch_size.load(Ordering::Relaxed)
            ),
            (2, 1, 1)
        );
        assert_eq!(feed.reads[7].unreadable.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn corrupt_depth_magic_surfaces_unavailable_status_but_keeps_l1_bbo() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("generic_bbo_badmagic_{uid}.shm"));
        let depth_path = dir.join(format!("generic_depth_badmagic_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let now_ms: u64 = 1_700_000_000_000;
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 7, now_ms, 100.0, 100.1, 0);
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 10, now_ms, 100.2, 100.3, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        // Correct size depth file, but WRONG magic -> ShmDepthReader::open returns Err.
        let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
        let mut depth_buf = vec![0_u8; depth_total];
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(b"ALEPHTX_DEP_BAD\0");
        fs::write(&depth_path, &depth_buf).unwrap();

        let cfg = test_pair_cfg(&bbo_path, &depth_path);
        let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();

        // Degradation is observable with a reason rather than a silent None.
        match feed.depth_status() {
            DepthStatus::Unavailable(reason) => assert!(!reason.is_empty()),
            DepthStatus::Attached => panic!("corrupt-magic depth must not report Attached"),
        }

        // BBO/L1 path still serves; snapshot degrades to a single L1 level per side.
        let (p, h) = feed
            .read_pair()
            .expect("L1 BBO still readable with dark L2");
        assert_eq!(p.source_ms, now_ms);
        assert!(p.feeder_receipt_ms.is_none());
        assert_eq!(h.bids.len(), 1);
        assert_eq!(h.asks.len(), 1);
    }

    #[test]
    fn fast_pair_reader_decodes_stack_f64_levels_and_falls_back_cleanly() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("generic_bbo_fast_{uid}.shm"));
        let depth_path = dir.join(format!("generic_depth_fast_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let now_ms: u64 = 1_700_000_000_000;
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 7, now_ms, 100.0, 100.1, 0);
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 10, now_ms, 100.2, 100.3, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
        let mut depth_buf = vec![0_u8; depth_total];
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
        write_test_depth_slot(
            &mut depth_buf,
            version_hdr,
            10,
            now_ms,
            [(100.2, 5.0), (100.1, 9.0)],
            [(100.3, 4.0), (100.4, 8.0)],
        );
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
        let (p_fast, h_fast) = feed.read_pair_fast().expect("fast read should succeed");
        let (p_dec, h_dec) = feed.read_pair().expect("decimal read should succeed");
        assert_eq!(p_fast.source_ms, p_dec.source_ms);
        assert!(p_fast.feeder_receipt_ms.is_none());
        assert_eq!(h_fast.bids.len(), 2);
        assert_eq!(h_fast.asks.len(), 2);
        assert_eq!(h_dec.bids.len(), 2);
        assert_eq!(h_fast.bids[1].price, 100.1);
        assert_eq!(h_fast.asks[1].size, 8.0);
        assert!((p_fast.mid_f64() - 100.05).abs() < 1e-12);
        assert!((p_fast.spread_bps() - (0.1 / 100.05) * 10_000.0).abs() < 1e-9);
        assert!((p_fast.top_depth_imbalance() - (1.0 / 9.0)).abs() < 1e-12);

        let degenerate = FastBookSnapshot {
            bid_px: 0.0,
            ask_px: 0.0,
            bid_sz: 0.0,
            ask_sz: 0.0,
            ..p_fast
        };
        assert_eq!(degenerate.spread_bps(), 0.0);
        assert_eq!(degenerate.top_depth_imbalance(), 0.0);
    }

    #[test]
    fn abi_v2_propagates_feeder_receipt_ms_while_zero_stays_none() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("abi_v2_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("abi_v2_depth_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let src_ms: u64 = 1_700_000_000_000;
        let rx_ms_primary: u64 = 1_700_000_000_123;
        write_test_bbo_slot(
            &mut bbo_buf,
            version_hdr,
            7,
            src_ms,
            100.0,
            100.1,
            rx_ms_primary * 1_000_000 + 456_789,
        );
        write_test_bbo_slot(&mut bbo_buf, version_hdr, 10, src_ms, 100.0, 100.1, 0);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        let cfg = ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: bbo_path.display().to_string(),
            depth_shm_path: depth_path.display().to_string(),
            symbol_id: 0,
            primary_exchange_id: 7,
            hedge_exchange_id: 10,
        };
        let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();
        let (p_fast, h_fast) = feed.read_pair_fast().expect("fast read succeeds");
        assert_eq!(p_fast.source_ms, src_ms);
        assert_eq!(p_fast.feeder_receipt_ms, Some(rx_ms_primary));
        assert_eq!(h_fast.feeder_receipt_ms, None);

        let (p_dec, h_dec) = feed.read_pair().expect("decimal read succeeds");
        assert_eq!(p_dec.feeder_receipt_ms, Some(rx_ms_primary));
        assert_eq!(h_dec.feeder_receipt_ms, None);
    }

    #[test]
    fn cross_process_go_to_rust_shm_abi_v2_shadow_roundtrip() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("shadow_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("shadow_depth_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let feeder_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("feeder");
        let before_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let out = std::process::Command::new("go")
            .args([
                "run",
                "./cmd/shm-verify",
                "-matrix",
                bbo_path.to_str().unwrap(),
                "-depth",
                depth_path.to_str().unwrap(),
                "-mode",
                "write",
            ])
            .current_dir(&feeder_dir)
            .output()
            .expect("invoke Go shm-verify");
        assert!(
            out.status.success(),
            "Go shm-verify write failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let after_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let cfg_btc = ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: bbo_path.display().to_string(),
            depth_shm_path: depth_path.display().to_string(),
            symbol_id: 1001,
            primary_exchange_id: 1,
            hedge_exchange_id: 10,
        };
        let feed_btc = GenericShmBookFeed::open(&cfg_btc).unwrap().unwrap();
        assert_eq!(feed_btc.depth_status(), &DepthStatus::Attached);
        let hl_snap = feed_btc
            .read_exchange(1)
            .expect("Rust must decode Go-written HL slot");
        assert_eq!(hl_snap.source_ms, 1_763_800_000_001);
        let hl_rx = hl_snap
            .feeder_receipt_ms
            .expect("Go WriteBBO must populate ABI v2 feeder_receipt_ms");
        assert!(
            hl_rx >= before_ms.saturating_sub(1_000) && hl_rx <= after_ms.saturating_add(1_000),
            "unexpected feeder_receipt_ms={hl_rx} outside [{before_ms}, {after_ms}]"
        );
        assert_eq!(hl_snap.bids.len(), 5);
        assert_eq!(hl_snap.asks.len(), 5);

        let cfg_nvda = ShmPairFeedConfig {
            symbol_id: 1003,
            ..cfg_btc
        };
        let feed_nvda = GenericShmBookFeed::open(&cfg_nvda).unwrap().unwrap();
        let xyz_fast = feed_nvda
            .read_exchange_fast(10)
            .expect("Rust must decode Go-written TradeXYZ slot");
        assert_eq!(xyz_fast.source_ms, 1_763_800_000_010);
        assert!(xyz_fast.feeder_receipt_ms.is_some());
        assert_eq!(xyz_fast.bid_px, 145.10);
        assert_eq!(xyz_fast.ask_px, 145.15);

        // Invalidate BBO via Go process and verify Rust observes fail-closed None.
        let inv = std::process::Command::new("go")
            .args([
                "run",
                "./cmd/shm-verify",
                "-matrix",
                bbo_path.to_str().unwrap(),
                "-depth",
                depth_path.to_str().unwrap(),
                "-mode",
                "invalidate-bbo",
            ])
            .current_dir(&feeder_dir)
            .output()
            .expect("invoke Go shm-verify invalidate-bbo");
        assert!(
            inv.status.success(),
            "Go shm-verify invalidate-bbo failed: {}",
            String::from_utf8_lossy(&inv.stderr)
        );
        assert!(feed_btc.read_exchange_fast(1).is_none());
        assert!(feed_nvda.read_exchange_fast(10).is_none());
    }
}
