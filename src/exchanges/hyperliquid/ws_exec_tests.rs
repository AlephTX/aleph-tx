use super::ws_codec::is_rate_limit_message;
use super::{
    CancelByCloidAction, CancelByCloidWire, ExecutionStatus, HlOrderDispatchError, HyperliquidInfo,
    HyperliquidTrading, HyperliquidWsExecSession, Network, OrderAction, OrderWire, PerpAsset,
    PerpOrder, TimeInForce, cancel_hl_by_cloid_ws_or_rest, submit_hl_orders_ws_or_rest,
};
use crate::transport::mock_ws_server::MockWsServer;
use aleph_domain::{Clock, LatencyStage, LatencyTrace, SystemClock};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::Message;

fn sample_order_action(cloid: &str) -> OrderAction {
    let asset = PerpAsset {
        name: "xyz:NVDA".to_owned(),
        sz_decimals: 2,
        max_leverage: 10,
        is_delisted: false,
        growth_mode: Some("enabled".to_owned()),
        deployer_fee_scale: None,
    };
    let order = PerpOrder {
        is_buy: false,
        size: Decimal::new(15, 2),
        limit_price: Decimal::new(13050, 2),
        reduce_only: true,
        time_in_force: TimeInForce::Ioc,
        client_order_id: Some(cloid.to_owned()),
    };
    let wire = OrderWire::new(110_002, &asset, &order).unwrap();
    OrderAction::new(vec![wire]).unwrap()
}

fn post_action_reply(id: u64, payload_json: &str) -> String {
    format!(
        r#"{{"channel":"post","data":{{"id":{id},"response":{{"type":"action","payload":{payload_json}}}}}}}"#
    )
}

