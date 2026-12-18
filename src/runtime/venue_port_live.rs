//! Live exchange-backed [`VenuePort`] implementations for Arcus, Hyperliquid/TradeXYZ/Entropy,
//! and BULK behind a unified [`LiveVenuePort`] enum.

#[path = "venue_port_live_arcus.rs"]
mod arcus;
#[path = "venue_port_live_bulk.rs"]
mod bulk;
#[path = "venue_port_live_hl.rs"]
mod hl;
#[path = "venue_port_live_verification.rs"]
mod verification;

pub use arcus::ArcusLivePort;
pub use bulk::BulkLivePort;
#[cfg(test)]
pub(crate) use bulk::classify_bulk_order_receipt;
pub use hl::{HyperliquidLivePort, validate_hl_entry_leverage};
pub(crate) use hl::{validate_hl_live_growth_mode, validate_hl_multi_dex_collateral};

use super::adapters::ShmBookPort;
use super::{
    OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::exchanges::arcus::{Fill as ArcusFill, Order as ArcusOrder, Side as ArcusSide};
use crate::exchanges::hyperliquid::{
    AssetPosition as HlAssetPosition, ExecutionStatus as HlExecStatus, HlOrderStatusKind,
    OrderLookup as HlOrderLookup, classify_hl_order_status_kind, validate_hex,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::{Decimal, RoundingStrategy};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, str::FromStr, time::Instant};
use verification::VerificationReads;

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

pub(crate) use super::quantize_price_for_tick;

pub(crate) fn quantize_qty_for_step(qty: Decimal, step: Decimal) -> Decimal {
    if step <= Decimal::ZERO {
        return qty;
    }
    let units = (qty / step).round_dp_with_strategy(0, RoundingStrategy::ToZero);
    (units * step).normalize()
}

/// Tighten static TOML sizing bounds to live exchange metadata without ever loosening stricter caps.
pub(crate) fn hydrate_spec_sizing(
    spec: &mut VenueMarketSpec,
    venue_step: Decimal,
    venue_min_order_size: Option<Decimal>,
) {
    if venue_step > Decimal::ZERO {
        spec.step_size = spec.step_size.max(venue_step);
    }
    if let Some(min_sz) = venue_min_order_size
        && min_sz > Decimal::ZERO
    {
        spec.min_order_size = spec.min_order_size.max(min_sz);
    }
    spec.min_order_size = spec.min_order_size.max(spec.step_size);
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

/// Verify an Arcus direct order lookup proves the intended order is actively resting on the book.
pub(crate) fn is_arcus_order_open(
    order: &ArcusOrder,
    req: &VenueOrderReq,
    order_id: &str,
    market_id: u16,
    qty: Decimal,
    price: Decimal,
) -> bool {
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
        || order.remaining_size <= Decimal::ZERO
        || order.remaining_size > qty
    {
        return false;
    }
    matches!(
        order.status.to_ascii_uppercase().as_str(),
        "OPEN" | "NEW" | "PENDING" | "PARTIALLY_FILLED"
    )
}

/// Classify a directly queried Arcus order into a terminal [`VenueOrderResult`] (or `Ok(None)`
/// while still resting), failing closed on identity mismatches, impossible quantities, or unknown
/// exchange statuses.
pub(crate) fn classify_arcus_order_lookup(
    order: &ArcusOrder,
    client_order_id: &str,
    expected_order_id: Option<&str>,
    market_id: u16,
) -> Result<Option<VenueOrderResult>> {
    ensure!(
        order.market_id == market_id,
        "Arcus order lookup market mismatch: expected {market_id}, got {}",
        order.market_id
    );
    ensure!(
        !order.order_id.trim().is_empty()
            && expected_order_id.is_none_or(|oid| order.order_id == oid),
        "Arcus order lookup exchange order ID mismatch"
    );
    ensure!(
        order
            .client_id
            .as_deref()
            .map_or(expected_order_id.is_some(), |cid| cid == client_order_id),
        "Arcus order lookup client order ID missing or mismatched"
    );
    ensure!(
        order.original_size > Decimal::ZERO
            && order.remaining_size >= Decimal::ZERO
            && order.remaining_size <= order.original_size,
        "Arcus order lookup remaining size outside original quantity"
    );
    let filled = order.original_size - order.remaining_size;
    let status_upper = order.status.to_ascii_uppercase();
    match status_upper.as_str() {
        "OPEN" | "NEW" | "PENDING" | "PARTIALLY_FILLED" => Ok(None),
        "FILLED" => {
            ensure!(
                filled == order.original_size,
                "Arcus FILLED order has non-zero remaining size {}",
                order.remaining_size
            );
            Ok(Some(VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: Some(order.order_id.clone()),
                status: VenueOrderStatus::Filled,
                filled_qty: filled,
                avg_fill_price: None,
                reason: None,
            }))
        }
        "CANCELED" | "MARGIN_CANCELED" | "TPSL_CANCELED" => {
            let status = if filled.is_zero() {
                VenueOrderStatus::Rejected
            } else if filled < order.original_size {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Filled
            };
            Ok(Some(VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: Some(order.order_id.clone()),
                status,
                filled_qty: filled,
                avg_fill_price: None,
                reason: Some(order.status.clone()),
            }))
        }
        "REJECTED" => {
            ensure!(
                filled.is_zero(),
                "Arcus REJECTED order reported non-zero fill {filled}"
            );
            Ok(Some(VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: Some(order.order_id.clone()),
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(order.status.clone()),
            }))
        }
        other => bail!("Unhandled Arcus order lookup status '{other}'"),
    }
}

