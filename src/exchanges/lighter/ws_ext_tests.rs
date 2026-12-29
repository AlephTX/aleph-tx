//! Regression tests for WS-first `nonce_init` preservation across 429 rate
//! limits and non-nonce definitive rejections under an active REST WAF latch.

use super::private_ws::LighterPrivateWsEvent;
use super::rest_guard::RestWafCircuitBreaker;
use super::trading::{LighterDomain, LighterTrading, ws_ext::LighterLaneKind};
use super::ws_codec::LighterWsCodec;
use super::ws_session::LighterWsSession;
use crate::exchange::{OrderParams, OrderType, Side};
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use aleph_domain::{LatencyStage, LatencyTrace};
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
    assert!(
        session
            .wait_until_ready(std::time::Duration::from_secs(2))
            .await
            .unwrap()
    );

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

#[tokio::test]
async fn cancel_order_uses_ws_even_when_other_lane_is_reconciling_and_waf_tripped() {
    use super::ws_session::LaneNonceState;

    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            http_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":200,"nonce":5}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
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
                let reply = json!({"type": "jsonapi/sendtx", "data": {"id": id, "code": 200, "tx_hash": "0xcancelok"}});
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
    assert!(
        session
            .wait_until_ready(std::time::Duration::from_secs(2))
            .await
            .unwrap()
    );

    let trading = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        4,
        Some(5),
        Some(6),
    );
    let _ = trading
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut session), 1_000)
        .await
        .unwrap();
    let seeded_hits = http_hits.load(Ordering::SeqCst);
    assert_eq!(seeded_hits, 1);

    session.mark_lane_ambiguous(6, 5, 1_010);
    assert!(!session.is_ws_ready());
    assert!(matches!(
        session.lane_state(6),
        LaneNonceState::Reconciling { .. }
    ));
    breaker.trip("HTTP 405 WAF", 1_015);

    assert!(
        trading
            .cancel_order_ws_preferred(77, Some(&mut session), 1_020)
            .await
            .is_ok()
    );
    assert_eq!(http_hits.load(Ordering::SeqCst), seeded_hits);
}

#[tokio::test]
async fn pre_send_failures_do_not_poison_nonce_watchdog() {
    use super::trading::pre_send::PlaceOrderPreSendError;

    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            http_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":200,"nonce":5}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    // Part A: No exec_ws + tripped WAF breaker fails PreSubmit before on_signed / watchdog.
    let (_tx_unused, exec_rx_none) = WsExecutionTransport::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (_priv_tx_none, priv_rx_none) = mpsc::channel(8);
    let breaker_none = RestWafCircuitBreaker::new();
    let mut session_none = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx_none,
        None,
        exec_rx_none,
        Arc::clone(&breaker_none),
    );
    let trading_a = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        4,
        Some(5),
        Some(6),
    );
    let _ = trading_a
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Taker, Some(&mut session_none), 1_000)
        .await
        .unwrap();
    let _ = trading_a
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut session_none), 1_000)
        .await
        .unwrap();
    let hits_before_waf = http_hits.load(Ordering::SeqCst);
    assert_eq!(hits_before_waf, 2);
    breaker_none.trip("HTTP 405 WAF", 1_005);

    let signed_calls = Arc::new(AtomicUsize::new(0));
    let signed_calls_ref = Arc::clone(&signed_calls);
    let order_a = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    let mut waf_trace = LatencyTrace::new();
    let res_a = trading_a
        .place_order_ws_preferred_traced(
            order_a,
            Some(&mut session_none),
            1_010,
            |_| {
                signed_calls_ref.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            Some(&mut waf_trace),
        )
        .await;
    assert_eq!(waf_trace, LatencyTrace::new());
    assert!(matches!(res_a, Err(PlaceOrderPreSendError::PreSubmit(_))));
    assert_eq!(signed_calls.load(Ordering::SeqCst), 0);
    assert!(
        trading_a
            .cancel_order_ws_preferred(77, Some(&mut session_none), 1_015)
            .await
            .is_err()
    );
    assert_eq!(http_hits.load(Ordering::SeqCst), hits_before_waf);

    // Part B: Failing on_signed after signing must release nonce from watchdog so next order at same nonce succeeds.
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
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
                let reply = json!({"type": "jsonapi/sendtx", "data": {"id": id, "code": 200, "tx_hash": "0xreusednonceok"}});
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
    assert!(
        session
            .wait_until_ready(std::time::Duration::from_secs(2))
            .await
            .unwrap()
    );

    let trading_b = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        4,
        Some(5),
        Some(6),
    );
    let _ = trading_b
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Taker, Some(&mut session), 1_000)
        .await
        .unwrap();

    let order_fail_hook = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    let mut trace = LatencyTrace::new();
    let hook_err = trading_b
        .place_order_ws_preferred_traced(
            order_fail_hook,
            Some(&mut session),
            1_020,
            |_| anyhow::bail!("simulated WAL persistence failure"),
            Some(&mut trace),
        )
        .await;
    assert!(matches!(
        hook_err,
        Err(PlaceOrderPreSendError::PreSubmit(_))
    ));

    assert!(trace.get(LatencyStage::Signed) > 0);
    assert_eq!(trace.get(LatencyStage::WireSent), 0);
    assert_eq!(trace.get(LatencyStage::VenueAck), 0);

    let order_retry = OrderParams {
        size: 0.1,
        price: 131.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    assert!(
        trading_b
            .place_order_ws_preferred_traced(
                order_retry,
                Some(&mut session),
                1_030,
                |_| Ok(()),
                Some(&mut trace)
            )
            .await
            .is_ok()
    );
    assert!(trace.get(LatencyStage::WireSent) >= trace.get(LatencyStage::Signed));
    assert!(trace.get(LatencyStage::VenueAck) >= trace.get(LatencyStage::WireSent));
}

