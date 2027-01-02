//! Bounded fail-closed Arcus fill VWAP resolution across `/v1/fills` indexing lag.

use super::super::{compute_arcus_order_vwap, is_arcus_order_open, terminal_arcus_order_fill};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, Fill as ArcusFill, HistoryWindow, Side as ArcusSide,
};
use crate::runtime::venue_port::{OrderTimeInForce, VenueOrderReq, VenueOrderStatus};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const ARCUS_FILL_VWAP_POLL_BACKOFF_MS: [u64; 4] = [0, 35, 75, 150];
const ARCUS_FILL_VWAP_TOTAL_BUDGET: Duration = Duration::from_millis(1_000);
pub(super) const ARCUS_RECEIPT_POLL_BACKOFF_MS: [u64; 6] = [0, 35, 75, 150, 300, 500];
pub(super) const ARCUS_RECEIPT_POLL_TOTAL_BUDGET: Duration = Duration::from_millis(2_000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArcusReceiptPollOutcome {
    Terminal(VenueOrderStatus, Decimal),
    Resting,
    Uncertain(&'static str),
}

/// Poll `/v1/order/{oid}` within a strict shared wall-clock budget, stopping immediately on HTTP
/// 429 or non-408 client errors so rate-limit storms are never amplified.
#[allow(clippy::too_many_arguments)]
pub(super) async fn poll_arcus_order_receipt_with_budget(
    port: &super::ArcusLivePort,
    req: &VenueOrderReq,
    oid: &str,
    qty: Decimal,
    px: Decimal,
    backoff_ms: &[u64],
    total_budget: Duration,
) -> ArcusReceiptPollOutcome {
    let (info, account, market_id) = (&port.info, &port.account, port.market.market_id);
    if oid.trim().is_empty() || backoff_ms.is_empty() {
        return ArcusReceiptPollOutcome::Uncertain("arcus_receipt_requires_reconcile");
    }
    let deadline = Instant::now() + total_budget;
    let mut reason = "arcus_receipt_requires_reconcile";
    for &delay_ms in backoff_ms {
        if delay_ms > 0 {
            let sleep_dur = Duration::from_millis(delay_ms);
            if deadline.saturating_duration_since(Instant::now()) <= sleep_dur {
                reason = "arcus_receipt_budget_exhausted";
                break;
            }
            tokio::time::sleep(sleep_dur).await;
        }
        if Instant::now() >= deadline {
            reason = "arcus_receipt_budget_exhausted";
            break;
        }
        if !port.lineage_clear(Some(oid), Some(&req.client_order_id)) {
            return ArcusReceiptPollOutcome::Uncertain(super::lineage::CONFLICT);
        }
        let lookup = async {
            if req.reduce_only && req.tif == OrderTimeInForce::Ioc {
                info.order_once(account, oid).await
            } else {
                info.order(account, oid).await
            }
        };
        let fetched = match timeout_at(deadline, lookup).await {
            Ok(res) => res,
            Err(_) => {
                reason = "arcus_receipt_budget_exhausted";
                break;
            }
        };
        match fetched {
            Ok(Some(ord)) => {
                if !port.observe_order(&ord, &req.client_order_id) {
                    return ArcusReceiptPollOutcome::Uncertain(super::lineage::CONFLICT);
                }
                if let Some((status, filled)) =
                    terminal_arcus_order_fill(&ord, req, oid, market_id, qty, px)
                {
                    return ArcusReceiptPollOutcome::Terminal(status, filled);
                }
                if req.tif == OrderTimeInForce::PostOnly
                    && is_arcus_order_open(&ord, req, oid, market_id, qty, px)
                {
                    return ArcusReceiptPollOutcome::Resting;
                }
            }
            Ok(None) => {}
            Err(err) => {
                let (retryable, err_kind) = classify_arcus_http_fetch_err(&err);
                if !retryable {
                    reason = match err_kind {
                        "fills_rate_limited" => "arcus_receipt_rate_limited",
                        _ => "arcus_receipt_client_error",
                    };
                    break;
                }
            }
        }
    }
    ArcusReceiptPollOutcome::Uncertain(reason)
}

/// The REST history endpoint returns account fills, not a proof of our wire.
/// Use only constraints actually established at the call site.
#[derive(Clone, Copy)]
pub(super) struct FillBinding<'a> {
    client_id: &'a str,
    limit: Option<(ArcusSide, Decimal)>,
    role: Option<&'static str>,
}

impl<'a> FillBinding<'a> {
    pub(super) fn submitted(wire: &'a VenueOrderReq) -> Self {
        Self {
            client_id: &wire.client_order_id,
            limit: Some((
                if wire.is_buy {
                    ArcusSide::Buy
                } else {
                    ArcusSide::Sell
                },
                wire.limit_price,
            )),
            role: match wire.tif {
                OrderTimeInForce::Ioc => Some("taker"),
                OrderTimeInForce::PostOnly => Some("maker"),
                OrderTimeInForce::Gtc => None,
            },
        }
    }

    pub(super) fn recovered(client_id: &'a str, limit: Option<(ArcusSide, Decimal)>) -> Self {
        Self {
            client_id,
            limit,
            role: None,
        }
    }

    fn accepts(self, row: &ArcusFill) -> bool {
        row.client_id
            .as_deref()
            .is_none_or(|id| id == self.client_id)
            && self
                .role
                .is_none_or(|role| row.role.eq_ignore_ascii_case(role))
            && self.limit.is_none_or(|(side, px)| {
                row.side == side
                    && match side {
                        ArcusSide::Buy => row.price <= px,
                        ArcusSide::Sell => row.price >= px,
                    }
            })
    }
}

struct FillQuery<'a> {
    market_id: u16,
    order_id: &'a str,
    filled_qty: Decimal,
    binding: Option<FillBinding<'a>>,
}