/// Compute exact exchange-reported VWAP for an Arcus order strictly from deduplicated fill rows.
/// Returns `None` if fills are not yet fully indexed (`sum(size) != expected_filled`) or invalid,
/// never falling back to order limit prices.
pub(crate) fn compute_arcus_order_vwap(
    fills: &[ArcusFill],
    order_id: &str,
    market_id: u16,
    expected_filled: Decimal,
) -> Option<Decimal> {
    if order_id.trim().is_empty() || expected_filled <= Decimal::ZERO {
        return None;
    }
    let mut seen = std::collections::HashMap::new();
    let (mut side, mut qty, mut notional) = (None, Decimal::ZERO, Decimal::ZERO);
    for fill in fills
        .iter()
        .filter(|f| f.order_id == order_id && f.market_id == market_id)
    {
        let same = !fill.trade_id.trim().is_empty() && fill.side == *side.get_or_insert(fill.side);
        if !same || fill.size <= Decimal::ZERO || fill.price <= Decimal::ZERO {
            return None;
        }
        if let Some(prev) = seen.insert(fill.trade_id.as_str(), fill) {
            if (prev.size, prev.price) != (fill.size, fill.price) {
                return None;
            }
            continue;
        }
        qty = qty.checked_add(fill.size)?;
        notional = notional.checked_add(fill.size.checked_mul(fill.price)?)?;
    }
    (qty == expected_filled).then(|| notional.checked_div(qty))?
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

/// Classify a Hyperliquid order submission status strictly, allowing [`VenueOrderStatus::Resting`]
/// ONLY for explicit [`OrderTimeInForce::PostOnly`] orders while keeping unexpected IOC resting
/// orders fail-closed as [`VenueOrderStatus::UncertainTimeout`].
pub(crate) fn classify_hl_exec_status_for_tif(
    client_order_id: &str,
    expected_qty: Decimal,
    status: Option<HlExecStatus>,
    tif: OrderTimeInForce,
) -> VenueOrderResult {
    if tif == OrderTimeInForce::PostOnly
        && let Some(HlExecStatus::Resting { order_id }) = status
    {
        return VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: Some(order_id.to_string()),
            status: VenueOrderStatus::Resting,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: None,
        };
    }
    classify_hl_exec_status(client_order_id, expected_qty, status)
}

