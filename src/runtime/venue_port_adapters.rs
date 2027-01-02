//! Concrete exchange-agnostic [`VenuePort`] adapters:
//! - [`ShmBookPort`]: sub-20 µs shared-memory BBO + L2 depth reader for any feeder exchange slot.
//! - [`PublicRestBookPort`]: live public orderbook adapter supporting Hyperliquid/TradeXYZ/Entropy,
//!   Arcus, BULK, Lighter, and Binance behind one neutral trait.
//! - [`HybridBookPort`]: SHM-first with automatic REST fallback and hit-rate counters.
//! - [`SimVenuePort`]: deterministic fault-injecting simulator for offline safety & parity tests.

#[path = "venue_port_sim.rs"]
mod sim;

pub use sim::{SimOrderOutcome, SimVenuePort};

use super::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::exchanges::arcus::{ArcusInfo, Network as ArcusNetwork};
#[cfg(feature = "venue-bulk")]
use crate::exchanges::bulk::BulkInfo;
use crate::exchanges::hyperliquid::{HyperliquidInfo, Network as HlNetwork};
use crate::shm_book::{
    AtomicDepthProvenance, DepthProvenance, FastBookSnapshot, GenericShmBookFeed,
    NormalizedBookSnapshot, ShmPairFeedConfig,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type ShmReadResponse = (Option<NormalizedBookSnapshot>, Option<DepthProvenance>);

const SHM_TOTALS_EMIT_INTERVAL_SECS: u64 = 60;
const MAX_PUBLIC_BOOK_BODY_BYTES: usize = 1_048_576;

struct SharedShmFeedInner {
    feed: GenericShmBookFeed,
    reader_id: u64,
    opened_at: Instant,
    last_report_secs: AtomicU64,
}

impl Drop for SharedShmFeedInner {
    fn drop(&mut self) {
        self.feed.emit_read_totals(self.reader_id);
    }
}

/// Lock-free `Send + Sync` shared handle to [`GenericShmBookFeed`].
///
/// Performs direct in-thread seqlock reads over `Arc` with zero thread spawns, zero per-read
/// heap allocations, zero locks, and zero Tokio worker blocking.
#[derive(Clone)]
pub struct SharedShmFeedHandle {
    inner: Arc<SharedShmFeedInner>,
}

impl SharedShmFeedHandle {
    pub fn open(cfg: &ShmPairFeedConfig) -> Result<Option<Self>> {
        cfg.validate()?;
        if !cfg.enabled {
            return Ok(None);
        }
        let Some(feed) = GenericShmBookFeed::open(cfg)? else {
            return Ok(None);
        };
        static NEXT_READER: AtomicU64 = AtomicU64::new(1);
        let reader_id = NEXT_READER.fetch_add(1, Ordering::Relaxed);
        Ok(Some(Self {
            inner: Arc::new(SharedShmFeedInner {
                feed,
                reader_id,
                opened_at: Instant::now(),
                last_report_secs: AtomicU64::new(0),
            }),
        }))
    }

    #[inline(always)]
    fn maybe_emit_periodic_totals(&self) {
        let elapsed = self.inner.opened_at.elapsed().as_secs();
        let last = self.inner.last_report_secs.load(Ordering::Relaxed);
        if elapsed.saturating_sub(last) >= SHM_TOTALS_EMIT_INTERVAL_SECS
            && self
                .inner
                .last_report_secs
                .compare_exchange(last, elapsed, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.inner.feed.emit_read_totals(self.inner.reader_id);
        }
    }

    #[inline(always)]
    pub fn read_exchange(&self, exchange_id: u8) -> Option<NormalizedBookSnapshot> {
        self.read_exchange_with_provenance(exchange_id).0
    }

    #[inline(always)]
    pub fn read_exchange_fast(&self, exchange_id: u8) -> Option<FastBookSnapshot> {
        let snap = self.inner.feed.read_exchange_fast(exchange_id);
        self.maybe_emit_periodic_totals();
        snap
    }

    #[inline(always)]
    pub fn read_exchange_with_provenance(&self, exchange_id: u8) -> ShmReadResponse {
        let out = self.inner.feed.read_exchange_with_provenance(exchange_id);
        self.maybe_emit_periodic_totals();
        out
    }
}

const DEFAULT_SHM_MAX_AGE_MS: u64 = 5_000;
const DEFAULT_SHM_MAX_CLOCK_SKEW_MS: u64 = 5_000;

/// Fail-closed SHM book freshness predicate aligned with `BasisCoreConfig` receipt/source bounds.
///
/// Rejects future `receipt_ms > now_ms` (never saturating to zero), expired receipt age,
/// future-skewed `source_ms > receipt_ms + max_skew_ms`, and frozen stale `source_ms` snapshots
/// that were re-stamped with a fresh feeder receipt timestamp.
pub(crate) fn shm_book_is_fresh(
    book: &NormalizedLegBook,
    now_ms: u64,
    max_age_ms: u64,
    max_skew_ms: u64,
) -> bool {
    if now_ms == 0 || book.receipt_ms == 0 || book.receipt_ms > now_ms {
        return false;
    }
    if now_ms - book.receipt_ms > max_age_ms {
        return false;
    }
    if book.source_ms == 0 || book.source_ms > book.receipt_ms.saturating_add(max_skew_ms) {
        return false;
    }
    now_ms.saturating_sub(book.source_ms) <= max_age_ms.saturating_add(max_skew_ms)
}

/// Lock-free read-only shared-memory book port wrapping [`SharedShmFeedHandle`] (`Send + Sync`, zero `unsafe`).
pub struct ShmBookPort {
    spec: VenueMarketSpec,
    exchange_id: u8,
    feed: SharedShmFeedHandle,
    max_shm_age_ms: u64,
    max_clock_skew_ms: u64,
    last_provenance: AtomicDepthProvenance,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedShmFeedHandle>();
    assert_send_sync::<ShmBookPort>();
};

#[derive(Clone, Copy, Debug)]
enum ShmReadReject {
    EmptySlot,
    MissingReceiptMs,
    InvalidFields,
}

impl ShmBookPort {
    pub fn open(spec: VenueMarketSpec, cfg: &ShmPairFeedConfig) -> Result<Self> {
        spec.validate()?;
        let exchange_id = spec
            .shm_exchange_id
            .unwrap_or_else(|| spec.venue.default_shm_exchange_id());
        let feed = SharedShmFeedHandle::open(cfg)?
            .context("ShmPairFeedConfig is disabled; cannot open ShmBookPort")?;
        Ok(Self {
            spec,
            exchange_id,
            feed,
            max_shm_age_ms: DEFAULT_SHM_MAX_AGE_MS,
            max_clock_skew_ms: DEFAULT_SHM_MAX_CLOCK_SKEW_MS,
            last_provenance: AtomicDepthProvenance::default(),
        })
    }

    pub fn from_shared_feed(
        spec: VenueMarketSpec,
        exchange_id: u8,
        feed: SharedShmFeedHandle,
    ) -> Result<Self> {
        spec.validate()?;
        Ok(Self {
            spec,
            exchange_id,
            feed,
            max_shm_age_ms: DEFAULT_SHM_MAX_AGE_MS,
            max_clock_skew_ms: DEFAULT_SHM_MAX_CLOCK_SKEW_MS,
            last_provenance: AtomicDepthProvenance::default(),
        })
    }

    /// Last per-read SHM depth provenance recorded for this venue's exchange slot.
    pub fn last_depth_provenance(&self) -> Option<DepthProvenance> {
        self.last_provenance.load()
    }

    pub(crate) fn clear_last_depth_provenance(&self) {
        self.last_provenance.store(None);
    }

    #[must_use]
    pub fn with_freshness(mut self, max_shm_age_ms: u64, max_clock_skew_ms: u64) -> Self {
        self.max_shm_age_ms = max_shm_age_ms;
        self.max_clock_skew_ms = max_clock_skew_ms;
        self
    }

    #[cfg(test)]
    pub(crate) fn exchange_id(&self) -> u8 {
        self.exchange_id
    }

    /// Zero-allocation stack snapshot read with identical receipt/BBO validation and provenance tracking.
    #[inline]
    fn try_read_valid_snapshot(
        &self,
    ) -> std::result::Result<(NormalizedBookSnapshot, u64), ShmReadReject> {
        let (snap_opt, prov) = self.feed.read_exchange_with_provenance(self.exchange_id);
        let Some(snap) = snap_opt else {
            self.clear_last_depth_provenance();
            return Err(ShmReadReject::EmptySlot);
        };
        let Some(receipt_ms) = snap.feeder_receipt_ms else {
            self.clear_last_depth_provenance();
            return Err(ShmReadReject::MissingReceiptMs);
        };
        if !(snap.source_ms > 0
            && receipt_ms > 0
            && snap.bid_px > Decimal::ZERO
            && snap.ask_px > snap.bid_px
            && snap.bid_sz > Decimal::ZERO
            && snap.ask_sz > Decimal::ZERO)
        {
            self.clear_last_depth_provenance();
            return Err(ShmReadReject::InvalidFields);
        }
        self.last_provenance.store(prov);
        Ok((snap, receipt_ms))
    }

    #[cold]
    fn format_read_reject(&self, reject: ShmReadReject) -> anyhow::Error {
        match reject {
            ShmReadReject::EmptySlot => anyhow::anyhow!(
                "SHM slot empty for {} (exchange_id={})",
                self.spec.venue,
                self.exchange_id
            ),
            ShmReadReject::MissingReceiptMs => {
                anyhow::anyhow!("NormalizedBookSnapshot missing independent feeder_receipt_ms")
            }
            ShmReadReject::InvalidFields => {
                anyhow::anyhow!("invalid NormalizedBookSnapshot fields")
            }
        }
    }

    #[inline]
    fn write_snapshot_into(
        snap: &NormalizedBookSnapshot,
        receipt_ms: u64,
        dst: &mut NormalizedLegBook,
    ) {
        dst.source_ms = snap.source_ms;
        dst.receipt_ms = receipt_ms;
        dst.bid_px = snap.bid_px;
        dst.bid_sz = snap.bid_sz;
        dst.ask_px = snap.ask_px;
        dst.ask_sz = snap.ask_sz;
        dst.bids.clear();
        dst.bids.extend_from_slice(snap.bids.as_slice());
        dst.asks.clear();
        dst.asks.extend_from_slice(snap.asks.as_slice());
    }

    /// Zero-allocation stack snapshot read with identical receipt/BBO validation and provenance tracking.
    #[inline]
    pub fn try_read_snapshot(&self) -> Result<NormalizedBookSnapshot> {
        match self.try_read_valid_snapshot() {
            Ok((snap, _)) => Ok(snap),
            Err(reject) => Err(self.format_read_reject(reject)),
        }
    }

    /// Zero-allocation in-place read into a caller-reused [`NormalizedLegBook`] buffer.
    ///
    /// Performs zero heap allocations when `dst.bids` and `dst.asks` already hold capacity for
    /// [`crate::shm_book::MAX_SHM_DEPTH_LEVELS`] (5) levels.
    #[inline]
    pub fn try_read_sync_into(&self, dst: &mut NormalizedLegBook) -> Result<()> {
        let (snap, receipt_ms) = self
            .try_read_valid_snapshot()
            .map_err(|reject| self.format_read_reject(reject))?;
        Self::write_snapshot_into(&snap, receipt_ms, dst);
        Ok(())
    }

    /// Zero-allocation freshness-checked read into a caller-reused [`NormalizedLegBook`] buffer.
    ///
    /// Returns `false` (without allocating) if the SHM slot is empty, invalid, or fails freshness.
    /// Note: on `false`, `dst` may still hold prior-tick or stale values and must not be consumed.
    #[must_use]
    #[inline]
    pub fn try_read_fresh_into(
        &self,
        now_ms: u64,
        max_age_override_ms: Option<u64>,
        dst: &mut NormalizedLegBook,
    ) -> bool {
        let Ok((snap, receipt_ms)) = self.try_read_valid_snapshot() else {
            return false;
        };
        Self::write_snapshot_into(&snap, receipt_ms, dst);
        if self.is_fresh_book(dst, now_ms, max_age_override_ms) {
            true
        } else {
            self.clear_last_depth_provenance();
            false
        }
    }

    pub fn try_read_sync(&self) -> Result<NormalizedLegBook> {
        let (snap_opt, prov) = self.feed.read_exchange_with_provenance(self.exchange_id);
        let Some(snap) = snap_opt else {
            self.clear_last_depth_provenance();
            bail!(
                "SHM slot empty for {} (exchange_id={})",
                self.spec.venue,
                self.exchange_id
            );
        };
        let book = match NormalizedLegBook::try_from(&snap) {
            Ok(book) => book,
            Err(err) => {
                self.clear_last_depth_provenance();
                return Err(err);
            }
        };
        self.last_provenance.store(prov);
        Ok(book)
    }

    fn is_fresh_book(
        &self,
        book: &NormalizedLegBook,
        now_ms: u64,
        max_age_override_ms: Option<u64>,
    ) -> bool {
        let max_age = max_age_override_ms.unwrap_or(self.max_shm_age_ms);
        // When live callers sample `now_ms` just before a cross-core SHM write crosses a 1 ms
        // integer boundary, re-sample host wall time post-read (bounded to `[now_ms, now_ms+1s]`)
        // so fresh live ticks are never dropped while VirtualClock tests & corrupt future books
        // remain strictly fail-closed.
        let eval_now_ms = if now_ms > 0 && book.receipt_ms > now_ms {
            let wall_ms = aleph_domain::Clock::now_unix_ms(&aleph_domain::SystemClock);
            if wall_ms >= now_ms && wall_ms.saturating_sub(now_ms) <= 1_000 {
                wall_ms
            } else {
                now_ms
            }
        } else {
            now_ms
        };
        shm_book_is_fresh(book, eval_now_ms, max_age, self.max_clock_skew_ms)
    }

    pub fn try_read_fresh(
        &self,
        now_ms: u64,
        max_age_override_ms: Option<u64>,
    ) -> Option<NormalizedLegBook> {
        let book = self.try_read_sync().ok()?;
        if self.is_fresh_book(&book, now_ms, max_age_override_ms) {
            Some(book)
        } else {
            self.clear_last_depth_provenance();
            None
        }
    }
}

#[async_trait]
impl VenuePort for ShmBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let book = self.try_read_sync()?;
        if !self.is_fresh_book(&book, now_ms, None) {
            self.clear_last_depth_provenance();
            bail!(
                "SHM book stale or future for {} (exchange_id={})",
                self.spec.venue,
                self.exchange_id
            );
        }
        Ok(book)
    }

    async fn fetch_account(&self, _now_ms: u64) -> Result<VenueAccountState> {
        bail!("ShmBookPort is read-only market data and does not provide account state")
    }

    async fn submit_order(&self, _req: &VenueOrderReq) -> Result<VenueOrderResult> {
        bail!("ShmBookPort is read-only market data and cannot submit orders")
    }

    async fn cancel_all(&self) -> Result<usize> {
        bail!("ShmBookPort is read-only market data and cannot cancel orders")
    }

    fn has_fast_book_feed(&self) -> bool {
        true
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.try_read_fresh(now_ms, None)
    }
}

