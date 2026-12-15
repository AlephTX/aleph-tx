//! Live [`VenuePort`] backed by Hyperliquid Core, TradeXYZ (`xyz:`), and Entropy (`io:`).
//!
//! Shares ONE [`SharedNoncePool`] and ONE persistent [`HyperliquidWsExecSession`] per signing
//! address across all ports in the process so multi-DEX pairs (`TradeXYZ <-> Entropy`) never
//! collide on nonces or duplicate WebSocket execution connections, configures `onlyIsolated`
//! HIP-3 markets to conservative `2x` isolated leverage on live connect, and isolates per-DEX
//! collateral in Manual/Standard mode without double-counting Core equity.

use super::super::adapters::ShmBookPort;
use super::super::{
    OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use super::{
    classify_hl_exec_status_for_tif, classify_hl_order_lookup, derive_hl_cloid, env_val,
    hydrate_spec_sizing, parse_hl_market_position,
};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, CancelAction, CancelByCloidAction, CancelByCloidWire,
    CancelWire, HlOrderDispatchError, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading,
    HyperliquidWsExecSession, Network as HlNetwork, OpenOrder as HlOpenOrder, OrderAction,
    OrderLookup as HlOrderLookup, OrderWire, PerpMarket as HlMarket, PerpOrder, SharedNoncePool,
    SpotClearinghouseState, TimeInForce as HlTif, aggregate_multi_dex_equity_with_unified_spot,
    aggregate_multi_dex_margin_used, cancel_hl_by_cloid_ws_or_rest_traced,
    submit_hl_orders_ws_or_rest,
};
use crate::runtime::runners::entropy_lighter::SharedHlPrivateWs;
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

type HlAbstractionCache = BTreeMap<String, (Instant, Option<String>)>;
type HlMarketsCache = BTreeMap<String, (Instant, Vec<HlMarket>)>;
type HlOnlyIsolatedCache = BTreeMap<String, (Instant, HashSet<String>)>;
type HlAccountSnapCache = BTreeMap<(String, String), (Instant, HlAccountState, Vec<HlOpenOrder>)>;

static SHARED_HL_NONCE_POOLS: OnceLock<StdMutex<BTreeMap<String, SharedNoncePool>>> =
    OnceLock::new();
static SHARED_HL_WS_EXEC: OnceLock<
    StdMutex<BTreeMap<String, Arc<AsyncMutex<HyperliquidWsExecSession>>>>,
> = OnceLock::new();
static SHARED_HL_PRIVATE_WS: OnceLock<StdMutex<BTreeMap<(String, String), SharedHlPrivateWs>>> =
    OnceLock::new();
static SHARED_HL_VALIDATED_AGENTS: OnceLock<AsyncMutex<BTreeMap<(String, String), Instant>>> =
    OnceLock::new();
static SHARED_HL_ABSTRACTION: OnceLock<AsyncMutex<HlAbstractionCache>> = OnceLock::new();
static SHARED_HL_MARKETS: OnceLock<AsyncMutex<HlMarketsCache>> = OnceLock::new();
static SHARED_HL_ONLY_ISOLATED: OnceLock<AsyncMutex<HlOnlyIsolatedCache>> = OnceLock::new();
static SHARED_HL_ACCOUNT_SNAP: OnceLock<AsyncMutex<HlAccountSnapCache>> = OnceLock::new();

const HL_META_CACHE_TTL: Duration = Duration::from_secs(60);
const HL_AGENT_CACHE_TTL: Duration = Duration::from_secs(300);
const HL_ACCOUNT_SNAP_TTL: Duration = Duration::from_millis(1_500);

async fn invalidate_hl_account_cache(account_address: &str, dex: &str) {
    let key = (account_address.to_ascii_lowercase(), dex.to_owned());
    let mut g = SHARED_HL_ACCOUNT_SNAP
        .get_or_init(|| AsyncMutex::new(BTreeMap::new()))
        .lock()
        .await;
    g.remove(&key);
}

