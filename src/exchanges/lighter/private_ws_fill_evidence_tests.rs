use super::*;
use crate::exchanges::lighter::ws_session::{LighterWsSession, RestWafCircuitBreaker};
use serde_json::{Value, json};

fn trade(id: i64, market: i64, time: u64) -> Value {
    json!({
        "trade_id": id, "market_id": market, "transaction_time":time,
        "size":"0.5", "price":"100.25", "ask_id":900, "bid_id":800,
        "ask_account_id":42, "bid_account_id":7, "ask_client_id":55,
        "block_height":time, "is_maker_ask":true
    })
}

fn all_trades(trades: Value) -> Value {
    json!({"type":"update/account_all_trades","channel":"account_all_trades:42","trades":trades})
}

struct Feed {
    cfg: LighterPrivateWsConfig,
    guard: SubscriptionGuard,
    tracker: LighterWatermarkTracker,
    events: mpsc::Sender<LighterPrivateWsEvent>,
    metrics: LighterPrivateWsMetrics,
}

impl Feed {
    fn session() -> (Self, LighterWsSession) {
        let auth = Arc::new(StaticLighterAuth::new("test").unwrap());
        let cfg =
            LighterPrivateWsConfig::for_market(LighterDomain::CoreMainnet, 42, 10, auth).unwrap();
        let (events, rx) = mpsc::channel(64);
        let (_, exec_rx) = mpsc::channel(1);
        let session = LighterWsSession::from_parts(
            cfg.domain,
            42,
            10,
            None,
            rx,
            None,
            exec_rx,
            RestWafCircuitBreaker::new(),
        );
        (
            Self {
                guard: SubscriptionGuard::new(&cfg.channels),
                cfg,
                tracker: LighterWatermarkTracker::default(),
                events,
                metrics: LighterPrivateWsMetrics::default(),
            },
            session,
        )
    }

    async fn ready(&mut self, session: &mut LighterWsSession) {
        assert!(self.frame(json!({"type":"subscribed/account_all_orders","channel":"account_all_orders:42","orders":[]})).await);
        assert!(self.frame(json!({"type":"subscribed/account_all_positions","channel":"account_all_positions:42","positions":{}})).await);
        self.events
            .send(LighterPrivateWsEvent::Connected {
                domain: self.cfg.domain,
                connection_epoch: 1,
            })
            .await
            .unwrap();
        assert!(!session.drain_events(1).entry_blocked);
    }

    async fn frame(&mut self, value: Value) -> bool {
        match handle_private_frame(
            &value.to_string(),
            &self.cfg,
            &mut self.guard,
            &mut self.tracker,
            &self.events,
            &self.metrics,
        )
        .await
        .unwrap()
        {
            FrameControl::Continue => true,
            FrameControl::StreamLost(reason) => {
                assert!(
                    emit_stream_lost(
                        &self.events,
                        &self.metrics,
                        &self.cfg,
                        &self.tracker,
                        1,
                        reason
                    )
                    .await
                );
                false
            }
            _ => panic!("unexpected control for synthetic trade frame"),
        }
    }
}

const EPOCH_MS: u64 = 1_700_000_000_000;

fn timed_trade(id: i64, market: i64, offset_ms: u64) -> Value {
    let mut fill = trade(id, market, offset_ms);
    fill["transaction_time"] = json!(EPOCH_MS + offset_ms);
    fill
}

