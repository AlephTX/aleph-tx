use super::tests::{ADDR, far_deadline, frame, open_row, order_delta, test_cfg};
use super::*;
use serde_json::json;

#[tokio::test]
async fn touched_is_bounded_and_overflow_fails_the_reply_for_retry() {
    let mut tracker = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, mut rx) = mpsc::channel(16);
    conn.track_in_flight(
        5,
        ReconcileOrigin {
            gap: None,
            market: None,
        },
        far_deadline(),
    );
    for i in 0..(MAX_TOUCHED_ORDERS + 10) {
        conn.touch(&format!("o{i}"), Some(i as u64));
    }
    assert_eq!(conn.touched.len(), MAX_TOUCHED_ORDERS);
    assert!(conn.touched_overflow);
    let reply = json!({"method": "orders", "id": 5, "status": 200,
                       "result": {"openOrders": [], "recentClosedOrders": []}})
    .to_string();
    assert!(matches!(
        frame(&reply, &mut tracker, &mut conn, &tx).await,
        FrameAction::ReconcileFailed { .. }
    ));
    assert!(
        rx.try_recv().is_err(),
        "an unorderable reply is not emitted"
    );
    assert!(!conn.touched_overflow && conn.touched.is_empty());
}

#[tokio::test]
async fn unanswered_get_orders_is_retried_by_the_stream_loop() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = ws.next().await;
        for msg in [
            json!({
                "type": "subscribed",
                "channel": "orders",
                "id": ADDR,
                "accountIndex": 0,
                "contents": {
                    "isSnapshot": true,
                    "lastSequenceId": 100,
                    "openOrders": [],
                    "recentClosedOrders": []
                }
            })
            .to_string(),
            order_delta("o", "OPEN", "1.0", 105),
        ] {
            let _ = ws.send(Message::Text(msg.into())).await;
        }
        // Never answer the `get orders`.
        while ws.next().await.is_some() {}
    });
    let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
    cfg.channels = vec![PrivateChannel::Orders];
    cfg.auto_reconnect = false;
    cfg.get_orders_timeout = Duration::from_millis(50);
    let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
    let mut ids = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = rx.recv().await {
            match ev {
                PrivateWsEvent::ReconciliationRequested {
                    id,
                    prev_seq,
                    new_seq,
                } => {
                    assert_eq!((prev_seq, new_seq), (100, 105));
                    ids.push(id);
                    if ids.len() == 2 {
                        break;
                    }
                }
                PrivateWsEvent::StreamLost { reason, .. } => panic!("lost: {reason}"),
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(
        ids,
        vec![1, 2],
        "the unanswered request is retried with a new id"
    );
    client.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn flexible_u64_fields_and_empty_or_alt_order_deltas_do_not_drop_stream() {
    let mut tracker = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, mut rx) = mpsc::channel(16);
    let cfg = test_cfg();

    // 1. Empty delta object `{ "isSnapshot": false }` does not trigger parse error.
    let empty_delta = json!({
        "type": "channel_data",
        "channel": "orders",
        "contents": { "isSnapshot": false }
    })
    .to_string();
    assert!(matches!(
        frame(&empty_delta, &mut tracker, &mut conn, &tx).await,
        FrameAction::None
    ));
    assert!(rx.try_recv().is_err());

    // 2. String-encoded timestamps/sequences and `orderUpdates` array decode cleanly.
    let alt_orders = json!({
        "type": "channel_data",
        "channel": "orders",
        "contents": {
            "orderUpdates": [{
                "orderId": "ord-s1",
                "clientId": "c-s1",
                "marketId": 16,
                "side": "BUY",
                "status": "OPEN",
                "price": "691.91",
                "originalSize": "0.02",
                "remainingSize": "0.02",
                "createdAt": "1796701714695106",
                "updatedAt": "1796701714695107",
                "sequenceNumber": "101"
            }]
        }
    })
    .to_string();
    assert!(matches!(
        handle_private_frame(&alt_orders, &cfg, &mut tracker, &mut conn, &tx)
            .await
            .unwrap(),
        FrameAction::None
    ));
    let Some(PrivateWsEvent::OrderUpdates { orders, .. }) = rx.try_recv().ok() else {
        panic!("expected OrderUpdates event");
    };
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].sequence_number, Some(101));
    assert_eq!(orders[0].created_at, Some(1_796_701_714_695_106));

    // 3. String-encoded createdAt / sequenceNumber in `userFills` delta decodes cleanly.
    let str_fill = json!({
        "type": "channel_data",
        "channel": "userFills",
        "isSnapshot": false,
        "contents": [{
            "tradeId": "tr-s1",
            "orderId": open_row("ord-s1", 101)["orderId"],
            "marketId": 16,
            "side": "BUY",
            "size": "0.02",
            "price": "691.91",
            "fee": "0",
            "role": "MAKER",
            "createdAt": "1796701714700000",
            "sequenceNumber": "102"
        }]
    })
    .to_string();
    assert!(matches!(
        handle_private_frame(&str_fill, &cfg, &mut tracker, &mut conn, &tx)
            .await
            .unwrap(),
        FrameAction::None
    ));
    let Some(PrivateWsEvent::FillUpdates { fills, .. }) = rx.try_recv().ok() else {
        panic!("expected FillUpdates event");
    };
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].created_at, 1_796_701_714_700_000);
    assert_eq!(fills[0].sequence_number, Some(102));
}

