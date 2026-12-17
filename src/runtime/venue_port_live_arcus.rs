//! Live [`VenuePort`] backed by Arcus REST/Ed25519 + optional SHM fast book.
//!
//! Mirrors [`super::hl::HyperliquidLivePort`] process-wide sharing invariants:
//! - Shares ONE [`ArcusTrading`] instance (and its monotonic `last_timestamp: AtomicU64` + TLS
//!   keep-alive pool) per `(account_address, account_index, signer_key_digest)`.
//! - Caches `/v1/markets` for `60 s` so `N`-slot portfolio startup calls `/v1/markets` once.
//! - Caches account summary, positions, and complete open orders for `1.5 s` per
//!   `(account_address, account_index)` and invalidates before & after every order submission or
//!   cancel, reducing `N`-slot periodic reconciliation from `3 * N` REST calls to `3`.

use super::super::adapters::ShmBookPort;
use super::super::{
    OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use super::{
    VerificationReads, classify_arcus_order_lookup, compute_arcus_order_vwap, env_val,
    hydrate_spec_sizing, is_arcus_order_open, quantize_price_for_tick, quantize_qty_for_step,
    terminal_arcus_order_fill,
};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, ExecutionError as ArcusExecErr,
    HistoryWindow, LimitOrder as ArcusLimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
pub(crate) struct CachedArcusAccountSnap {
    pub(crate) observed_at: Instant,
    pub(crate) equity_usd: f64,
    pub(crate) available_margin_usd: f64,
    pub(crate) positions_by_market: BTreeMap<u16, Decimal>,
    pub(crate) open_orders_by_market: BTreeMap<u16, usize>,
}

type ArcusAccountCacheKey = (String, u8);
type ArcusTradingCacheKey = (String, u8, String);
type ArcusMarketsCache = Option<(Instant, Vec<ArcusMarket>)>;
type ArcusAccountCache = BTreeMap<ArcusAccountCacheKey, CachedArcusAccountSnap>;
type ArcusTradingCache = BTreeMap<ArcusTradingCacheKey, Arc<ArcusTrading>>;

static SHARED_ARCUS_MARKETS: OnceLock<AsyncMutex<ArcusMarketsCache>> = OnceLock::new();
static SHARED_ARCUS_ACCOUNT_SNAP: OnceLock<AsyncMutex<ArcusAccountCache>> = OnceLock::new();
static CANCEL_ORDERS: VerificationReads<ArcusAccountCacheKey, BTreeMap<u16, usize>> =
    VerificationReads::new();
static VERIFY_ARCUS: VerificationReads<ArcusAccountCacheKey, CachedArcusAccountSnap> =
    VerificationReads::new();
static SHARED_ARCUS_TRADING: OnceLock<StdMutex<ArcusTradingCache>> = OnceLock::new();

const ARCUS_MARKETS_CACHE_TTL: Duration = Duration::from_secs(60);
const ARCUS_ACCOUNT_SNAP_TTL: Duration = Duration::from_millis(1_500);
const ARCUS_OPEN_ORDERS_PAGE_LIMIT: u16 = 1_000;
const ARCUS_RECEIPT_POLL_BACKOFF_MS: [u64; 6] = [0, 35, 75, 150, 300, 500];

pub(crate) async fn invalidate_arcus_account_cache(key: &ArcusAccountCacheKey) {
    let mut g = SHARED_ARCUS_ACCOUNT_SNAP
        .get_or_init(|| AsyncMutex::new(BTreeMap::new()))
        .lock()
        .await;
    g.remove(key);
}

pub(crate) fn extract_arcus_market_account_state(
    snap: &CachedArcusAccountSnap,
    market_id: u16,
    now_ms: u64,
) -> VenueAccountState {
    VenueAccountState {
        equity_usd: snap.equity_usd,
        available_margin_usd: snap.available_margin_usd,
        position_qty: snap
            .positions_by_market
            .get(&market_id)
            .copied()
            .unwrap_or(Decimal::ZERO),
        open_orders_count: snap
            .open_orders_by_market
            .get(&market_id)
            .copied()
            .unwrap_or(0),
        observed_at_ms: now_ms,
        is_authoritative: true,
    }
}

async fn cached_arcus_markets(info: &ArcusInfo) -> Result<Vec<ArcusMarket>> {
    let cache = SHARED_ARCUS_MARKETS.get_or_init(|| AsyncMutex::new(None));
    let mut g = cache.lock().await;
    if let Some((ts, mkts)) = g.as_ref()
        && ts.elapsed() < ARCUS_MARKETS_CACHE_TTL
    {
        return Ok(mkts.clone());
    }
    let mkts = info.markets().await?;
    *g = Some((Instant::now(), mkts.clone()));
    Ok(mkts)
}

async fn cached_arcus_account_snap(
    info: &ArcusInfo,
    account: &ArcusAccount,
    key: &ArcusAccountCacheKey,
) -> Result<CachedArcusAccountSnap> {
    let cache = SHARED_ARCUS_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some(snap) = g.get(key)
        && snap.observed_at.elapsed() < ARCUS_ACCOUNT_SNAP_TTL
    {
        return Ok(snap.clone());
    }
    let snap = read_arcus_account_snap(info, account).await?;
    g.insert(key.clone(), snap.clone());
    Ok(snap)
}

async fn read_open_counts(
    info: &ArcusInfo,
    account: &ArcusAccount,
) -> Result<BTreeMap<u16, usize>> {
    let window = HistoryWindow {
        limit: Some(ARCUS_OPEN_ORDERS_PAGE_LIMIT),
        ..HistoryWindow::default()
    };
    let orders = info.open_orders_scoped(account, &window, None).await?;
    ensure!(
        orders.len() < usize::from(ARCUS_OPEN_ORDERS_PAGE_LIMIT),
        "Arcus open orders page reached its limit; order absence is unverified"
    );
    let mut counts = BTreeMap::new();
    for order in orders {
        *counts.entry(order.market_id).or_insert(0) += 1;
    }
    Ok(counts)
}

async fn read_arcus_account_snap(
    info: &ArcusInfo,
    account: &ArcusAccount,
) -> Result<CachedArcusAccountSnap> {
    let (summary_res, pos_res, orders_res) = tokio::join!(
        info.account(account),
        info.positions(account),
        read_open_counts(info, account),
    );
    let summary = summary_res?;
    let positions = pos_res?;
    let open_orders_by_market = orders_res?;
    let equity_usd = summary.equity.to_f64().context("Arcus equity f64")?;
    let available_margin_usd = summary
        .free_collateral
        .to_f64()
        .context("Arcus free_collateral f64")?;
    let positions_by_market = positions
        .into_iter()
        .map(|(mkt, pos)| (mkt, pos.size))
        .collect();
    Ok(CachedArcusAccountSnap {
        observed_at: Instant::now(),
        equity_usd,
        available_margin_usd,
        positions_by_market,
        open_orders_by_market,
    })
}

fn shared_arcus_trading(addr: &str, idx: u8, key_bytes: &[u8; 32]) -> Result<Arc<ArcusTrading>> {
    let digest = hex::encode(Sha256::digest(key_bytes));
    let cache_key = (addr.to_ascii_lowercase(), idx, digest);
    let cache = SHARED_ARCUS_TRADING.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = g.get(&cache_key) {
        return Ok(Arc::clone(existing));
    }
    let signer = ArcusSigner::new(SigningKey::from_bytes(key_bytes), addr, idx)?;
    let trading = Arc::new(ArcusTrading::new(ArcusNetwork::Mainnet, signer)?);
    g.insert(cache_key, Arc::clone(&trading));
    Ok(trading)
}

/// Live [`VenuePort`] backed by Arcus REST/Ed25519 + optional SHM fast book.
pub struct ArcusLivePort {
    spec: VenueMarketSpec,
    info: ArcusInfo,
    trading: Option<Arc<ArcusTrading>>,
    account: ArcusAccount,
    cache_key: ArcusAccountCacheKey,
    market: ArcusMarket,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
}

impl ArcusLivePort {
    async fn cancel_market(&self, sweep: Option<(u64, Instant)>) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only (no ARCUS_API_PRIVATE_KEY configured)")?;
        let id = self.market.market_id;
        let count = if let Some((now, fence)) = sweep {
            let (_, counts) = CANCEL_ORDERS
                .read(
                    self.cache_key.clone(),
                    now,
                    fence,
                    read_open_counts(&self.info, &self.account),
                )
                .await
                .context("Arcus pre-cancel listing")?;
            counts.get(&id).copied().unwrap_or(0)
        } else {
            self.info
                .complete_market_open_orders(&self.account, id, ARCUS_OPEN_ORDERS_PAGE_LIMIT)
                .await?
                .len()
        };
        // Always invalidate cached account/open-order snapshots before returning so
        // shutdown `cancel_all() -> fetch_account()` never reuses a pre-shutdown cached zero.
        invalidate_arcus_account_cache(&self.cache_key).await;
        if count > 0 {
            let res = trading
                .cancel_all_acknowledged(Some(self.market.market_id))
                .await;
            invalidate_arcus_account_cache(&self.cache_key).await;
            res?;
        }
        Ok(count)
    }

    pub async fn connect(
        spec: VenueMarketSpec,
        env: &BTreeMap<String, String>,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
        require_signer: bool,
    ) -> Result<Self> {
        spec.validate()?;
        let addr = env_val(
            env,
            &["ARCUS_ACCOUNT_ADDRESS", "ALEPH_MONITOR_ARCUS_ADDRESS"],
        )
        .context("missing ARCUS_ACCOUNT_ADDRESS")?;
        let idx: u8 = env_val(env, &["ARCUS_ACCOUNT_INDEX", "ALEPH_MONITOR_ARCUS_INDEX"])
            .unwrap_or("0")
            .parse()
            .context("invalid ARCUS_ACCOUNT_INDEX")?;
        let account = ArcusAccount::new(addr, idx)?;
        let cache_key = (addr.to_ascii_lowercase(), idx);
        let info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
        let trading = if let Some(key_hex) = env_val(env, &["ARCUS_API_PRIVATE_KEY"]) {
            let mut key_bytes = [0u8; 32];
            hex::decode_to_slice(
                key_hex.strip_prefix("0x").unwrap_or(key_hex),
                &mut key_bytes,
            )
            .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be 32-byte hex"))?;
            Some(shared_arcus_trading(addr, idx, &key_bytes)?)
        } else {
            ensure!(
                !require_signer,
                "missing ARCUS_API_PRIVATE_KEY for live Arcus signing"
            );
            None
        };
        let markets = cached_arcus_markets(&info).await?;
        let market = markets
            .into_iter()
            .find(|m| m.market_display_name == spec.market)
            .with_context(|| format!("Arcus market {} not found", spec.market))?;
        ensure!(
            market.status == "ONLINE",
            "Arcus market {} status is {}",
            spec.market,
            market.status
        );
        let mut spec = spec;
        hydrate_spec_sizing(&mut spec, market.step_size, Some(market.min_order_size));
        Ok(Self {
            spec,
            info,
            trading,
            account,
            cache_key,
            market,
            shm,
            max_shm_age_ms,
        })
    }

    pub(crate) fn account_key(&self) -> (&str, u8) {
        (&self.cache_key.0, self.cache_key.1)
    }
    pub(super) async fn lookup_recovery(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<super::super::RecoveryLookup> {
        use super::super::RecoveryLookup;
        use aleph_domain::{Clock, SystemClock};
        ensure!(
            market_id == u32::from(self.market.market_id),
            "Arcus recovery market mismatch"
        );
        let (order, can_prove_absence) = if let Some(id) = oid {
            (self.info.order(&self.account, id).await?, false)
        } else {
            let Some(rows) = self
                .info
                .recovery_orders(
                    &self.account,
                    &self.market,
                    intent_ns,
                    SystemClock.now_unix_ns(),
                )
                .await?
            else {
                return Ok(RecoveryLookup::Inconclusive);
            };
            let all_rows_have_client_id = rows.iter().all(|o| o.client_id.is_some());
            let mut matches = rows
                .into_iter()
                .filter(|o| o.client_id.as_deref() == Some(&req.client_order_id));
            let first = matches.next();
            ensure!(matches.next().is_none(), "ambiguous Arcus recovery id");
            (first, all_rows_have_client_id)
        };
        let Some(order) = order else {
            // Only the operator attestation path may use a complete negative IOC lookup.
            return Ok(if can_prove_absence && req.tif == OrderTimeInForce::Ioc {
                RecoveryLookup::NotFound
            } else {
                RecoveryLookup::Inconclusive
            });
        };
        let side = if req.is_buy {
            ArcusSide::Buy
        } else {
            ArcusSide::Sell
        };
        ensure!(
            order.client_id.as_deref() == Some(req.client_order_id.as_str())
                && order.side == side
                && order.original_size == req.qty
                && order.price == req.limit_price,
            "Arcus recovery request mismatch"
        );
        Ok(
            classify_arcus_order_lookup(&order, &req.client_order_id, oid, self.market.market_id)?
                .map_or(RecoveryLookup::Inconclusive, RecoveryLookup::Terminal),
        )
    }

    pub fn market_id(&self) -> u16 {
        self.market.market_id
    }

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }

    async fn resolve_fill_vwap(&self, order_id: &str, filled_qty: Decimal) -> Option<Decimal> {
        if filled_qty <= Decimal::ZERO {
            return None;
        }
        let win = HistoryWindow {
            limit: Some(100),
            ..HistoryWindow::default()
        };
        let fills = self
            .info
            .fills_scoped(&self.account, &win, Some(self.market.market_id))
            .await
            .ok()?;
        compute_arcus_order_vwap(&fills, order_id, self.market.market_id, filled_qty)
    }
}