#[tokio::test]
async fn overlapping_channels_enrich_target_fill_without_retriggering_or_crossing_market_clocks() {
    let (mut feed, mut session) = Feed::session();
    session.remember_signed_order("signed-test".into(), 55);
    let mut bare = timed_trade(1, 10, 100);
    bare.as_object_mut().unwrap().remove("transaction_time");
    bare.as_object_mut().unwrap().remove("ask_client_id");
    assert!(
        feed.frame(all_trades(json!([timed_trade(1, 11, 500), bare])))
            .await
    );
    let summary = session.drain_events(100);
    assert_eq!(summary.new_fills.len(), 1);
    assert_eq!(summary.new_fills[0].market_id, 10);
    assert_eq!(session.fill_transaction_time(), None);
    assert!(session.fills_for_coi(55).is_empty());
    assert_eq!(
        session.last_fill_time_for_signed_order("signed-test", false, Decimal::new(5, 1)),
        None
    );
    let mut full = timed_trade(1, 10, 100);
    full["maker_fee"] = json!(-2);
    let market = json!({"type":"update/account_market","channel":"account_market:10:42","transaction_time":EPOCH_MS+120,"trades":[full]});
    assert!(feed.frame(market).await);
    let enriched = session.drain_events(120);
    assert!(enriched.new_fills.is_empty());
    assert_eq!(session.fills_for_coi(55).len(), 1);
    assert_eq!(
        session.fills_for_coi(55)[0].fee_ppm_for_account(42),
        Some(-2)
    );
    assert_eq!(
        session.last_fill_time_for_signed_order("signed-test", false, Decimal::new(5, 1)),
        Some(EPOCH_MS + 100)
    );
    assert_eq!(session.fill_transaction_time(), Some(EPOCH_MS + 100));
    assert_eq!(
        feed.tracker.fill_transaction_time(42, 11),
        Some(EPOCH_MS + 500)
    );
    assert!(feed.frame(all_trades(json!([bare, full]))).await);
    assert!(session.drain_events(200).new_fills.is_empty());
    assert_eq!(
        session.fills_for_coi(55)[0].fee_ppm_for_account(42),
        Some(-2)
    );
    // Once per-trade time is known, a later sparse delivery's envelope cannot
    // move the REST cursor past other executions that the feed may have missed.
    assert!(feed.frame(json!({"type":"update/account_market","channel":"account_market:10:42","transaction_time":EPOCH_MS+900,"trades":[bare]})).await);
    assert!(session.drain_events(900).new_fills.is_empty());
    assert_eq!(
        feed.tracker.fill_transaction_time(42, 10),
        Some(EPOCH_MS + 100)
    );
    assert_eq!(session.fill_transaction_time(), Some(EPOCH_MS + 100));
}

#[tokio::test]
async fn disputed_frame_atomically_rolls_back_and_withdraws_session_evidence() {
    for (field, replacement) in [
        ("size", json!("0.75")),
        ("price", json!("101")),
        ("ask_id", json!(901)),
        ("ask_client_id", json!(56)),
        ("is_maker_ask", json!(false)),
        ("maker_fee", json!(0)),
        ("transaction_time", json!(EPOCH_MS + 89)),
    ] {
        let (mut feed, mut session) = Feed::session();
        feed.ready(&mut session).await;
        session.remember_signed_order("signed-test".into(), 55);
        let mut trusted = timed_trade(1, 10, 100);
        trusted["maker_fee"] = json!(-3);
        assert!(
            feed.frame(all_trades(json!([trusted, timed_trade(1, 11, 550)])))
                .await
        );
        assert_eq!(session.drain_events(100).new_fills.len(), 1);
        assert_eq!(
            session.last_fill_time_for_signed_order("signed-test", false, Decimal::new(5, 1)),
            Some(EPOCH_MS + 100)
        );
        let mut changed = trusted.clone();
        changed[field] = replacement;
        // The apparently good fill is first and carries a much later clock and block height.
        let good = timed_trade(2, 10, 800);
        assert!(
            !feed.frame(all_trades(json!([good, changed]))).await,
            "{field}"
        );
        let result = session.drain_events(800);
        assert!(result.new_fills.is_empty());
        assert!(result.entry_blocked);
        assert_eq!(result.stream_lost_events, 1);
        assert!(session.fills_for_coi(55).is_empty());
        assert_eq!(
            session.last_fill_time_for_signed_order("signed-test", false, Decimal::new(5, 1)),
            None
        );
        assert_eq!(session.fill_transaction_time(), Some(EPOCH_MS + 100));
        assert_eq!(feed.tracker.high_water_block_height(), Some(550));
        let hint = session.last_fallback_hint().unwrap();
        let cursor = EPOCH_MS + if field == "transaction_time" { 88 } else { 99 };
        assert_eq!(hint.trades_backfill_from_transaction_time, Some(cursor));
        assert_eq!(
            hint.fill_watermarks,
            BTreeMap::from([(10, cursor), (11, EPOCH_MS + 550)])
        );
        feed.tracker.reset_for_connection();
        assert!(!feed.frame(all_trades(json!([trusted]))).await);
        assert!(session.drain_events(900).new_fills.is_empty());
        assert!(feed.frame(all_trades(json!([good]))).await);
        assert_eq!(session.drain_events(901).new_fills[0].trade_id, 2);
    }
}

#[tokio::test]
async fn disagreement_before_first_publication_and_between_queued_frames_cannot_trigger_a_fill() {
    let (mut feed, mut session) = Feed::session();
    let first = trade(1, 10, 50);
    let mut changed = first.clone();
    changed["bid_id"] = json!(999);
    assert!(!feed.frame(all_trades(json!([first, changed]))).await);
    assert!(session.drain_events(50).new_fills.is_empty());
    assert_eq!(feed.tracker.fill_transaction_time(42, 10), None);
    let first = trade(2, 10, 150);
    let mut changed = first.clone();
    changed["size"] = json!("1");
    assert!(feed.frame(all_trades(json!([first]))).await);
    assert!(!feed.frame(all_trades(json!([changed]))).await);
    assert!(session.drain_events(150).new_fills.is_empty());
    assert!(session.fills_for_coi(55).is_empty());
}

