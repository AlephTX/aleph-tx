use super::tests::{TestPrivateServer, ack_subset, recv_json};
use super::*;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// A channel that never acks must not block forever: the connection is lost after
/// `subscription_timeout` without signalling readiness.
#[tokio::test]
async fn missing_ack_never_signals_readiness_and_times_out() {
    let server = TestPrivateServer::start(|_idx, ws| {
        ack_subset(ws, 3, &["account_all_orders", "account_all_positions"])
    })
    .await;
    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
    cfg.auto_reconnect = false;
    cfg.subscription_timeout = Duration::from_millis(150);
    cfg.ping_interval = Duration::from_secs(60);
    let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
    loop {
        match rx.recv().await.unwrap() {
            LighterPrivateWsEvent::Connected { .. } => {
                panic!("readiness signalled without the account_all_trades ack")
            }
            LighterPrivateWsEvent::StreamLost {
                reason,
                connection_epoch,
                ..
            } => {
                assert_eq!(connection_epoch, 1);
                assert!(reason.contains("subscription ack timeout"), "{reason}");
                break;
            }
            _ => {}
        }
    }
    client.shutdown().await;
}

/// Review repro (nit): with `biased` polling of the socket first, a peer that floods
/// frames starved shutdown. Shutdown is now polled first.
#[tokio::test]
async fn shutdown_is_not_starved_by_a_frame_flood() {
    let server = TestPrivateServer::start(|_idx, mut ws| async move {
        for _ in 0..3 {
            let _ = recv_json(&mut ws).await;
        }
        loop {
            if ws
                .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    })
    .await;
    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
    cfg.auto_reconnect = false;
    let (client, _rx) = LighterPrivateWs::spawn(cfg).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(3), client.shutdown())
        .await
        .expect("shutdown starved by inbound frames");
}

/// A half-open peer that never answers the close handshake cannot stall shutdown
/// beyond [`CLOSE_TIMEOUT`].
#[tokio::test(start_paused = true)]
async fn close_is_bounded_on_a_peer_that_never_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        // Hold the socket without reading, so the close frame is never answered.
        tokio::time::sleep(Duration::from_secs(3_600)).await;
        drop(ws);
    });
    let (mut ws, _) = connect_async_with_config(format!("ws://{addr}"), None, true)
        .await
        .unwrap();
    let started = Instant::now();
    close_quietly(&mut ws).await;
    assert!(started.elapsed() <= CLOSE_TIMEOUT + Duration::from_millis(10));
    srv.abort();
}

#[tokio::test]
async fn account_market_zero_placeholder_position_normalizes_to_channel_market() {
    let server = TestPrivateServer::start(|_idx, mut ws| async move {
        for _ in 0..4 {
            let _ = recv_json(&mut ws).await;
        }
        for frame in [
            json!({"type": "subscribed/account_all_orders", "channel": "account_all_orders:42", "orders": {}}),
            json!({"type": "subscribed/account_all_trades", "channel": "account_all_trades:42", "trades": {}}),
            json!({"type": "subscribed/account_all_positions", "channel": "account_all_positions:42", "positions": {}, "transaction_time": 2000}),
            json!({
                "type": "subscribed/account_market",
                "channel": "account_market:164:42",
                "account": 42,
                "transaction_time": 2000,
                "orders": [],
                "trades": [],
                "position": {
                    "market_id": 0,
                    "symbol": "",
                    "sign": 0,
                    "position": "0",
                    "avg_entry_price": "",
                    "position_value": "",
                    "unrealized_pnl": "",
                    "realized_pnl": "",
                    "liquidation_price": ""
                }
            }),
        ] {
            let _ = ws.send(Message::Text(frame.to_string().into())).await;
        }
        let _ = recv_json(&mut ws).await;
    })
    .await;

    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::for_market(LighterDomain::CoreMainnet, 42, 164, auth)
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
    cfg.auto_reconnect = false;
    let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();

    let mut saw_connected = false;
    let mut saw_market_pos = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for Connected")
    {
        match ev {
            LighterPrivateWsEvent::Positions {
                channel, positions, ..
            } if channel == "account_market/164/42" => {
                assert_eq!(positions.len(), 1);
                assert_eq!(positions[0].market_id, 164);
                assert!(positions[0].signed_position.is_zero());
                saw_market_pos = true;
            }
            LighterPrivateWsEvent::Connected { .. } => {
                saw_connected = true;
                break;
            }
            LighterPrivateWsEvent::StreamLost { reason, .. } => {
                panic!("unexpected StreamLost on zero placeholder: {reason}");
            }
            _ => {}
        }
    }
    assert!(saw_connected && saw_market_pos);
    client.shutdown().await;
}

