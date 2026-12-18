//! Live [`VenuePort`] backed by Hyperliquid Core, TradeXYZ (`xyz:`), and Entropy (`io:`).
//!
//! Shares ONE [`SharedNoncePool`] and ONE persistent [`HyperliquidWsExecSession`] per signing
//! address across all ports in the process so multi-DEX pairs (`TradeXYZ <-> Entropy`) never
//! collide on nonces or duplicate WebSocket execution connections. Connections never configure
//! accounts. Entry checks verify isolated leverage separately from risk reduction and recovery.

use super::super::adapters::ShmBookPort;
use super::super::{
    OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use super::{
    LiveVenuePort, classify_hl_exec_status_for_tif, classify_hl_order_lookup, derive_hl_cloid,
    env_val, hydrate_spec_sizing, parse_hl_market_position,
};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, CancelAction, CancelByCloidAction, CancelByCloidWire,
    CancelWire, ExecutionStatus, HlOrderDispatchError, HyperliquidInfo, HyperliquidSigner,
    HyperliquidTrading, HyperliquidWsExecSession, Network as HlNetwork, OpenOrder as HlOpenOrder,
    OrderAction, OrderLookup as HlOrderLookup, OrderWire, PerpMarket as HlMarket, PerpOrder,
    SharedNoncePool, SpotClearinghouseState, TimeInForce as HlTif,
    aggregate_multi_dex_equity_with_unified_spot, aggregate_multi_dex_margin_used,
    cancel_hl_by_cloid_ws_or_rest_traced, resolve_hl_trading_account, submit_hl_orders_ws_or_rest,
    validate_hex,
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

type HlAbstractionCache = BTreeMap<String, (Instant, String)>;
type HlMarketsCache = BTreeMap<String, (Instant, Vec<HlMarket>)>;
type HlAccountSnapCache = BTreeMap<(String, String), (Instant, Arc<account::DexSnapshot>)>;

static CANCEL_ORDERS: super::VerificationReads<(String, String), Vec<HlOpenOrder>> =
    super::VerificationReads::new();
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

async fn cached_user_abstraction(info: &HyperliquidInfo, account_address: &str) -> Result<String> {
    let key = account_address.to_ascii_lowercase();
    let cache = SHARED_HL_ABSTRACTION.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, val)) = g.get(&key)
        && ts.elapsed() < HL_META_CACHE_TTL
    {
        return Ok(val.clone());
    }
    let val = info.user_abstraction(account_address).await?;
    g.insert(key, (Instant::now(), val.clone()));
    Ok(val)
}

/// Fail closed when a live port requests HIP-3 `growth_mode` fees but the live exchange asset
/// does not report `growthMode == "enabled"` (prevents silent 10x fee exposure).
pub(crate) fn validate_hl_live_growth_mode(
    tier: &str,
    market: &str,
    live_growth_mode: Option<&str>,
) -> Result<()> {
    if tier.eq_ignore_ascii_case("growth_mode") {
        ensure!(
            live_growth_mode == Some("enabled"),
            "Hyperliquid market {market} configured with tier='growth_mode' but live growthMode is {live_growth_mode:?} (refusing 10x standard fee exposure)"
        );
    }
    Ok(())
}

