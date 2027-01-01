use super::tests::{SYNTH_USER, ack_subscriptions, fast_backoff, next_event};
use super::*;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;

#[test]
fn subscribe_frames_match_official_schema_and_45s_default_idle_ping() {
    let cfg = HyperliquidPrivateWsConfig::for_network(Network::Mainnet, SYNTH_USER).unwrap();
    assert_eq!(cfg.endpoint_url, "wss://api.hyperliquid.xyz/ws");
    assert_eq!(cfg.ping_interval, Duration::from_secs(45));
    assert_eq!(cfg.user, SYNTH_USER.to_ascii_lowercase());

    let subs = build_subscribe_messages(&cfg).unwrap();
    assert_eq!(subs.len(), 2);
    let sub0: serde_json::Value = serde_json::from_str(&subs[0]).unwrap();
    assert_eq!(
        sub0,
        json!({
            "method": "subscribe",
            "subscription": {
                "type": "orderUpdates",
                "user": SYNTH_USER.to_ascii_lowercase()
            }
        })
    );
    let sub1: serde_json::Value = serde_json::from_str(&subs[1]).unwrap();
    assert_eq!(
        sub1,
        json!({
            "method": "subscribe",
            "subscription": {
                "type": "userFills",
                "user": SYNTH_USER.to_ascii_lowercase(),
                "aggregateByTime": false
            }
        })
    );
}

#[tokio::test]
async fn dropped_event_receiver_stops_worker_without_reconnecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
    cfg.reconnect_backoff = fast_backoff();
    let (client, rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

    let (stream, _) = listener.accept().await.unwrap();
    let mut ws = accept_async(stream).await.unwrap();
    ack_subscriptions(&mut ws, 2).await;
    drop(rx);

    // The worker closes the socket instead of waiting for the next frame.
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "worker kept the socket open");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "worker reconnected for a dropped receiver"
    );
    assert_eq!(client.metrics().connection_epoch.load(Ordering::Relaxed), 1);
    tokio::time::timeout(Duration::from_secs(1), client.shutdown())
        .await
        .unwrap();
}

