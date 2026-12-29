//! Pure exchange order, fill VWAP, and position parsers for live [`super::LiveVenuePort`] adapters.

use super::super::{OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus};
use super::derive_hl_cloid;
use crate::exchanges::arcus::{
    ExecutionError as ArcusExecErr, Fill as ArcusFill, Order as ArcusOrder, Side as ArcusSide,
};
use crate::exchanges::hyperliquid::{
    AssetPosition as HlAssetPosition, ExecutionStatus as HlExecStatus, HlOrderStatusKind,
    OrderLookup as HlOrderLookup, classify_hl_order_status_kind, parse_hl_market_position_rows,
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

fn arcus_order_matches_intent(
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
    crate::exchanges::arcus::order_reason_consistent(&order.status, order.cancel_reason.as_deref())
        && order.order_id == order_id
        && order.market_id == market_id
        && order
            .client_id
            .as_ref()
            .is_none_or(|id| id == &req.client_order_id)
        && order.side == side
        && order.original_size == qty
        && order.price == price
        && qty > Decimal::ZERO
        && order.remaining_size >= Decimal::ZERO
        && order.remaining_size <= qty
}

pub(super) fn is_arcus_open_status(status_upper: &str) -> bool {
    matches!(
        status_upper,
        "OPEN" | "NEW" | "PENDING" | "PARTIALLY_FILLED"
    )
}

/// Classify a terminal Arcus status string into `(VenueOrderStatus, include_reason)`.
/// Returns `Ok(None)` while still resting and `Err` on contradictory fill sizes or unknown statuses.
pub(super) fn classify_arcus_status(
    status_upper: &str,
    original_size: Decimal,
    filled: Decimal,
) -> Result<Option<(VenueOrderStatus, bool)>> {
    match status_upper {
        s if is_arcus_open_status(s) => Ok(None),
        "FILLED" => {
            ensure!(
                filled == original_size,
                "Arcus FILLED order has non-zero remaining size"
            );
            Ok(Some((VenueOrderStatus::Filled, false)))
        }
        "CANCELED" | "MARGIN_CANCELED" | "TPSL_CANCELED" => {
            let status = if filled.is_zero() {
                VenueOrderStatus::Rejected
            } else if filled < original_size {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Filled
            };
            Ok(Some((status, true)))
        }
        "REJECTED" => {
            ensure!(
                filled.is_zero(),
                "Arcus REJECTED order reported non-zero fill"
            );
            Ok(Some((VenueOrderStatus::Rejected, true)))
        }
        _ => bail!("Unhandled Arcus order lookup status"),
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
    if !arcus_order_matches_intent(order, req, order_id, market_id, qty, price) {
        return None;
    }
    let filled = qty - order.remaining_size;
    let status_upper = order.status.to_ascii_uppercase();
    let (status, _) = classify_arcus_status(&status_upper, qty, filled).ok()??;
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
    arcus_order_matches_intent(order, req, order_id, market_id, qty, price)
        && order.remaining_size > Decimal::ZERO
        && is_arcus_open_status(&order.status.to_ascii_uppercase())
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
    ensure!(
        crate::exchanges::arcus::order_reason_consistent(
            &order.status,
            order.cancel_reason.as_deref()
        ),
        "Arcus order cancellation is transitional or unrecognized"
    );
    let filled = order.original_size - order.remaining_size;
    let status_upper = order.status.to_ascii_uppercase();
    let Some((status, include_reason)) =
        classify_arcus_status(&status_upper, order.original_size, filled)?
    else {
        return Ok(None);
    };
    Ok(Some(VenueOrderResult {
        client_order_id: client_order_id.to_owned(),
        exchange_order_id: Some(order.order_id.clone()),
        status,
        filled_qty: if filled.is_zero() {
            Decimal::ZERO
        } else {
            filled
        },
        avg_fill_price: None,
        reason: include_reason.then(|| order.status.clone()),
    }))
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
    parse_hl_market_position_rows(positions, market)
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

/// Match the complete prepared request before trusting any terminal quantities.
/// Recovery reads it from the journal. Passive supervision repeats native price rounding.
pub(crate) fn classify_hl_lookup_for_request(
    req: &VenueOrderReq,
    market: &str,
    oid: Option<u64>,
    lookup: HlOrderLookup,
) -> Result<Option<VenueOrderResult>> {
    if let HlOrderLookup::Found(loc) = &lookup {
        let original = loc
            .order
            .original_size
            .as_deref()
            .context("missing HL size")?;
        ensure!(
            Decimal::from_str_exact(original)? == req.qty
                && req.limit_price > Decimal::ZERO
                && Decimal::from_str_exact(&loc.order.limit_px)? == req.limit_price
                && loc.order.side == if req.is_buy { "B" } else { "A" },
            "HL order lookup request mismatch"
        );
        ensure!(
            req.tif == OrderTimeInForce::Ioc
                || loc.status != "filled"
                || Decimal::from_str_exact(&loc.order.sz)?.is_zero(),
            "HL non-IOC filled status with remainder requires reconciliation"
        );
    }
    classify_hl_order_lookup_with_fill_px_policy(
        &req.client_order_id,
        market,
        oid,
        lookup,
        req.tif == OrderTimeInForce::PostOnly,
    )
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
