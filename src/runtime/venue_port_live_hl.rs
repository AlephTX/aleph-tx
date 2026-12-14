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
use super::{classify_hl_exec_status, derive_hl_cloid, env_val, parse_hl_market_position};
use crate::exchanges::hyperliquid::{
    AccountState as HlAccountState, CancelAction, CancelWire, HlOrderDispatchError,
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, HyperliquidWsExecSession,
    Network as HlNetwork, OrderAction, OrderWire, PerpMarket as HlMarket, PerpOrder,
    SharedNoncePool, SpotClearinghouseState, TimeInForce as HlTif,
    aggregate_multi_dex_equity_with_unified_spot, aggregate_multi_dex_margin_used,
    submit_hl_orders_ws_or_rest,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

static SHARED_HL_NONCE_POOLS: OnceLock<StdMutex<BTreeMap<String, SharedNoncePool>>> =
    OnceLock::new();
static SHARED_HL_WS_EXEC: OnceLock<
    StdMutex<BTreeMap<String, Arc<AsyncMutex<HyperliquidWsExecSession>>>>,
> = OnceLock::new();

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
                info.validate_agent(&signer, &account_address).await?;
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
        let user_abstraction = info.user_abstraction(&account_address).await.ok();
        let dex_opt = (!dex.is_empty()).then_some(dex);
        let markets = info.perpetual_markets(dex_opt).await?;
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
            && let Ok(only_iso) = info.only_isolated_coins(dex_opt).await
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
        Ok(Self {
            spec,
            info,
            trading,
            ws_exec,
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
        let (core_res, dex_res, ord_res) = tokio::join!(
            self.info.account_state(&self.account_address),
            self.info
                .account_state_for_dex(&self.account_address, &self.dex),
            self.info
                .open_orders_for_dex(&self.account_address, &self.dex),
        );
        let core_state = core_res?;
        let dex_state = dex_res?;
        let orders = ord_res?;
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
        match submit_hl_orders_ws_or_rest(
            self.ws_exec.as_ref(),
            trading,
            &action,
            None,
            Some(&SystemClock),
        )
        .await
        {
            Ok((statuses, _transport)) => Ok(classify_hl_exec_status(
                &req.client_order_id,
                norm.size,
                statuses.into_iter().next(),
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
        if count > 0 {
            let action = CancelAction::new(cancels)?;
            let _ = trading.cancel_orders(&action).await?;
        }
        Ok(count)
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
}
