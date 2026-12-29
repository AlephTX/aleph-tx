//! A completed Arcus account round covers all of its markets, even when
//! the write fence prevents dispatch and direct verification on siblings.
use super::super::super::{ShutdownObservationWindow, VenueKind};
use super::*;

pub(super) async fn read_open_counts(
    info: &ArcusInfo,
    account: &ArcusAccount,
) -> Result<BTreeMap<u16, usize>> {
    let window = HistoryWindow {
        limit: Some(ARCUS_OPEN_ORDERS_PAGE_LIMIT),
        ..HistoryWindow::default()
    };
    let orders = info.open_orders_scoped(account, &window, None).await?;
    ensure!(
        orders.len() < usize::from(ARCUS_OPEN_ORDERS_PAGE_LIMIT),
        "Arcus open orders page reached its limit; order absence is unverified"
    );
    let mut counts = BTreeMap::new();
    for order in orders {
        *counts.entry(order.market_id).or_insert(0) += 1;
    }
    Ok(counts)
}

impl ArcusLivePort {
    pub(super) fn observed_position_only(&self, w: ShutdownObservationWindow) -> Option<Decimal> {
        if self.spec.venue != VenueKind::Arcus
            || self.spec.market != self.market.market_display_name
            || !self
                .account
                .address()
                .eq_ignore_ascii_case(&self.cache_key.0)
            || self.account.index() != self.cache_key.1
            || w.list_fence >= w.account_fence
            || w.list_start_ms == 0
        {
            return None;
        }
        // Only the final account-wide reads. The ordinary TTL cache, old
        // rounds, paginated/truncated failures and other accounts cannot help.
        let (listed_ms, listing) = CANCEL_ORDERS.completed(&self.cache_key, w.list_fence)?;
        let (observed_ms, snap) = VERIFY_ARCUS.completed(&self.cache_key, w.account_fence)?;
        let id = self.market.market_id;
        if !(w.list_start_ms..=w.account_start_ms).contains(&listed_ms)
            || !(w.account_start_ms..=w.end_ms).contains(&observed_ms)
            || listing.get(&id).copied().unwrap_or(0) != 0
            || snap.open_orders_by_market.get(&id).copied().unwrap_or(0) != 0
        {
            return None;
        }
        Some(
            snap.positions_by_market
                .get(&id)
                .copied()
                .unwrap_or(Decimal::ZERO),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::LiveVenuePort;
    use super::super::super::verification::tests::mock_exchange;
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn shutdown_observation_never_waits_or_retries_a_missing_round() {
        let cache = VerificationReads::<u8, usize>::new();
        let fence = Instant::now();
        assert!(cache.completed(&1, fence).is_none());
        let mut read = std::pin::pin!(cache.read(1, 10, fence, std::future::pending()));
        assert!(futures::poll!(&mut read).is_pending());
        assert!(cache.completed(&1, fence).is_none());
        let _ = cache
            .read(2, 10, fence, async { anyhow::bail!("HTTP 429") })
            .await;
        assert!(cache.completed(&2, fence).is_none());
        cache.read(3, 10, fence, async { Ok(7) }).await.unwrap();
        assert_eq!(cache.completed(&3, fence).unwrap(), (10, Arc::new(7)));
        let later = Instant::now();
        assert!(later > fence);
        assert!(cache.completed(&3, later).is_none());
        cache.read(3, 20, later, async { Ok(8) }).await.unwrap();
        assert!(cache.completed(&3, fence).is_none());
    }

    #[tokio::test]
    async fn shutdown_observation_projects_22_siblings_without_another_request() {
        let address = format!("0x{}", "a7".repeat(20));
        let calls = Arc::new(AtomicUsize::new(0));
        let url = mock_exchange({
            let (address, calls) = (address.clone(), calls.clone());
            move |path, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                match path {
                    "/v1/account" => {
                        json!({"address":address, "accountIndex":1, "netQuoteBalance":"5",
                        "equity":"15", "freeCollateral":"8", "sequenceNumber":1})
                    }
                    "/v1/openOrders" => json!({"orders":[]}),
                    "/v1/positions" => json!({"positions":{"54":{"marketId":54,
                        "marketDisplayName":"TEST54-USD","side":"buy","size":"1"}}}),
                    _ => panic!("unexpected request"),
                }
            }
        })
        .await;
        let port = |id: u16, index| {
            let spec =
                serde_json::from_value(json!({"venue":"arcus","market":format!("TEST{id}-USD"),
                "maker_fee_bps":0,"taker_fee_bps":1}))
                .unwrap();
            let mut p = ArcusLivePort::for_test(
                spec,
                ArcusInfo::new(ArcusNetwork::Testnet)
                    .unwrap()
                    .with_test_url(url.clone()),
                None,
                ArcusAccount::new(&address, index).unwrap(),
            );
            p.market.market_id = id;
            LiveVenuePort::Arcus(p)
        };
        let first = port(53, 1);
        let list_fence = Instant::now();
        assert_eq!(
            first
                .shutdown_open_orders_absent_since(10, list_fence)
                .await
                .unwrap(),
            0
        );
        let w = ShutdownObservationWindow {
            list_fence,
            account_fence: Instant::now(),
            list_start_ms: 10,
            account_start_ms: 20,
            end_ms: 30,
        };
        let second = port(54, 1);
        assert_eq!(second.shutdown_observed_position(w), None);
        first
            .fetch_account_since(22, w.account_fence)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        for id in 54..=75 {
            let qty = if id == 54 {
                Decimal::ONE
            } else {
                Decimal::ZERO
            };
            assert_eq!(port(id, 1).shutdown_observed_position(w), Some(qty));
        }
        assert_eq!(port(54, 2).shutdown_observed_position(w), None);
        for bad in [
            ShutdownObservationWindow {
                list_start_ms: 11,
                ..w
            },
            ShutdownObservationWindow {
                account_start_ms: 23,
                ..w
            },
            ShutdownObservationWindow { end_ms: 21, ..w },
            ShutdownObservationWindow {
                list_fence: w.account_fence,
                ..w
            },
            ShutdownObservationWindow {
                account_fence: Instant::now(),
                ..w
            },
        ] {
            assert_eq!(second.shutdown_observed_position(bad), None);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn shutdown_observation_demands_two_complete_empty_listings() {
        let address = format!("0x{}", "a8".repeat(20));
        let spec = serde_json::from_value(json!({"venue":"arcus","market":"TEST-USD",
            "maker_fee_bps":0,"taker_fee_bps":1}))
        .unwrap();
        let port = ArcusLivePort::for_test(
            spec,
            ArcusInfo::new(ArcusNetwork::Testnet)
                .unwrap()
                .with_test_url("http://127.0.0.1:1".into()),
            None,
            ArcusAccount::new(&address, 1).unwrap(),
        );
        for (first, second, fail) in [(0, 0, false), (1, 0, false), (0, 1, false), (0, 0, true)] {
            let list_fence = Instant::now();
            let _ = CANCEL_ORDERS
                .read(port.cache_key.clone(), 10, list_fence, async {
                    if fail {
                        anyhow::bail!("truncated synthetic listing");
                    }
                    Ok(BTreeMap::from([(53, first)]))
                })
                .await;
            let account_fence = Instant::now();
            VERIFY_ARCUS
                .read(port.cache_key.clone(), 20, account_fence, async {
                    Ok(CachedArcusAccountSnap {
                        equity_usd: 1.,
                        available_margin_usd: 1.,
                        positions_by_market: BTreeMap::from([(53, Decimal::ONE)]),
                        open_orders_by_market: BTreeMap::from([(53, second)]),
                    })
                })
                .await
                .unwrap();
            let w = ShutdownObservationWindow {
                list_fence,
                account_fence,
                list_start_ms: 10,
                account_start_ms: 20,
                end_ms: 20,
            };
            assert_eq!(
                port.shutdown_observed_position(w),
                (first == 0 && second == 0 && !fail).then_some(Decimal::ONE)
            );
        }
    }

    #[tokio::test]
    async fn completed_peek_survives_concurrent_unrelated_key_updates() {
        let cache = Arc::new(VerificationReads::<u32, usize>::new());
        let fence = Instant::now();
        cache.read(0, 100, fence, async { Ok(42) }).await.unwrap();
        let writer_cache = Arc::clone(&cache);
        let writer = tokio::spawn(async move {
            for k in 1_u32..=2_000 {
                let _ = writer_cache
                    .read(k, u64::from(k), fence, async { Ok(1) })
                    .await;
            }
        });
        for _ in 0..2_000 {
            assert_eq!(cache.completed(&0, fence), Some((100, Arc::new(42))));
        }
        writer.await.unwrap();
    }
}
