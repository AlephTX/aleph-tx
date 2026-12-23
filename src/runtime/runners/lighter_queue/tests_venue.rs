use super::*;
use crate::exchanges::lighter::trading::pre_send::pre_send_nonce_tests::spawn_mock_lt;
use rust_decimal::Decimal;
use std::sync::atomic::Ordering;

const MOCK_ACCOUNT: i64 = 10;
const EPOCH_US: u64 = 1_800_000_000_000_000;

fn evidence(now: Instant, signed_lots: i64, tx: u64) -> PositionEvidence {
    PositionEvidence {
        account_index: MOCK_ACCOUNT,
        market_id: 0,
        position: Decimal::new(signed_lots, 4),
        transaction_time: Some(EPOCH_US + tx),
        requested_at: now,
        received_at: now,
    }
}

#[test]
fn rate_limit_classifier_rejects_non_status_429_numbers() {
    for msg in [
        "429",
        "HTTP/1.1 429 Too Many Requests",
        "Arcus rate limited (HTTP 429)",
        "status=429 rate limited",
        "Lighter rejected submission code=429: slow down",
        "Lighter rejected submission code=429: unknown",
        "account response code 429",
        "Lighter rejected submission code=23000: throttled",
        "rate limit exceeded",
        "Lighter volume quota exceeded",
    ] {
        assert_eq!(looks_like_rate_limit(msg), Some(1_500), "{msg}");
    }
    for msg in [
        "invalid price: 429",
        "HTTP 400: order 110429 rejected",
        "429.50 below tick",
        "asset=110429 not tradable",
        "Lighter rejected submission code=4290: unknown",
        "Lighter rejected submission code=230001: unknown",
    ] {
        assert_eq!(looks_like_rate_limit(msg), None, "{msg}");
    }
}

#[test]
fn delayed_ws_does_not_replace_or_renew_fresher_rest() {
    let t = Instant::now();
    let ttl = Duration::from_secs(5);
    let later = t + Duration::from_secs(1);
    let rest = evidence(t, 0, 105);
    let mut cache = PositionCache::default();
    assert_eq!(cache.record(rest, false, t, ttl), Some(rest));
    assert!(
        cache
            .record(evidence(later, 30, 104), true, later, ttl)
            .is_none()
    );
    assert_eq!(cache.fresh(later, ttl), Some(rest));
    assert!(cache.fresh(later + ttl, ttl).is_none());
    cache.test_watermark(EPOCH_US + 106);
    assert!(
        cache
            .record(evidence(later, 30, 104), true, later, ttl)
            .is_none()
    );
    assert!(cache.fresh(later, ttl).is_none());
}

#[test]
fn position_proof_requires_fresh_source_and_covers_fills() {
    let ttl = Duration::from_secs(5);
    let t = Instant::now();
    let later = t + ttl + Duration::from_millis(1);
    let mut cache = PositionCache::default();
    let mut unknown = evidence(t, 433, 100);
    unknown.transaction_time = None;
    assert!(cache.record(unknown, true, t, ttl).is_none());
    assert_eq!(cache.record(unknown, false, t, ttl), Some(unknown));
    let ws = evidence(t, 433, 100);
    assert_eq!(cache.record(ws, true, t, ttl), Some(ws));
    // Re-draining the same position, even with a new receipt, cannot extend its TTL.
    assert!(
        cache
            .record(evidence(later, 433, 100), true, later, ttl)
            .is_none()
    );
    assert!(cache.fresh(later, ttl).is_none());
    let rest = evidence(later, 133, 101);
    assert_eq!(cache.record(rest, false, later, ttl), Some(rest));
    assert!(cache.record(ws, true, later, ttl).is_none());
    assert_eq!(cache.fresh(later, ttl), Some(rest));
    let out_of_order = evidence(later, 433, 100);
    assert!(cache.record(out_of_order, true, later, ttl).is_none());
    assert_eq!(cache.fresh(later, ttl), Some(rest));
    assert!(cache.record(out_of_order, false, later, ttl).is_none());
    assert!(cache.fresh(later, ttl).is_none());
    assert!(cache.record(rest, false, later, ttl).is_some());
    cache.test_watermark(EPOCH_US + 102);
    assert!(cache.fresh(later, ttl).is_none());
    let mut missing = evidence(later, 30, 102);
    missing.transaction_time = None;
    assert!(cache.record(missing, false, later, ttl).is_none());
    let mut slow_rest = evidence(later, 30, 102);
    slow_rest.requested_at = t;
    assert!(cache.record(slow_rest, false, later, ttl).is_none());
}