enum RestBackend {
    Hyperliquid(HyperliquidInfo),
    Arcus(ArcusInfo),
    #[cfg(feature = "venue-bulk")]
    Bulk(BulkInfo),
    GenericHttp(reqwest::Client),
}

/// Live read-only public REST orderbook port supporting every onboarded exchange neutrally.
pub struct PublicRestBookPort {
    spec: VenueMarketSpec,
    backend: RestBackend,
}

impl PublicRestBookPort {
    pub fn new(spec: VenueMarketSpec) -> Result<Self> {
        spec.validate()?;
        let backend = match spec.venue {
            VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy => {
                RestBackend::Hyperliquid(HyperliquidInfo::new(HlNetwork::Mainnet)?)
            }
            VenueKind::Arcus => RestBackend::Arcus(ArcusInfo::new(ArcusNetwork::Mainnet)?),
            #[cfg(feature = "venue-bulk")]
            VenueKind::Bulk => RestBackend::Bulk(BulkInfo::new()?),
            #[cfg(not(feature = "venue-bulk"))]
            VenueKind::Bulk => {
                bail!(
                    "venue `bulk` is disabled in this build (compile with `--features venue-bulk`)"
                )
            }
            #[cfg(not(feature = "venue-lighter"))]
            VenueKind::Lighter | VenueKind::LighterRobinhood => {
                bail!(
                    "venue `{}` is disabled in this build (compile with `--features venue-lighter`)",
                    spec.venue
                )
            }
            #[cfg(feature = "venue-lighter")]
            VenueKind::Lighter | VenueKind::LighterRobinhood => {
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .user_agent("AlephTX/PairBasis")
                    .build()?;
                RestBackend::GenericHttp(client)
            }
            VenueKind::Binance | VenueKind::Extended => {
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .user_agent("AlephTX/PairBasis")
                    .build()?;
                RestBackend::GenericHttp(client)
            }
        };
        Ok(Self { spec, backend })
    }

