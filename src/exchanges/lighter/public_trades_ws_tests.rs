use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;

#[test]
fn parser_normalizes_channels_seeds_snapshot_dedup_and_skips_zero_or_invalid_rows() {
    let subscribed: BTreeSet<i64> = [11, 13].into_iter().collect();
    let mut acked = BTreeSet::new();
    let mut ready = false;
    let mut dedup = TradeDedup::new(64);
    let now_ms = 1_800_000_000_000_u64;

    // Update before subscribed/trade ack fails closed.
    let early = json!({
        "type": "update/trade",
        "channel": "trade:11",
        "trades": [{"trade_id": 1, "market_id": 11, "timestamp": now_ms, "price": "100.0", "size": "1.0", "is_maker_ask": true}]
    })
    .to_string();
    assert_eq!(
        parse_public_trade_frame(
            &early,
            &subscribed,
            &mut acked,
            &mut ready,
            &mut dedup,
            now_ms
        ),
        Err(FrameProtocolError::UpdateBeforeSnapshot)
    );

    // Foreign channel fails closed.
    let foreign = json!({
        "type": "subscribed/trade",
        "channel": "trade:99",
        "trades": []
    })
    .to_string();
    assert_eq!(
        parse_public_trade_frame(
            &foreign,
            &subscribed,
            &mut acked,
            &mut ready,
            &mut dedup,
            now_ms
        ),
        Err(FrameProtocolError::UnexpectedChannel)
    );

    // Snapshot on colon channel "trade:11" seeds trade_id=100 without emitting any print.
    let snap11 = json!({
        "type": "subscribed/trade",
        "channel": "trade:11",
        "trades": [
            {"trade_id": 100, "market_id": 11, "timestamp": now_ms - 5_000, "price": "100.0", "size": "2.0", "is_maker_ask": false}
        ]
    })
    .to_string();
    let res11 = parse_public_trade_frame(
        &snap11,
        &subscribed,
        &mut acked,
        &mut ready,
        &mut dedup,
        now_ms,
    )
    .unwrap();
    assert_eq!(
        res11,
        ParsedTradeFrame::Processed {
            became_ready: false,
            prints: Vec::new(),
            skipped_invalid: 0,
            duplicates: 0,
        }
    );

    // Snapshot on slash channel "trade/13" with empty trades completes readiness!
    let snap13 = json!({
        "type": "subscribed/trade",
        "channel": "trade/13",
        "trades": []
    })
    .to_string();
    let res13 = parse_public_trade_frame(
        &snap13,
        &subscribed,
        &mut acked,
        &mut ready,
        &mut dedup,
        now_ms,
    )
    .unwrap();
    assert_eq!(
        res13,
        ParsedTradeFrame::Processed {
            became_ready: true,
            prints: Vec::new(),
            skipped_invalid: 0,
            duplicates: 0,
        }
    );

    // Live update/trade batch: duplicate(100), zero-size(101), zero-price(102), missing is_maker_ask(103),
    // wrong market_id(104), valid ask-maker buy-aggressor(105), valid bid-maker sell-aggressor(106).
    let live = json!({
        "type": "update/trade",
        "channel": "trade:11",
        "trades": [
            {"trade_id": 100, "market_id": 11, "timestamp": now_ms, "price": "100.0", "size": "2.0", "is_maker_ask": false},
            {"trade_id": 101, "market_id": 11, "timestamp": now_ms, "price": "100.0", "size": "0", "is_maker_ask": true},
            {"trade_id": 102, "market_id": 11, "timestamp": now_ms, "price": "0.00", "size": "1.0", "is_maker_ask": false},
            {"trade_id": 103, "market_id": 11, "timestamp": now_ms, "price": "100.0", "size": "1.0"},
            {"trade_id": 104, "market_id": 13, "timestamp": now_ms, "price": "100.0", "size": "1.0", "is_maker_ask": true},
            {"trade_id": 105, "market_id": 11, "timestamp": now_ms / 1_000, "price": "100.25", "size": "1.5", "is_maker_ask": true},
            {"trade_id": 106, "market_id": 11, "timestamp": now_ms + 5, "price": 100.10, "size": 0.75, "is_maker_ask": false}
        ]
    })
    .to_string();
    let res_live = parse_public_trade_frame(
        &live,
        &subscribed,
        &mut acked,
        &mut ready,
        &mut dedup,
        now_ms + 10,
    )
    .unwrap();
    let ParsedTradeFrame::Processed {
        became_ready,
        prints,
        skipped_invalid,
        duplicates,
    } = res_live
    else {
        panic!("expected Processed");
    };
    assert!(!became_ready);
    assert_eq!(duplicates, 1);
    assert_eq!(skipped_invalid, 4);
    assert_eq!(prints.len(), 2);
    assert_eq!(prints[0].trade_id, 105);
    assert!(prints[0].is_buy_aggressor);
    assert_eq!(prints[0].exchange_ts_ms, Some((now_ms / 1_000) * 1_000));
    assert_eq!(prints[1].trade_id, 106);
    assert!(!prints[1].is_buy_aggressor);
    assert_eq!(prints[1].exchange_ts_ms, Some(now_ms + 5));
}

