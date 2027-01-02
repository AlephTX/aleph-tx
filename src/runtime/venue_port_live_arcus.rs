//! Live [`VenuePort`] backed by Arcus REST/Ed25519 + optional SHM fast book.
//! Shares one [`ArcusTrading`] clock and connection pool per address, account index
//! and signer digest. Caches markets for 60 s, and account, positions and complete
//! open orders for 1.5 s per address and index. Orders and cancels invalidate that
//! cache before and after transmission. Verification reads use separate fences.

use super::super::adapters::ShmBookPort;
use super::super::{
    OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use super::classify::{arcus_private_error, classify_arcus_submit_err};
use super::{
    SHARED_REST_BOOK_GUARD, TtlAccountCache, VerificationReads, classify_arcus_order_lookup,
    env_val, hydrate_spec_sizing, quantize_qty_for_step,
};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, ExecutionError as ArcusExecErr,
    HistoryWindow, LimitOrder as ArcusLimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Side as ArcusSide, TimeInForce as ArcusTif, effective_tick_size_at, quantize_price_for_ticks,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::{Clock, SystemClock};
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
    pub(crate) equity_usd: f64,
    pub(crate) available_margin_usd: f64,
    pub(crate) positions_by_market: BTreeMap<u16, Decimal>,
    pub(crate) open_orders_by_market: BTreeMap<u16, usize>,
}

type ArcusAccountCacheKey = (String, u8);
type ArcusTradingCacheKey = (String, u8, String);
type ArcusMarketsCache = BTreeMap<String, (Instant, u64, Vec<ArcusMarket>)>;
type ArcusTradingCache = BTreeMap<ArcusTradingCacheKey, Arc<ArcusTrading>>;

static SHARED_ARCUS_MARKETS: OnceLock<AsyncMutex<ArcusMarketsCache>> = OnceLock::new();
static SHARED_ARCUS_ACCOUNT_SNAP: TtlAccountCache<ArcusAccountCacheKey, CachedArcusAccountSnap> =
    TtlAccountCache::new();
static CANCEL_ORDERS: VerificationReads<ArcusAccountCacheKey, BTreeMap<u16, usize>> =
    VerificationReads::new();
static VERIFY_ARCUS: VerificationReads<ArcusAccountCacheKey, CachedArcusAccountSnap> =
    VerificationReads::new();
static SHARED_ARCUS_TRADING: OnceLock<StdMutex<ArcusTradingCache>> = OnceLock::new();

const ARCUS_MARKETS_CACHE_TTL: Duration = Duration::from_secs(60);
const ARCUS_ACCOUNT_SNAP_TTL: Duration = Duration::from_millis(1_500);
const ARCUS_OPEN_ORDERS_PAGE_LIMIT: u16 = 1_000;

pub(crate) async fn invalidate_arcus_account_cache(key: &ArcusAccountCacheKey) {
    SHARED_ARCUS_ACCOUNT_SNAP.invalidate(key);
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

async fn cached_arcus_markets(info: &ArcusInfo) -> Result<(Vec<ArcusMarket>, u64)> {
    let key = info.base_url().to_owned();
    let cache = SHARED_ARCUS_MARKETS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, fetched_ms, mkts)) = g.get(&key)
        && ts.elapsed() < ARCUS_MARKETS_CACHE_TTL
    {
        return Ok((mkts.clone(), *fetched_ms));
    }
    let mkts = info.markets().await?;
    let fetched_ms = SystemClock.now_unix_ms();
    g.insert(key, (Instant::now(), fetched_ms, mkts.clone()));
    Ok((mkts, fetched_ms))
}

async fn cached_arcus_account_snap(
    info: &ArcusInfo,
    account: &ArcusAccount,
    key: &ArcusAccountCacheKey,
) -> Result<Arc<CachedArcusAccountSnap>> {
    SHARED_ARCUS_ACCOUNT_SNAP
        .get_or_fetch(
            key.clone(),
            ARCUS_ACCOUNT_SNAP_TTL,
            read_arcus_account_snap(info, account),
        )
        .await
}

#[path = "venue_port_live_arcus_projection.rs"]
mod projection;
use projection::read_open_counts;