async fn cached_validate_agent(
    info: &HyperliquidInfo,
    signer: &HyperliquidSigner,
    account_address: &str,
) -> Result<()> {
    let key = (
        signer.address().to_ascii_lowercase(),
        account_address.to_ascii_lowercase(),
    );
    let cache = SHARED_HL_VALIDATED_AGENTS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if g.get(&key)
        .is_some_and(|ts| ts.elapsed() < HL_AGENT_CACHE_TTL)
    {
        return Ok(());
    }
    info.validate_agent(signer, account_address).await?;
    g.insert(key, Instant::now());
    Ok(())
}

async fn cached_user_abstraction(info: &HyperliquidInfo, account_address: &str) -> Option<String> {
    let key = account_address.to_ascii_lowercase();
    let cache = SHARED_HL_ABSTRACTION.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, val)) = g.get(&key)
        && ts.elapsed() < HL_META_CACHE_TTL
    {
        return val.clone();
    }
    let val = info.user_abstraction(account_address).await.ok();
    g.insert(key, (Instant::now(), val.clone()));
    val
}

async fn cached_perpetual_markets(info: &HyperliquidInfo, dex: &str) -> Result<Vec<HlMarket>> {
    let cache = SHARED_HL_MARKETS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, mkts)) = g.get(dex)
        && ts.elapsed() < HL_META_CACHE_TTL
    {
        return Ok(mkts.clone());
    }
    let dex_opt = (!dex.is_empty()).then_some(dex);
    let mkts = info.perpetual_markets(dex_opt).await?;
    g.insert(dex.to_owned(), (Instant::now(), mkts.clone()));
    Ok(mkts)
}

async fn cached_only_isolated(info: &HyperliquidInfo, dex: &str) -> Option<HashSet<String>> {
    let cache = SHARED_HL_ONLY_ISOLATED.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, set)) = g.get(dex)
        && ts.elapsed() < HL_AGENT_CACHE_TTL
    {
        return Some(set.clone());
    }
    let dex_opt = (!dex.is_empty()).then_some(dex);
    let set = info.only_isolated_coins(dex_opt).await.ok()?;
    g.insert(dex.to_owned(), (Instant::now(), set.clone()));
    Some(set)
}

async fn cached_dex_account_and_orders(
    info: &HyperliquidInfo,
    account_address: &str,
    dex: &str,
) -> Result<(HlAccountState, Vec<HlOpenOrder>)> {
    let key = (account_address.to_ascii_lowercase(), dex.to_owned());
    let cache = SHARED_HL_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, st, ords)) = g.get(&key)
        && ts.elapsed() < HL_ACCOUNT_SNAP_TTL
    {
        return Ok((st.clone(), ords.clone()));
    }
    let (dex_res, ord_res) = tokio::join!(
        info.account_state_for_dex(account_address, dex),
        info.open_orders_for_dex(account_address, dex),
    );
    let st = dex_res?;
    let ords = ord_res?;
    g.insert(key, (Instant::now(), st.clone(), ords.clone()));
    Ok((st, ords))
}

/// Process-wide shared monotonic nonce pool keyed by lowercased Hyperliquid signer address.
pub(crate) fn shared_hl_nonce_pool_for_signer(signer_address: &str) -> SharedNoncePool {
    let key = signer_address.trim().to_ascii_lowercase();
    let map = SHARED_HL_NONCE_POOLS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(key).or_default().clone()
}

async fn shared_hl_ws_exec_for_signer(
    signer_address: &str,
) -> Option<Arc<AsyncMutex<HyperliquidWsExecSession>>> {
    let key = signer_address.trim().to_ascii_lowercase();
    let map = SHARED_HL_WS_EXEC.get_or_init(|| StdMutex::new(BTreeMap::new()));
    if let Some(existing) = map.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(Arc::clone(existing));
    }
    match HyperliquidWsExecSession::spawn(HlNetwork::Mainnet) {
        Ok(mut ws) => {
            let connected = ws.wait_connected(Duration::from_secs(3)).await;
            tracing::info!(
                connected,
                ws_url = ws.ws_url(),
                "venue_port Hyperliquid WS execution session initialized"
            );
            let handle = Arc::new(AsyncMutex::new(ws));
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            Some(Arc::clone(guard.entry(key).or_insert(handle)))
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "venue_port Hyperliquid WS execution spawn failed; continuing via HTTP /exchange"
            );
            None
        }
    }
}