#[tokio::test]
async fn stream_handles_snapshot_live_prints_disconnect_barrier_and_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_srv = Arc::clone(&conn_count);

    let srv = tokio::spawn(async move {
        for attempt in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            conn_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = accept_async(tcp).await.unwrap();
            // Expect subscribe frame "trade/11".
            let sub = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let sub_json: serde_json::Value = serde_json::from_str(&sub).unwrap();
            assert_eq!(sub_json["type"], "subscribe");
            assert_eq!(sub_json["channel"], "trade/11");

            // Send subscribed/trade snapshot with historical trade 500.
            let snap = json!({
                "type": "subscribed/trade",
                "channel": "trade:11",
                "trades": [
                    {"trade_id": 500, "market_id": 11, "timestamp": 1_800_000_000_000_i64, "price": "99.90", "size": "5.0", "is_maker_ask": false}
                ]
            })
            .to_string();
            ws.send(Message::Text(snap.into())).await.unwrap();

            if attempt == 0 {
                // Send duplicate(500) + zero-size(501) + live(502), then drop connection abruptly.
                let upd = json!({
                    "type": "update/trade",
                    "channel": "trade:11",
                    "trades": [
                        {"trade_id": 500, "market_id": 11, "timestamp": 1_800_000_000_100_i64, "price": "99.90", "size": "5.0", "is_maker_ask": false},
                        {"trade_id": 501, "market_id": 11, "timestamp": 1_800_000_000_100_i64, "price": "99.90", "size": "0", "is_maker_ask": false},
                        {"trade_id": 502, "market_id": 11, "timestamp": 1_800_000_000_200_i64, "price": "100.50", "size": "1.25", "is_maker_ask": true}
                    ]
                })
                .to_string();
                ws.send(Message::Text(upd.into())).await.unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = ws.close(None).await;
            } else {
                // Second connection: send trade 503 and stay open until client drops.
                let upd = json!({
                    "type": "update/trade",
                    "channel": "trade:11",
                    "trades": [
                        {"trade_id": 503, "market_id": 11, "timestamp": 1_800_000_000_500_i64, "price": "100.10", "size": "0.5", "is_maker_ask": false}
                    ]
                })
                .to_string();
                ws.send(Message::Text(upd.into())).await.unwrap();
                while let Some(Ok(_)) = ws.next().await {}
            }
        }
    });

    let mut cfg = LighterPublicTradeStreamConfig::for_domain(
        LighterDomain::RobinhoodMainnet,
        Some(&url),
        vec![11, 11], // duplicates deduplicated cleanly
    )
    .unwrap();
    cfg.reconnect_backoff = ReconnectBackoff::with_limits(
        Duration::from_millis(20),
        Duration::from_millis(100),
        Duration::from_secs(5),
    );
    let stream = LighterPublicTradeStream::spawn(cfg).unwrap();

    let mut collected = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        stream.drain_into(&mut collected);
        if collected
            .iter()
            .any(|e| matches!(e, LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 503))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        !collected
            .iter()
            .any(|e| matches!(e, LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 500 || p.trade_id == 501)),
        "snapshot trade 500 and zero-size trade 501 must never emit live prints: {collected:?}"
    );
    let mut seq_tags = Vec::new();
    for ev in &collected {
        match ev {
            LighterPublicTradeEvent::Ready { .. } => seq_tags.push("ready"),
            LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 502 => {
                assert!(p.is_buy_aggressor);
                seq_tags.push("t502");
            }
            LighterPublicTradeEvent::StreamBarrier {
                reason: TradeStreamBarrierReason::Disconnected,
                ..
            } => seq_tags.push("barrier_disc"),
            LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 503 => {
                assert!(!p.is_buy_aggressor);
                seq_tags.push("t503");
            }
            _ => {}
        }
    }
    assert_eq!(
        seq_tags,
        vec!["ready", "t502", "barrier_disc", "ready", "t503"]
    );
    assert_eq!(conn_count.load(Ordering::SeqCst), 2);
    let m = stream.metrics();
    assert_eq!(m.duplicate_prints, 1);
    assert_eq!(m.skipped_invalid_prints, 1);
    assert_eq!(m.ready_transitions, 2);
    assert!(m.barriers_emitted >= 1);

    drop(stream);
    srv.await.unwrap();
}

