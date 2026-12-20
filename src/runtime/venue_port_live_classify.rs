//! Pure exchange order, fill VWAP, and position parsers for live [`super::LiveVenuePort`] adapters.

use super::super::{OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus};
use super::derive_hl_cloid;
use crate::exchanges::arcus::{
    ExecutionError as ArcusExecErr, Fill as ArcusFill, Order as ArcusOrder, Side as ArcusSide,
};
use crate::exchanges::hyperliquid::{
    AssetPosition as HlAssetPosition, ExecutionStatus as HlExecStatus, HlOrderStatusKind,
    OrderLookup as HlOrderLookup, classify_hl_order_status_kind,
};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::str::FromStr;

/// Keep exchange bodies and account URLs out of both the reason and the error chain.
pub(super) fn arcus_private_error(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<ArcusExecErr>() {
        Some(ArcusExecErr::Rejected { status, .. }) => {
            anyhow::anyhow!("Arcus rejected HTTP {}", status.as_u16())
        }
        Some(ArcusExecErr::TransmissionFailed { .. }) => {
            anyhow::anyhow!("order not delivered to engine")
        }
        Some(ArcusExecErr::RateLimited { .. }) => anyhow::anyhow!("Arcus rate limited (HTTP 429)"),
        _ => anyhow::Error::msg(super::super::verification_error(&err)),
    }
}

pub(super) fn classify_arcus_submit_err(
    client_order_id: &str,
    err: anyhow::Error,
) -> VenueOrderResult {
    let status = match err.downcast_ref::<ArcusExecErr>() {
        Some(ArcusExecErr::Rejected { .. } | ArcusExecErr::TransmissionFailed { .. }) => {
            VenueOrderStatus::Rejected
        }
        _ => VenueOrderStatus::UncertainTimeout,
    };
    VenueOrderResult {
        client_order_id: client_order_id.to_owned(),
        exchange_order_id: None,
        status,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some(arcus_private_error(err).to_string()),
    }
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
        "CANCELED" | "MARGIN_CANCELED" | "TPSL_CANCELED" if filled == qty => {
            VenueOrderStatus::Filled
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
        "Arcus order lookup market mismatch"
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
                "Arcus FILLED order has non-zero remaining size"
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
                "Arcus REJECTED order reported non-zero fill"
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
        _ => bail!("Unhandled Arcus order lookup status"),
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
/// Only `PostOnly` maker fills (`allow_limit_px_as_fill_px = true`) execute at `limit_px`;
/// marketable IOC recovery lookups must pass `allow_limit_px_as_fill_px = false` so slippage-padded
/// limit prices are never reported as execution VWAP.
pub(crate) fn classify_hl_order_lookup_with_fill_px_policy(
    client_order_id: &str,
    expected_market: &str,
    expected_oid: Option<u64>,
    lookup: HlOrderLookup,
    allow_limit_px_as_fill_px: bool,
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
    let maker_limit_px = allow_limit_px_as_fill_px
        .then(|| Decimal::from_str(&loc.order.limit_px).ok())
        .flatten()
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
            status: if filled.is_zero() {
                VenueOrderStatus::Rejected
            } else if rem.is_zero() {
                VenueOrderStatus::Filled
            } else {
                VenueOrderStatus::PartialFill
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

/// Maker-fill convenience wrapper for resting `PostOnly` terminal lookups.
pub(crate) fn classify_hl_order_lookup(
    client_order_id: &str,
    expected_market: &str,
    expected_oid: Option<u64>,
    lookup: HlOrderLookup,
) -> Result<Option<VenueOrderResult>> {
    classify_hl_order_lookup_with_fill_px_policy(
        client_order_id,
        expected_market,
        expected_oid,
        lookup,
        true,
    )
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