#[tokio::test]
async fn account_market_nonzero_foreign_market_position_still_fails_closed() {
    let server = TestPrivateServer::start(|_idx, mut ws| async move {
        for _ in 0..4 {
            let _ = recv_json(&mut ws).await;
        }
        for frame in [
            json!({"type": "subscribed/account_all_orders", "channel": "account_all_orders:42", "orders": {}}),
            json!({"type": "subscribed/account_all_trades", "channel": "account_all_trades:42", "trades": {}}),
            json!({"type": "subscribed/account_all_positions", "channel": "account_all_positions:42", "positions": {}, "transaction_time": 2000}),
            json!({
                "type": "subscribed/account_market",
                "channel": "account_market:164:42",
                "account": 42,
                "transaction_time": 2000,
                "orders": [],
                "trades": [],
                "position": {
                    "market_id": 0,
                    "symbol": "ETH",
                    "sign": 1,
                    "position": "0.1"
                }
            }),
        ] {
            let _ = ws.send(Message::Text(frame.to_string().into())).await;
        }
        let _ = recv_json(&mut ws).await;
    })
    .await;

    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::for_market(LighterDomain::CoreMainnet, 42, 164, auth)
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
    cfg.auto_reconnect = false;
    let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();

    loop {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for StreamLost")
            .unwrap()
        {
            LighterPrivateWsEvent::Connected { .. } => {
                panic!("foreign market position unexpectedly passed")
            }
            LighterPrivateWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("market 0"), "{reason}");
                break;
            }
            _ => {}
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn zero_connect_or_write_timeout_is_rejected() {
    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth.clone())
        .unwrap()
        .with_endpoint_url("ws://127.0.0.1:1")
        .unwrap();
    cfg.connect_timeout = Duration::ZERO;
    assert!(LighterPrivateWs::spawn(cfg).is_err());

    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
        .unwrap()
        .with_endpoint_url("ws://127.0.0.1:1")
        .unwrap();
    cfg.write_timeout = Duration::ZERO;
    assert!(LighterPrivateWs::spawn(cfg).is_err());
}

/// A blackholed peer that accepts TCP but never finishes the WS handshake must
/// fail closed within `connect_timeout` instead of hanging indefinitely.
#[tokio::test]
async fn connect_timeout_bounds_stalled_handshake_and_emits_stream_lost() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(tokio::sync::Notify::new());
    let accepted_srv = Arc::clone(&accepted);
    let srv = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        accepted_srv.notify_one();
        // Hold the TCP socket open without answering the HTTP Upgrade request.
        std::future::pending::<()>().await;
    });

    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
        .unwrap()
        .with_endpoint_url(&format!("ws://{addr}"))
        .unwrap();
    cfg.auto_reconnect = false;
    cfg.connect_timeout = Duration::from_millis(150);
    let started = Instant::now();
    let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();

    tokio::time::timeout(Duration::from_secs(2), accepted.notified())
        .await
        .expect("server never accepted TCP connection");

    loop {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("connect_timeout failed to bound stalled handshake")
            .unwrap()
        {
            LighterPrivateWsEvent::Connected { .. } => {
                panic!("stalled handshake unexpectedly connected")
            }
            LighterPrivateWsEvent::StreamLost {
                reason,
                connection_epoch,
                ..
            } => {
                assert_eq!(connection_epoch, 1);
                assert!(reason.contains("WS connect timed out"), "{reason}");
                assert!(started.elapsed() < Duration::from_secs(2));
                break;
            }
            _ => {}
        }
    }
    client.shutdown().await;
    srv.abort();
}

#[tokio::test]
async fn first_connection_signals_readiness_only_after_every_subscription_ack() {
    let server = TestPrivateServer::start(|_idx, ws| {
        ack_subset(
            ws,
            3,
            &[
                "account_all_orders",
                "account_all_trades",
                "account_all_positions",
            ],
        )
    })
    .await;
    let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
    let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
    cfg.auto_reconnect = false;
    let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
    let mut before = Vec::new();
    let epoch = loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            LighterPrivateWsEvent::Connected {
                connection_epoch, ..
            } => break connection_epoch,
            LighterPrivateWsEvent::StreamLost { reason, .. } => panic!("lost: {reason}"),
            other => before.push(other),
        }
    };
    assert_eq!(epoch, 1);
    // The live update and the orders/positions snapshots all preceded readiness.
    assert!(before.iter().any(|e| matches!(
        e,
        LighterPrivateWsEvent::Orders {
            is_snapshot: false,
            ..
        }
    )));
    assert!(before.iter().any(|e| matches!(
        e,
        LighterPrivateWsEvent::Positions {
            is_snapshot: true,
            ..
        }
    )));
    client.shutdown().await;
}