#[tokio::test]
async fn hl_ws_exec_filled_and_cancel_by_cloid_roundtrip_over_ws() {
    let seen_posts = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen_posts);
    let srv = MockWsServer::start(move |_conn_idx, mut ws| {
        let seen_clone = Arc::clone(&seen_clone);
        async move {
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                assert_eq!(val["method"], "post");
                let id = val["id"].as_u64().unwrap();
                let n = seen_clone.fetch_add(1, Ordering::Relaxed) + 1;
                let action_type = val["request"]["payload"]["action"]["type"].as_str().unwrap();
                let reply = if action_type == "order" {
                    assert_eq!(n, 1);
                    post_action_reply(
                        id,
                        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.15","avgPx":"130.52","oid":778899}}]}}}"#,
                    )
                } else {
                    assert_eq!(action_type, "cancelByCloid");
                    assert_eq!(
                        val["request"]["payload"]["action"]["f"],
                        serde_json::json!(true)
                    );
                    post_action_reply(
                        id,
                        r#"{"status":"ok","response":{"type":"cancelByCloid","data":{"statuses":["success"]}}}"#,
                    )
                };
                ws.send(Message::Text(reply.into())).await.unwrap();
            }
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url(srv.ws_url()).unwrap();
    assert!(session.wait_connected(Duration::from_secs(2)).await);
    let ws_arc = Arc::new(AsyncMutex::new(session));

    let trading =
        HyperliquidTrading::unsigned_for_test(HyperliquidInfo::new(Network::Mainnet).unwrap());
    let clock = SystemClock;
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(clock.now_monotonic_ns());

    let (statuses, transport) = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000101"),
        Some(&mut trace),
        Some(&clock),
    )
    .await
    .unwrap();
    assert_eq!(transport, "ws");
    assert_eq!(
        statuses,
        vec![ExecutionStatus::Filled {
            order_id: 778899,
            total_size: Decimal::new(15, 2),
            average_price: Decimal::new(13052, 2),
        }]
    );
    assert!(trace.get(LatencyStage::Signed) > 0);
    assert!(trace.get(LatencyStage::WireSent) > 0);
    assert!(trace.get(LatencyStage::VenueAck) > 0);

    let cancel = CancelByCloidAction::new(vec![
        CancelByCloidWire::new(110_002, "0x606627febc4649810000000000000102").unwrap(),
    ])
    .unwrap()
    .with_fast(true);
    let cancel_statuses = cancel_hl_by_cloid_ws_or_rest(Some(&ws_arc), &trading, &cancel)
        .await
        .unwrap();
    assert_eq!(cancel_statuses, vec![ExecutionStatus::Canceled]);
    assert_eq!(seen_posts.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn hl_ws_exec_transmission_failed_falls_back_cleanly_while_disconnect_after_send_is_uncertain()
 {
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_clone = Arc::clone(&post_count);
    let srv = MockWsServer::start(move |_conn_idx, mut ws| {
        let post_clone = Arc::clone(&post_clone);
        async move {
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = val["id"].as_u64().unwrap();
                let n = post_clone.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 {
                    // Explicit OrderTransmissionFailed -> guaranteed unsent -> safe REST fallback!
                    let reply = format!(
                        r#"{{"channel":"post","data":{{"id":{id},"response":{{"type":"error","payload":{{"code":"OrderTransmissionFailed","errorType":"Transmission","message":"not sent"}}}}}}}}"#
                    );
                    ws.send(Message::Text(reply.into())).await.unwrap();
                } else {
                    // Disconnect after wire write with no reply -> MUST be Uncertain, NEVER REST fallback!
                    let _ = ws.close(None).await;
                    break;
                }
            }
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url(srv.ws_url()).unwrap();
    session.set_submit_timeout_for_test(Duration::from_secs(2));
    assert!(session.wait_connected(Duration::from_secs(2)).await);
    let ws_arc = Arc::new(AsyncMutex::new(session));

    // Point REST fallback to an invalid closed local port: fallback attempt returns
    // `Uncertain("error sending request ...")`, proving fallback DID execute after NotSent.
    let info = HyperliquidInfo::new(Network::Mainnet)
        .unwrap()
        .with_test_url("http://127.0.0.1:9".to_owned());
    let trading = HyperliquidTrading::unsigned_for_test(info);

    let mut trace1 = LatencyTrace::new();
    let err1 = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000103"),
        Some(&mut trace1),
        Some(&SystemClock),
    )
    .await
    .unwrap_err();
    assert_eq!(trace1.get(LatencyStage::VenueAck), 0);
    assert_eq!(trace1.get(LatencyStage::WireSent), 0);
    match err1 {
        HlOrderDispatchError::Uncertain {
            err: e,
            expires_after_ms,
        } => {
            assert!(expires_after_ms.is_some());
            assert!(
                !format!("{e:#}").contains("transmission"),
                "expected REST fallback attempt error, got {e:#}"
            );
        }
        other => panic!("expected Uncertain from REST fallback on :9, got {other:?}"),
    }

    // Wait briefly so session reconnects or still tests mid-flight disconnect cleanly.
    {
        let mut s = ws_arc.lock().await;
        assert!(s.wait_connected(Duration::from_secs(2)).await);
    }
    let mut trace2 = LatencyTrace::new();
    let err2 = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000104"),
        Some(&mut trace2),
        Some(&SystemClock),
    )
    .await
    .unwrap_err();
    assert_eq!(trace2.get(LatencyStage::VenueAck), 0);
    assert!(trace2.get(LatencyStage::WireSent) > 0);
    match err2 {
        HlOrderDispatchError::Uncertain {
            err: e,
            expires_after_ms,
        } => {
            assert!(expires_after_ms.is_some());
            let msg = format!("{e:#}").to_ascii_lowercase();
            assert!(
                msg.contains("disconnect") || msg.contains("closed") || msg.contains("stream"),
                "expected WS disconnect Uncertain without REST fallback, got {e:#}"
            );
        }
        other => panic!("expected Uncertain on in-flight disconnect, got {other:?}"),
    }
    assert_eq!(post_count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn hl_ws_exec_rate_limit_429_maps_to_uncertain_rate_limit_message() {
    let srv = MockWsServer::start(move |_conn_idx, mut ws| async move {
        if let Some(Ok(Message::Text(txt))) = ws.next().await {
            let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
            let id = val["id"].as_u64().unwrap();
            let reply = format!(
                r#"{{"channel":"post","data":{{"id":{id},"response":{{"type":"error","payload":"429 Too Many Requests"}}}}}}"#
            );
            ws.send(Message::Text(reply.into())).await.unwrap();
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url(srv.ws_url()).unwrap();
    assert!(session.wait_connected(Duration::from_secs(2)).await);
    let ws_arc = Arc::new(AsyncMutex::new(session));
    let trading =
        HyperliquidTrading::unsigned_for_test(HyperliquidInfo::new(Network::Mainnet).unwrap());

    let err = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000105"),
        None,
        None::<&SystemClock>,
    )
    .await
    .unwrap_err();
    match err {
        HlOrderDispatchError::Uncertain {
            err: e,
            expires_after_ms,
        } => {
            assert!(expires_after_ms.is_some());
            assert!(format!("{e:#}").contains("429"), "got {e:#}");
        }
        other => panic!("expected Uncertain rate limit, got {other:?}"),
    }
}

#[tokio::test]
async fn hl_ws_exec_post_submit_timeout_is_uncertain_and_does_not_alias_next_request() {
    let post_count = Arc::new(AtomicUsize::new(0));
    let post_clone = Arc::clone(&post_count);
    let srv = MockWsServer::start(move |_conn_idx, mut ws| {
        let post_clone = Arc::clone(&post_clone);
        async move {
            let mut req1_id = None;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = val["id"].as_u64().unwrap();
                let n = post_clone.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 {
                    req1_id = Some(id);
                } else {
                    if let Some(id1) = req1_id.take() {
                        ws.send(Message::Text(
                            post_action_reply(
                                id1,
                                r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.15","avgPx":"130.01","oid":111111}}]}}}"#,
                            )
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    ws.send(Message::Text(
                        post_action_reply(
                            id,
                            r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.15","avgPx":"130.02","oid":222222}}]}}}"#,
                        )
                        .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url(srv.ws_url()).unwrap();
    session.set_submit_timeout_for_test(Duration::from_millis(120));
    assert!(session.wait_connected(Duration::from_secs(2)).await);
    let ws_arc = Arc::new(AsyncMutex::new(session));

    let info = HyperliquidInfo::new(Network::Mainnet)
        .unwrap()
        .with_test_url("http://127.0.0.1:9".to_owned());
    let trading = HyperliquidTrading::unsigned_for_test(info);

    let err_aaa = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000106"),
        None,
        None::<&SystemClock>,
    )
    .await
    .unwrap_err();
    match err_aaa {
        HlOrderDispatchError::Uncertain {
            err: e,
            expires_after_ms,
        } => {
            assert!(expires_after_ms.is_some());
            assert!(
                format!("{e:#}").to_ascii_lowercase().contains("timeout"),
                "expected timeout Uncertain without REST fallback, got {e:#}"
            );
        }
        other => panic!("expected Uncertain timeout, got {other:?}"),
    }

    let (statuses_bbb, transport) = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000107"),
        None,
        None::<&SystemClock>,
    )
    .await
    .unwrap();
    assert_eq!(transport, "ws");
    assert_eq!(
        statuses_bbb,
        vec![ExecutionStatus::Filled {
            order_id: 222222,
            total_size: Decimal::new(15, 2),
            average_price: Decimal::new(13002, 2),
        }]
    );
}

#[tokio::test]
async fn hl_ws_exec_cumulative_request_limit_maps_to_uncertain_rate_limit() {
    let srv = MockWsServer::start(move |_conn_idx, mut ws| async move {
        if let Some(Ok(Message::Text(txt))) = ws.next().await {
            let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
            let id = val["id"].as_u64().unwrap();
            let reply = post_action_reply(
                id,
                r#"{"status":"err","response":"Too many cumulative requests sent (100 > 90)"}"#,
            );
            ws.send(Message::Text(reply.into())).await.unwrap();
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url(srv.ws_url()).unwrap();
    assert!(session.wait_connected(Duration::from_secs(2)).await);
    let ws_arc = Arc::new(AsyncMutex::new(session));
    let trading =
        HyperliquidTrading::unsigned_for_test(HyperliquidInfo::new(Network::Mainnet).unwrap());

    let err = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000108"),
        None,
        None::<&SystemClock>,
    )
    .await
    .unwrap_err();
    match err {
        HlOrderDispatchError::Uncertain {
            err: e,
            expires_after_ms,
        } => {
            assert!(expires_after_ms.is_some());
            let formatted = format!("{e:#}");
            assert!(
                formatted.contains("Too many cumulative requests")
                    && crate::order_budget::looks_like_rate_limit_error(&formatted),
                "got {formatted}"
            );
        }
        other => panic!("expected Uncertain cumulative rate limit, got {other:?}"),
    }
}

/// A rate limit is only a leading HTTP `429` or a message opening with a known rate-limit
/// phrase; a substring `429`/`rate limit` inside a definite refusal must stay definite.
#[test]
fn ws_exec_rate_limit_classification_never_trusts_substrings() {
    for text in [
        "429 Too Many Requests",
        "Too many requests",
        "Too many cumulative requests sent (10000 USDC traded)",
    ] {
        assert!(is_rate_limit_message(text), "{text}");
    }
    for text in [
        "asset=110429",
        "Order has invalid price. px=429.5",
        "4290 Unknown",
        "Order rejected: too many requests are pending",
        "asset=110429 rate limit",
    ] {
        assert!(!is_rate_limit_message(text), "{text}");
    }
}

#[tokio::test]
async fn hl_ws_exec_sends_json_ping_and_survives_idle_window() {
    let pings_seen = Arc::new(AtomicUsize::new(0));
    let pings_clone = Arc::clone(&pings_seen);
    let srv = MockWsServer::start(move |conn_idx, mut ws| {
        let pings_clone = Arc::clone(&pings_clone);
        async move {
            assert_eq!(conn_idx, 0, "session must stay connected without reconnecting");
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let val: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                if val.get("method").and_then(|v| v.as_str()) == Some("ping") {
                    pings_clone.fetch_add(1, Ordering::Relaxed);
                    ws.send(Message::Text(r#"{"channel":"pong"}"#.into()))
                        .await
                        .unwrap();
                    continue;
                }
                if val.get("method").and_then(|v| v.as_str()) == Some("post") {
                    let id = val["id"].as_u64().unwrap();
                    let reply = post_action_reply(
                        id,
                        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.15","avgPx":"130.50","oid":998877}}]}}}"#,
                    );
                    ws.send(Message::Text(reply.into())).await.unwrap();
                }
            }
        }
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url_and_keepalive(
        srv.ws_url(),
        Duration::from_millis(60),
        Duration::from_millis(180),
    )
    .unwrap();
    assert!(session.wait_connected(Duration::from_secs(2)).await);

    // Stay idle well beyond `liveness_timeout` (180ms -> 300ms): JSON ping/pong keeps link alive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.drain_events();
    assert!(
        session.is_connected(),
        "session should remain connected via JSON ping/pong"
    );
    assert!(
        pings_seen.load(Ordering::Relaxed) >= 2,
        "expected >=2 HL JSON ping frames, got {}",
        pings_seen.load(Ordering::Relaxed)
    );

    let ws_arc = Arc::new(AsyncMutex::new(session));
    let trading =
        HyperliquidTrading::unsigned_for_test(HyperliquidInfo::new(Network::Mainnet).unwrap());
    let (statuses, transport) = submit_hl_orders_ws_or_rest(
        Some(&ws_arc),
        &trading,
        &sample_order_action("0x606627febc4649810000000000000109"),
        None,
        None::<&SystemClock>,
    )
    .await
    .unwrap();
    assert_eq!(transport, "ws");
    assert_eq!(
        statuses,
        vec![ExecutionStatus::Filled {
            order_id: 998877,
            total_size: Decimal::new(15, 2),
            average_price: Decimal::new(13050, 2),
        }]
    );
}

#[tokio::test]
async fn hl_rest_fallback_unwraps_submission_error_before_rate_limit_check() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let seq = Arc::new(AtomicUsize::new(0));
    let seq_srv = Arc::clone(&seq);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).await.unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
                if let Some(v) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut body).await.unwrap();
            }
            let step = seq_srv.fetch_add(1, Ordering::AcqRel);
            let (status, reason, payload) = match step {
                0 => (
                    429,
                    "Too Many Requests",
                    r#"{"status":"err","response":"slow down"}"#,
                ),
                1 => (
                    200,
                    "OK",
                    r#"{"status":"err","response":"Too many cumulative requests sent (100 > 90)"}"#,
                ),
                2 => (
                    200,
                    "OK",
                    r#"{"status":"err","response":"Order has asset=110429"}"#,
                ),
                other => panic!("unexpected request step {other}"),
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            let _ = reader.get_mut().shutdown().await;
        }
    });

    let info = HyperliquidInfo::new(Network::Testnet)
        .unwrap()
        .with_test_url(base_url);
    let signer = super::HyperliquidSigner::from_private_key(&"11".repeat(32)).unwrap();
    let trading = HyperliquidTrading::new(info, signer, None).unwrap();

    for (idx, expect_tag) in [(0, true), (1, true), (2, false)] {
        let cloid = format!("0x606627febc464981000000000000020{idx}");
        let err = submit_hl_orders_ws_or_rest(
            None,
            &trading,
            &sample_order_action(&cloid),
            None,
            None::<&SystemClock>,
        )
        .await
        .unwrap_err();
        match err {
            HlOrderDispatchError::Uncertain { err, .. } => {
                let formatted = format!("{err:#}");
                assert_eq!(
                    formatted.starts_with("rate limit:"),
                    expect_tag,
                    "step {idx}: got {formatted}"
                );
                assert_eq!(
                    crate::order_budget::looks_like_rate_limit_error(&formatted),
                    expect_tag,
                    "step {idx}: got {formatted}"
                );
            }
            other => panic!("expected Uncertain on step {idx}, got {other:?}"),
        }
    }
    srv.abort();
}

#[tokio::test]
async fn hl_ws_exec_outer_timeout_drop_still_records_live_action_weight() {
    use std::os::unix::net::UnixDatagram;
    let srv = MockWsServer::start(|_conn_idx, mut ws| async move {
        // Hold the connection open and never reply so outer `timeout_at` cancels `submit_action`.
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;

    let mut session = HyperliquidWsExecSession::spawn_with_url_and_keepalive(
        srv.ws_url(),
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .unwrap();
    assert!(session.wait_connected(Duration::from_secs(2)).await);

    let trading =
        HyperliquidTrading::unsigned_for_test(HyperliquidInfo::new(Network::Mainnet).unwrap());
    let op = trading
        .sign_order_ws_op(
            &sample_order_action("0x606627febc4649810000000000000301"),
            None,
        )
        .await
        .unwrap();

    let tag = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let attempts_path = std::path::PathBuf::from(format!("/tmp/aleph-ws-a-{tag}.sock"));
    let events_path = std::path::PathBuf::from(format!("/tmp/aleph-ws-e-{tag}.sock"));
    let rx_attempts = UnixDatagram::bind(&attempts_path).unwrap();
    rx_attempts.set_nonblocking(true).unwrap();

    crate::order_budget::rest_load::with_test_sender(&attempts_path, &events_path, async {
        let cancel = tokio::time::timeout(
            Duration::from_millis(25),
            session.submit_action(op, "order", 1, &trading, None, None::<&SystemClock>),
        )
        .await;
        assert!(cancel.is_err(), "outer timeout must cancel submit_action");
    })
    .await;

    let mut buf = [0u8; 64];
    let n = rx_attempts
        .recv(&mut buf)
        .expect("WeightDropGuard must emit AE41 HlAction even when submit_action is dropped");
    assert_eq!(n, 25);
    assert_eq!(&buf[..4], b"AE41");
    assert_eq!(buf[20], 2, "expected Kind::HlAction (2)");

    session.shutdown().await;
    let _ = std::fs::remove_file(&attempts_path);
    let _ = std::fs::remove_file(&events_path);
}

#[test]
fn hl_ws_codec_classify_observed_single_pass_borrows_zero_copy_slice_and_matches_dom() {
    use crate::exchanges::hyperliquid::ws_codec::{HyperliquidWsCodec, classify_ws_response};
    use crate::exchanges::hyperliquid::ws_exec::RecordingHlWsCodec;
    use crate::transport::{
        RejectEffect,
        ws_exec::{PostOutcome, WsPostCodec, WsRpcReply},
    };
    use serde_json::Value;

    let codec = HyperliquidWsCodec::new();
    let payloads = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let recording = RecordingHlWsCodec::new(Arc::clone(&payloads));

    // 1. Hot-path action reply: action_payload must borrow directly inside `frame` (zero-copy!).
    let payload_body = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":4242,"totalSz":"0.1","avgPx":"100.5"}}]}}}"#;
    let frame = format!(
        r#"{{"channel":"post","data":{{"id":7,"response":{{"type":"action","payload":{payload_body}}}}}}}"#
    );
    let obs = codec.classify_observed(&frame);
    assert_eq!(
        obs.reply,
        WsRpcReply::Outcome {
            id: Some(7),
            outcome: PostOutcome::Confirmed200 {
                order_id: Some("4242".to_owned()),
                client_id: None,
                status: "filled".to_owned(),
            },
        }
    );
    let (cap_id, cap_slice) = obs.action_payload.expect("action payload captured");
    assert_eq!(cap_id, 7);
    assert_eq!(cap_slice, payload_body);
    let base = frame.as_ptr() as usize;
    let end = base + frame.len();
    let ptr = cap_slice.as_ptr() as usize;
    assert!(
        ptr >= base && ptr + cap_slice.len() <= end,
        "action_payload must borrow zero-copy subslice of frame_text"
    );

    // 2. Duplicate keys use last-wins semantics matching serde_json::Value.
    let dup = r#"{"channel":"pong","channel":"post","data":{"id":7,"id":8,"response":{"type":"error","type":"action","payload":{"status":"err","status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":99}}]}}}}}}"#;
    let obs_dup = codec.classify_observed(dup);
    assert_eq!(
        obs_dup.reply,
        WsRpcReply::Outcome {
            id: Some(8),
            outcome: PostOutcome::Confirmed200 {
                order_id: Some("99".to_owned()),
                client_id: None,
                status: "resting".to_owned(),
            },
        }
    );
    let (dup_id, dup_slice) = obs_dup.action_payload.expect("dup action payload");
    assert_eq!(dup_id, 8);
    let dup_val: Value = serde_json::from_str(dup_slice).unwrap();
    assert_eq!(dup_val["status"], "ok");

    // 3. Transmission failure takes precedence even when status=="ok"; item key precedence matches DOM.
    let tx_fail = r#"{"channel":"post","data":{"id":9,"response":{"type":"action","payload":{"status":"ok","errorType":"Transmission","message":"OrderTransmissionFailed"}}}}"#;
    assert!(matches!(
        codec.classify_observed(tx_fail).reply,
        WsRpcReply::Outcome {
            id: Some(9),
            outcome: PostOutcome::TransmissionFailed { .. }
        }
    ));
    let item_prec = r#"{"channel":"post","data":{"id":10,"response":{"type":"action","payload":{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":1},"error":"denied","filled":{"oid":2}}]}}}}}}"#;
    assert!(matches!(
        codec.classify_observed(item_prec).reply,
        WsRpcReply::Outcome {
            id: Some(10),
            outcome: PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ref message,
                ..
            }
        } if message == "denied"
    ));

    // 4. Non-object valid JSON -> NonRpcFrame; malformed / trailing garbage -> Uncertain.
    for non_obj in ["null", "[]", "123", "\"hello\"", r#"{"channel":"pong"}"#] {
        let o = codec.classify_observed(non_obj);
        assert_eq!(o.reply, WsRpcReply::NonRpcFrame, "input={non_obj}");
        assert_eq!(o.action_payload, None);
    }
    for bad in ["{bad", r#"{"channel":"pong"} trailing"#, ""] {
        assert!(matches!(
            classify_ws_response(bad),
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Uncertain { .. }
            }
        ));
    }

    // 5. RecordingHlWsCodec caches id>0 single-pass raw payload and skips unusable id==0.
    let id0_frame = r#"{"channel":"post","data":{"id":0,"response":{"type":"action","payload":{"status":"ok"}}}}"#;
    let _ = recording.classify_response(id0_frame);
    assert!(!payloads.lock().unwrap().contains_key(&0));
    let _ = recording.classify_response(&frame);
    assert_eq!(
        payloads.lock().unwrap().get(&7).map(String::as_str),
        Some(payload_body)
    );
}