fn shared_hl_private_ws_for_dex(account_address: &str, dex: &str) -> Option<SharedHlPrivateWs> {
    let key = (account_address.to_ascii_lowercase(), dex.to_owned());
    let map = SHARED_HL_PRIVATE_WS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    if let Some(existing) = map.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(existing.clone());
    }
    match SharedHlPrivateWs::spawn(HlNetwork::Mainnet, account_address, dex, "*") {
        Ok(ws) => {
            tracing::info!(
                dex,
                "venue_port Hyperliquid private WS orderUpdates cache initialized"
            );
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            Some(guard.entry(key).or_insert(ws).clone())
        }
        Err(err) => {
            tracing::warn!(
                dex,
                error = %err,
                "venue_port Hyperliquid private WS spawn failed; continuing with throttled REST lookup"
            );
            None
        }
    }
}

/// Compute `(equity_usd, margin_used_usd)` for a single Hyperliquid port without double-counting
/// Core collateral when two non-unified HIP-3 DEXs (`xyz:` + `io:`) run as Primary and Hedge.
pub(crate) fn compute_hl_port_equity_and_margin(
    dex: &str,
    user_abstraction: Option<&str>,
    core_state: &HlAccountState,
    dex_state: &HlAccountState,
    spot_state: Option<&SpotClearinghouseState>,
) -> Result<(Decimal, Decimal)> {
    let is_unified = matches!(user_abstraction, Some("unifiedAccount" | "portfolioMargin"));
    if !is_unified && !dex.is_empty() {
        let eq = Decimal::from_str(&dex_state.margin_summary.account_value).with_context(|| {
            format!(
                "invalid Hyperliquid DEX '{dex}' accountValue '{}'",
                dex_state.margin_summary.account_value
            )
        })?;
        let used =
            Decimal::from_str(&dex_state.margin_summary.total_margin_used).with_context(|| {
                format!(
                    "invalid Hyperliquid DEX '{dex}' totalMarginUsed '{}'",
                    dex_state.margin_summary.total_margin_used
                )
            })?;
        return Ok((eq, used));
    }
    let dex_slice = [(dex, dex_state)];
    let eq = aggregate_multi_dex_equity_with_unified_spot(
        core_state,
        &dex_slice,
        spot_state,
        user_abstraction,
    )?;
    let used = aggregate_multi_dex_margin_used(core_state, &dex_slice)?;
    Ok((eq, used))
}

/// Live [`VenuePort`] backed by Hyperliquid Core / TradeXYZ (`xyz:`) / Entropy (`io:`).
pub struct HyperliquidLivePort {
    spec: VenueMarketSpec,
    info: HyperliquidInfo,
    trading: Option<HyperliquidTrading>,
    ws_exec: Option<Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    private_ws: Option<SharedHlPrivateWs>,
    account_address: String,
    dex: String,
    user_abstraction: Option<String>,
    market: HlMarket,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
}

