//! Concrete exchange-agnostic [`VenuePort`] adapters:
//! - [`ShmBookPort`]: sub-20 µs shared-memory BBO + L2 depth reader for any feeder exchange slot.
//! - [`PublicRestBookPort`]: live public orderbook adapter supporting Hyperliquid/TradeXYZ/Entropy,
//!   Arcus, BULK, Lighter, and Binance behind one neutral trait.
//! - [`HybridBookPort`]: SHM-first with automatic REST fallback and hit-rate counters.
//! - [`SimVenuePort`]: deterministic fault-injecting simulator for offline safety & parity tests.

use super::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use crate::exchanges::arcus::{ArcusInfo, Network as ArcusNetwork};
use crate::exchanges::bulk::BulkInfo;
use crate::exchanges::hyperliquid::{HyperliquidInfo, Network as HlNetwork};
use crate::shm_book::{GenericShmBookFeed, NormalizedBookSnapshot, ShmPairFeedConfig};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use crossbeam::channel;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type ShmReadRequest = (u8, channel::Sender<Option<NormalizedBookSnapshot>>);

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
                while let Ok((exchange_id, resp_tx)) = req_rx.recv() {
                    let snap = feed.read_exchange(exchange_id);
                    let _ = resp_tx.send(snap);
                }
            })
            .context("spawning SHM port reader thread")?;
        init_rx
            .recv()
            .context("SHM port thread terminated during init")??;
        Ok(Some(Self { req_tx }))
    }

    pub fn read_exchange(&self, exchange_id: u8) -> Option<NormalizedBookSnapshot> {
        let (resp_tx, resp_rx) = channel::bounded(1);
        self.req_tx.send((exchange_id, resp_tx)).ok()?;
        resp_rx.recv().ok().flatten()
    }
}

/// Read-only shared-memory book port wrapping [`SharedShmFeedHandle`] (`Send + Sync`, zero `unsafe`).
pub struct ShmBookPort {
    spec: VenueMarketSpec,
    exchange_id: u8,
    feed: SharedShmFeedHandle,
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
        })
    }

    pub fn try_read_sync(&self) -> Result<NormalizedLegBook> {
        let snap = self.feed.read_exchange(self.exchange_id).with_context(|| {
            format!(
                "SHM slot empty for {} (exchange_id={})",
                self.spec.venue, self.exchange_id
            )
        })?;
        NormalizedLegBook::try_from(&snap)
    }
}

#[async_trait]
impl VenuePort for ShmBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, _now_ms: u64) -> Result<NormalizedLegBook> {
        self.try_read_sync()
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
}