/// Convert a Hyperliquid `orderStatus` or private-WS `orderUpdates` lookup into a terminal
/// [`VenueOrderResult`] using canonical [`classify_hl_order_status_kind`].
///
/// Note: Hyperliquid's order lookup exposes `limit_px` rather than execution VWAP. This is exact
/// for resting `PostOnly` maker fills (which execute at `limit_px`) and must not be used to infer
/// execution VWAP for marketable IOC orders.
///
/// Returns `Ok(None)` while the order is still open or not yet indexed, and fails closed (`Err`)
/// on unrelated orders, impossible sizes, or unknown Hyperliquid order statuses.
pub(crate) fn classify_hl_order_lookup(
    client_order_id: &str,
    expected_market: &str,
    expected_oid: Option<u64>,
    lookup: HlOrderLookup,
) -> Result<Option<VenueOrderResult>> {
    let HlOrderLookup::Found(loc) = lookup else {
        return Ok(None);
    };
    ensure!(
        loc.order.coin == expected_market,
        "Hyperliquid order lookup coin mismatch: expected {expected_market}, got {}",
        loc.order.coin
    );
    ensure!(
        loc.order.oid != 0 && expected_oid.is_none_or(|oid| oid == loc.order.oid),
        "Hyperliquid order lookup exchange order ID mismatch"
    );
    ensure!(
        loc.order
            .cloid
            .as_deref()
            .map_or(expected_oid.is_some(), |cloid| {
                cloid.eq_ignore_ascii_case(&derive_hl_cloid(client_order_id))
            }),
        "Hyperliquid order lookup client order ID missing or mismatched"
    );
    let kind = classify_hl_order_status_kind(&loc.status);
    if kind == HlOrderStatusKind::Open {
        return Ok(None);
    }
    let rem = Decimal::from_str_exact(&loc.order.sz).context("invalid HL order remaining sz")?;
    let orig = Decimal::from_str_exact(
        loc.order
            .original_size
            .as_deref()
            .context("missing HL order origSz")?,
    )
    .context("invalid HL order origSz")?;
    ensure!(
        orig > Decimal::ZERO && rem >= Decimal::ZERO && rem <= orig,
        "Hyperliquid order lookup remaining size outside original quantity"
    );
    let filled = orig - rem;
    let maker_limit_px = Decimal::from_str(&loc.order.limit_px)
        .ok()
        .filter(|p| *p > Decimal::ZERO);
    let oid_str = Some(loc.order.oid.to_string());
    match kind {
        HlOrderStatusKind::Open => Ok(None),
        HlOrderStatusKind::TerminalFillOrCancel if loc.status == "filled" => {
            ensure!(
                filled > Decimal::ZERO,
                "HL filled order reported zero filled qty"
            );
            Ok(Some(VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: oid_str,
                status: if rem.is_zero() {
                    VenueOrderStatus::Filled
                } else {
                    VenueOrderStatus::PartialFill
                },
                filled_qty: filled,
                avg_fill_price: maker_limit_px,
                reason: None,
            }))
        }
        HlOrderStatusKind::TerminalFillOrCancel => Ok(Some(VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: oid_str,
            status: if filled > Decimal::ZERO {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Rejected
            },
            filled_qty: filled,
            avg_fill_price: (filled > Decimal::ZERO).then_some(maker_limit_px).flatten(),
            reason: Some(loc.status),
        })),
        HlOrderStatusKind::ZeroFillRejected => {
            ensure!(
                filled.is_zero(),
                "HL zero-fill rejected status '{}' reported non-zero fill {}",
                loc.status,
                filled
            );
            Ok(Some(VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: oid_str,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(loc.status),
            }))
        }
        HlOrderStatusKind::Unknown => bail!(
            "Unhandled Hyperliquid orderStatus lookup status '{}'",
            loc.status
        ),
    }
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

    pub fn hl_user_abstraction(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => p.user_abstraction(),
            Self::Arcus(_) | Self::Bulk(_) => None,
        }
    }

    pub fn hl_account_address(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => Some(p.account_address()),
            Self::Arcus(_) | Self::Bulk(_) => None,
        }
    }

    pub fn hl_growth_mode(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => p.growth_mode(),
            Self::Arcus(_) | Self::Bulk(_) => None,
        }
    }
}