#[test]
fn buffered_gap_or_position_regression_invalidates_ws_before_signing() {
    use crate::exchanges::lighter::private_ws::{
        LighterPrivateWsEvent as Event, LighterRestFallbackHint,
    };
    use tokio::sync::mpsc;
    let (tx, rx) = mpsc::channel(16);
    let (_exec_tx, exec_rx) = mpsc::channel(16);
    let domain = LighterDomain::RobinhoodMainnet;
    let mut ws = LighterWsSession::from_parts(
        domain,
        MOCK_ACCOUNT,
        0,
        None,
        rx,
        None,
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    let position = |time: u64| Event::Positions {
        domain,
        channel: format!("account_all_positions/{MOCK_ACCOUNT}"),
        is_snapshot: true,
        positions: vec![],
        transaction_time: Some(EPOCH_US + time),
    };
    let connect = |epoch, time: u64| {
        tx.try_send(Event::Orders {
            domain,
            channel: format!("account_all_orders/{MOCK_ACCOUNT}"),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(EPOCH_US + time),
        })
        .unwrap();
        tx.try_send(position(time)).unwrap();
        tx.try_send(Event::Connected {
            domain,
            connection_epoch: epoch,
        })
        .unwrap();
    };
    let ttl = Duration::from_secs(5);
    let mut cache = PositionCache::default();
    connect(1, 99);
    tx.try_send(position(98)).unwrap();
    ws.drain_events_buffered(1);
    assert!(ws.is_ws_ready());
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_none());
    tx.try_send(position(100)).unwrap();
    ws.drain_events_buffered(2);
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_some());
    tx.try_send(Event::StreamLost {
        domain,
        connection_epoch: 1,
        reason: "synthetic disconnect".to_owned(),
        fallback_hint: LighterRestFallbackHint {
            domain,
            account_index: MOCK_ACCOUNT,
            requires_get_active_orders: true,
            requires_position_evidence: true,
            requires_trades_backfill: true,
            use_http_send_tx: true,
            trades_backfill_from_transaction_time: None,
            fill_watermarks: BTreeMap::new(),
            position_watermarks: BTreeMap::new(),
            all_markets_position_watermark: None,
            high_water_nonces: BTreeMap::new(),
            high_water_block_height: None,
        },
    })
    .unwrap();
    connect(2, 101);
    ws.drain_events_buffered(3);
    assert!(ws.is_ws_ready());
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_none());
    assert!(cache.fresh(Instant::now(), ttl).is_none());
    assert_eq!(ws.drain_events(4).stream_lost_events, 1);
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_none());
    tx.try_send(position(102)).unwrap();
    ws.drain_events_buffered(5);
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_some());

    let now = Instant::now();
    let rest = evidence(now, 0, 105);
    assert_eq!(cache.record(rest, false, now, ttl), Some(rest));
    tx.try_send(position(104)).unwrap();
    ws.drain_events_buffered(6);
    assert!(cache.observe_ws(&ws, false, Instant::now(), ttl).is_none());
    assert_eq!(cache.fresh(Instant::now(), ttl), Some(rest));
}