#[tokio::test]
async fn account_channel_activity_delta_placed_is_ignored_without_stream_lost() {
    let mut tracker = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, mut rx) = mpsc::channel(16);
    let cfg = test_cfg();

    let snap_init = json!({
        "type": "subscribed",
        "channel": "account",
        "id": ADDR,
        "accountIndex": 0,
        "contents": {
            "isSnapshot": true,
            "address": ADDR,
            "accountIndex": 0,
            "lastSequenceId": 1058,
            "netQuoteBalance": "99.591039824",
            "freeCollateral": "99.591039824",
            "accountEquity": "99.591039824",
            "netDeposits": "100",
            "positions": {}
        }
    })
    .to_string();
    assert!(matches!(
        frame(&snap_init, &mut tracker, &mut conn, &tx).await,
        FrameAction::None
    ));
    assert!(matches!(
        rx.try_recv().ok(),
        Some(PrivateWsEvent::AccountSnapshot(_))
    ));

    // Live order activity delta on `account` omits `isSnapshot`, `accountEquity`, `freeCollateral`.
    let activity_delta = json!({
        "type": "channel_data",
        "channel": "account",
        "id": ADDR,
        "accountIndex": 0,
        "contents": {
            "type": "PLACED",
            "id": "7a44b16dabc744b5",
            "clientId": "a-0003-000000000f0a",
            "marketDisplayName": "MU-USD",
            "marketId": 16,
            "side": "BUY",
            "price": "688.35",
            "originalSize": "0.02",
            "remainingSize": "0.02",
            "timeInForce": "ALO",
            "goodTilTime": "1800159311692927",
            "sequenceNumber": 1059,
            "orderState": "OPEN",
            "netQuoteBalance": "99.591039824",
            "reduceOnly": false
        }
    })
    .to_string();
    assert!(matches!(
        frame(&activity_delta, &mut tracker, &mut conn, &tx).await,
        FrameAction::None
    ));
    assert!(rx.try_recv().is_err());

    // Subsequent 5s snapshot at `1058` then `1059` must succeed without false regression.
    for seq in [1058_u64, 1059_u64] {
        let periodic = json!({
            "type": "channel_data",
            "channel": "account",
            "id": ADDR,
            "accountIndex": 0,
            "contents": {
                "isSnapshot": true,
                "address": ADDR,
                "accountIndex": 0,
                "lastSequenceId": seq,
                "netQuoteBalance": "99.591039824",
                "freeCollateral": "99.591039824",
                "accountEquity": "99.591039824",
                "positions": {}
            }
        })
        .to_string();
        assert!(matches!(
            frame(&periodic, &mut tracker, &mut conn, &tx).await,
            FrameAction::None
        ));
        assert!(matches!(
            rx.try_recv().ok(),
            Some(PrivateWsEvent::AccountSnapshot(_))
        ));
    }

    // Malformed `isSnapshot: true` missing `accountEquity` still errors.
    let bad_snap = json!({
        "type": "channel_data",
        "channel": "account",
        "contents": {
            "isSnapshot": true,
            "address": ADDR,
            "accountIndex": 0,
            "netQuoteBalance": "99.5"
        }
    })
    .to_string();
    assert!(
        handle_private_frame(&bad_snap, &cfg, &mut tracker, &mut conn, &tx)
            .await
            .is_err()
    );

    // Non-snapshot `account` delta with mismatched `accountIndex` still errors fail-closed.
    let wrong_acct_delta = json!({
        "type": "channel_data",
        "channel": "account",
        "id": ADDR,
        "accountIndex": 1,
        "contents": {
            "type": "PLACED",
            "orderState": "OPEN",
            "netQuoteBalance": "99.5"
        }
    })
    .to_string();
    assert!(
        handle_private_frame(&wrong_acct_delta, &cfg, &mut tracker, &mut conn, &tx)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn user_fills_subscribed_ack_without_trade_id_is_accepted_and_malformed_fills_fail_closed() {
    let cfg = test_cfg();
    for raw in [
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "id": ADDR,
            "accountIndex": 0
        }),
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "id": ADDR,
            "accountIndex": 0,
            "contents": {"isSnapshot": false}
        }),
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "id": ADDR,
            "accountIndex": 0,
            "contents": {}
        }),
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "id": ADDR,
            "accountIndex": 0,
            "contents": {"fills": null}
        }),
    ] {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(8);
        let action = handle_private_frame(&raw.to_string(), &cfg, &mut tracker, &mut conn, &tx)
            .await
            .expect("empty userFills subscribed ack must succeed");
        assert!(matches!(action, FrameAction::None));
        let ev = rx.try_recv().expect("expected FillsSnapshot event");
        assert!(
            matches!(ev, PrivateWsEvent::FillsSnapshot { ref fills, .. } if fills.is_empty()),
            "expected empty FillsSnapshot, got {ev:?}"
        );
    }

    for malformed in [
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "contents": {"orderId": "o1", "size": "1"}
        }),
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "contents": {"fills": [{"orderId": "o1"}]}
        }),
        json!({
            "type": "subscribed",
            "channel": "userFills",
            "contents": {"fills": "bad"}
        }),
        json!({
            "type": "channel_data",
            "channel": "userFills",
            "contents": {}
        }),
    ] {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, _rx) = mpsc::channel(8);
        assert!(
            handle_private_frame(&malformed.to_string(), &cfg, &mut tracker, &mut conn, &tx)
                .await
                .is_err(),
            "malformed userFills frame must fail closed: {malformed}"
        );
    }
}

