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
    DepthProvenance, GenericShmBookFeed, NormalizedBookSnapshot, ShmPairFeedConfig,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use crossbeam::channel;
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type ShmReadResponse = (Option<NormalizedBookSnapshot>, Option<DepthProvenance>);
type ShmReadRequest = (u8, channel::Sender<ShmReadResponse>);

/// `Send + Sync` handle to a dedicated OS thread owning `!Send` [`GenericShmBookFeed`].
/// Zero `unsafe`; thread exits cleanly when all handles drop.
#[derive(Clone)]
pub struct SharedShmFeedHandle {
    req_tx: channel::Sender<ShmReadRequest>,
}

impl SharedShmFeedHandle {
    pub fn open(cfg: &ShmPairFeedConfig) -> Result<Option<Self>> {
        cfg.validate()?;
        if !cfg.enabled {
            return Ok(None);
        }
        let cfg_cloned = cfg.clone();
        let (init_tx, init_rx) = channel::bounded::<Result<()>>(1);
        let (req_tx, req_rx) = channel::bounded::<ShmReadRequest>(16);
        std::thread::Builder::new()
            .name("aleph-shm-port".to_owned())
            .spawn(move || {
                let mut feed = match GenericShmBookFeed::open(&cfg_cloned) {
                    Ok(Some(feed)) => {
                        let _ = init_tx.send(Ok(()));
                        feed
                    }
                    Ok(None) => {
                        let _ = init_tx.send(Err(anyhow::anyhow!("SHM feed disabled")));
                        return;
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                // Emit cumulative per-key counters off the trading thread, only
                // after returning the requested book. No extra IPC per read.
                static NEXT_READER: AtomicU64 = AtomicU64::new(1);
                let reader = NEXT_READER.fetch_add(1, Ordering::Relaxed);
                let mut reported = std::time::Instant::now();
                while let Ok((exchange_id, resp_tx)) = req_rx.recv() {
                    let snap = feed.read_exchange(exchange_id);
                    let prov = feed.last_depth_provenance(exchange_id);
                    let _ = resp_tx.send((snap, prov));
                    if reported.elapsed() >= Duration::from_secs(60) {
                        feed.emit_read_totals(reader);
                        reported = std::time::Instant::now();
                    }
                }
                feed.emit_read_totals(reader);
            })
            .context("spawning SHM port reader thread")?;
        init_rx
            .recv()
            .context("SHM port thread terminated during init")??;
        Ok(Some(Self { req_tx }))
    }

    pub fn read_exchange(&self, exchange_id: u8) -> Option<NormalizedBookSnapshot> {
        self.read_exchange_with_provenance(exchange_id).0
    }

    pub fn read_exchange_with_provenance(&self, exchange_id: u8) -> ShmReadResponse {
        let (resp_tx, resp_rx) = channel::bounded(1);
        if self.req_tx.send((exchange_id, resp_tx)).is_err() {
            return (None, None);
        }
        resp_rx.recv().unwrap_or((None, None))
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

/// Read-only shared-memory book port wrapping [`SharedShmFeedHandle`] (`Send + Sync`, zero `unsafe`).
pub struct ShmBookPort {
    spec: VenueMarketSpec,
    exchange_id: u8,
    feed: SharedShmFeedHandle,
    max_shm_age_ms: u64,
    max_clock_skew_ms: u64,
    last_provenance: Mutex<Option<DepthProvenance>>,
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
            last_provenance: Mutex::new(None),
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
            last_provenance: Mutex::new(None),
        })
    }

    /// Last per-read SHM depth provenance recorded for this venue's exchange slot.
    pub fn last_depth_provenance(&self) -> Option<DepthProvenance> {
        self.last_provenance.lock().ok().and_then(|g| *g)
    }

    pub(crate) fn clear_last_depth_provenance(&self) {
        if let Ok(mut guard) = self.last_provenance.lock() {
            *guard = None;
        }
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
        if let Ok(mut guard) = self.last_provenance.lock() {
            *guard = prov;
        }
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
        let body: serde_json::Value = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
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
        let body: serde_json::Value = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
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