#[test]
fn bounded_tracker_distinguishes_accounts_and_evicts_the_oldest_identity() {
    let mut tracker = LighterWatermarkTracker::default();
    let fill: LighterWsFill = serde_json::from_value(trade(1, 10, 100)).unwrap();
    for account in [42, 7] {
        assert_eq!(
            tracker
                .observe_fills(account, vec![fill.clone()], None)
                .unwrap()
                .len(),
            1
        );
    }
    for id in 2..=MAX_SEEN_TRADE_IDS as i64 {
        tracker
            .observe_fills(
                42,
                vec![LighterWsFill {
                    trade_id: id,
                    ..fill.clone()
                }],
                None,
            )
            .unwrap();
    }
    // Heavy traffic on market 11 must not evict market 10 on account 42.
    for id in 1..=MAX_SEEN_TRADE_IDS as i64 {
        tracker
            .observe_fills(
                42,
                vec![LighterWsFill {
                    market_id: 11,
                    trade_id: id,
                    ..fill.clone()
                }],
                None,
            )
            .unwrap();
    }
    assert!(
        tracker
            .observe_fills(42, vec![fill.clone()], None)
            .unwrap()
            .is_empty()
    );
    // Overflowing account 42 market 10 by one evicts only its oldest fill, keeping account 7 intact.
    tracker
        .observe_fills(
            42,
            vec![LighterWsFill {
                market_id: 10,
                trade_id: MAX_SEEN_TRADE_IDS as i64 + 1,
                ..fill.clone()
            }],
            None,
        )
        .unwrap();
    assert!(
        tracker
            .observe_fills(
                7,
                vec![LighterWsFill {
                    market_id: 10,
                    trade_id: 1,
                    ..fill.clone()
                }],
                None,
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tracker
            .observe_fills(
                42,
                vec![LighterWsFill {
                    market_id: 10,
                    trade_id: 1,
                    ..fill
                }],
                None,
            )
            .unwrap()
            .len(),
        1
    );
    assert_eq!(tracker.verified_fills(42, 10).count(), MAX_SEEN_TRADE_IDS);
}

#[tokio::test]
async fn local_session_fill_conflict_blocks_entries_and_records_stream_lost() {
    let (mut feed, mut session) = Feed::session();
    feed.ready(&mut session).await;
    let first: LighterWsFill = serde_json::from_value(trade(1, 10, 100)).unwrap();
    let mut changed = first.clone();
    changed.size = Decimal::new(2, 0);
    feed.events
        .send(LighterPrivateWsEvent::Fills {
            domain: feed.cfg.domain,
            channel: "account_market:10:42".into(),
            is_snapshot: false,
            fills: vec![first],
            high_water_block_height: None,
            transaction_time: Some(100),
        })
        .await
        .unwrap();
    assert_eq!(session.drain_events(100).new_fills.len(), 1);
    feed.events
        .send(LighterPrivateWsEvent::Fills {
            domain: feed.cfg.domain,
            channel: "account_market:10:42".into(),
            is_snapshot: false,
            fills: vec![changed],
            high_water_block_height: None,
            transaction_time: Some(110),
        })
        .await
        .unwrap();
    let summary = session.drain_events(110);
    assert!(summary.new_fills.is_empty());
    assert!(summary.entry_blocked);
    assert_eq!(summary.stream_lost_events, 1);
    assert!(session.fills_for_coi(55).is_empty());
    assert!(session.last_fallback_hint().is_some());
}

#[tokio::test]
async fn terminal_fill_clock_requires_one_native_order_and_precise_time_on_every_partial() {
    for (second_order, second_time, expected) in [
        (900, Some(EPOCH_MS + 4), Some(EPOCH_MS + 4)),
        (901, Some(EPOCH_MS + 4), None),
        (900, Some(EPOCH_MS / 1_000), None),
        (900, None, None),
    ] {
        let (mut feed, mut session) = Feed::session();
        session.remember_signed_order("owned".into(), 55);
        let first = timed_trade(1, 10, 1);
        let mut second = timed_trade(2, 10, 4);
        second["ask_id"] = json!(second_order);
        second["transaction_time"] = json!(second_time);
        assert!(feed.frame(all_trades(json!([first, second]))).await);
        assert_eq!(session.drain_events(EPOCH_MS + 5).new_fills.len(), 2);
        assert_eq!(
            session.last_fill_time_for_signed_order("owned", false, Decimal::ONE),
            expected
        );
    }
}