#[test]
fn effective_stale_timeout_defaults_to_three_pings_and_spawn_validates_bounds() {
    let mut cfg = test_cfg();
    assert_eq!(cfg.ping_interval, Duration::from_secs(15));
    assert_eq!(cfg.stale_timeout, None);
    assert_eq!(cfg.effective_stale_timeout(), Duration::from_secs(45));

    cfg.ping_interval = Duration::ZERO;
    assert!(ArcusPrivateWs::spawn(cfg.clone()).is_err());

    cfg.ping_interval = Duration::from_secs(10);
    cfg.stale_timeout = Some(Duration::from_secs(10));
    assert!(ArcusPrivateWs::spawn(cfg.clone()).is_err());

    cfg.ping_interval = Duration::from_millis(1);
    cfg.stale_timeout = Some(Duration::from_millis(4));
    assert!(ArcusPrivateWs::spawn(cfg).is_err());
}

#[tokio::test]
async fn get_orders_reply_with_explicit_null_error_fields_succeeds() {
    let mut tracker = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, mut rx) = mpsc::channel(8);
    conn.track_in_flight(
        7,
        ReconcileOrigin {
            gap: None,
            market: None,
        },
        far_deadline(),
    );
    let reply = json!({
        "method": "orders",
        "id": 7,
        "status": 200,
        "error": null,
        "errorType": null,
        "result": {
            "error": null,
            "errorType": null,
            "openOrders": [],
            "recentClosedOrders": []
        }
    })
    .to_string();
    assert!(matches!(
        frame(&reply, &mut tracker, &mut conn, &tx).await,
        FrameAction::None
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(PrivateWsEvent::OrdersReconciled { id: Some(7), .. })
    ));
}

