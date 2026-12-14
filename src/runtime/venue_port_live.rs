//! Live exchange-backed [`VenuePort`] implementations for Arcus, Hyperliquid/TradeXYZ/Entropy,
//! and BULK behind a unified [`LiveVenuePort`] enum.

#[path = "venue_port_live_bulk.rs"]
mod bulk;

pub use bulk::BulkLivePort;
#[cfg(test)]
pub(crate) use bulk::classify_bulk_order_receipt;

use super::adapters::ShmBookPort;
use super::{
    OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, ExecutionError as ArcusExecErr,
    LimitOrder as ArcusLimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Order as ArcusOrder, Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::exchanges::hyperliquid::{
    AssetPosition as HlAssetPosition, CancelAction, CancelWire, ExecutionStatus as HlExecStatus,
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, Network as HlNetwork, OrderAction,
    OrderWire, PerpMarket as HlMarket, PerpOrder, TimeInForce as HlTif,
    aggregate_multi_dex_equity_with_unified_spot, aggregate_multi_dex_margin_used, validate_hex,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

/// Parse one or more `KEY=VALUE` `.env` files into a merged map without printing secret values.
pub fn load_env_files(paths: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for path in paths {
        let content = std::fs::read_to_string(Path::new(path))
            .with_context(|| format!("reading env file {path}"))?;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let stripped = line.strip_prefix("export ").unwrap_or(line);
            if let Some((k, v)) = stripped.split_once('=') {
                let key = k.trim();
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty() {
                    map.insert(key.to_owned(), val.to_owned());
                }
            }
        }
    }
    Ok(map)
}

pub(crate) fn env_val<'a>(env: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(v) = env.get(*key).map(String::as_str)
            && !v.trim().is_empty()
        {
            return Some(v.trim());
        }
    }
    None
}

pub(crate) fn quantize_price_for_tick(px: Decimal, tick: Decimal, is_buy: bool) -> Decimal {
    if tick <= Decimal::ZERO {
        return px;
    }
    let strat = if is_buy {
        RoundingStrategy::ToNegativeInfinity
    } else {
        RoundingStrategy::ToPositiveInfinity
    };
    let units = (px / tick).round_dp_with_strategy(0, strat);
    (units * tick).normalize()
}

pub(crate) fn quantize_qty_for_step(qty: Decimal, step: Decimal) -> Decimal {
    if step <= Decimal::ZERO {
        return qty;
    }
    let units = (qty / step).round_dp_with_strategy(0, RoundingStrategy::ToZero);
    (units * step).normalize()
}

pub(crate) fn derive_hl_cloid(client_order_id: &str) -> String {
    if validate_hex(client_order_id, 16).is_ok() {
        return client_order_id.to_ascii_lowercase();
    }
    let digest = Sha256::digest(client_order_id.as_bytes());
    format!("0x{}", hex::encode(&digest[..16]))
}

/// A directly looked up order only supplies a terminal fill count after its intent matches.
pub(crate) fn terminal_arcus_order_fill(
    order: &ArcusOrder,
    req: &VenueOrderReq,
    order_id: &str,
    market_id: u16,
    qty: Decimal,
    price: Decimal,
) -> Option<(VenueOrderStatus, Decimal)> {
    let side = if req.is_buy {
        ArcusSide::Buy
    } else {
        ArcusSide::Sell
    };
    if order.order_id != order_id
        || order.market_id != market_id
        || order
            .client_id
            .as_ref()
            .is_some_and(|id| id != &req.client_order_id)
        || order.side != side
        || order.original_size != qty
        || order.price != price
        || qty <= Decimal::ZERO
        || order.remaining_size < Decimal::ZERO
        || order.remaining_size > qty
    {
        return None;
    }
    let filled = qty - order.remaining_size;
    let status = match order.status.to_ascii_uppercase().as_str() {
        "FILLED" if filled == qty => VenueOrderStatus::Filled,
        "CANCELED" | "MARGIN_CANCELED" | "TPSL_CANCELED" if filled == Decimal::ZERO => {
            VenueOrderStatus::Rejected
        }
        "CANCELED" | "MARGIN_CANCELED" | "TPSL_CANCELED" if filled < qty => {
            VenueOrderStatus::PartialFill
        }
        "REJECTED" if filled == Decimal::ZERO => VenueOrderStatus::Rejected,
        _ => return None,
    };
    Some((status, filled))
}

/// Fail-closed parser for Hyperliquid market position rows: malformed or duplicate rows error.
pub(crate) fn parse_hl_market_position(
    positions: &[HlAssetPosition],
    market: &str,
) -> Result<Decimal> {
    let mut found: Option<Decimal> = None;
    for item in positions {
        if item.position.coin != market {
            continue;
        }
        ensure!(
            found.is_none(),
            "duplicate Hyperliquid position row for {market}"
        );
        let parsed = Decimal::from_str(&item.position.szi).with_context(|| {
            format!(
                "invalid Hyperliquid position size '{}' for {market}",
                item.position.szi
            )
        })?;
        found = Some(parsed);
    }
    Ok(found.unwrap_or(Decimal::ZERO))
}