#[tokio::test]
async fn queue_reduce_only_checks_proof_before_sign_and_send() {
    let expire_once = Arc::new(parking_lot::Mutex::new(None::<Arc<LiveLighterQueueApi>>));
    let during_nonce = Arc::clone(&expire_once);
    let (url, _, sends, server) = spawn_mock_lt(move || {
        if let Some(api) = during_nonce.lock().take() {
            let mut cache = api.last_verified_position.lock();
            cache.test_current().as_mut().unwrap().requested_at -= Duration::from_secs(6);
        }
    })
    .await;
    let api = Arc::new(LiveLighterQueueApi {
        trading: LighterTrading::mock_multi_lane_test_client(&url, MOCK_ACCOUNT, 7, None, None),
        ws: None,
        waf_breaker: RestWafCircuitBreaker::new(),
        http: build_http_client().unwrap(),
        base_url: "http://127.0.0.1:0",
        account_index: MOCK_ACCOUNT,
        market_id: 0,
        symbol: "ETH".to_owned(),
        last_verified_position: parking_lot::Mutex::default(),
        max_position_age: Duration::from_secs(5),
        clock: SystemClock,
    });
    // Expire a valid proof while awaiting the nonce. It must not reach
    // journal admission or the mock transport even if signing succeeded.
    *api.last_verified_position.lock().test_current() = Some(evidence(Instant::now(), 433, 99));
    *expire_once.lock() = Some(Arc::clone(&api));
    assert!(matches!(
        api.place_reduce_only_ioc(QuoteSide::Ask, 692.0, 0.0433, 999, &mut |_| panic!(
            "expired proof reached journal"
        ))
        .await,
        PlaceOutcome::Rejected { coi: None, .. }
    ));
    assert!(expire_once.lock().is_none());
    assert_eq!(sends.load(Ordering::Acquire), 0);
    let mut signed = 0;
    let mut on_signed = |_| {
        signed += 1;
        Ok(())
    };
    for (side, lots, tx) in [(QuoteSide::Bid, -433, 100), (QuoteSide::Ask, 433, 101)] {
        let t = Instant::now();
        api.last_verified_position
            .lock()
            .record(evidence(t, lots, tx), false, t, api.max_position_age)
            .unwrap();
        assert!(matches!(
            api.place_post_only(side, 691.0, 0.0433, true, 1_000, &mut on_signed)
                .await,
            PlaceOutcome::Accepted { .. }
        ));
        assert!(matches!(
            api.place_reduce_only_ioc(side, 692.0, 0.0433, 1_001, &mut on_signed)
                .await,
            PlaceOutcome::Accepted { .. }
        ));
    }
    assert_eq!(sends.load(Ordering::Acquire), 4);

    // The breaker prevents a REST refresh. No invalid proof may reach signing.
    api.waf_breaker.trip("synthetic failure", 1_010);
    let now = Instant::now();
    let valid = evidence(now, 433, 101);
    let mut wrong_market = valid;
    wrong_market.market_id = 9;
    let mut stale = valid;
    stale.requested_at = now - Duration::from_secs(6);
    for proof in [
        None,
        Some(wrong_market),
        Some(stale),
        Some(evidence(now, -433, 101)),
        Some(evidence(now, 33, 101)),
        Some(evidence(now, 433, 99)),
    ] {
        *api.last_verified_position.lock().test_current() = proof;
        let side = QuoteSide::Ask;
        assert!(matches!(
            api.place_post_only(side, 691.0, 0.0433, true, 1_011, &mut on_signed)
                .await,
            PlaceOutcome::Rejected { coi: None, .. }
        ));
        assert!(matches!(
            api.place_reduce_only_ioc(side, 692.0, 0.0433, 1_012, &mut on_signed)
                .await,
            PlaceOutcome::Rejected { coi: None, .. }
        ));
    }
    assert_eq!(signed, 4);
    assert_eq!(sends.load(Ordering::Acquire), 4);
    server.abort();

    let now = Instant::now();
    let last = PrivateDrainSnapshot::default();
    api.last_verified_position
        .lock()
        .record(evidence(now, 0, 102), false, now, api.max_position_age)
        .unwrap();
    assert!(api.confirms_flat_position(&last, 0.0001));
    assert!(
        api.last_verified_position
            .lock()
            .record(evidence(now, 33, 102), true, now, api.max_position_age)
            .is_none()
    );
    assert!(!api.confirms_flat_position(&last, 0.0001));
}