#[async_trait]
impl VenuePort for ArcusLivePort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm
            && let Ok(book) = shm.try_read_sync()
            && now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms
        {
            return Ok(book);
        }
        let book = self.info.bbo(&self.spec.market).await?;
        let bid = book.best_bid.context("Arcus BBO missing bid")?;
        let ask = book.best_ask.context("Arcus BBO missing ask")?;
        let source_ms = if book.timestamp > 10_000_000_000_000 {
            book.timestamp / 1_000
        } else {
            book.timestamp
        };
        NormalizedLegBook::from_l1(source_ms, now_ms, bid.price, bid.size, ask.price, ask.size)
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let snap = cached_arcus_account_snap(&self.info, &self.account, &self.cache_key).await?;
        Ok(extract_arcus_market_account_state(
            &snap,
            self.market.market_id,
            now_ms,
        ))
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        let (observed_at_ms, snap) = VERIFY_ARCUS
            .read(
                self.cache_key.clone(),
                now_ms,
                min_fresh_at,
                read_arcus_account_snap(&self.info, &self.account),
            )
            .await
            .context("Arcus account verification")?;
        Ok(extract_arcus_market_account_state(
            &snap,
            self.market.market_id,
            observed_at_ms,
        ))
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.submit_with_journal(req, &mut |_, _| Ok(())).await
    }

    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only (no ARCUS_API_PRIVATE_KEY configured)")?;
        let px = quantize_price_for_tick(req.limit_price, self.market.tick_size, req.is_buy);
        let qty = quantize_qty_for_step(req.qty, self.market.step_size);
        if qty <= Decimal::ZERO {
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("quantized_qty_zero".to_owned()),
            });
        }
        let tif = match req.tif {
            OrderTimeInForce::Ioc => ArcusTif::Ioc,
            OrderTimeInForce::PostOnly => ArcusTif::Alo,
            OrderTimeInForce::Gtc => ArcusTif::Gtt,
        };
        let order = ArcusLimitOrder {
            side: if req.is_buy {
                ArcusSide::Buy
            } else {
                ArcusSide::Sell
            },
            quantity: qty,
            price: px,
            time_in_force: tif,
            reduce_only: req.reduce_only,
            client_id: &req.client_order_id,
        };
        invalidate_arcus_account_cache(&self.cache_key).await;
        // A local signing failure cannot have reached the engine. Never infer
        // non-delivery from the text of an error after submit_limit begins.
        let prepared = match trading.prepare_limit(&self.market, order) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(market = %self.spec.market, reduce_only = req.reduce_only, qty = %qty, error = %err, "arcus local prepare_limit rejected");
                return Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: None,
                    status: VenueOrderStatus::Rejected,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("arcus_local_prepare_failed".to_owned()),
                });
            }
        };
        let wire = VenueOrderReq {
            qty,
            limit_price: px,
            ..req.clone()
        };
        before_send(&wire, Some(u32::from(self.market.market_id)))?;
        let place_res = trading.submit_limit(prepared).await;
        invalidate_arcus_account_cache(&self.cache_key).await;
        match place_res {
            Ok(receipt) => {
                if let Some(oid) = receipt.order_id.as_deref() {
                    for delay_ms in ARCUS_RECEIPT_POLL_BACKOFF_MS {
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                        if let Ok(Some(ord)) = self.info.order(&self.account, oid).await {
                            if let Some((status, filled)) = terminal_arcus_order_fill(
                                &ord,
                                req,
                                oid,
                                self.market.market_id,
                                qty,
                                px,
                            ) {
                                let avg_fill_price = self.resolve_fill_vwap(oid, filled).await;
                                return Ok(VenueOrderResult {
                                    client_order_id: req.client_order_id.clone(),
                                    exchange_order_id: Some(oid.to_owned()),
                                    status,
                                    filled_qty: filled,
                                    avg_fill_price,
                                    reason: receipt.rejection_reason,
                                });
                            }
                            if req.tif == OrderTimeInForce::PostOnly
                                && is_arcus_order_open(
                                    &ord,
                                    req,
                                    oid,
                                    self.market.market_id,
                                    qty,
                                    px,
                                )
                            {
                                return Ok(VenueOrderResult {
                                    client_order_id: req.client_order_id.clone(),
                                    exchange_order_id: Some(oid.to_owned()),
                                    status: VenueOrderStatus::Resting,
                                    filled_qty: Decimal::ZERO,
                                    avg_fill_price: None,
                                    reason: None,
                                });
                            }
                        }
                    }
                }
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: receipt.order_id,
                    status: VenueOrderStatus::UncertainTimeout,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("arcus_receipt_requires_reconcile".to_owned()),
                })
            }
            Err(err) => Ok(classify_arcus_submit_err(&req.client_order_id, err)),
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.cancel_market(None).await
    }

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        self.cancel_market(Some((now_ms, min_fresh_at))).await
    }

    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        (self.market.tick_size > Decimal::ZERO).then_some(self.market.tick_size)
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        let shm = self.shm.as_ref()?;
        let book = shm.try_read_sync().ok()?;
        (now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms).then_some(book)
    }

    async fn cancel_order(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only (no ARCUS_API_PRIVATE_KEY configured)")?;
        invalidate_arcus_account_cache(&self.cache_key).await;
        let res = if let Some(oid) = exchange_order_id {
            trading.cancel_by_order_id(self.market.market_id, oid).await
        } else {
            trading
                .cancel_by_client_id(self.market.market_id, client_order_id)
                .await
        };
        invalidate_arcus_account_cache(&self.cache_key).await;
        match res {
            Ok(_) => Ok(()),
            // Order may have filled or already reached terminal cancel before cancel arrived;
            // allow caller to proceed directly to authoritative `query_order_terminal`.
            Err(err)
                if matches!(
                    err.downcast_ref::<ArcusExecErr>(),
                    Some(ArcusExecErr::Rejected { .. })
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        let oid = exchange_order_id
            .filter(|s| !s.trim().is_empty())
            .context("Arcus order terminal lookup requires exchange order ID")?;
        let Some(ord) = self.info.order(&self.account, oid).await? else {
            return Ok(None);
        };
        let mut res =
            classify_arcus_order_lookup(&ord, client_order_id, Some(oid), self.market.market_id)?;
        if let Some(ref mut term) = res
            && term.filled_qty > Decimal::ZERO
            && term.avg_fill_price.is_none()
        {
            term.avg_fill_price = self.resolve_fill_vwap(oid, term.filled_qty).await;
        }
        Ok(res)
    }
}

/// Classify an Arcus order submission error fail-closed: deterministic exchange rejections and
/// explicit `OrderTransmissionFailed` (guaranteed not delivered to engine) map to `Rejected`;
/// ambiguous transport/timeout errors map to `UncertainTimeout`.
fn classify_arcus_submit_err(client_order_id: &str, err: anyhow::Error) -> VenueOrderResult {
    match err.downcast_ref::<ArcusExecErr>() {
        Some(
            ArcusExecErr::Rejected { message, .. }
            | ArcusExecErr::TransmissionFailed { message, .. },
        ) => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: None,
            status: VenueOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: Some(message.clone()),
        },
        _ => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: None,
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: Some(err.to_string()),
        },
    }
}