/// Validate Hyperliquid HIP-3 `growthMode` fee tier and multi-DEX `userAbstraction` collateral
/// isolation across a set of live ports (shared by all preflight and live canary entrypoints).
pub fn validate_live_ports_hl_safety(ports: &[(&VenueMarketSpec, &LiveVenuePort)]) -> Result<()> {
    let mut multi_dex_entries = Vec::with_capacity(ports.len());
    for &(spec, port) in ports {
        if matches!(
            spec.venue,
            VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy
        ) {
            validate_hl_live_growth_mode(&spec.tier, &spec.market, port.hl_growth_mode())?;
        }
        multi_dex_entries.push((
            spec.venue,
            port.hl_account_address(),
            port.hl_user_abstraction(),
        ));
    }
    validate_hl_multi_dex_collateral(&multi_dex_entries)
}

#[async_trait]
impl VenuePort for LiveVenuePort {
    fn recovery_scope(&self) -> Option<String> {
        Some(crate::runtime::pair_basis_locks::live_scope(self))
    }

    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<super::RecoveryLookup> {
        match self {
            Self::Arcus(p) => p.lookup_recovery(req, oid, market_id, intent_ns).await,
            Self::Hyperliquid(p) => p.lookup_recovery(req, oid, market_id).await,
            Self::Bulk(_) => Ok(super::RecoveryLookup::Unsupported),
        }
    }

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

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        match self {
            Self::Arcus(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
            Self::Hyperliquid(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
            Self::Bulk(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
        }
    }

    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.submit_with_journal(req, before_send).await,
            Self::Hyperliquid(p) => p.submit_with_journal(req, before_send).await,
            Self::Bulk(p) => p.submit_with_journal(req, before_send).await,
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

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        match self {
            Self::Arcus(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
            Self::Hyperliquid(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
            Self::Bulk(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
        }
    }

    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.price_tick_at(price),
            Self::Hyperliquid(p) => p.price_tick_at(price),
            Self::Bulk(p) => p.price_tick_at(price),
        }
    }

    fn has_price_quantizer(&self) -> bool {
        !matches!(self, Self::Bulk(p) if !p.has_price_quantizer())
    }
    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.quantize_limit_price(price, is_buy),
            Self::Hyperliquid(p) => p.quantize_limit_price(price, is_buy),
            Self::Bulk(p) => p.quantize_limit_price(price, is_buy),
        }
    }

    fn has_fast_book_feed(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_fast_book_feed(),
            Self::Hyperliquid(p) => p.has_fast_book_feed(),
            Self::Bulk(p) => p.has_fast_book_feed(),
        }
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        match self {
            Self::Arcus(p) => p.try_read_fast_book(now_ms),
            Self::Hyperliquid(p) => p.try_read_fast_book(now_ms),
            Self::Bulk(p) => p.try_read_fast_book(now_ms),
        }
    }

    fn has_fast_terminal_feed(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_fast_terminal_feed(),
            Self::Hyperliquid(p) => p.has_fast_terminal_feed(),
            Self::Bulk(p) => p.has_fast_terminal_feed(),
        }
    }

    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.try_poll_order_terminal_fast(client_order_id, exchange_order_id),
            Self::Hyperliquid(p) => {
                p.try_poll_order_terminal_fast(client_order_id, exchange_order_id)
            }
            Self::Bulk(p) => p.try_poll_order_terminal_fast(client_order_id, exchange_order_id),
        }
    }

    async fn cancel_order(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        match self {
            Self::Arcus(p) => p.cancel_order(client_order_id, exchange_order_id).await,
            Self::Hyperliquid(p) => p.cancel_order(client_order_id, exchange_order_id).await,
            Self::Bulk(p) => p.cancel_order(client_order_id, exchange_order_id).await,
        }
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        match self {
            Self::Arcus(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
            Self::Hyperliquid(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
            Self::Bulk(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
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