#[tokio::test]
async fn stream_emits_channel_lagged_barrier_and_recovers_with_fresh_ready() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());

    let srv = tokio::spawn(async move {
        for attempt in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let _ = ws.next().await;
            let snap = json!({"type": "subscribed/trade", "channel": "trade:11", "trades": []})
                .to_string();
            ws.send(Message::Text(snap.into())).await.unwrap();
            if attempt == 0 {
                // Burst 32 prints into a capacity-16 queue without consumer draining -> forces ChannelLagged!
                let trades: Vec<_> = (1..=32)
                    .map(|id| json!({"trade_id": id, "market_id": 11, "timestamp": 1_800_000_000_000_i64 + id, "price": "100.0", "size": "0.1", "is_maker_ask": true}))
                    .collect();
                let upd = json!({"type": "update/trade", "channel": "trade:11", "trades": trades})
                    .to_string();
                ws.send(Message::Text(upd.into())).await.unwrap();
                let _ = ws.next().await;
            } else {
                let upd = json!({
                    "type": "update/trade",
                    "channel": "trade:11",
                    "trades": [{"trade_id": 999, "market_id": 11, "timestamp": 1_800_000_001_000_i64, "price": "100.0", "size": "0.2", "is_maker_ask": false}]
                })
                .to_string();
                ws.send(Message::Text(upd.into())).await.unwrap();
                while let Some(Ok(_)) = ws.next().await {}
            }
        }
    });

    let mut cfg = LighterPublicTradeStreamConfig::for_domain(
        LighterDomain::RobinhoodMainnet,
        Some(&url),
        vec![11],
    )
    .unwrap();
    cfg.queue_capacity = 16;
    cfg.reconnect_backoff = ReconnectBackoff::with_limits(
        Duration::from_millis(20),
        Duration::from_millis(100),
        Duration::from_secs(5),
    );
    let stream = LighterPublicTradeStream::spawn(cfg).unwrap();

    // Wait briefly so the 32-print burst overflows the 16-slot queue BEFORE our first drain!
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        stream.drain_into(&mut events);
        if events
            .iter()
            .any(|e| matches!(e, LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 999))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        events.iter().any(|e| matches!(
            e,
            LighterPublicTradeEvent::StreamBarrier {
                reason: TradeStreamBarrierReason::ChannelLagged,
                ..
            }
        )),
        "expected ChannelLagged barrier on overflow: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, LighterPublicTradeEvent::TradePrint(p) if p.trade_id == 999)),
        "stream must reconnect cleanly after ChannelLagged and deliver post-recovery prints"
    );
    assert!(stream.metrics().dropped_events > 0);

    drop(stream);
    srv.await.unwrap();
}

