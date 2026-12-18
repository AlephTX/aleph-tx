//! Bounded fail-closed Arcus fill VWAP resolution across `/v1/fills` indexing lag.

use super::super::compute_arcus_order_vwap;
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, Fill as ArcusFill, HistoryWindow,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const ARCUS_FILL_VWAP_POLL_BACKOFF_MS: [u64; 4] = [0, 35, 75, 150];
const ARCUS_FILL_VWAP_TOTAL_BUDGET: Duration = Duration::from_millis(1_000);

pub(super) async fn resolve_fill_vwap(
    info: &ArcusInfo,
    account: &ArcusAccount,
    market_id: u16,
    market_label: &str,
    order_id: &str,
    filled_qty: Decimal,
) -> Option<Decimal> {
    resolve_fill_vwap_with_backoff(
        info,
        account,
        market_id,
        market_label,
        order_id,
        filled_qty,
        &ARCUS_FILL_VWAP_POLL_BACKOFF_MS,
        ARCUS_FILL_VWAP_TOTAL_BUDGET,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_fill_vwap_with_backoff(
    info: &ArcusInfo,
    account: &ArcusAccount,
    market_id: u16,
    market_label: &str,
    order_id: &str,
    filled_qty: Decimal,
    backoff_ms: &[u64],
    total_budget: Duration,
) -> Option<Decimal> {
    if order_id.trim().is_empty() || filled_qty <= Decimal::ZERO || backoff_ms.is_empty() {
        return None;
    }
    let deadline = Instant::now() + total_budget;
    let win = HistoryWindow {
        limit: Some(100),
        ..HistoryWindow::default()
    };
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
                if let Some(vwap) =
                    compute_arcus_order_vwap(&fills, order_id, market_id, filled_qty)
                {
                    return Some(vwap);
                }
                if !is_arcus_vwap_incomplete_only(&fills, order_id, market_id, filled_qty) {
                    reason = "fills_inconsistent";
                    break;
                }
                reason = "fills_incomplete_after_backoff";
            }
            Err(err) => {
                let (retryable, err_reason) = classify_arcus_fills_fetch_err(&err);
                reason = err_reason;
                if !retryable {
                    break;
                }
            }
        }
    }
    tracing::warn!(
        market = market_label,
        filled_qty = %filled_qty,
        attempts,
        reason,
        "arcus fill VWAP unavailable; preserving fail-closed avg_fill_price=None"
    );
    None
}

/// Returns `true` only when every matching fill row is internally consistent and the deduplicated
/// filled quantity is still strictly below `expected_filled` (indicating `/v1/fills` indexing lag).
/// Corrupt, conflicting, overflowing, or overfilled rows fail closed immediately without retrying.
fn is_arcus_vwap_incomplete_only(
    fills: &[ArcusFill],
    order_id: &str,
    market_id: u16,
    expected_filled: Decimal,
) -> bool {
    let mut seen = HashMap::new();
    let (mut side, mut qty, mut notional) = (None, Decimal::ZERO, Decimal::ZERO);
    for fill in fills
        .iter()
        .filter(|f| f.order_id == order_id && f.market_id == market_id)
    {
        let same = !fill.trade_id.trim().is_empty() && fill.side == *side.get_or_insert(fill.side);
        if !same || fill.size <= Decimal::ZERO || fill.price <= Decimal::ZERO {
            return false;
        }
        if let Some(prev) = seen.insert(fill.trade_id.as_str(), fill) {
            if (prev.size, prev.price) != (fill.size, fill.price) {
                return false;
            }
            continue;
        }
        let Some(next_qty) = qty.checked_add(fill.size) else {
            return false;
        };
        let Some(fill_notional) = fill.size.checked_mul(fill.price) else {
            return false;
        };
        let Some(next_notional) = notional.checked_add(fill_notional) else {
            return false;
        };
        qty = next_qty;
        notional = next_notional;
    }
    qty < expected_filled
}

fn classify_arcus_fills_fetch_err(err: &anyhow::Error) -> (bool, &'static str) {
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