#[test]
fn clock_skew_uses_ms_but_ordering_keeps_submillisecond_precision() {
    let ms = EPOCH_US / 1_000;
    assert_eq!(transaction_time_ms(ms), Some(ms));
    assert_eq!(transaction_time_ms(EPOCH_US + 999), Some(ms));
    assert_eq!(transaction_time_ms(0), None);
    assert_eq!(transaction_time_ms(ms * 10), None);
    let now = Instant::now();
    let ttl = Duration::from_secs(5);
    let mut cache = PositionCache::default();
    let rest = evidence(now, 0, 105);
    assert_eq!(cache.record(rest, false, now, ttl), Some(rest));
    let mut mixed = evidence(now, 42, 106);
    mixed.transaction_time = Some(ms + 1);
    assert!(cache.record(mixed, true, now, ttl).is_none());
    assert!(cache.fresh(now, ttl).is_none());
    // Re-fetching the old REST value must not erase a newer, incomparable WS watermark.
    assert!(cache.record(rest, false, now, ttl).is_none());
    let mut cache = PositionCache::default();
    assert_eq!(cache.record(rest, false, now, ttl), Some(rest));
    let conflict = evidence(now, 42, 105);
    assert!(cache.record(conflict, true, now, ttl).is_none());
    assert!(cache.fresh(now, ttl).is_none());
}

#[test]
fn incomplete_ws_snapshot_can_disprove_but_never_certify_rest_flat() {
    use crate::exchanges::lighter::private_ws::{LighterPrivateWsEvent, LighterWsPosition};
    use tokio::sync::mpsc;
    let domain = LighterDomain::RobinhoodMainnet;
    let ttl = Duration::from_secs(5);
    for (time, confirmed) in [
        (Some(EPOCH_US + 105), false),
        (None, false),
        (Some(EPOCH_US + 106), false),
        (Some(EPOCH_US + 104), true),
        (Some(EPOCH_US / 1_000 + 1), false),
    ] {
        let (tx, rx) = mpsc::channel(1);
        let (_exec_tx, exec_rx) = mpsc::channel(1);
        let mut ws = LighterWsSession::from_parts(
            domain,
            MOCK_ACCOUNT,
            0,
            None,
            rx,
            None,
            exec_rx,
            RestWafCircuitBreaker::new(),
        );
        let mut cache = PositionCache::default();
        let t = Instant::now();
        let rest = evidence(t, 0, 105);
        cache.record(rest, false, t, ttl).unwrap();
        tx.try_send(LighterPrivateWsEvent::Positions {
            domain,
            channel: format!("account_all_positions/{MOCK_ACCOUNT}"),
            is_snapshot: true,
            positions: vec![LighterWsPosition {
                market_id: 0,
                symbol: "ETH".to_owned(),
                sign: 1,
                size: Decimal::ONE,
                signed_position: Decimal::ONE,
                avg_entry_price: None,
                position_value: None,
                unrealized_pnl: None,
                realized_pnl: None,
                liquidation_price: None,
                transaction_time: time,
            }],
            transaction_time: time,
        })
        .unwrap();
        ws.drain_events_buffered(1);
        assert!(!ws.is_ws_ready());
        let now = Instant::now();
        assert!(cache.observe_ws(&ws, false, now, ttl).is_none());
        assert_eq!(cache.fresh(now, ttl).is_some(), confirmed, "{time:?}");
        if time == Some(EPOCH_US / 1_000 + 1) {
            assert!(cache.record(rest, false, now, ttl).is_none());
        }
    }
}

#[test]
fn only_fresh_same_precision_lag_is_retryable() {
    use crate::exchanges::lighter::position::PositionBehindWatermark;
    let t = Instant::now();
    let ttl = Duration::from_secs(2);
    let mut cache = PositionCache::default();
    let rest = evidence(t, 0, 105);
    cache.record_rest(rest, t, ttl).unwrap();
    let lag = evidence(t, 40, 104);
    assert!(
        cache
            .record_rest(lag, t, ttl)
            .unwrap_err()
            .is::<PositionBehindWatermark>()
    );
    assert!(cache.fresh(t, ttl).is_none());
    assert!(
        !cache
            .record_rest(lag, t + ttl + ttl, ttl)
            .unwrap_err()
            .is::<PositionBehindWatermark>()
    );
    let mut missing = lag;
    missing.transaction_time = None;
    assert!(
        !cache
            .record_rest(missing, t, ttl)
            .unwrap_err()
            .is::<PositionBehindWatermark>()
    );
    assert_eq!(cache.record_rest(rest, t, ttl).unwrap(), rest);
    let mut mixed = lag;
    mixed.transaction_time = Some(EPOCH_US / 1000);
    assert!(
        !cache
            .record_rest(mixed, t, ttl)
            .unwrap_err()
            .is::<PositionBehindWatermark>()
    );
    assert!(cache.record_rest(rest, t, ttl).is_err());
}