    #[cfg(test)]
    #[cfg(feature = "venue-bulk")]
    pub(crate) fn new_bulk_with_base(spec: VenueMarketSpec, base_url: String) -> Result<Self> {
        spec.validate()?;
        ensure!(spec.venue == VenueKind::Bulk, "expected VenueKind::Bulk");
        Ok(Self {
            spec,
            backend: RestBackend::Bulk(BulkInfo::with_base(Some(base_url))?),
        })
    }

    #[cfg(feature = "venue-lighter")]
    async fn fetch_lighter_rest(
        client: &reqwest::Client,
        base_url: &str,
        market: &str,
        now_ms: u64,
    ) -> Result<NormalizedLegBook> {
        let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market}&limit=5");
        let resp = client.get(&url).send().await?;
        let body: serde_json::Value =
            aleph_transport::http_rest::check_bounded_response_waf_and_json(
                resp,
                &url,
                MAX_PUBLIC_BOOK_BODY_BYTES,
            )
            .await?;
        let parse_side = |key: &str| -> Result<Vec<(Decimal, Decimal)>> {
            let arr = body
                .get(key)
                .and_then(serde_json::Value::as_array)
                .with_context(|| format!("missing {key} in Lighter orderBookOrders"))?;
            let mut out = Vec::with_capacity(arr.len().min(5));
            for row in arr.iter().take(5) {
                let px_s = row
                    .get("price")
                    .and_then(serde_json::Value::as_str)
                    .context("missing Lighter level price")?;
                let sz_s = row
                    .get("remaining_base_amount")
                    .and_then(serde_json::Value::as_str)
                    .context("missing Lighter level size")?;
                let px = Decimal::from_str(px_s)?;
                let sz = Decimal::from_str(sz_s)?;
                if px > Decimal::ZERO && sz > Decimal::ZERO {
                    out.push((px, sz));
                }
            }
            Ok(out)
        };
        let bids = parse_side("bids")?;
        let asks = parse_side("asks")?;
        let (bid_px, bid_sz) = *bids.first().context("empty Lighter bids")?;
        let (ask_px, ask_sz) = *asks.first().context("empty Lighter asks")?;
        ensure!(bid_px < ask_px, "crossed Lighter book");
        Ok(NormalizedLegBook {
            source_ms: now_ms,
            receipt_ms: now_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids,
            asks,
        })
    }

    async fn fetch_binance_rest(
        client: &reqwest::Client,
        symbol: &str,
        now_ms: u64,
    ) -> Result<NormalizedLegBook> {
        let url = format!("https://fapi.binance.com/fapi/v1/depth?symbol={symbol}&limit=5");
        let resp = client.get(&url).send().await?;
        let body: serde_json::Value =
            aleph_transport::http_rest::check_bounded_response_waf_and_json(
                resp,
                &url,
                MAX_PUBLIC_BOOK_BODY_BYTES,
            )
            .await?;
        let source_ms = body
            .get("E")
            .and_then(serde_json::Value::as_u64)
            .filter(|&ts| ts > 0)
            .unwrap_or(now_ms);
        let parse_side = |key: &str| -> Result<Vec<(Decimal, Decimal)>> {
            let arr = body
                .get(key)
                .and_then(serde_json::Value::as_array)
                .with_context(|| format!("missing {key} in Binance depth"))?;
            let mut out = Vec::with_capacity(arr.len().min(5));
            for row in arr.iter().take(5) {
                let px = Decimal::from_str(
                    row.get(0)
                        .and_then(serde_json::Value::as_str)
                        .context("missing Binance px")?,
                )?;
                let sz = Decimal::from_str(
                    row.get(1)
                        .and_then(serde_json::Value::as_str)
                        .context("missing Binance sz")?,
                )?;
                if px > Decimal::ZERO && sz > Decimal::ZERO {
                    out.push((px, sz));
                }
            }
            Ok(out)
        };
        let bids = parse_side("bids")?;
        let asks = parse_side("asks")?;
        let (bid_px, bid_sz) = *bids.first().context("empty Binance bids")?;
        let (ask_px, ask_sz) = *asks.first().context("empty Binance asks")?;
        ensure!(bid_px < ask_px, "crossed Binance book");
        Ok(NormalizedLegBook {
            source_ms,
            receipt_ms: now_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids,
            asks,
        })
    }
}