#[tokio::test]
async fn w6_4_ws_high_water_nonce_regression_falls_back_to_rest_next_nonce() {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            http_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"code":200,"nonce":11}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_exec_tx, exec_rx) = mpsc::channel(4);
    let (priv_tx, priv_rx) = mpsc::channel(8);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        None,
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    let stale_ord: super::private_ws::LighterWsOrder = serde_json::from_str(
        r#"{"order_index":1,"client_order_index":1,"market_index":110,"initial_base_amount":"1","price":"100","remaining_base_amount":"1","is_ask":false,"status":"open","api_key_index":4,"nonce":5}"#,
    ).unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".into(),
            is_snapshot: true,
            orders: vec![stale_ord],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(1_000);

    let trading =
        LighterTrading::mock_multi_lane_test_client(&format!("http://{addr}"), 110, 4, None, None);
    trading.mark_lane_committed_for_test(LighterLaneKind::Maker, 10);
    let nonce = trading
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Maker, Some(&mut session), 1_010)
        .await
        .expect("stale WS high-water must fall back to REST nextNonce");
    assert_eq!(nonce, 11);
    assert_eq!(http_hits.load(Ordering::SeqCst), 1);
    session.mark_lane_ambiguous(4, 5, 1_011);
    let recovered = trading
        .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Maker, Some(&mut session), 1_012)
        .await
        .expect("a stale WS watermark must also fall back for a reconciling lane");
    assert_eq!(recovered, 11);
    assert_eq!(http_hits.load(Ordering::SeqCst), 2);
    assert!(!session.any_lane_reconciling());
}

#[tokio::test]
async fn w6_5_typed_21104_reject_without_text_clears_nonce_init_and_resyncs() {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            let n = http_hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let (status, body) = match n {
                0 => ("503 Service Unavailable", "{}"),
                1 | 2 => ("200 OK", r#"{"code":200,"nonce":5}"#),
                _ => ("200 OK", r#"{"code":200,"nonce":3}"#),
            };
            // This fixture serves exactly one response per accepted socket.
            // Do not let the client pool it while the peer is closing.
            let resp = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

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
                idx += 1;
                assert_eq!(val["data"]["tx_info"]["Nonce"], [5, 3, 4][idx - 1]);
                // Attempt 1 returns typed code=21104 WITHOUT "21104"/"invalid nonce" in message.
                let data = if idx == 1 || idx == 3 {
                    json!({"id": id, "code": 21104, "message": "bad tx"})
                } else {
                    json!({"id": id, "code": 200, "tx_hash": "0xresynced"})
                };
                let _ = write
                    .send(Message::Text(
                        json!({"type": "jsonapi/sendtx", "data": data})
                            .to_string()
                            .into(),
                    ))
                    .await;
            }
        }
    });

    let (exec_ws, exec_rx) = WsExecutionTransport::spawn(
        WsExecutionConfig::new(format!("ws://{ws_addr}")),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(8);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    let order_with_nonce = |nonce| {
        serde_json::from_value(json!({
            "order_index":1, "client_order_index":1, "market_index":110,
            "initial_base_amount":"1", "price":"100", "remaining_base_amount":"1",
            "is_ask":false, "status":"open", "api_key_index":4, "nonce":nonce
        }))
        .unwrap()
    };
    for ev in [
        LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".into(),
            is_snapshot: true,
            orders: vec![order_with_nonce(4)],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".into(),
            is_snapshot: true,
            positions: vec![],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        },
    ] {
        priv_tx.send(ev).await.unwrap();
    }
    assert!(
        session
            .wait_until_ready(std::time::Duration::from_secs(2))
            .await
            .unwrap()
    );

    let trading = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        4,
        None,
        None,
    );
    let ioc = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    assert!(
        trading
            .place_order_ws_preferred(ioc.clone(), Some(&mut session), 1_010, |_| Ok(()))
            .await
            .is_err()
    );
    // No independent nonce read was needed before the typed rejection of candidate 5.
    assert_eq!(http_hits.load(Ordering::SeqCst), 0);
    for tick in 1_015..=1_017 {
        assert!(
            trading
                .place_order_ws_preferred(ioc.clone(), Some(&mut session), tick, |_| {
                    panic!("failed or contradictory nonce reads must prevent signing")
                })
                .await
                .is_err()
        );
    }
    assert!(
        trading
            .place_order_ws_preferred(ioc, Some(&mut session), 1_020, |_| Ok(()))
            .await
            .is_ok()
    );
    assert_eq!(http_hits.load(Ordering::SeqCst), 4);

    assert_eq!(
        trading
            .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Taker, Some(&mut session), 1_025)
            .await
            .unwrap(),
        4
    );

    // The cancel shares the same signing key. During a REST latch only advanced
    // key-scoped WS evidence can recover from its independent invalid-nonce rejection.
    assert!(
        trading
            .cancel_order_ws_preferred(99, Some(&mut session), 1_030)
            .await
            .is_err()
    );
    session.waf_breaker().trip("synthetic WAF", 1_031);
    assert!(
        trading
            .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut session), 1_032)
            .await
            .is_err()
    );
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".into(),
            is_snapshot: false,
            orders: vec![order_with_nonce(24)],
            transaction_time: Some(1_035),
        })
        .await
        .unwrap();
    session.drain_events(1_036);
    assert_eq!(
        trading
            .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut session), 1_036)
            .await
            .unwrap(),
        25
    );
    assert_eq!(http_hits.load(Ordering::SeqCst), 4);
}