enum FillFailure {
    Unavailable,
    Conflict,
}

impl super::ArcusLivePort {
    pub(super) async fn resolve_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        self.resolve_bound_fill_vwap(order_id, filled_qty, None)
            .await
    }

    pub(super) async fn resolve_bound_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
        binding: Option<FillBinding<'_>>,
    ) -> Option<Decimal> {
        let cid = binding.map(|b| b.client_id);
        if !self.lineage_clear(Some(order_id), cid) {
            return None;
        }
        if let Some(vwap) = self.resolve_fill_vwap_fast(order_id, filled_qty) {
            return self.lineage_clear(Some(order_id), cid).then_some(vwap);
        }
        let query = FillQuery {
            market_id: self.market.market_id,
            order_id,
            filled_qty,
            binding,
        };
        match poll_fill_vwap(
            &self.info,
            &self.account,
            query,
            &ARCUS_FILL_VWAP_POLL_BACKOFF_MS,
            ARCUS_FILL_VWAP_TOTAL_BUDGET,
        )
        .await
        {
            Ok(price) => self.lineage_clear(Some(order_id), cid).then_some(price),
            Err(FillFailure::Unavailable) => None,
            Err(FillFailure::Conflict) => {
                // Missing history and rate limits retain the existing policy.
                // A contradictory row must also veto later non-VWAP recovery.
                // An unbound historical query may have asked for an older
                // cumulative quantity. It cannot invalidate a terminal order.
                if cid.is_some()
                    && let Ok(mut blocked) = self.conflicts.lock()
                {
                    tracing::warn!(
                        market_id = self.market.market_id,
                        order_id = %order_id,
                        client_id = ?cid,
                        cause = "rest_fill_vwap_conflict",
                        "arcus_lineage_conflict_recorded"
                    );
                    blocked.record(order_id, cid);
                }
                None
            }
        }
    }
}

#[cfg(test)]
pub(super) async fn resolve_fill_vwap_with_backoff(
    info: &ArcusInfo,
    account: &ArcusAccount,
    market_id: u16,
    order_id: &str,
    filled_qty: Decimal,
    backoff_ms: &[u64],
    total_budget: Duration,
) -> Option<Decimal> {
    let query = FillQuery {
        market_id,
        order_id,
        filled_qty,
        binding: None,
    };
    poll_fill_vwap(info, account, query, backoff_ms, total_budget)
        .await
        .ok()
}