#[async_trait]
impl VenuePort for PublicRestBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        ensure!(now_ms > 0, "now_ms must be positive");
        match &self.backend {
            RestBackend::Hyperliquid(info) => {
                let book = info.l2_book(&self.spec.market).await?;
                Ok(NormalizedLegBook {
                    source_ms: book.bbo.timestamp_ms,
                    receipt_ms: now_ms,
                    bid_px: book.bbo.bid,
                    bid_sz: book.bbo.bid_size,
                    ask_px: book.bbo.ask,
                    ask_sz: book.bbo.ask_size,
                    bids: book.bids,
                    asks: book.asks,
                })
            }
            RestBackend::Arcus(info) => {
                let book = info.bbo(&self.spec.market).await?;
                let bid = book.best_bid.context("Arcus BBO missing bid")?;
                let ask = book.best_ask.context("Arcus BBO missing ask")?;
                let source_ms = if book.timestamp > 10_000_000_000_000 {
                    book.timestamp / 1_000
                } else {
                    book.timestamp
                };
                NormalizedLegBook::from_l1(
                    source_ms, now_ms, bid.price, bid.size, ask.price, ask.size,
                )
            }
            #[cfg(feature = "venue-bulk")]
            RestBackend::Bulk(info) => {
                let bbo = info.bbo(&self.spec.market).await?;
                let bid = bbo.bid.context("BULK BBO missing bid")?;
                let ask = bbo.ask.context("BULK BBO missing ask")?;
                NormalizedLegBook::from_l1(bbo.timestamp_ms, now_ms, bid.px, bid.sz, ask.px, ask.sz)
            }
            RestBackend::GenericHttp(client) => match self.spec.venue {
                #[cfg(feature = "venue-lighter")]
                VenueKind::Lighter => {
                    Self::fetch_lighter_rest(
                        client,
                        "https://mainnet.zklighter.elliot.ai",
                        &self.spec.market,
                        now_ms,
                    )
                    .await
                }
                #[cfg(feature = "venue-lighter")]
                VenueKind::LighterRobinhood => {
                    Self::fetch_lighter_rest(
                        client,
                        "https://mainnet.robinhood.elliot.ai",
                        &self.spec.market,
                        now_ms,
                    )
                    .await
                }
                VenueKind::Binance => {
                    Self::fetch_binance_rest(client, &self.spec.market, now_ms).await
                }
                other => bail!("public REST book fetch not implemented for venue {other}"),
            },
        }
    }

    async fn fetch_account(&self, _now_ms: u64) -> Result<VenueAccountState> {
        bail!("PublicRestBookPort is read-only and does not provide private account state")
    }

    async fn submit_order(&self, _req: &VenueOrderReq) -> Result<VenueOrderResult> {
        bail!("PublicRestBookPort is read-only and cannot submit orders")
    }

    async fn cancel_all(&self) -> Result<usize> {
        bail!("PublicRestBookPort is read-only and cannot cancel orders")
    }
}