impl HyperliquidLivePort {
    pub async fn connect(
        spec: VenueMarketSpec,
        env: &BTreeMap<String, String>,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
        require_signer: bool,
    ) -> Result<Self> {
        spec.validate()?;
        let dex = match spec.venue {
            VenueKind::Hyperliquid => "",
            VenueKind::TradeXyz => "xyz",
            VenueKind::Entropy => "io",
            other => bail!("HyperliquidLivePort does not support venue {other}"),
        };
        let account_address = env_val(
            env,
            &["HYPERLIQUID_ACCOUNT_ADDRESS", "ALEPH_MONITOR_HL_ADDRESS"],
        )
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .to_owned();
        let vault_address = env_val(env, &["HYPERLIQUID_VAULT_ADDRESS"]).map(str::to_owned);
        let info = HyperliquidInfo::new(HlNetwork::Mainnet)?;
        let (trading, ws_exec) =
            if let Some(key_hex) = env_val(env, &["HYPERLIQUID_AGENT_PRIVATE_KEY"]) {
                let signer = HyperliquidSigner::from_private_key(key_hex)
                    .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
                cached_validate_agent(&info, &signer, &account_address).await?;
                let signer_addr = signer.address();
                let nonce_pool = shared_hl_nonce_pool_for_signer(&signer_addr);
                let client = HyperliquidTrading::with_shared_nonce(
                    info.clone(),
                    signer,
                    vault_address,
                    nonce_pool,
                )?;
                let ws = if require_signer {
                    shared_hl_ws_exec_for_signer(&signer_addr).await
                } else {
                    None
                };
                (Some(client), ws)
            } else {
                ensure!(
                    !require_signer,
                    "missing HYPERLIQUID_AGENT_PRIVATE_KEY for live signing"
                );
                (None, None)
            };
        let user_abstraction = cached_user_abstraction(&info, &account_address).await;
        let markets = cached_perpetual_markets(&info, dex).await?;
        let market = markets
            .into_iter()
            .find(|m| m.asset.name == spec.market)
            .with_context(|| {
                format!(
                    "Hyperliquid market {} not found on dex '{dex}'",
                    spec.market
                )
            })?;
        // Protect `onlyIsolated` HIP-3 markets against Hyperliquid's default 10x isolated leverage.
        if require_signer
            && let Some(ref tr) = trading
            && let Some(only_iso) = cached_only_isolated(&info, dex).await
            && only_iso.contains(spec.market.as_str())
        {
            let lev = 2_u32.min(market.asset.max_leverage).max(1);
            match tr.update_leverage(market.asset_id, false, lev).await {
                Ok(()) => tracing::info!(
                    coin = %spec.market,
                    dex,
                    leverage = lev,
                    "venue_port configured onlyIsolated market to conservative isolated leverage"
                ),
                Err(err) => tracing::warn!(
                    coin = %spec.market,
                    dex,
                    leverage = lev,
                    error = %err,
                    "venue_port failed to configure isolated leverage on onlyIsolated market"
                ),
            }
        }
        let private_ws = if require_signer {
            shared_hl_private_ws_for_dex(&account_address, dex)
        } else {
            None
        };
        let mut spec = spec;
        hydrate_spec_sizing(&mut spec, Decimal::new(1, market.asset.sz_decimals), None);
        Ok(Self {
            spec,
            info,
            trading,
            ws_exec,
            private_ws,
            account_address,
            dex: dex.to_owned(),
            user_abstraction,
            market,
            shm,
            max_shm_age_ms,
        })
    }

    pub fn growth_mode(&self) -> Option<&str> {
        self.market.asset.growth_mode.as_deref()
    }

    pub fn user_abstraction(&self) -> Option<&str> {
        self.user_abstraction.as_deref()
    }

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }
}