enum RestBackend {
    Hyperliquid(HyperliquidInfo),
    Arcus(ArcusInfo),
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
            VenueKind::Bulk => RestBackend::Bulk(BulkInfo::new()?),
            VenueKind::Lighter
            | VenueKind::LighterRobinhood
            | VenueKind::Binance
            | VenueKind::Extended => {
                let client = reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .user_agent("AlephTX/PairBasis")
                    .build()?;
                RestBackend::GenericHttp(client)
            }
        };
        Ok(Self { spec, backend })
    }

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
            RestBackend::Bulk(info) => {
                let bbo = info.bbo(&self.spec.market).await?;
                let bid = bbo.bid.context("BULK BBO missing bid")?;
                let ask = bbo.ask.context("BULK BBO missing ask")?;
                NormalizedLegBook::from_l1(bbo.timestamp_ms, now_ms, bid.px, bid.sz, ask.px, ask.sz)
            }
            RestBackend::GenericHttp(client) => match self.spec.venue {
                VenueKind::Lighter => {
                    Self::fetch_lighter_rest(
                        client,
                        "https://mainnet.zklighter.elliot.ai",
                        &self.spec.market,
                        now_ms,
                    )
                    .await
                }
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

    pub fn shm_hits(&self) -> u64 {
        self.shm_hits.load(Ordering::Relaxed)
    }

    pub fn rest_fallbacks(&self) -> u64 {
        self.rest_fallbacks.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl VenuePort for HybridBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm
            && let Ok(book) = shm.try_read_sync()
            && now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms
        {
            self.shm_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(book);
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
}

/// Scripted order outcome for deterministic fault-injection testing with [`SimVenuePort`].
#[derive(Debug, Clone)]
pub enum SimOrderOutcome {
    FillFull,
    FillRatio(Decimal),
    Reject(String),
    UncertainTimeout,
}

#[derive(Debug)]
struct SimInner {
    book: Option<NormalizedLegBook>,
    equity_usd: f64,
    position_qty: Decimal,
    open_orders_count: usize,
    authoritative_account: bool,
    fail_next_account_queries: usize,
    outcomes: VecDeque<SimOrderOutcome>,
    submitted: Vec<VenueOrderReq>,
    cancel_calls: usize,
    account_queries: usize,
}

/// Deterministic fault-injecting in-memory [`VenuePort`] for offline strategy & safety verification.
#[derive(Debug, Clone)]
pub struct SimVenuePort {
    spec: VenueMarketSpec,
    inner: Arc<Mutex<SimInner>>,
}

impl SimVenuePort {
    pub fn new(spec: VenueMarketSpec, initial_equity_usd: f64) -> Result<Self> {
        spec.validate()?;
        Ok(Self {
            spec,
            inner: Arc::new(Mutex::new(SimInner {
                book: None,
                equity_usd: initial_equity_usd,
                position_qty: Decimal::ZERO,
                open_orders_count: 0,
                authoritative_account: true,
                fail_next_account_queries: 0,
                outcomes: VecDeque::new(),
                submitted: Vec::new(),
                cancel_calls: 0,
                account_queries: 0,
            })),
        })
    }

    pub fn set_book(&self, book: NormalizedLegBook) {
        self.inner.lock().book = Some(book);
    }

    pub fn set_position(&self, qty: Decimal) {
        self.inner.lock().position_qty = qty;
    }

    pub fn set_open_orders(&self, count: usize) {
        self.inner.lock().open_orders_count = count;
    }

    pub fn set_equity(&self, equity_usd: f64) {
        self.inner.lock().equity_usd = equity_usd;
    }

    pub fn set_authoritative_account(&self, authoritative: bool) {
        self.inner.lock().authoritative_account = authoritative;
    }

    pub fn fail_next_account_queries(&self, n: usize) {
        self.inner.lock().fail_next_account_queries = n;
    }

    pub fn push_outcome(&self, outcome: SimOrderOutcome) {
        self.inner.lock().outcomes.push_back(outcome);
    }

    pub fn position(&self) -> Decimal {
        self.inner.lock().position_qty
    }

    pub fn submitted_orders(&self) -> Vec<VenueOrderReq> {
        self.inner.lock().submitted.clone()
    }

    pub fn cancel_calls(&self) -> usize {
        self.inner.lock().cancel_calls
    }

    pub fn account_queries(&self) -> usize {
        self.inner.lock().account_queries
    }
}

#[async_trait]
impl VenuePort for SimVenuePort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, _now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner
            .lock()
            .book
            .clone()
            .with_context(|| format!("SimVenuePort {} has no book loaded", self.spec.venue))
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let mut g = self.inner.lock();
        g.account_queries += 1;
        if g.fail_next_account_queries > 0 {
            g.fail_next_account_queries -= 1;
            bail!("injected account query failure on {}", self.spec.venue);
        }
        Ok(VenueAccountState {
            equity_usd: g.equity_usd,
            available_margin_usd: g.equity_usd,
            position_qty: g.position_qty,
            open_orders_count: g.open_orders_count,
            observed_at_ms: now_ms,
            is_authoritative: g.authoritative_account,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut g = self.inner.lock();
        g.submitted.push(req.clone());
        let outcome = g.outcomes.pop_front().unwrap_or(SimOrderOutcome::FillFull);
        let fill_px = g
            .book
            .as_ref()
            .map(|b| if req.is_buy { b.ask_px } else { b.bid_px })
            .unwrap_or(req.limit_price);
        let seq = g.submitted.len();
        match outcome {
            SimOrderOutcome::FillFull => {
                if req.is_buy {
                    g.position_qty += req.qty;
                } else {
                    g.position_qty -= req.qty;
                }
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(format!("sim-{}-{seq}", self.spec.venue)),
                    status: VenueOrderStatus::Filled,
                    filled_qty: req.qty,
                    avg_fill_price: Some(fill_px),
                    reason: None,
                })
            }
            SimOrderOutcome::FillRatio(ratio) => {
                let filled = (req.qty * ratio).max(Decimal::ZERO).min(req.qty);
                if req.is_buy {
                    g.position_qty += filled;
                } else {
                    g.position_qty -= filled;
                }
                let status = if filled == req.qty {
                    VenueOrderStatus::Filled
                } else if filled > Decimal::ZERO {
                    VenueOrderStatus::PartialFill
                } else {
                    VenueOrderStatus::Rejected
                };
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(format!("sim-{}-{seq}", self.spec.venue)),
                    status,
                    filled_qty: filled,
                    avg_fill_price: (filled > Decimal::ZERO).then_some(fill_px),
                    reason: (filled < req.qty).then(|| "partial_fill".to_owned()),
                })
            }
            SimOrderOutcome::Reject(msg) => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(msg),
            }),
            SimOrderOutcome::UncertainTimeout => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::UncertainTimeout,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("timeout_receipt_uncertain".to_owned()),
            }),
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        let mut g = self.inner.lock();
        g.cancel_calls += 1;
        let canceled = g.open_orders_count;
        g.open_orders_count = 0;
        Ok(canceled)
    }
}
