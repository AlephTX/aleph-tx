use crate::exchanges::arcus::HistoryWindow;
use anyhow::{Result, bail, ensure};
use std::future::Future;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

/// Arcus returns newest first, with both microsecond bounds inclusive. Reconcile only
/// complete windows: ties at a full boundary cannot be resolved by guessing the next time.
pub(super) async fn complete_window<T, F, Fut>(
    mut window: HistoryWindow,
    mut fetch: F,
    timestamp: impl Fn(&T) -> u64,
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
    for _ in 0..4 {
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
            "Arcus history response exceeds requested window"
        );
        rows.extend(page);
        if len < limit {
            return Ok(rows);
        }
        let oldest = oldest.expect("nonempty full page");
        ensure!(
            window.to_us.is_none_or(|prev| oldest < prev),
            "Arcus history saturated at inclusive timestamp"
        );
        window.to_us = Some(oldest);
        extra_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
    }
    bail!("Arcus shutdown history exceeded bounded pagination")
}

#[cfg(test)]
mod tests {
    use super::*;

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