#[async_trait]
impl VenuePort for HyperliquidLivePort {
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
        let book = self.info.l2_book(&self.spec.market).await?;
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

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let is_unified = matches!(
            self.user_abstraction.as_deref(),
            Some("unifiedAccount" | "portfolioMargin")
        );
        let (dex_state, orders) =
            cached_dex_account_and_orders(&self.info, &self.account_address, &self.dex).await?;
        let core_state = if is_unified || self.dex.is_empty() {
            if self.dex.is_empty() {
                dex_state.clone()
            } else {
                cached_dex_account_and_orders(&self.info, &self.account_address, "")
                    .await?
                    .0
            }
        } else {
            dex_state.clone()
        };
        let spot_state = if is_unified {
            Some(
                self.info
                    .spot_clearinghouse_state(&self.account_address)
                    .await?,
            )
        } else {
            None
        };
        let (equity, margin_used) = compute_hl_port_equity_and_margin(
            &self.dex,
            self.user_abstraction.as_deref(),
            &core_state,
            &dex_state,
            spot_state.as_ref(),
        )?;
        let equity_usd = equity.to_f64().context("HL equity f64")?;
        let avail_usd = (equity - margin_used)
            .max(Decimal::ZERO)
            .to_f64()
            .context("HL available margin f64")?;
        let pos_qty = parse_hl_market_position(&dex_state.asset_positions, &self.spec.market)?;
        let open_orders_count = orders.iter().filter(|o| o.coin == self.spec.market).count();
        Ok(VenueAccountState {
            equity_usd,
            available_margin_usd: avail_usd,
            position_qty: pos_qty,
            open_orders_count,
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let trading = self
            .trading
            .as_ref()
            .context("HyperliquidLivePort is read-only (no signing key configured)")?;
        let tif = match req.tif {
            OrderTimeInForce::Ioc => HlTif::Ioc,
            OrderTimeInForce::PostOnly => HlTif::Alo,
            OrderTimeInForce::Gtc => HlTif::Gtc,
        };
        let cloid = derive_hl_cloid(&req.client_order_id);
        let raw_order = PerpOrder {
            is_buy: req.is_buy,
            limit_price: req.limit_price,
            size: req.qty,
            reduce_only: req.reduce_only,
            time_in_force: tif,
            client_order_id: Some(cloid),
        };
        let norm = self.market.asset.normalize_order(raw_order)?;
        if norm.size <= Decimal::ZERO {
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("quantized_qty_zero".to_owned()),
            });
        }
        let wire = OrderWire::new(self.market.asset_id, &self.market.asset, &norm)?;
        let action = OrderAction::new(vec![wire])?;
        invalidate_hl_account_cache(&self.account_address, &self.dex).await;
        let dispatch_res = submit_hl_orders_ws_or_rest(
            self.ws_exec.as_ref(),
            trading,
            &action,
            None,
            Some(&SystemClock),
        )
        .await;
        invalidate_hl_account_cache(&self.account_address, &self.dex).await;
        match dispatch_res {
            Ok((statuses, _transport)) => Ok(classify_hl_exec_status_for_tif(
                &req.client_order_id,
                norm.size,
                statuses.into_iter().next(),
                req.tif,
            )),
            Err(HlOrderDispatchError::PreSubmit(err)) => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(err.to_string()),
            }),
            Err(HlOrderDispatchError::Uncertain { err, .. }) => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::UncertainTimeout,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(err.to_string()),
            }),
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("HyperliquidLivePort is read-only (no signing key configured)")?;
        let orders = self
            .info
            .open_orders_for_dex(&self.account_address, &self.dex)
            .await?;
        let cancels: Vec<CancelWire> = orders
            .into_iter()
            .filter(|o| o.coin == self.spec.market)
            .map(|o| CancelWire {
                a: self.market.asset_id,
                o: o.oid,
            })
            .collect();
        let count = cancels.len();
        // Always invalidate cached account/open-order snapshots before returning so
        // shutdown `cancel_all() -> fetch_account()` never reuses a pre-shutdown cached zero.
        invalidate_hl_account_cache(&self.account_address, &self.dex).await;
        if count > 0 {
            let action = CancelAction::new(cancels)?;
            let res = trading.cancel_orders(&action).await;
            invalidate_hl_account_cache(&self.account_address, &self.dex).await;
            let _ = res?;
        }
        Ok(count)
    }

    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        self.market.asset.price_tick_at(price)
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        let shm = self.shm.as_ref()?;
        let book = shm.try_read_sync().ok()?;
        (now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms).then_some(book)
    }

    fn has_fast_terminal_feed(&self) -> bool {
        self.private_ws.as_ref().is_some_and(|ws| ws.is_ready())
    }

    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        let ws = self.private_ws.as_ref()?;
        if !ws.is_ready() {
            return None;
        }
        let cloid = derive_hl_cloid(client_order_id);
        let oid = exchange_order_id.map(str::parse::<u64>).transpose().ok()?;
        let loc = ws.lookup_order(&cloid, oid.unwrap_or(0))?;
        classify_hl_order_lookup(
            client_order_id,
            &self.spec.market,
            oid,
            HlOrderLookup::Found(loc),
        )
        .ok()
        .flatten()
    }

    async fn cancel_order(
        &self,
        client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Result<()> {
        let trading = self
            .trading
            .as_ref()
            .context("HyperliquidLivePort is read-only (no signing key configured)")?;
        let cloid = derive_hl_cloid(client_order_id);
        let action = CancelByCloidAction::new(vec![CancelByCloidWire {
            asset: self.market.asset_id,
            cloid,
        }])?
        .with_fast(true);
        invalidate_hl_account_cache(&self.account_address, &self.dex).await;
        let _ = cancel_hl_by_cloid_ws_or_rest_traced(
            self.ws_exec.as_ref(),
            trading,
            &action,
            Some(&SystemClock),
        )
        .await?;
        invalidate_hl_account_cache(&self.account_address, &self.dex).await;
        Ok(())
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        if let Some(term) = self.try_poll_order_terminal_fast(client_order_id, exchange_order_id) {
            return Ok(Some(term));
        }
        let cloid = derive_hl_cloid(client_order_id);
        let oid = exchange_order_id
            .map(str::parse::<u64>)
            .transpose()
            .context("invalid expected Hyperliquid exchange order ID")?;
        let mut lookup = self
            .info
            .order_by_client_id(&self.account_address, &cloid)
            .await?;
        if matches!(lookup, HlOrderLookup::Unknown)
            && let Some(oid) = oid
        {
            lookup = self.info.order_by_oid(&self.account_address, oid).await?;
        }
        classify_hl_order_lookup(client_order_id, &self.spec.market, oid, lookup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::MarginSummary;

    fn acct(val: &str, used: &str) -> HlAccountState {
        HlAccountState {
            margin_summary: MarginSummary {
                account_value: val.into(),
                total_ntl_pos: "0".into(),
                total_margin_used: used.into(),
            },
            asset_positions: Vec::new(),
            withdrawable: val.into(),
            time: 1_700_000_000_000,
        }
    }

    #[test]
    fn manual_mode_isolates_hip3_dex_equity_without_double_counting_core() {
        let core = acct("18.00", "0.0");
        let xyz = acct("50.45", "5.0");
        let io = acct("21.92", "2.0");

        let (xyz_eq, xyz_used) =
            compute_hl_port_equity_and_margin("xyz", Some("disabled"), &core, &xyz, None).unwrap();
        let (io_eq, io_used) =
            compute_hl_port_equity_and_margin("io", Some("disabled"), &core, &io, None).unwrap();
        assert_eq!(xyz_eq, Decimal::new(5045, 2));
        assert_eq!(xyz_used, Decimal::new(50, 1));
        assert_eq!(io_eq, Decimal::new(2192, 2));
        assert_eq!(io_used, Decimal::new(20, 1));

        // Unified account mode aggregates Spot USDC collateral + unrealized PnL.
        let spot = SpotClearinghouseState {
            balances: vec![crate::exchanges::hyperliquid::SpotBalance {
                coin: "USDC".into(),
                token: 0,
                total: "100.00".into(),
                hold: "0".into(),
            }],
        };
        let (uni_eq, _) = compute_hl_port_equity_and_margin(
            "xyz",
            Some("unifiedAccount"),
            &core,
            &xyz,
            Some(&spot),
        )
        .unwrap();
        assert_eq!(uni_eq, Decimal::new(10000, 2));
    }

    #[test]
    fn shared_nonce_pool_reuses_same_monotonic_pool_per_signer_address() {
        let p1 = shared_hl_nonce_pool_for_signer("0xAbCd000000000000000000000000000000000001");
        let p2 = shared_hl_nonce_pool_for_signer("0xabcd000000000000000000000000000000000001");
        let n1 = p1.next_nonce_now(1_700_000_000_000).unwrap();
        let n2 = p2.next_nonce_now(1_700_000_000_000).unwrap();
        assert!(n2 > n1, "shared pool must strictly advance across ports");
    }

    #[tokio::test]
    async fn account_cache_invalidation_evicts_target_dex_only() {
        let addr = "0xdeadbeef00000000000000000000000000000001";
        let cache = SHARED_HL_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
        {
            let mut g = cache.lock().await;
            g.insert(
                (addr.to_owned(), "xyz".to_owned()),
                (Instant::now(), acct("50.0", "0.0"), Vec::new()),
            );
            g.insert(
                (addr.to_owned(), "io".to_owned()),
                (Instant::now(), acct("22.0", "0.0"), Vec::new()),
            );
        }
        invalidate_hl_account_cache(addr, "xyz").await;
        let g = cache.lock().await;
        assert!(!g.contains_key(&(addr.to_owned(), "xyz".to_owned())));
        assert!(g.contains_key(&(addr.to_owned(), "io".to_owned())));
    }
}