#[tokio::test]
async fn blackholed_silent_socket_fires_default_stale_timeout_without_close_hang() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        // Hold the accepted WS open without reading pings or sending any frames.
        tokio::time::sleep(Duration::from_secs(10)).await;
    });

    let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
    cfg.channels = vec![PrivateChannel::Orders];
    cfg.auto_reconnect = false;
    cfg.ping_interval = Duration::from_millis(25);
    cfg.stale_timeout = None;
    assert_eq!(cfg.effective_stale_timeout(), Duration::from_millis(75));

    let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
    let mut saw_stale = false;
    let started = Instant::now();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = rx.recv().await {
            if let PrivateWsEvent::StreamLost { reason, .. } = ev
                && reason.contains("stale timeout")
            {
                saw_stale = true;
                break;
            }
        }
    })
    .await;
    assert!(saw_stale, "expected default stale timeout to fire");
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "stale timeout must drop blackholed socket directly without 1s close hang"
    );
    client.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn stalled_handshake_cancels_promptly_on_shutdown() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let Ok((_stream, _)) = listener.accept().await else {
            return;
        };
        // Accept TCP but never send an HTTP 101 Switching Protocols reply.
        tokio::time::sleep(Duration::from_secs(30)).await;
    });

    let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
    cfg.channels = vec![PrivateChannel::Orders];
    cfg.auto_reconnect = true;
    let (client, _rx) = ArcusPrivateWs::spawn(cfg).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(1), client.shutdown())
        .await
        .expect("shutdown must cancel stalled WS connect promptly");
    assert!(started.elapsed() < Duration::from_millis(500));
    server.abort();
}

