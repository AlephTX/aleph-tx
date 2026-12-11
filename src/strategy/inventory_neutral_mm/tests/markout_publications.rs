use super::*;
use crate::config::{EXCH_BINANCE, EXCH_HYPERLIQUID, LocalToxicityConfig};

struct Market {
    strategy: InventoryNeutralMM,
    tracker: Arc<OrderTracker>,
    directory: std::path::PathBuf,
    local: ShmBboMessage,
    exchanges: [(u8, ShmBboMessage); NUM_EXCHANGES],
    origin_ns: u64,
}

impl Market {
    fn new(external: bool, horizon: f64) -> Self {
        let (mut strategy, tracker, directory) = wake_test_strategy(100, 20);
        strategy.use_external_fair_value = external;
        strategy.config.external_staleness_ms = 2_000;
        strategy.config.local_staleness_ms = 2_000;
        strategy.config.local_toxicity = Some(LocalToxicityConfig {
            enable_local_markout: true,
            ..Default::default()
        });
        strategy.markout = markout::MarkoutTracker::new(horizon, 20.0, -1.0)
            .with_side_samples(Some(Duration::from_secs(5)));
        let origin_ns = wall_time_ns();
        let mut local = ShmBboMessage {
            exchange_id: strategy.config.exchange_id,
            timestamp_ns: origin_ns,
            bid_price: 1997.9,
            ask_price: 1998.1,
            bid_size: 1.0,
            ask_size: 1.0,
            ..Default::default()
        };
        local.set_feeder_receipt_ns(origin_ns);
        Self {
            strategy,
            tracker,
            directory,
            local,
            exchanges: [(0, ShmBboMessage::default()); NUM_EXCHANGES],
            origin_ns,
        }
    }

    fn fill(&self, count: u64) {
        for i in 0..count {
            apply_test_fill(&self.tracker, i as i64 + 19, 2 * i + 1);
        }
    }

    fn publish(&mut self, venue: u8, source_ms: Option<u64>, receipt_ms: Option<u64>) {
        let stamp = |offset: Option<u64>| offset.map_or(0, |ms| self.origin_ns + ms * 1_000_000);
        let mut book = self.local;
        book.exchange_id = venue;
        book.timestamp_ns = stamp(source_ms);
        book.set_feeder_receipt_ns(stamp(receipt_ms));
        if venue == self.local.exchange_id {
            self.local = book;
        } else {
            self.exchanges[venue as usize] = (venue, book);
        }
    }

    fn poll(&mut self) -> bool {
        self.strategy
            .calculate_pricing_inputs(&self.exchanges, &self.local)
            .using_external_fair_value
    }

    fn outcomes(&self) -> (u64, u64) {
        let stats = self.strategy.markout.stats();
        (stats.marked, stats.expired)
    }

    fn bid_floor(&self) -> f64 {
        self.strategy
            .markout
            .adverse_quantile_loss_bps(Instant::now(), 0.25, None)[0]
    }
}