#[cfg(test)]
#[path = "venue_port_live_arcus_verification_tests.rs"]
mod verification_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_arcus_market_account_state_isolates_positions_and_open_orders_per_market() {
        let mut positions = BTreeMap::new();
        positions.insert(46, Decimal::new(-7, 1));
        positions.insert(86, Decimal::new(13, 2));
        let mut orders = BTreeMap::new();
        orders.insert(46, 2);
        let snap = CachedArcusAccountSnap {
            observed_at: Instant::now(),
            equity_usd: 100.88,
            available_margin_usd: 82.40,
            positions_by_market: positions,
            open_orders_by_market: orders,
        };
        let rklb = extract_arcus_market_account_state(&snap, 46, 1_700_000_000_000);
        assert_eq!(rklb.position_qty, Decimal::new(-7, 1));
        assert_eq!(rklb.open_orders_count, 2);
        assert!((rklb.equity_usd - 100.88).abs() < 1e-9);
        assert!(rklb.is_authoritative);

        let nbis = extract_arcus_market_account_state(&snap, 86, 1_700_000_000_000);
        assert_eq!(nbis.position_qty, Decimal::new(13, 2));
        assert_eq!(nbis.open_orders_count, 0);

        let flat = extract_arcus_market_account_state(&snap, 99, 1_700_000_000_000);
        assert!(flat.position_qty.is_zero());
        assert_eq!(flat.open_orders_count, 0);
    }

    #[tokio::test]
    async fn invalidate_arcus_account_cache_clears_only_target_account_key() {
        let k1 = ("0xaaa_test_cache".to_owned(), 0_u8);
        let k2 = ("0xbbb_test_cache".to_owned(), 0_u8);
        let snap = CachedArcusAccountSnap {
            observed_at: Instant::now(),
            equity_usd: 100.0,
            available_margin_usd: 90.0,
            positions_by_market: BTreeMap::new(),
            open_orders_by_market: BTreeMap::new(),
        };
        {
            let cache = SHARED_ARCUS_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
            let mut g = cache.lock().await;
            g.insert(k1.clone(), snap.clone());
            g.insert(k2.clone(), snap);
        }
        invalidate_arcus_account_cache(&k1).await;
        let cache = SHARED_ARCUS_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
        let mut g = cache.lock().await;
        assert!(!g.contains_key(&k1));
        assert!(g.contains_key(&k2));
        g.remove(&k2);
    }

    #[test]
    fn arcus_order_vwap_deduplicates_trades_and_fails_closed_on_incomplete_fills() {
        use crate::exchanges::arcus::Fill as ArcusFill;
        let mk_fill = |tid: &str, oid: &str, mkt: u16, sz: Decimal, px: Decimal| ArcusFill {
            trade_id: tid.into(),
            order_id: oid.into(),
            client_id: Some("pb-1".into()),
            market_id: mkt,
            side: ArcusSide::Buy,
            size: sz,
            price: px,
            fee: Decimal::ZERO,
            role: "taker".into(),
            created_at: 1_700_000_000_000,
        };
        let fills = vec![
            mk_fill("t1", "oid-1", 46, Decimal::new(1, 1), Decimal::from(100)),
            mk_fill("t1", "oid-1", 46, Decimal::new(1, 1), Decimal::from(100)), // dup ignored
            mk_fill("t2", "oid-1", 46, Decimal::new(3, 1), Decimal::from(104)),
            mk_fill("t3", "oid-other", 46, Decimal::from(1), Decimal::from(200)), // other order
        ];
        // Weighted avg: (0.1*100 + 0.3*104) / 0.4 = (10 + 31.2) / 0.4 = 103.0
        let vwap = compute_arcus_order_vwap(&fills, "oid-1", 46, Decimal::new(4, 1)).unwrap();
        assert_eq!(vwap, Decimal::from(103));
        // Incomplete indexing (expected 0.5 != 0.4 indexed) must return None, never partial VWAP.
        assert!(compute_arcus_order_vwap(&fills, "oid-1", 46, Decimal::new(5, 1)).is_none());
        // Wrong market returns None.
        assert!(compute_arcus_order_vwap(&fills, "oid-1", 86, Decimal::new(4, 1)).is_none());
    }

    #[test]
    fn arcus_transmission_failed_maps_to_rejected_while_uncertain_halts() {
        let tx_failed = ArcusExecErr::TransmissionFailed {
            path: "/orders",
            message: "order not delivered to engine".to_owned(),
        };
        let res_tx = classify_arcus_submit_err("pb-1", tx_failed.into());
        assert_eq!(res_tx.status, VenueOrderStatus::Rejected);
        assert_eq!(
            res_tx.reason.as_deref(),
            Some("order not delivered to engine")
        );
        let rej = ArcusExecErr::Rejected {
            path: "/orders",
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "insufficient margin".to_owned(),
        };
        assert_eq!(
            classify_arcus_submit_err("pb-2", rej.into()).status,
            VenueOrderStatus::Rejected
        );
        let unc = ArcusExecErr::Uncertain {
            path: "/orders",
            message: "gateway timeout".to_owned(),
        };
        assert_eq!(
            classify_arcus_submit_err("pb-3", unc.into()).status,
            VenueOrderStatus::UncertainTimeout
        );
    }
}
