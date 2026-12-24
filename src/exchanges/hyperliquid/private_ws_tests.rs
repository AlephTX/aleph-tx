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