#[tokio::test]
async fn top_level_error_binary_invalid_utf8_cross_market_dedup_and_stale_timeout_drop() {
    // 1. Top-level "error" object without type="error" fails closed as VenueError, and
    //    (market_id, trade_id) dedup never collides across distinct markets.
    let subscribed: BTreeSet<i64> = [11, 13].into_iter().collect();
    let mut acked: BTreeSet<i64> = [11, 13].into_iter().collect();
    let mut ready = true;
    let mut dedup = TradeDedup::new(64);
    let now_ms = 1_800_000_000_000_u64;

    let top_err = json!({"error": {"code": 23000, "message": "rate limit"}}).to_string();
    assert_eq!(
        parse_public_trade_frame(
            &top_err,
            &subscribed,
            &mut acked,
            &mut ready,
            &mut dedup,
            now_ms
        ),
        Err(FrameProtocolError::VenueError)
    );
    let m11 = json!({
        "type": "update/trade",
        "channel": "trade:11",
        "trades": [{"trade_id": 7, "market_id": 11, "timestamp": now_ms, "price": "100.0", "size": "1.0", "is_maker_ask": true}]
    })
    .to_string();
    let m13 = json!({
        "type": "update/trade",
        "channel": "trade:13",
        "trades": [{"trade_id": 7, "market_id": 13, "timestamp": now_ms, "price": "200.0", "size": "1.0", "is_maker_ask": false}]
    })
    .to_string();
    assert!(matches!(
        parse_public_trade_frame(&m11, &subscribed, &mut acked, &mut ready, &mut dedup, now_ms),
        Ok(ParsedTradeFrame::Processed { prints, .. }) if prints.len() == 1 && prints[0].market_id == 11
    ));
    assert!(matches!(
        parse_public_trade_frame(&m13, &subscribed, &mut acked, &mut ready, &mut dedup, now_ms),
        Ok(ParsedTradeFrame::Processed { prints, .. }) if prints.len() == 1 && prints[0].market_id == 13
    ));

    // 2. Invalid UTF-8 Binary frame triggers ProtocolError barrier; subsequent silent connection
    //    triggers StaleTimeout barrier promptly, and Drop completes promptly without hanging.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        // Attempt 1: send subscribed/trade then invalid UTF-8 binary frame -> ProtocolError barrier.
        let (tcp1, _) = listener.accept().await.unwrap();
        let mut ws1 = accept_async(tcp1).await.unwrap();
        let _ = ws1.next().await;
        ws1.send(Message::Text(
            json!({"type": "subscribed/trade", "channel": "trade:11", "trades": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        ws1.send(Message::Binary(vec![0xff, 0xfe].into()))
            .await
            .unwrap();
        let _ = ws1.next().await;

        // Attempt 2: accept, send subscribed/trade, then go completely silent (ignore pings) -> StaleTimeout.
        let (tcp2, _) = listener.accept().await.unwrap();
        let mut ws2 = accept_async(tcp2).await.unwrap();
        let _ = ws2.next().await;
        ws2.send(Message::Text(
            json!({"type": "subscribed/trade", "channel": "trade:11", "trades": []})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let mut cfg = LighterPublicTradeStreamConfig::for_domain(
        LighterDomain::RobinhoodMainnet,
        Some(&url),
        vec![11],
    )
    .unwrap();
    cfg.ping_interval = Duration::from_millis(30);
    cfg.stale_timeout = Some(Duration::from_millis(120));
    cfg.reconnect_backoff = ReconnectBackoff::with_limits(
        Duration::from_millis(20),
        Duration::from_millis(100),
        Duration::from_secs(5),
    );
    let stream = LighterPublicTradeStream::spawn(cfg).unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        stream.drain_into(&mut events);
        let saw_proto = events.iter().any(|e| {
            matches!(
                e,
                LighterPublicTradeEvent::StreamBarrier {
                    reason: TradeStreamBarrierReason::ProtocolError,
                    ..
                }
            )
        });
        let saw_stale = events.iter().any(|e| {
            matches!(
                e,
                LighterPublicTradeEvent::StreamBarrier {
                    reason: TradeStreamBarrierReason::StaleTimeout,
                    ..
                }
            )
        });
        if saw_proto && saw_stale {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        events.iter().any(|e| matches!(
            e,
            LighterPublicTradeEvent::StreamBarrier {
                reason: TradeStreamBarrierReason::ProtocolError,
                ..
            }
        )),
        "invalid UTF-8 binary frame must trigger ProtocolError barrier: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            LighterPublicTradeEvent::StreamBarrier {
                reason: TradeStreamBarrierReason::StaleTimeout,
                ..
            }
        )),
        "silent connection must trigger StaleTimeout barrier promptly: {events:?}"
    );

    let t_drop = std::time::Instant::now();
    drop(stream);
    assert!(
        t_drop.elapsed() < Duration::from_secs(1),
        "Drop must never hang waiting on a stalled socket"
    );
    srv.abort();
}

#[tokio::test]
async fn stop_mid_close_quietly_exits_worker_cleanly_without_repoll_panic() {
    // 1. Deterministic check: a sink whose poll_close stays Pending forever exits Stopped
    //    when stop_rx resolves, and run_worker exits cleanly if stop_tx is already dropped.
    struct PendingCloseSink;
    impl futures::Sink<Message> for PendingCloseSink {
        type Error = ();
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(
            self: std::pin::Pin<&mut Self>,
            _item: Message,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let _ = stop_tx.send(());
    let mut pending_sink = PendingCloseSink;
    assert!(matches!(
        close_and_exit(&mut pending_sink, &mut stop_rx, Duration::from_secs(1)).await,
        ConnectionExit::Stopped
    ));
    let (dropped_tx, closed_rx) = oneshot::channel::<()>();
    drop(dropped_tx);
    let closed_cfg = LighterPublicTradeStreamConfig::for_domain(
        LighterDomain::RobinhoodMainnet,
        Some("ws://127.0.0.1:1/stream"),
        vec![11],
    )
    .unwrap();
    let subscribed = closed_cfg.validate().unwrap();
    run_worker(
        closed_cfg,
        subscribed,
        Arc::new(TradeEventQueue::new(16)),
        closed_rx,
    )
    .await;

    // 2. End-to-end: peer sends malformed JSON (entering close_and_exit) and stalls close ack;
    //    stopping during close_and_exit must terminate the worker thread cleanly with Ok(()).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/stream", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(tcp).await.unwrap();
        let _ = ws.next().await;
        ws.send(Message::Text("{malformed-json".into()))
            .await
            .unwrap();
        // Hold socket open without replying to Close so client sits in close_and_exit.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let cfg = LighterPublicTradeStreamConfig::for_domain(
        LighterDomain::RobinhoodMainnet,
        Some(&url),
        vec![11],
    )
    .unwrap();
    let mut stream = LighterPublicTradeStream::spawn(cfg).unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        stream.drain_into(&mut events);
        if events.iter().any(|e| {
            matches!(
                e,
                LighterPublicTradeEvent::StreamBarrier {
                    reason: TradeStreamBarrierReason::ProtocolError,
                    ..
                }
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(
        events.iter().any(|e| matches!(
            e,
            LighterPublicTradeEvent::StreamBarrier {
                reason: TradeStreamBarrierReason::ProtocolError,
                ..
            }
        )),
        "expected ProtocolError barrier before stop: {events:?}"
    );
    let t_stop = std::time::Instant::now();
    if let Some(tx) = stream.stop_tx.take() {
        let _ = tx.send(());
    }
    let join_res = stream.worker.take().unwrap().join();
    assert!(
        join_res.is_ok(),
        "worker thread must exit cleanly without oneshot re-poll panic: {join_res:?}"
    );
    assert!(
        t_stop.elapsed() < Duration::from_millis(500),
        "worker thread must abort close_and_exit promptly on stop"
    );
    srv.abort();
}

#[test]
fn zero_dom_parser_preserves_error_precedence_atomicity_and_reconnect_dedup() {
    let mut parser = LighterPublicTradeParser::new([11], 8).unwrap();
    let mut prints = Vec::new();
    let now_ms = 1_800_000_000_000_u64;

    // 1. Explicit null error is ignored; any non-null error type triggers VenueError.
    assert_eq!(
        parser.parse_frame_into(r#"{"type":"ping","error":null}"#, now_ms, &mut prints),
        Ok(ParsedTradeFrameMeta::Ping)
    );
    for err_val in ["false", "0", "\"boom\"", "{}", "[]"] {
        let raw = format!(r#"{{"type":"ping","error":{err_val}}}"#);
        assert_eq!(
            parser.parse_frame_into(&raw, now_ms, &mut prints),
            Err(FrameProtocolError::VenueError),
            "expected VenueError for error={err_val}"
        );
    }

    // 2. Malformed trades on ping/error frames preserve InvalidJson precedence over VenueError/Ping.
    for raw in [
        r#"{"type":"ping","trades":null}"#,
        r#"{"type":"error","trades":123}"#,
        r#"{"type":"error","trades":[{"market_id":"bad"}]}"#,
        r#"{"type":"ping","extra":"\uD800"}"#,
    ] {
        assert_eq!(
            parser.parse_frame_into(raw, now_ms, &mut prints),
            Err(FrameProtocolError::InvalidJson),
            "expected InvalidJson for {raw}"
        );
    }

    // 3. Out-of-order JSON fields & escaped channel/type strings work seamlessly.
    let snap = r#"{"trades":[{"trade_id":"50","market_id":11}],"channel":"trade\/11","type":"subscribed\/trade"}"#;
    assert_eq!(
        parser.parse_frame_into(snap, now_ms, &mut prints),
        Ok(ParsedTradeFrameMeta::Processed {
            became_ready: true,
            skipped_invalid: 0,
            duplicates: 0,
        })
    );
    assert!(parser.is_ready());
    assert!(prints.is_empty());

    // 4. Atomicity on mid-batch InvalidJson: earlier valid rows must NOT poison dedup or prints.
    let bad_batch = r#"{"type":"update/trade","channel":"trade:11","trades":[
        {"trade_id":77,"market_id":11,"timestamp":1800000000100,"price":"100.5","size":"1.0","is_maker_ask":true},
        {"trade_id":78,"market_id":"bad_int","timestamp":1800000000100,"price":"100.5","size":"1.0","is_maker_ask":true}
    ]}"#;
    assert_eq!(
        parser.parse_frame_into(bad_batch, now_ms, &mut prints),
        Err(FrameProtocolError::InvalidJson)
    );
    assert!(prints.is_empty());

    // Trade 77 must still be accepted cleanly (proving zero dedup poisoning) while exotic invalid rows skip cleanly.
    let mixed = r#"{"trades":[
        {"trade_id":77,"market_id":11,"timestamp":1800000000100,"price":"100.5","size":1.25,"is_maker_ask":true},
        {"trade_id":18446744073709551615,"market_id":11,"price":"100.5","size":"1.0","is_maker_ask":true},
        {"trade_id":100.0,"market_id":11,"price":"100.5","size":"1.0","is_maker_ask":true},
        {"trade_id":79,"market_id":11,"price":true,"size":"1.0","is_maker_ask":true},
        {"trade_id":80,"market_id":11,"price":{"bad":1},"size":[1],"is_maker_ask":true},
        {"trade_id":50,"market_id":11,"price":"100.5","size":"1.0","is_maker_ask":false}
    ],"channel":"trade:11","type":"update/trade"}"#;
    assert_eq!(
        parser.parse_frame_into(mixed, now_ms + 5, &mut prints),
        Ok(ParsedTradeFrameMeta::Processed {
            became_ready: false,
            skipped_invalid: 4,
            duplicates: 1,
        })
    );
    assert_eq!(prints.len(), 1);
    assert_eq!(prints[0].trade_id, 77);
    assert!((prints[0].price - 100.5).abs() < 1e-12);
    assert!((prints[0].size - 1.25).abs() < 1e-12);

    // 5. reset_connection() clears snapshot readiness while retaining dedup across reconnects.
    parser.reset_connection();
    assert!(!parser.is_ready());
    assert_eq!(
        parser.parse_frame_into(
            r#"{"type":"update/trade","channel":"trade:11","trades":[]}"#,
            now_ms + 10,
            &mut prints
        ),
        Err(FrameProtocolError::UpdateBeforeSnapshot)
    );
    assert_eq!(
        parser.parse_frame_into(
            r#"{"type":"subscribed/trade","channel":"trade:11","trades":[]}"#,
            now_ms + 15,
            &mut prints
        ),
        Ok(ParsedTradeFrameMeta::Processed {
            became_ready: true,
            skipped_invalid: 0,
            duplicates: 0,
        })
    );
    assert_eq!(
        parser.parse_frame_into(
            r#"{"type":"update/trade","channel":"trade:11","trades":[{"trade_id":77,"market_id":11,"price":"100.5","size":"1.0","is_maker_ask":true}]}"#,
            now_ms + 20,
            &mut prints
        ),
        Ok(ParsedTradeFrameMeta::Processed {
            became_ready: false,
            skipped_invalid: 0,
            duplicates: 1,
        })
    );
    assert!(prints.is_empty());
}
