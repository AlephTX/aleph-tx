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