impl Drop for Market {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn cached_quotes_cannot_warm_reserves_but_same_price_republications_can() {
    for external in [false, true] {
        let mut market = Market::new(external, 1.0);
        let primary = if external {
            EXCH_HYPERLIQUID
        } else {
            market.local.exchange_id
        };
        market.publish(primary, Some(0), Some(0));
        if external {
            market.publish(EXCH_BINANCE, Some(0), Some(0));
        }
        market.fill(8);
        assert_eq!(market.poll(), external);
        tokio::time::advance(Duration::from_secs(1)).await;
        market.poll();
        assert_eq!(market.outcomes(), (0, 0));
        assert_eq!(market.bid_floor(), 0.0);
        market.publish(primary, Some(1_000), Some(1_000));
        if external {
            market.poll();
            assert_eq!(
                market.outcomes(),
                (0, 0),
                "other median input predates target"
            );
            market.publish(EXCH_BINANCE, Some(1_000), Some(1_000));
        }
        market.poll();
        assert_eq!(market.outcomes(), (8, 0));
        assert!((market.bid_floor() - 10.0).abs() < 1e-8);
        market.poll();
        assert_eq!(market.outcomes(), (8, 0));
    }
}

#[tokio::test(start_paused = true)]
async fn missing_regressing_and_late_publications_expire_at_the_real_entry() {
    // Each attempted update arrives inside the target window. Either clock
    // can disqualify a quote that would appear eligible by poll time alone.
    for next in [
        (Some(105), Some(110)), // receipt rolled back
        (Some(116), None),      // v2 receipt disappeared
        (None, Some(116)),      // missing source
        (Some(99), Some(116)),  // pre-target source, recent receipt
        (Some(135), Some(135)), // future when first observed
        (Some(120), Some(119)), // source follows its own receipt
    ] {
        let mut market = Market::new(false, 0.1);
        let venue = market.local.exchange_id;
        market.fill(1);
        market.poll();
        tokio::time::advance(Duration::from_millis(115)).await;
        market.publish(venue, Some(99), Some(115));
        market.poll();
        tokio::time::advance(Duration::from_millis(5)).await;
        market.publish(venue, next.0, next.1);
        market.poll();
        tokio::time::advance(Duration::from_millis(25)).await;
        market.poll();
        assert_eq!(market.outcomes(), (0, 0), "next={next:?}");
        tokio::time::advance(Duration::from_millis(6)).await;
        market.publish(venue, Some(149), Some(151));
        market.poll();
        assert_eq!(market.outcomes(), (0, 1));
    }
}

#[tokio::test(start_paused = true)]
async fn external_loss_requires_explicit_local_fallback_and_legacy_books_use_source_time() {
    for enabled in [false, true] {
        let mut market = Market::new(true, 0.1);
        let local = market.local.exchange_id;
        market
            .strategy
            .config
            .local_toxicity
            .as_mut()
            .unwrap()
            .enable_local_markout = enabled;
        market.publish(local, Some(0), None);
        market.publish(EXCH_HYPERLIQUID, Some(0), Some(0));
        market.fill(1);
        assert!(market.poll());
        tokio::time::advance(Duration::from_millis(100)).await;
        market.publish(EXCH_HYPERLIQUID, None, None);
        assert!(!market.poll());
        assert_eq!(
            market.outcomes(),
            (0, 0),
            "fallback must not refresh a cached local price"
        );
        market.publish(local, Some(100), None);
        assert!(!market.poll());
        assert_eq!(market.outcomes(), (u64::from(enabled), 0));
        tokio::time::advance(Duration::from_millis(51)).await;
        market.poll();
        assert_eq!(market.outcomes(), (u64::from(enabled), u64::from(!enabled)));
    }
}

#[tokio::test(start_paused = true)]
async fn regressed_or_inverted_external_input_holds_the_median_until_republished() {
    let mut market = Market::new(true, 0.1);
    for venue in [EXCH_HYPERLIQUID, EXCH_BINANCE] {
        market.publish(venue, Some(0), Some(0));
    }
    market.fill(1);
    assert!(market.poll());
    tokio::time::advance(Duration::from_millis(115)).await;
    market.publish(EXCH_HYPERLIQUID, Some(115), Some(115));
    market.poll();
    assert_eq!(market.outcomes(), (0, 0));
    tokio::time::advance(Duration::from_millis(20)).await;
    market.publish(EXCH_BINANCE, Some(135), Some(135));
    market.publish(EXCH_HYPERLIQUID, Some(110), Some(135));
    market.poll();
    assert_eq!(
        market.outcomes(),
        (0, 0),
        "rolled-back source is individually in-window"
    );
    market.publish(EXCH_HYPERLIQUID, Some(134), Some(130));
    market.poll();
    assert_eq!(market.outcomes(), (0, 0), "inverted source and receipt");
    market.publish(EXCH_HYPERLIQUID, Some(135), Some(135));
    market.exchanges[EXCH_HYPERLIQUID as usize].1.ask_price = 0.0;
    // Also withdraw Binance so the invalid HL price cannot be replaced by a
    // genuinely eligible one-venue median on this poll.
    market.publish(EXCH_BINANCE, None, None);
    market.poll();
    assert_eq!(market.outcomes(), (0, 0));
    market.publish(EXCH_BINANCE, Some(135), Some(135));
    market.publish(EXCH_HYPERLIQUID, Some(130), Some(132));
    market.poll();
    assert_eq!(
        market.outcomes(),
        (1, 0),
        "invalid clocks did not advance either watermark"
    );
}