/// Reject portfolios/pairs that combine `>= 2` distinct Hyperliquid-family venues
/// (`Hyperliquid`, `TradeXyz`, `Entropy`) on the SAME account unless `userAbstraction` is
/// explicitly in isolated standard/manual DEX mode (`disabled` / `default` / `standard`),
/// preventing shared `unifiedAccount` / `portfolioMargin` collateral double-counting.
pub(crate) fn validate_hl_multi_dex_collateral(
    ports: &[(VenueKind, Option<&str>, Option<&str>)],
) -> Result<()> {
    let mut by_acct: BTreeMap<String, (HashSet<VenueKind>, Vec<Option<&str>>)> = BTreeMap::new();
    for &(venue, acct_opt, mode_opt) in ports {
        if !matches!(
            venue,
            VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy
        ) {
            continue;
        }
        let Some(acct) = acct_opt
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let entry = by_acct.entry(acct).or_default();
        entry.0.insert(venue);
        entry.1.push(mode_opt);
    }
    for (venues, modes) in by_acct.into_values() {
        if venues.len() < 2 {
            continue;
        }
        for mode in modes {
            ensure!(
                matches!(mode, Some("disabled" | "default" | "standard")),
                "Hyperliquid account spans multiple DEXs ({venues:?}) with an unsupported userAbstraction; multi-DEX portfolios require isolated standard/disabled mode to prevent unifiedAccount/portfolioMargin collateral double-counting"
            );
        }
    }
    Ok(())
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

/// Check before enabling new risk. Never gate emergency exits or recovery on leverage.
/// Deduplicate within this check only, so subsequent starts always read fresh settings.
pub async fn validate_hl_entry_leverage(
    ports: &[(&VenueMarketSpec, &LiveVenuePort)],
) -> Result<()> {
    let mut by_dex = BTreeMap::new();
    let mut checked = HashSet::new();
    for &(spec, port) in ports {
        ensure!(
            spec.venue == port.spec().venue && spec.market == port.spec().market,
            "entry leverage check received a mismatched port"
        );
        let LiveVenuePort::Hyperliquid(hl) = port else {
            continue;
        };
        let dex = hl.dex.as_str();
        if let std::collections::btree_map::Entry::Vacant(entry) = by_dex.entry(dex) {
            entry.insert(hl.info.perp_margin_limits(dex).await?);
        }
        let coin = spec.market.as_str();
        let &(max_leverage, isolated) = by_dex[dex]
            .get(coin)
            .with_context(|| format!("Hyperliquid margin metadata missing for {coin}"))?;
        ensure!(
            max_leverage == hl.market.asset.max_leverage,
            "Hyperliquid margin metadata changed for {coin}"
        );
        if isolated && checked.insert((hl.account_address.to_ascii_lowercase(), dex, coin)) {
            let leverage = hl
                .info
                .isolated_leverage(&hl.account_address, coin)
                .await
                .with_context(|| format!("cannot verify isolated leverage for {coin}"))?;
            ensure!(
                leverage <= 2.min(max_leverage),
                "Hyperliquid isolated leverage exceeds the entry limit for {coin}"
            );
        }
    }
    Ok(())
}

#[path = "venue_port_live_hl_account.rs"]
mod account;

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
    async fn cancel_market(&self, sweep: Option<(u64, Instant)>) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("HyperliquidLivePort is read-only (no signing key configured)")?;
        let read = self
            .info
            .open_orders_for_dex(&self.account_address, &self.dex);
        let orders = if let Some((now, fence)) = sweep {
            let key = (self.account_address.to_ascii_lowercase(), self.dex.clone());
            CANCEL_ORDERS
                .read(key, now, fence, read)
                .await
                .context("Hyperliquid pre-cancel listing")?
                .1
        } else {
            Arc::new(read.await?)
        };
        let cancels: Vec<CancelWire> = orders
            .iter()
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
        // CancelAction accepts at most 100 orders. Require every batch ACK.
        for batch in cancels.chunks(100) {
            let action = CancelAction::new(batch.to_vec())?;
            let res = trading.cancel_orders(&action).await;
            invalidate_hl_account_cache(&self.account_address, &self.dex).await;
            let statuses = res?;
            ensure!(
                statuses.len() == batch.len()
                    && statuses
                        .iter()
                        .all(|s| matches!(s, ExecutionStatus::Canceled)),
                "Hyperliquid cancel batch was not fully acknowledged"
            );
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
        Self::connect_with_info(
            spec,
            env,
            shm,
            max_shm_age_ms,
            require_signer,
            HyperliquidInfo::new(HlNetwork::Mainnet)?,
        )
        .await
    }

    async fn connect_with_info(
        spec: VenueMarketSpec,
        env: &BTreeMap<String, String>,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
        require_signer: bool,
        info: HyperliquidInfo,
    ) -> Result<Self> {
        spec.validate()?;
        let dex = match spec.venue {
            VenueKind::Hyperliquid => "",
            VenueKind::TradeXyz => "xyz",
            VenueKind::Entropy => "io",
            other => bail!("HyperliquidLivePort does not support venue {other}"),
        };
        let master = env_val(
            env,
            &["HYPERLIQUID_ACCOUNT_ADDRESS", "ALEPH_MONITOR_HL_ADDRESS"],
        )
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?;
        let (vault_address, account_address) =
            resolve_hl_trading_account(master, env_val(env, &["HYPERLIQUID_VAULT_ADDRESS"]));
        validate_hex(master, 20).context("invalid Hyperliquid master account")?;
        validate_hex(&account_address, 20).context("invalid Hyperliquid trading account")?;
        let (trading, ws_exec) =
            if let Some(key_hex) = env_val(env, &["HYPERLIQUID_AGENT_PRIVATE_KEY"]) {
                let signer = HyperliquidSigner::from_private_key(key_hex)
                    .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
                cached_validate_agent(&info, &signer, master).await?;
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
        let user_abstraction = if require_signer {
            Some(
                cached_user_abstraction(&info, &account_address)
                    .await
                    .context("failed to query Hyperliquid userAbstraction for live account")?,
            )
        } else {
            cached_user_abstraction(&info, &account_address).await.ok()
        };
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

    pub(super) async fn lookup_recovery(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
    ) -> Result<super::super::RecoveryLookup> {
        use super::super::RecoveryLookup;
        ensure!(
            market_id == self.market.asset_id,
            "HL recovery market mismatch"
        );
        let oid = oid.map(str::parse::<u64>).transpose()?;
        let lookup = match oid {
            Some(id) => self.info.order_by_oid(&self.account_address, id).await?,
            None => {
                self.info
                    .order_by_client_id(
                        &self.account_address,
                        &derive_hl_cloid(&req.client_order_id),
                    )
                    .await?
            }
        };
        let loc = match &lookup {
            HlOrderLookup::Found(loc) => loc,
            HlOrderLookup::Unknown if oid.is_none() && req.tif == OrderTimeInForce::Ioc => {
                return Ok(RecoveryLookup::NotFound);
            }
            HlOrderLookup::Unknown => return Ok(RecoveryLookup::Inconclusive),
        };
        ensure!(
            loc.order.cloid.is_some()
                && Decimal::from_str_exact(&loc.order.limit_px)? == req.limit_price
                && loc.order.side == if req.is_buy { "B" } else { "A" }
                && Decimal::from_str_exact(
                    loc.order
                        .original_size
                        .as_deref()
                        .context("missing HL size")?
                )? == req.qty,
            "HL recovery request mismatch"
        );
        Ok(
            classify_hl_order_lookup(&req.client_order_id, &self.spec.market, oid, lookup)?
                .map_or(RecoveryLookup::Inconclusive, RecoveryLookup::Terminal),
        )
    }

    pub fn account_address(&self) -> &str {
        &self.account_address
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
        self.account_snapshot(now_ms, None).await
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        self.account_snapshot(now_ms, Some(min_fresh_at)).await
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
        let norm = match self.market.asset.normalize_order(raw_order) {
            Ok(n) => n,
            Err(err) => {
                return Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: None,
                    status: VenueOrderStatus::Rejected,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some(format!("hl_local_normalize_failed:{err}")),
                });
            }
        };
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
        let actual = VenueOrderReq {
            qty: norm.size,
            limit_price: norm.limit_price,
            ..req.clone()
        };
        before_send(&actual, Some(self.market.asset_id))?;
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
        self.cancel_market(None).await
    }

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        self.cancel_market(Some((now_ms, min_fresh_at))).await
    }

    fn has_price_quantizer(&self) -> bool {
        true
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
#[path = "venue_port_live_hl_tests.rs"]
mod tests;