async fn poll_fill_vwap(
    info: &ArcusInfo,
    account: &ArcusAccount,
    query: FillQuery<'_>,
    backoff_ms: &[u64],
    total_budget: Duration,
) -> Result<Decimal, FillFailure> {
    let FillQuery {
        market_id,
        order_id,
        filled_qty,
        binding,
    } = query;
    if order_id.trim().is_empty() || filled_qty <= Decimal::ZERO || backoff_ms.is_empty() {
        return Err(FillFailure::Unavailable);
    }
    let deadline = Instant::now() + total_budget;
    let win = HistoryWindow {
        limit: Some(100),
        ..HistoryWindow::default()
    };
    let mut observed = HashMap::new();
    let mut attempts = 0usize;
    let mut reason = "fills_incomplete_after_backoff";
    for &delay_ms in backoff_ms {
        if delay_ms > 0 {
            let sleep_dur = Duration::from_millis(delay_ms);
            if deadline.saturating_duration_since(Instant::now()) <= sleep_dur {
                reason = "fills_budget_exhausted";
                break;
            }
            tokio::time::sleep(sleep_dur).await;
        }
        attempts += 1;
        let fetched =
            match timeout_at(deadline, info.fills_scoped(account, &win, Some(market_id))).await {
                Ok(res) => res,
                Err(_) => {
                    reason = "fills_budget_exhausted";
                    break;
                }
            };
        match fetched {
            Ok(fills) => {
                let snapshot_qty = observe_arcus_fill_snapshot(
                    &fills,
                    order_id,
                    market_id,
                    filled_qty,
                    binding,
                    &mut observed,
                )?;
                if snapshot_qty == filled_qty {
                    return compute_arcus_order_vwap(&fills, order_id, market_id, filled_qty)
                        .ok_or(FillFailure::Unavailable);
                }
                reason = "fills_incomplete_after_backoff";
            }
            Err(err) => {
                let (retryable, err_reason) = classify_arcus_http_fetch_err(&err);
                reason = err_reason;
                if !retryable {
                    break;
                }
            }
        }
    }
    tracing::warn!(
        attempts,
        reason,
        "arcus fill VWAP unavailable; preserving fail-closed avg_fill_price=None"
    );
    Err(FillFailure::Unavailable)
}

struct TradeObservation {
    side: ArcusSide,
    qty: Decimal,
    price: Decimal,
    created_at: u64,
    role: String,
}

/// Validates each `/v1/fills` snapshot against the immutable scoped fills already observed in
/// this retry loop. The union enforces cross-poll consistency (no price/size/side mutation or
/// disappearing fills whose union would exceed `expected_filled`), while VWAP still requires a
/// single complete authoritative snapshot (`snapshot_qty == expected_filled`).
fn observe_arcus_fill_snapshot(
    fills: &[ArcusFill],
    order_id: &str,
    market_id: u16,
    expected_filled: Decimal,
    binding: Option<FillBinding<'_>>,
    observed: &mut HashMap<String, TradeObservation>,
) -> Result<Decimal, FillFailure> {
    let mut snapshot = HashSet::new();
    let mut snapshot_qty = Decimal::ZERO;
    for fill in fills
        .iter()
        .filter(|f| f.order_id == order_id && f.market_id == market_id)
    {
        if fill.trade_id.trim().is_empty()
            || fill.price <= Decimal::ZERO
            || fill.size <= Decimal::ZERO
            || binding.is_some_and(|b| !b.accepts(fill))
        {
            return Err(FillFailure::Conflict);
        }
        if let Some(prior) = observed.get(&fill.trade_id) {
            if prior.side != fill.side
                || prior.qty != fill.size
                || prior.price != fill.price
                || prior.created_at != fill.created_at
                || !prior.role.eq_ignore_ascii_case(&fill.role)
            {
                return Err(FillFailure::Conflict);
            }
        } else {
            observed.insert(
                fill.trade_id.clone(),
                TradeObservation {
                    side: fill.side,
                    qty: fill.size,
                    price: fill.price,
                    created_at: fill.created_at,
                    role: fill.role.clone(),
                },
            );
        }
        if snapshot.insert(fill.trade_id.as_str()) {
            snapshot_qty = snapshot_qty
                .checked_add(fill.size)
                .ok_or(FillFailure::Unavailable)?;
        }
    }

    let (mut side, mut qty, mut notional) = (None, Decimal::ZERO, Decimal::ZERO);
    for row in observed.values() {
        let (fill_side, size, price) = (row.side, row.qty, row.price);
        if fill_side != *side.get_or_insert(fill_side) {
            return Err(FillFailure::Conflict);
        }
        qty = qty.checked_add(size).ok_or(FillFailure::Unavailable)?;
        notional = size
            .checked_mul(price)
            .and_then(|v| notional.checked_add(v))
            .ok_or(FillFailure::Unavailable)?;
    }
    (qty <= expected_filled)
        .then_some(snapshot_qty)
        .ok_or(FillFailure::Conflict)
}

fn classify_arcus_http_fetch_err(err: &anyhow::Error) -> (bool, &'static str) {
    match err
        .downcast_ref::<reqwest::Error>()
        .and_then(reqwest::Error::status)
    {
        Some(reqwest::StatusCode::TOO_MANY_REQUESTS) => (false, "fills_rate_limited"),
        Some(status)
            if status.is_client_error() && status != reqwest::StatusCode::REQUEST_TIMEOUT =>
        {
            (false, "fills_client_error")
        }
        _ => (true, "fills_fetch_error"),
    }
}