async fn read_arcus_account_snap(
    info: &ArcusInfo,
    account: &ArcusAccount,
) -> Result<CachedArcusAccountSnap> {
    let (summary_res, pos_res, orders_res) = tokio::try_join!(
        super::watch_quota(info.account(account)),
        super::watch_quota(info.positions(account)),
        super::watch_quota(read_open_counts(info, account)),
    )?;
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
    conflicts: std::sync::Mutex<lineage::Conflicts>,
    passive_witness: Option<Arc<passive_ws::ArcusPassiveWsWitness>>,
    meta: super::meta::VenueMetaHandle,
    last_submit_ack_rtt_ms: std::sync::atomic::AtomicU64,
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
                .await
                .map_err(arcus_private_error)
                .context("Arcus pre-cancel listing")?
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
            res.map_err(arcus_private_error)?;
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
        let (markets, fetched_ms) = cached_arcus_markets(&info).await?;
        let meta = super::meta::arcus_meta_handle(
            &info,
            &spec.market,
            &markets,
            fetched_ms,
            info.base_url() == ArcusNetwork::Mainnet.base_url(),
        );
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
        if let Some(min_ntl) = market.min_order_notional.to_f64()
            && min_ntl.is_finite()
            && min_ntl > 0.0
        {
            spec.min_order_notional_usd = spec.min_order_notional_usd.max(min_ntl);
        }
        let passive_witness = terminal::maybe_spawn_passive_witness(env, addr, idx, require_signer);
        Ok(Self {
            spec,
            info,
            trading,
            account,
            cache_key,
            market,
            shm,
            max_shm_age_ms,
            conflicts: Default::default(),
            passive_witness,
            meta,
            last_submit_ack_rtt_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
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
        self.lookup_with_budget(req, oid, market_id, intent_ns, false)
            .await
    }

    pub(super) async fn lookup_with_budget(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
        stop: bool,
    ) -> Result<super::super::RecoveryLookup> {
        use super::super::RecoveryLookup;
        use aleph_domain::{Clock, SystemClock};
        ensure!(
            market_id == u32::from(self.market.market_id),
            "Arcus recovery market mismatch"
        );
        let cid = req.client_order_id.as_str();
        ensure!(self.lineage_clear(oid, Some(cid)), lineage::CONFLICT);
        let (order, can_prove_absence) = if let Some(id) = oid {
            (
                self.info
                    .order(&self.account, id)
                    .await
                    .map_err(arcus_private_error)?,
                false,
            )
        } else {
            let Some(rows) = self
                .info
                .recovery_orders(
                    &self.account,
                    &self.market,
                    intent_ns,
                    SystemClock.now_unix_ns(),
                    stop,
                )
                .await
                .map_err(arcus_private_error)?
            else {
                return Ok(RecoveryLookup::Inconclusive);
            };
            let all_rows_have_client_id = rows.iter().all(|o| o.client_id.is_some());
            let matches = rows
                .into_iter()
                .filter(|o| o.client_id.as_deref() == Some(&req.client_order_id));
            let mut first = None;
            for row in matches {
                ensure!(self.observe_order(&row, cid), lineage::CONFLICT);
                ensure!(first.is_none(), "ambiguous Arcus recovery id");
                first = Some(row);
            }
            (first, all_rows_have_client_id)
        };
        ensure!(self.lineage_clear(oid, Some(cid)), lineage::CONFLICT);
        let Some(order) = order else {
            // Only the operator attestation path may use a complete negative IOC lookup.
            return Ok(
                if can_prove_absence
                    && req.tif == OrderTimeInForce::Ioc
                    && self
                        .passive_witness
                        .as_ref()
                        .is_none_or(|w| w.permits_negative_lookup(self.market.market_id, cid))
                {
                    RecoveryLookup::NotFound
                } else {
                    RecoveryLookup::Inconclusive
                },
            );
        };
        ensure!(self.observe_order(&order, cid), lineage::CONFLICT);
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
        Ok(self
            .verified_terminal(classify_arcus_order_lookup(
                &order,
                &req.client_order_id,
                oid,
                self.market.market_id,
            )?)?
            .map_or(RecoveryLookup::Inconclusive, RecoveryLookup::Terminal))
    }

    pub fn market_id(&self) -> u16 {
        self.market.market_id
    }

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }
}

#[async_trait]
impl VenuePort for ArcusLivePort {
    fn requires_shutdown_journal(&self) -> bool {
        true
    }

    async fn shutdown_order_pool(&self) -> Result<Option<super::super::ShutdownOrderPool>> {
        let pool = self
            .info
            .rate_limit_once(self.account.address(), u32::from(self.account.index()))
            .await
            .map_err(arcus_private_error)?
            .order;
        Ok(Some(super::super::ShutdownOrderPool {
            used: pool.charged_usage(),
            cap: pool.cap,
            next_available_ms: pool.next_available_ms,
        }))
    }

    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    fn authoritative_step_size(&self) -> Option<Decimal> {
        (self.market.step_size > Decimal::ZERO).then_some(self.market.step_size)
    }