/// Classify a Hyperliquid order submission status strictly, isolating Resting and contradictory fills.
pub(crate) fn classify_hl_exec_status(
    client_order_id: &str,
    expected_qty: Decimal,
    status: Option<HlExecStatus>,
) -> VenueOrderResult {
    match status {
        Some(HlExecStatus::Filled {
            order_id,
            total_size,
            average_price,
        }) => {
            if expected_qty <= Decimal::ZERO
                || total_size <= Decimal::ZERO
                || total_size > expected_qty
                || average_price <= Decimal::ZERO
            {
                return VenueOrderResult {
                    client_order_id: client_order_id.to_owned(),
                    exchange_order_id: Some(order_id.to_string()),
                    status: VenueOrderStatus::UncertainTimeout,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("hl_contradictory_filled_status".to_owned()),
                };
            }
            VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: Some(order_id.to_string()),
                status: if total_size == expected_qty {
                    VenueOrderStatus::Filled
                } else {
                    VenueOrderStatus::PartialFill
                },
                filled_qty: total_size,
                avg_fill_price: Some(average_price),
                reason: None,
            }
        }
        Some(HlExecStatus::Rejected { reason }) => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: None,
            status: VenueOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: Some(reason),
        },
        Some(HlExecStatus::Resting { order_id }) => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: Some(order_id.to_string()),
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: Some("hl_resting_order_requires_reconcile".to_owned()),
        },
        _ => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: None,
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: Some("hl_empty_or_unexpected_status".to_owned()),
        },
    }
}

/// Live [`VenuePort`] backed by Arcus REST/Ed25519 + optional SHM fast book.
pub struct ArcusLivePort {
    spec: VenueMarketSpec,
    info: ArcusInfo,
    trading: Option<ArcusTrading>,
    account: ArcusAccount,
    market: ArcusMarket,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
}