/// SHM-first book port with automatic public REST fallback and explicit hit counters.
pub struct HybridBookPort {
    spec: VenueMarketSpec,
    shm: Option<ShmBookPort>,
    rest: PublicRestBookPort,
    max_shm_age_ms: u64,
    shm_hits: AtomicU64,
    rest_fallbacks: AtomicU64,
}

impl HybridBookPort {
    pub fn new(
        spec: VenueMarketSpec,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
    ) -> Result<Self> {
        let rest = PublicRestBookPort::new(spec.clone())?;
        Ok(Self {
            spec,
            shm,
            rest,
            max_shm_age_ms,
            shm_hits: AtomicU64::new(0),
            rest_fallbacks: AtomicU64::new(0),
        })
    }

    #[cfg(test)]
    #[cfg(feature = "venue-bulk")]
    pub(crate) fn with_rest(
        spec: VenueMarketSpec,
        shm: Option<ShmBookPort>,
        rest: PublicRestBookPort,
        max_shm_age_ms: u64,
    ) -> Self {
        Self {
            spec,
            shm,
            rest,
            max_shm_age_ms,
            shm_hits: AtomicU64::new(0),
            rest_fallbacks: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn shm_exchange_id(&self) -> Option<u8> {
        self.shm.as_ref().map(ShmBookPort::exchange_id)
    }

    pub fn shm_hits(&self) -> u64 {
        self.shm_hits.load(Ordering::Relaxed)
    }

    pub fn rest_fallbacks(&self) -> u64 {
        self.rest_fallbacks.load(Ordering::Relaxed)
    }

    pub fn last_depth_provenance(&self) -> Option<DepthProvenance> {
        self.shm
            .as_ref()
            .and_then(ShmBookPort::last_depth_provenance)
    }
}

#[async_trait]
impl VenuePort for HybridBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm {
            if let Some(book) = shm.try_read_fresh(now_ms, Some(self.max_shm_age_ms)) {
                self.shm_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(book);
            }
            shm.clear_last_depth_provenance();
        }
        self.rest_fallbacks.fetch_add(1, Ordering::Relaxed);
        self.rest.fetch_book(now_ms).await
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.rest.fetch_account(now_ms).await
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.rest.submit_order(req).await
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.rest.cancel_all().await
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.shm
            .as_ref()?
            .try_read_fresh(now_ms, Some(self.max_shm_age_ms))
    }
}

