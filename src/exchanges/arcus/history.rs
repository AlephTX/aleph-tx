use super::{Account, ArcusInfo, HistoryWindow, Market, Order};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Incomplete(&'static str);

const MAX_HISTORY_PAGES: u32 = 4;
/// Automatic Pair Basis stop shares a fixed proof pool across slots.
/// A full final page is always inconclusive, even with a matching order.
pub(crate) const STOP_HISTORY_PAGES: u32 = 1;

/// Arcus returns newest first, with both microsecond bounds inclusive. Reconcile only
/// complete windows: ties at a full boundary cannot be resolved by guessing the next time.
#[cfg(any(test, feature = "legacy-routes"))]
pub(crate) async fn complete_window<T, F, Fut>(
    window: HistoryWindow,
    fetch: F,
    timestamp: impl Fn(&T) -> u64,
) -> Result<Vec<T>>
where
    F: FnMut(HistoryWindow) -> Fut,
    Fut: Future<Output = Result<Vec<T>>>,
{
    bounded_window(window, fetch, timestamp, MAX_HISTORY_PAGES).await
}

async fn bounded_window<T, F, Fut>(
    mut window: HistoryWindow,
    mut fetch: F,
    timestamp: impl Fn(&T) -> u64,
    max_pages: u32,
) -> Result<Vec<T>>
where
    F: FnMut(HistoryWindow) -> Fut,
    Fut: Future<Output = Result<Vec<T>>>,
{
    let limit = usize::from(
        window
            .limit
            .ok_or_else(|| anyhow::anyhow!("missing Arcus page limit"))?,
    );
    ensure!(limit > 0, "invalid Arcus page limit");
    let mut rows = Vec::new();
    let mut extra_deadline = None;
    for _ in 0..max_pages {
        let request = fetch(window.clone());
        let page = if let Some(deadline) = extra_deadline {
            timeout_at(deadline, request).await??
        } else {
            request.await?
        };
        let len = page.len();
        let oldest = page.iter().map(&timestamp).min();
        ensure!(
            len <= limit
                && page.iter().all(|r| {
                    let ts = timestamp(r);
                    window.from_us.is_none_or(|from| ts >= from)
                        && window.to_us.is_none_or(|to| ts <= to)
                }),
            Incomplete("Arcus history response exceeds requested window")
        );
        rows.extend(page);
        if len < limit {
            return Ok(rows);
        }
        let oldest = oldest.expect("nonempty full page");
        ensure!(
            window.to_us.is_none_or(|prev| oldest < prev),
            Incomplete("Arcus history saturated at inclusive timestamp")
        );
        window.to_us = Some(oldest);
        extra_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
    }
    bail!(Incomplete("Arcus history exceeded bounded pagination"))
}

// The recovery reader must not silently accept an error envelope or pagination
// metadata that an ordinary best-effort history query might ignore.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    orders: Vec<StoredOrder>,
    total: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredOrder {
    address: String,
    #[serde(default)]
    account_index: u8,
    market_display_name: String,
    #[serde(flatten)]
    order: Order,
}

// /v1/orders uses inclusive updatedAt microseconds. Include delayed updates
// through verification, and allow the same one-minute skew as Arcus shutdown.
fn recovery_window(intent: aleph_domain::JournalNs, now_ns: u64) -> Option<HistoryWindow> {
    const PAD_US: u64 = 60_000_000;
    let from_us = (intent.0 / 1_000).checked_sub(PAD_US)?;
    (intent.0 <= now_ns && from_us >= 100_000_000_000_000).then_some(HistoryWindow {
        from_us: Some(from_us),
        to_us: Some(now_ns / 1_000 + PAD_US),
        limit: Some(1_000),
    })
}

impl ArcusInfo {
    async fn recovery_page(
        &self,
        account: &Account,
        market: &Market,
        window: HistoryWindow,
    ) -> Result<Vec<(Order, Option<usize>)>> {
        let request =
            self.scoped_orders_request("/v1/orders", account, &window, Some(market.market_id), &[]);
        let response = Self::read_once(request).await?.error_for_status()?;
        ensure!(
            response.status() == reqwest::StatusCode::OK
                && !response
                    .headers()
                    .contains_key(reqwest::header::CONTENT_RANGE)
                && !response.headers().contains_key(reqwest::header::LINK),
            Incomplete("Arcus partial order history")
        );
        let page: Page = response.json().await?;
        // The API documents a page count. Accept a larger count only on a full
        // page and verify it against the entire distinct window after paging.
        let len = page.orders.len();
        let window_total = page.total.filter(|&n| n != len);
        ensure!(
            window_total.is_none_or(|n| n > len && window.limit.map(usize::from) == Some(len)),
            Incomplete("Arcus history count mismatch")
        );
        fn address(s: &str) -> &str {
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s)
        }
        let expected = address(account.address());
        page.orders
            .into_iter()
            .map(|row| {
                ensure!(
                    address(&row.address).eq_ignore_ascii_case(expected)
                        && row.account_index == account.index()
                        && row.market_display_name == market.market_display_name
                        && row.order.market_id == market.market_id
                        && super::validate_id(&row.order.order_id).is_ok()
                        && row
                            .order
                            .client_id
                            .as_ref()
                            .is_none_or(|id| super::validate_client_id(id).is_ok()),
                    Incomplete("Arcus order history identity missing or mismatched")
                );
                Ok((row.order, window_total))
            })
            .collect()
    }

    /// None means the window could not be proven complete. A complete window
    /// with any missing client IDs can prove a match, never absence.
    pub(crate) async fn recovery_orders(
        &self,
        account: &Account,
        market: &Market,
        intent_ns: aleph_domain::JournalNs,
        now_ns: u64,
        stop: bool,
    ) -> Result<Option<Vec<Order>>> {
        let Some(window) = recovery_window(intent_ns, now_ns) else {
            return Ok(None);
        };
        let limit = usize::from(window.limit.unwrap_or_default());
        let result = bounded_window(
            window,
            |window| self.recovery_page(account, market, window),
            |(row, _)| row.updated_at,
            if stop {
                STOP_HISTORY_PAGES
            } else {
                MAX_HISTORY_PAGES
            },
        )
        .await;
        match result {
            Ok(rows) => Ok(verified_orders(rows, limit)),
            Err(e) if e.is::<Incomplete>() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Each full page must be followed by all the rows at its oldest microsecond,
/// repeated identically. Never skip ties, accept an empty tail, or merge IDs
/// that repeat away from the inclusive boundary.
fn verified_orders(rows: Vec<(Order, Option<usize>)>, limit: usize) -> Option<Vec<Order>> {
    if !rows.is_empty()
        && (rows.len().is_multiple_of(limit)
            || !rows.is_sorted_by_key(|(o, _)| std::cmp::Reverse(o.updated_at)))
    {
        return None;
    }
    let mut edge = BTreeSet::new();
    let mut unique = BTreeMap::<String, Order>::new();
    let mut last_us = 0;
    let mut expected = None;
    for (i, (row, window_total)) in rows.into_iter().enumerate() {
        if i > 0 && i.is_multiple_of(limit) {
            if !edge.is_empty() {
                return None;
            }
            edge.extend(
                unique
                    .values()
                    .filter(|r| r.updated_at == last_us)
                    .map(|r| r.order_id.clone()),
            );
        }
        if i.is_multiple_of(limit)
            && let Some(count) = window_total
        {
            // Only rows strictly newer than this inclusive window count as a prefix.
            let total = (unique.len() - edge.len()).checked_add(count)?;
            if expected.replace(total).is_some_and(|n| n != total) {
                return None;
            }
        }
        last_us = row.updated_at;
        if let Some(prior) = unique.get(&row.order_id) {
            if *prior != row || !edge.remove(&row.order_id) {
                return None;
            }
        } else {
            unique.insert(row.order_id.clone(), row);
        }
    }
    (edge.is_empty() && expected.is_none_or(|n| n == unique.len()))
        .then(|| unique.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_query_uses_microseconds_and_explicit_inclusive_market_bounds() {
        use crate::exchanges::arcus::Network;
        let ns = 1_700_000_000_000_000_999;
        let now = ns + 90_000_000_000;
        let window = recovery_window(aleph_domain::JournalNs(ns), now).unwrap();
        let account = Account::new(&format!("0x{}", "42".repeat(20)), 1).unwrap();
        let info = ArcusInfo::new(Network::Testnet).unwrap();
        let req = info
            .scoped_orders_request("/v1/orders", &account, &window, Some(7), &[])
            .build()
            .unwrap();
        assert_eq!(
            req.url().query().unwrap(),
            format!(
                "address={}&accountIndex=1&from=1699999940000000&to=1700000150000000&limit=1000&market=7",
                account.address()
            )
        );
    }

    fn window() -> HistoryWindow {
        HistoryWindow {
            from_us: Some(5),
            to_us: None,
            limit: Some(3),
        }
    }

    #[tokio::test]
    async fn overlapping_bounds_retain_all_tied_trades_and_older_orders() {
        let mut bounds = Vec::new();
        let data = [(11, 1), (10, 2), (10, 3), (9, 4), (8, 5), (7, 6)];
        let rows = complete_window(
            window(),
            |w| {
                bounds.push(w.to_us);
                let page = data
                    .iter()
                    .copied()
                    .filter(|(t, _)| w.to_us.is_none_or(|hi| *t <= hi))
                    .take(3)
                    .collect();
                std::future::ready(Ok(page))
            },
            |(t, _)| *t,
        )
        .await
        .unwrap();
        assert_eq!(bounds, [None, Some(10), Some(9), Some(7)]);
        let unique: std::collections::BTreeSet<_> = rows.iter().map(|(_, id)| *id).collect();
        assert_eq!(unique.len(), 6);
    }

    #[tokio::test]
    async fn saturated_microsecond_and_exhausted_page_budget_leave_coverage_unknown() {
        let mut count = 0;
        let result = complete_window(
            window(),
            |_| {
                count += 1;
                std::future::ready(Ok(vec![7, 7, 7]))
            },
            |t| *t,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(count, 2);
        let mut count = 0;
        let result = complete_window(
            window(),
            |w| {
                count += 1;
                let t = w.to_us.unwrap_or(20);
                std::future::ready(Ok(vec![t, t - 1, t - 2]))
            },
            |t| *t,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(count, 4);
    }
}