#[tokio::test]
async fn reconnect_backoff_sleep_observes_shutdown() {
    // Bind and release a port so the connect is refused.
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
    cfg.reconnect_backoff = ReconnectBackoff::with_limits(
        Duration::from_secs(30),
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();
    assert!(matches!(
        next_event(&mut rx).await,
        HyperliquidPrivateWsEvent::StreamLost {
            connection_epoch: 1,
            ..
        }
    ));
    // The worker is now in a >= 15 s backoff sleep; shutdown must not wait for it.
    tokio::time::timeout(Duration::from_secs(1), client.shutdown())
        .await
        .expect("shutdown blocked by reconnect backoff");
}

#[tokio::test]
async fn zero_write_timeout_is_rejected() {
    let mut cfg = HyperliquidPrivateWsConfig::new("ws://127.0.0.1:1", SYNTH_USER).unwrap();
    cfg.write_timeout = Duration::ZERO;
    assert!(HyperliquidPrivateWs::spawn(cfg).is_err());
}

#[test]
fn zero_dom_classifier_covers_acks_keepalives_and_depth_limit() {
    let cfg = HyperliquidPrivateWsConfig::new("ws://127.0.0.1:1", SYNTH_USER).unwrap();
    assert_eq!(
        classify_hyperliquid_private_frame(r#"{"channel":"pong"}"#, &cfg),
        HyperliquidPrivateFastClass::Keepalive
    );
    let ack_orders = json!({
        "channel": "subscriptionResponse",
        "data": {
            "method": "subscribe",
            "subscription": { "type": "orderUpdates", "user": SYNTH_USER }
        }
    })
    .to_string();
    assert_eq!(
        classify_hyperliquid_private_frame(&ack_orders, &cfg),
        HyperliquidPrivateFastClass::SubscriptionAck(HyperliquidPrivateChannel::OrderUpdates)
    );
    let ack_unsub = json!({
        "channel": "subscriptionResponse",
        "data": {
            "method": "unsubscribe",
            "subscription": { "type": "userFills", "user": SYNTH_USER }
        }
    })
    .to_string();
    assert_eq!(
        classify_hyperliquid_private_frame(&ack_unsub, &cfg),
        HyperliquidPrivateFastClass::Keepalive
    );
    assert_eq!(
        classify_hyperliquid_private_frame(r#"{"channel":"orderUpdates","data":[]}"#, &cfg),
        HyperliquidPrivateFastClass::Stateful
    );
    assert_eq!(
        classify_hyperliquid_private_frame("42", &cfg),
        HyperliquidPrivateFastClass::NonObject
    );
    assert_eq!(
        classify_hyperliquid_private_frame("{bad", &cfg),
        HyperliquidPrivateFastClass::Malformed
    );
    let deep = format!(
        "{{\"channel\":\"pong\",\"x\":{}{}}}",
        "[".repeat(128),
        "]".repeat(128)
    );
    assert_eq!(
        classify_hyperliquid_private_frame(&deep, &cfg),
        HyperliquidPrivateFastClass::Malformed
    );
}

#[tokio::test]
async fn zero_dom_handler_parses_object_shapes_errors_and_user_mismatch() {
    let cfg = HyperliquidPrivateWsConfig::new("ws://127.0.0.1:1", SYNTH_USER).unwrap();
    let metrics = HyperliquidPrivateWsMetrics::default();
    let mut fills_seen = FillDedup::new(8);
    let (tx, mut rx) = mpsc::channel(8);

    // Object-form orderUpdates with nested isSnapshot.
    let obj_orders = json!({
        "channel": "orderUpdates",
        "data": {
            "isSnapshot": true,
            "orders": [{
                "order": {
                    "coin": "BTC", "side": "B", "limitPx": "95000", "sz": "0.5",
                    "oid": 77, "timestamp": 1700000001000_u64
                },
                "status": "open",
                "statusTimestamp": 1700000001001_u64
            }]
        }
    })
    .to_string();
    assert_eq!(
        handle_private_frame(&obj_orders, 1, &cfg, &tx, &mut fills_seen, &metrics)
            .await
            .unwrap(),
        FrameEffect::Continue
    );
    match rx.try_recv().unwrap() {
        HyperliquidPrivateWsEvent::OrderUpdate {
            is_snapshot,
            orders,
            ..
        } => {
            assert!(is_snapshot);
            assert_eq!(orders.len(), 1);
            assert_eq!(orders[0].order.oid, 77);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // Error object & string forms.
    assert_eq!(
        handle_private_frame(
            r#"{"channel":"error","data":{"message":"rate limit"}}"#,
            1,
            &cfg,
            &tx,
            &mut fills_seen,
            &metrics
        )
        .await
        .unwrap(),
        FrameEffect::Lost("rate limit".to_owned())
    );
    assert_eq!(
        handle_private_frame(
            r#"{"channel":"error","data":"plain error"}"#,
            1,
            &cfg,
            &tx,
            &mut fills_seen,
            &metrics
        )
        .await
        .unwrap(),
        FrameEffect::Lost("plain error".to_owned())
    );
    // Foreign user in userFills payload must fail closed.
    let wrong_user = json!({
        "channel": "userFills",
        "data": {
            "user": "0x2222222222222222222222222222222222222222",
            "fills": []
        }
    })
    .to_string();
    assert!(
        handle_private_frame(&wrong_user, 1, &cfg, &tx, &mut fills_seen, &metrics)
            .await
            .is_err()
    );
    // Non-object valid JSON is ignored, malformed JSON fails closed.
    assert_eq!(
        handle_private_frame("[]", 1, &cfg, &tx, &mut fills_seen, &metrics)
            .await
            .unwrap(),
        FrameEffect::Continue
    );
    assert!(
        handle_private_frame("{bad", 1, &cfg, &tx, &mut fills_seen, &metrics)
            .await
            .is_err()
    );
}

#[test]
fn fill_dedup_fifo_rollover_remains_bounded_with_doubled_capacity() {
    let mut dedup = FillDedup::new(16);
    for i in 1_u64..=128 {
        let fill: UserFill = serde_json::from_value(json!({
            "coin": "BTC", "px": "95000", "sz": "0.1", "side": "B",
            "time": 1700000000000_u64 + i, "oid": i, "tid": i,
            "crossed": false, "fee": "0.01", "feeToken": "USDC"
        }))
        .unwrap();
        assert_eq!(dedup.insert(&fill), FillObservation::New);
        assert_eq!(dedup.insert(&fill), FillObservation::Duplicate);
    }
    assert_eq!(dedup.len(), 16);
}