impl ArcusLivePort {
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
        let info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
        let trading = if let Some(key_hex) = env_val(env, &["ARCUS_API_PRIVATE_KEY"]) {
            let mut key_bytes = [0u8; 32];
            hex::decode_to_slice(
                key_hex.strip_prefix("0x").unwrap_or(key_hex),
                &mut key_bytes,
            )
            .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be 32-byte hex"))?;
            let signer = ArcusSigner::new(SigningKey::from_bytes(&key_bytes), addr, idx)?;
            Some(ArcusTrading::new(ArcusNetwork::Mainnet, signer)?)
        } else {
            ensure!(
                !require_signer,
                "missing ARCUS_API_PRIVATE_KEY for live Arcus signing"
            );
            None
        };
        let markets = info.markets().await?;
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
        Ok(Self {
            spec,
            info,
            trading,
            account,
            market,
            shm,
            max_shm_age_ms,
        })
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
        let (summary_res, pos_res, orders_res) = tokio::join!(
            self.info.account(&self.account),
            self.info.positions(&self.account),
            self.info
                .complete_market_open_orders(&self.account, self.market.market_id, 1000),
        );
        let summary = summary_res?;
        let positions = pos_res?;
        let orders = orders_res?;
        let pos_qty = positions
            .get(&self.market.market_id)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);
        Ok(VenueAccountState {
            equity_usd: summary.equity.to_f64().context("Arcus equity f64")?,
            available_margin_usd: summary
                .free_collateral
                .to_f64()
                .context("Arcus free_collateral f64")?,
            position_qty: pos_qty,
            open_orders_count: orders.len(),
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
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
        match trading.place_limit(&self.market, order).await {
            Ok(receipt) => {
                if let Some(oid) = receipt.order_id.as_deref()
                    && let Ok(Some(ord)) = self.info.order(&self.account, oid).await
                    && let Some((status, filled)) =
                        terminal_arcus_order_fill(&ord, req, oid, self.market.market_id, qty, px)
                {
                    return Ok(VenueOrderResult {
                        client_order_id: req.client_order_id.clone(),
                        exchange_order_id: Some(oid.to_owned()),
                        status,
                        filled_qty: filled,
                        avg_fill_price: None,
                        reason: receipt.rejection_reason,
                    });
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
            Err(err) => {
                if let Some(ArcusExecErr::Rejected { message, .. }) =
                    err.downcast_ref::<ArcusExecErr>()
                {
                    return Ok(VenueOrderResult {
                        client_order_id: req.client_order_id.clone(),
                        exchange_order_id: None,
                        status: VenueOrderStatus::Rejected,
                        filled_qty: Decimal::ZERO,
                        avg_fill_price: None,
                        reason: Some(message.clone()),
                    });
                }
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: None,
                    status: VenueOrderStatus::UncertainTimeout,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some(err.to_string()),
                })
            }
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only (no ARCUS_API_PRIVATE_KEY configured)")?;
        let open = self
            .info
            .complete_market_open_orders(&self.account, self.market.market_id, 1000)
            .await?;
        let count = open.len();
        if count > 0 {
            trading
                .cancel_all_acknowledged(Some(self.market.market_id))
                .await?;
        }
        Ok(count)
    }
}

/// Live [`VenuePort`] backed by Hyperliquid Core / TradeXYZ (`xyz:`) / Entropy (`io:`).
pub struct HyperliquidLivePort {
    spec: VenueMarketSpec,
    info: HyperliquidInfo,
    trading: Option<HyperliquidTrading>,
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
        let trading = if let Some(key_hex) = env_val(env, &["HYPERLIQUID_AGENT_PRIVATE_KEY"]) {
            let signer = HyperliquidSigner::from_private_key(key_hex)
                .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
            info.validate_agent(&signer, &account_address).await?;
            Some(HyperliquidTrading::new(
                info.clone(),
                signer,
                vault_address,
            )?)
        } else {
            ensure!(
                !require_signer,
                "missing HYPERLIQUID_AGENT_PRIVATE_KEY for live signing"
            );
            None
        };
        let user_abstraction = info.user_abstraction(&account_address).await.ok();
        let markets = info
            .perpetual_markets((!dex.is_empty()).then_some(dex))
            .await?;
        let market = markets
            .into_iter()
            .find(|m| m.asset.name == spec.market)
            .with_context(|| {
                format!(
                    "Hyperliquid market {} not found on dex '{dex}'",
                    spec.market
                )
            })?;
        Ok(Self {
            spec,
            info,
            trading,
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
        let dex_slice = [(&*self.dex, &dex_state)];
        let equity = aggregate_multi_dex_equity_with_unified_spot(
            &core_state,
            &dex_slice,
            spot_state.as_ref(),
            self.user_abstraction.as_deref(),
        )?;
        let margin_used = aggregate_multi_dex_margin_used(&core_state, &dex_slice)?;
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
        match trading.submit_orders(&action).await {
            Ok(statuses) => Ok(classify_hl_exec_status(
                &req.client_order_id,
                norm.size,
                statuses.into_iter().next(),
            )),
            Err(err) => Ok(VenueOrderResult {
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

/// Unified enum dispatching any live venue adapter behind [`VenuePort`].
pub enum LiveVenuePort {
    Arcus(ArcusLivePort),
    Hyperliquid(HyperliquidLivePort),
    Bulk(BulkLivePort),
}

impl LiveVenuePort {
    pub fn has_signer(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_signer(),
            Self::Hyperliquid(p) => p.has_signer(),
            Self::Bulk(p) => p.has_signer(),
        }
    }
}

#[async_trait]
impl VenuePort for LiveVenuePort {
    fn spec(&self) -> &VenueMarketSpec {
        match self {
            Self::Arcus(p) => p.spec(),
            Self::Hyperliquid(p) => p.spec(),
            Self::Bulk(p) => p.spec(),
        }
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        match self {
            Self::Arcus(p) => p.fetch_book(now_ms).await,
            Self::Hyperliquid(p) => p.fetch_book(now_ms).await,
            Self::Bulk(p) => p.fetch_book(now_ms).await,
        }
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        match self {
            Self::Arcus(p) => p.fetch_account(now_ms).await,
            Self::Hyperliquid(p) => p.fetch_account(now_ms).await,
            Self::Bulk(p) => p.fetch_account(now_ms).await,
        }
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.submit_order(req).await,
            Self::Hyperliquid(p) => p.submit_order(req).await,
            Self::Bulk(p) => p.submit_order(req).await,
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        match self {
            Self::Arcus(p) => p.cancel_all().await,
            Self::Hyperliquid(p) => p.cancel_all().await,
            Self::Bulk(p) => p.cancel_all().await,
        }
    }
}

/// Construct the appropriate live [`LiveVenuePort`] for any supported [`VenueKind`].
pub async fn connect_live_port(
    spec: VenueMarketSpec,
    env: &BTreeMap<String, String>,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
    require_signer: bool,
) -> Result<LiveVenuePort> {
    match spec.venue {
        VenueKind::Arcus => Ok(LiveVenuePort::Arcus(
            ArcusLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer).await?,
        )),
        VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy => {
            Ok(LiveVenuePort::Hyperliquid(
                HyperliquidLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer)
                    .await?,
            ))
        }
        VenueKind::Bulk => Ok(LiveVenuePort::Bulk(
            BulkLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer).await?,
        )),
        other => bail!("live VenuePort adapter not yet wired for venue {other}"),
    }
}