#[cfg(test)]
mod adapter_tests {
    use super::*;
    use crate::shm_depth_reader::DEPTH_MAGIC_V12;
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};

    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn test_spec(venue: VenueKind, market: &str, shm_ex: u8) -> VenueMarketSpec {
        VenueMarketSpec {
            venue,
            market: market.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "default".to_owned(),
            settlement_currency: None,
            maker_fee_bps: 0.0,
            taker_fee_bps: 1.0,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 3),
            min_order_size: Decimal::new(1, 3),
            min_order_notional_usd: 10.0,
            shm_exchange_id: Some(shm_ex),
            shm_symbol_id: Some(0),
        }
    }

    #[test]
    fn shared_shm_feed_and_port_support_concurrent_lock_free_reads_and_in_place_parity() {
        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("adapter_lockfree_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("adapter_lockfree_depth_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let hdr = NUM_SYMBOLS * 8;
        let mut bbo_buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
        bbo_buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        let mut depth_buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
        depth_buf[hdr + 184..hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);

        let ts_ms: u64 = 1_795_000_000_000;
        for (exch, bid, ask) in [(7_u8, 100.0_f64, 100.2_f64), (10_u8, 100.3_f64, 100.5_f64)] {
            let b_off = hdr + usize::from(exch) * 64;
            bbo_buf[b_off..b_off + 4].copy_from_slice(&2_u32.to_le_bytes());
            bbo_buf[b_off + 4] = 1;
            bbo_buf[b_off + 5] = exch;
            bbo_buf[b_off + 8..b_off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
            bbo_buf[b_off + 16..b_off + 24].copy_from_slice(&bid.to_le_bytes());
            bbo_buf[b_off + 24..b_off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
            bbo_buf[b_off + 32..b_off + 40].copy_from_slice(&ask.to_le_bytes());
            bbo_buf[b_off + 40..b_off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
            bbo_buf[b_off + 48..b_off + 56]
                .copy_from_slice(&((ts_ms + 5) * 1_000_000).to_ne_bytes());

            let d_off = hdr + usize::from(exch) * 256;
            depth_buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
            depth_buf[d_off + 4] = exch;
            depth_buf[d_off + 16..d_off + 24].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
            for (i, (px, sz)) in [(bid, 5.0_f64), (bid - 0.1, 10.0_f64)]
                .into_iter()
                .enumerate()
            {
                let p = d_off + 24 + i * 16;
                depth_buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
                depth_buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
            }
            for (i, (px, sz)) in [(ask, 4.0_f64), (ask + 0.1, 8.0_f64)]
                .into_iter()
                .enumerate()
            {
                let p = d_off + 104 + i * 16;
                depth_buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
                depth_buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
            }
        }
        std::fs::write(&bbo_path, &bbo_buf).unwrap();
        std::fs::write(&depth_path, &depth_buf).unwrap();

        let cfg = ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: bbo_path.display().to_string(),
            depth_shm_path: depth_path.display().to_string(),
            symbol_id: 0,
            primary_exchange_id: 7,
            hedge_exchange_id: 10,
        };
        let feed = SharedShmFeedHandle::open(&cfg).unwrap().unwrap();
        let p_port = Arc::new(
            ShmBookPort::from_shared_feed(
                test_spec(VenueKind::Arcus, "NVDA-USD", 7),
                7,
                feed.clone(),
            )
            .unwrap(),
        );
        let h_port = Arc::new(
            ShmBookPort::from_shared_feed(test_spec(VenueKind::TradeXyz, "xyz:NVDA", 10), 10, feed)
                .unwrap(),
        );

        let expected_p = p_port.try_read_sync().unwrap();
        let mut reused = NormalizedLegBook {
            source_ms: 0,
            receipt_ms: 0,
            bid_px: Decimal::ZERO,
            bid_sz: Decimal::ZERO,
            ask_px: Decimal::ZERO,
            ask_sz: Decimal::ZERO,
            bids: Vec::with_capacity(crate::shm_book::MAX_SHM_DEPTH_LEVELS),
            asks: Vec::with_capacity(crate::shm_book::MAX_SHM_DEPTH_LEVELS),
        };
        p_port.try_read_sync_into(&mut reused).unwrap();
        assert_eq!(reused, expected_p);
        assert_eq!(reused.bids.len(), 2);
        assert_eq!(reused.asks.len(), 2);
        assert!(p_port.try_read_fresh_into(ts_ms + 50, None, &mut reused));
        assert!(!p_port.try_read_fresh_into(ts_ms + 60_000, None, &mut reused));
        assert!(p_port.last_depth_provenance().is_none());

        let t1 = {
            let p = Arc::clone(&p_port);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let snap = p.try_read_snapshot().unwrap();
                    assert_eq!(snap.bids.len(), 2);
                    assert_eq!(snap.source_ms, ts_ms);
                }
            })
        };
        let t2 = {
            let h = Arc::clone(&h_port);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    let snap = h.try_read_snapshot().unwrap();
                    assert_eq!(snap.asks.len(), 2);
                    assert_eq!(snap.source_ms, ts_ms);
                }
            })
        };
        t1.join().unwrap();
        t2.join().unwrap();
    }

    #[cfg(feature = "venue-lighter")]
    #[tokio::test]
    async fn fetch_lighter_rest_routes_through_waf_and_bounded_json_guard() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let resp =
                "HTTP/1.1 200 OK\r\nx-amzn-waf-action: challenge\r\nContent-Length: 2\r\n\r\n{}";
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let err = PublicRestBookPort::fetch_lighter_rest(
            &client,
            &format!("http://{addr}"),
            "110",
            1_795_000_000_000,
        )
        .await
        .expect_err("WAF challenge response must be rejected");
        srv.await.unwrap();
        let msg = format!("{err:#}");
        assert!(
            aleph_transport::http_rest::is_waf_or_405(None, &msg),
            "expected WAF-classified error, got: {msg}"
        );
    }
}
