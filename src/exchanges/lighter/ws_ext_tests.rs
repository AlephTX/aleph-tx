//! Regression tests for WS-first `nonce_init` preservation across 429 rate
//! limits and non-nonce definitive rejections under an active REST WAF latch.

use super::private_ws::LighterPrivateWsEvent;
use super::rest_guard::RestWafCircuitBreaker;
use super::trading::{LighterDomain, LighterTrading, ws_ext::LighterLaneKind};
use super::ws_codec::LighterWsCodec;
use super::ws_session::LighterWsSession;
use crate::exchange::{OrderParams, OrderType, Side};
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn ws_rate_limited_and_non_nonce_reject_preserve_nonce_init_without_rest_resync() {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            let n = http_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 1024];
            let _ = sock.read(&mut buf).await;
            let (status, body) = if n < 2 {
                ("200 OK", r#"{"code":200,"nonce":5}"#)
            } else {
                ("405 Method Not Allowed", "AwsWafIntegration")
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    // WS sequence: [0] 429, [1] 21706 reject, [2] 200 ok (place); [3] 429, [4] 21706, [5] 200 ok (cancel)
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut idx = 0_usize;
        while let Ok((stream, _)) = ws_listener.accept().await {
            let ws = accept_async(stream).await.unwrap();
            let (mut write, mut read) = ws.split();
            while let Some(Ok(Message::Text(txt))) = read.next().await {
                let val: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                let id = val
                    .get("data")
                    .and_then(|d| d.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("1")
                    .to_owned();
                let step = idx % 3;
                idx += 1;
                let data = match step {
                    0 => json!({"id": id, "code": 429, "message": "rate limit"}),
                    1 => json!({"id": id, "code": 21706, "message": "post-only cross"}),
                    _ => json!({"id": id, "code": 200, "tx_hash": format!("0xok{idx}")}),
                };
                let reply = json!({"type": "jsonapi/sendtx", "data": data});
                let _ = write.send(Message::Text(reply.to_string().into())).await;
            }
        }
    });

    let exec_cfg = WsExecutionConfig::new(format!("ws://{ws_addr}"));
    let (exec_ws, exec_rx) = WsExecutionTransport::spawn(exec_cfg, LighterWsCodec::new()).unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(16);
    let breaker = RestWafCircuitBreaker::new();
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_rx,
        Arc::clone(&breaker),
    );
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let _ = session.drain_events(1_000);

    let trading = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        4,
        Some(5),
        Some(6),
    );
    let _ = trading
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Taker, Some(&mut session), 1_000)
        .await
        .unwrap();
    let _ = trading
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut session), 1_000)
        .await
        .unwrap();
    let seeded_hits = http_hits.load(Ordering::SeqCst);
    assert_eq!(seeded_hits, 2);
    assert!(session.high_water_nonce(6).is_none());
    breaker.trip("HTTP 405 WAF", 1_010);

    let ioc = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    assert!(
        trading
            .place_order_ws_preferred(ioc.clone(), Some(&mut session), 1_020, |_| Ok(()))
            .await
            .is_err()
    );
    assert!(
        trading
            .place_order_ws_preferred(ioc.clone(), Some(&mut session), 1_030, |_| Ok(()))
            .await
            .is_err()
    );
    assert!(
        trading
            .place_order_ws_preferred(ioc, Some(&mut session), 1_040, |_| Ok(()))
            .await
            .is_ok()
    );

    assert!(
        trading
            .cancel_order_ws_preferred(77, Some(&mut session), 1_050)
            .await
            .is_err()
    );
    assert!(
        trading
            .cancel_order_ws_preferred(77, Some(&mut session), 1_060)
            .await
            .is_err()
    );
    assert!(
        trading
            .cancel_order_ws_preferred(77, Some(&mut session), 1_070)
            .await
            .is_ok()
    );
    assert_eq!(http_hits.load(Ordering::SeqCst), seeded_hits);
}