#[test]
fn zero_dom_classifier_and_error_tags_match_all_arcus_frame_shapes() {
    for keepalive in [
        r#"{"type":"connected"}"#,
        r#"{"type":"pong"}"#,
        r#"{"type":"ping"}"#,
        r#"{"type":"heartbeat"}"#,
        r#"{"type":"unsubscribed","channel":"orders"}"#,
    ] {
        assert_eq!(
            classify_arcus_private_frame(keepalive),
            ArcusPrivateFastClass::Keepalive
        );
    }
    assert_eq!(
        classify_arcus_private_frame(
            r#"{"type":"degraded","channel":"orders","reason":"warming","retryAfterMs":500}"#
        ),
        ArcusPrivateFastClass::Degraded
    );
    assert_eq!(
        classify_arcus_private_frame(
            r#"{"type":"channel_data","channel":"other","contents":{"nested":[1,2,3]}}"#
        ),
        ArcusPrivateFastClass::UnknownChannel
    );
    assert_eq!(
        classify_arcus_private_frame("[]"),
        ArcusPrivateFastClass::NonObject
    );
    assert_eq!(
        classify_arcus_private_frame("{"),
        ArcusPrivateFastClass::Malformed
    );
    // Exact serde_json 128-level container nesting limit must fail closed.
    let deep = format!(
        "{{\"type\":\"pong\",\"x\":{}{}}}",
        "[".repeat(128),
        "]".repeat(128)
    );
    assert_eq!(
        classify_arcus_private_frame(&deep),
        ArcusPrivateFastClass::Malformed
    );
    for stateful in [
        r#"{"type":"channel_data","channel":"orders","contents":[]}"#,
        r#"{"type":"channel_data","channel":"userFills","contents":[]}"#,
        r#"{"type":"channel_data","channel":"positions","contents":[]}"#,
        r#"{"type":"channel_data","channel":"account","contents":{"noActivity":true}}"#,
        r#"{"type":"error","message":"auth failed"}"#,
        r#"{"type":"get","id":7,"data":{"openOrders":[]}}"#,
    ] {
        assert_eq!(
            classify_arcus_private_frame(stateful),
            ArcusPrivateFastClass::Stateful
        );
    }

    assert_eq!(
        parse::extract_error_frame_tags(r#"{"type":"channel_data","channel":"orders"}"#),
        ("channel_data".into(), "orders".into())
    );
    assert_eq!(
        parse::extract_error_frame_tags("123"),
        ("unknown".into(), "none".into())
    );
    assert_eq!(
        parse::extract_error_frame_tags("{bad"),
        ("invalid_json".into(), "unknown".into())
    );
}

#[test]
fn zero_dom_account_snapshot_and_positions_preserve_strict_parity() {
    let with_acct_eq = r#"{"accountEquity":"126.10","equity":"not-a-number","freeCollateral":"100.0","netQuoteBalance":"126.10","lastSequenceId":12}"#;
    let snap = parse::parse_account_snapshot_raw(with_acct_eq, true).unwrap();
    assert_eq!(snap.account_equity, Decimal::new(12610, 2));
    assert_eq!(snap.last_sequence_id, Some(12));

    let with_alias = r#"{"equity":"99.50","freeCollateral":"80.0","netQuoteBalance":"99.50","sequenceNumber":13}"#;
    let snap_alias = parse::parse_account_snapshot_raw(with_alias, false).unwrap();
    assert_eq!(snap_alias.account_equity, Decimal::new(9950, 2));
    assert_eq!(snap_alias.last_sequence_id, Some(13));

    assert!(
        parse::parse_account_snapshot_raw(
            r#"{"accountEquity":null,"equity":"99.50","freeCollateral":"80.0","netQuoteBalance":"99.50"}"#,
            true
        )
        .is_err()
    );

    // Zero-DOM positions parser must match Value-based parser across map, array, and single-object shapes.
    for payload in [
        r#"{"sequenceNumber":40,"positions":{"15":{"marketId":15,"side":"LONG","size":"2.5","entryPrice":"100.0"}}}"#,
        r#"[{"marketId":15,"side":"LONG","size":"2.5","sequenceNumber":41}]"#,
        r#"{"marketId":15,"side":"SHORT","size":"1.25","sequenceNumber":42}"#,
    ] {
        let from_str = parse_positions_from_str(payload).unwrap();
        let val: serde_json::Value = serde_json::from_str(payload).unwrap();
        let from_val = parse_positions(&val).unwrap();
        assert_eq!(from_str, from_val);
    }

    // Duplicate keys (including unicode-escaped alias) and non-canonical market keys must fail closed.
    let dup_escaped = r#"{"\u00315":{"marketId":15,"size":"1"},"15":{"marketId":15,"size":"2"}}"#;
    assert!(parse_positions_from_str(dup_escaped).is_err());
    let non_canonical = r#"{"015":{"marketId":15,"size":"1"}}"#;
    assert!(parse_positions_from_str(non_canonical).is_err());
}

#[tokio::test]
async fn zero_dom_error_message_precedence_and_non_object_parity() {
    let mut tracker = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, _rx) = mpsc::channel(8);

    // Non-string top-level `message` still masks nested `error.message`, matching Value `.get("message").or_else(...)`.
    assert!(matches!(
        frame(
            r#"{"type":"error","message":123,"error":{"message":"inner"}}"#,
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await,
        FrameAction::StreamLost(ref msg) if msg == "private WS error"
    ));
    assert!(matches!(
        frame(
            r#"{"type":"error","error":{"message":"inner error"}}"#,
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await,
        FrameAction::StreamLost(ref msg) if msg == "inner error"
    ));
    assert!(matches!(
        frame("[]", &mut tracker, &mut conn, &tx).await,
        FrameAction::None
    ));
}