    fn authoritative_min_order_size(&self) -> Option<Decimal> {
        (self.market.min_order_size > Decimal::ZERO).then_some(self.market.min_order_size)
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm
            && let Some(book) = shm.try_read_fresh(now_ms, Some(self.max_shm_age_ms))
        {
            return Ok(book);
        }
        let book = SHARED_REST_BOOK_GUARD
            .fetch_book(self.info.base_url(), || self.info.bbo(&self.spec.market))
            .await?;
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
        self.submit_with_journal_inner(req, before_send, false)
            .await
    }

    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        self.submit_with_journal_inner(req, before_send, true).await
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.cancel_market(None).await
    }

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        self.cancel_market(Some((now_ms, min_fresh_at))).await
    }

    async fn shutdown_open_orders_absent_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<usize> {
        let (_, counts) = CANCEL_ORDERS
            .read(
                self.cache_key.clone(),
                now_ms,
                min_fresh_at,
                read_open_counts(&self.info, &self.account),
            )
            .await?;
        ensure!(
            counts.get(&self.market.market_id).copied().unwrap_or(0) == 0,
            "open Arcus orders on a fenced market"
        );
        Ok(0)
    }

    fn shutdown_observed_position(
        &self,
        window: super::super::ShutdownObservationWindow,
    ) -> Option<Decimal> {
        self.observed_position_only(window)
    }

    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        effective_tick_size_at(price, self.market.tick_size, &self.market.tick_tiers).ok()
    }

    fn has_price_quantizer(&self) -> bool {
        true
    }

    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        quantize_price_for_ticks(
            price,
            self.market.tick_size,
            &self.market.tick_tiers,
            is_buy,
        )
        .ok()
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.shm
            .as_ref()?
            .try_read_fresh(now_ms, Some(self.max_shm_age_ms))
    }

    fn has_fast_terminal_feed(&self) -> bool {
        self.has_fast_terminal_feed_inner()
    }

    fn observe_fenced_ioc(
        &self,
        query: &super::super::FencedIoc,
    ) -> Option<super::super::FencedObservation> {
        if query.market != u32::from(self.market.market_id) {
            return None;
        }
        let blocked = self.conflicts.try_lock().ok()?;
        self.passive_witness.as_ref()?.observe_fenced(
            self.account.address(),
            self.account.index(),
            query,
            |oid, cid| !blocked.blocks(Some(oid), Some(cid)),
        )
    }

    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.poll_arcus_order_terminal_fast(client_order_id, exchange_order_id, false)
    }

    fn try_poll_passive_terminal_fast(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.poll_arcus_passive_terminal_fast(req, exchange_order_id)
    }

    async fn query_passive_terminal_urgent(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_arcus_passive_terminal_urgent(req, exchange_order_id)
            .await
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
            // Never swallow HTTP 401/403 authentication rejections as `cancel_ok`.
            Err(err)
                if matches!(
                    err.downcast_ref::<ArcusExecErr>(),
                    Some(ArcusExecErr::Rejected { status, .. })
                        if *status == reqwest::StatusCode::BAD_REQUEST
                            || *status == reqwest::StatusCode::NOT_FOUND
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(arcus_private_error(err)),
        }
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_order_terminal_inner(client_order_id, exchange_order_id, true)
            .await
    }

    async fn query_order_terminal_urgent(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_order_terminal_inner(client_order_id, exchange_order_id, false)
            .await
    }

    async fn resolve_order_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        self.resolve_fill_vwap(order_id, filled_qty).await
    }

    fn supports_passive_dms(&self) -> bool {
        self.trading.is_some()
    }

    fn passive_dms_may_be_armed(&self) -> bool {
        self.supports_passive_dms() && super::dms::arcus_lease_may_exist(&self.account)
    }

    async fn ensure_passive_dms_armed(&self, _now_ms: u64) -> Result<()> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only")?;
        super::dms::ensure_arcus_passive_dms_armed(&self.account, trading).await
    }

    async fn disarm_passive_dms_after_clean_shutdown(
        &self,
        clean_flat_verified: bool,
    ) -> Result<()> {
        let Some(trading) = self.trading.as_ref() else {
            return Ok(());
        };
        super::dms::disarm_arcus_passive_dms_after_clean_shutdown(
            &self.account,
            trading,
            clean_flat_verified,
        )
        .await
    }

    fn try_read_funding_sample(&self, now_ms: u64) -> Option<super::super::VenueLegFundingSample> {
        self.meta.try_read_funding(now_ms)
    }

    fn try_read_oracle_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::strategy::venue_guards::ReferenceOracleSample> {
        self.meta.try_read_oracle(now_ms)
    }

    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        let v = self
            .last_submit_ack_rtt_ms
            .load(std::sync::atomic::Ordering::Acquire);
        (v != u64::MAX).then_some(v)
    }
}

#[path = "venue_port_live_arcus_lineage.rs"]
mod lineage;

#[path = "venue_port_live_arcus_passive_ws.rs"]
pub mod passive_ws;

#[path = "venue_port_live_arcus_terminal.rs"]
mod terminal;

#[path = "venue_port_live_arcus_vwap.rs"]
mod vwap;

#[cfg(test)]
#[path = "venue_port_live_arcus_verification_tests.rs"]
mod verification_tests;

#[cfg(test)]
#[path = "venue_port_live_arcus_vwap_tests.rs"]
mod vwap_tests;

#[path = "venue_port_live_arcus_submit.rs"]
mod submit;
