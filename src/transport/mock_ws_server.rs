//! Local `tokio_tungstenite` mock WebSocket server and exhaustive FMEA + 10k stress tests
//! exercising the real `ArcusPrivateWs`, `ArcusWsCodec`, and `WsExecutionTransport` paths.

use crate::exchanges::arcus::{
    ArcusSigner, LimitOrder, Market, Side, TimeInForce,
    private_ws::{
        ArcusPrivateWs, ArcusPrivateWsConfig, ArcusTimeInForce, PrivateChannel, PrivateWsEvent,
    },
    ws_codec::{
        ArcusModifyOrder, ArcusModifyTarget, ArcusWsCodec, ArcusWsModifySigner, ArcusWsSignedPost,
    },
};
use crate::transport::{
    LatencyTrace,
    http_rest::RateLimitReason,
    ws_exec::{PostOutcome, WsExecEvent, WsExecutionConfig, WsExecutionTransport},
};
use ed25519_dalek::SigningKey;
use futures::{FutureExt, SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::{
    future::Future,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const TEST_ADDRESS: &str = "0x11111111111111111111111111111111111111ab";
const TEST_KEY: [u8; 32] = [7; 32];
const BASE_TS_NS: u64 = 1_800_000_000_000_000_000;

fn test_market() -> Market {
    serde_json::from_value(json!({
        "marketId": 15,
        "marketDisplayName": "NVDA-USD",
        "status": "ONLINE",
        "type": "PERPETUAL",
        "baseAsset": "NVDA",
        "quoteAsset": "USD",
        "tickSize": "0.01",
        "stepSize": "0.01",
        "minOrderSize": "0.01",
        "maxOrderSize": "1000",
        "minOrderNotional": "5"
    }))
    .unwrap()
}

fn signed_place_with_reduce(
    signer: &ArcusSigner,
    market: &Market,
    cid: &str,
    reduce_only: bool,
    ts_ns: u64,
) -> ArcusWsSignedPost {
    let req = signer
        .place_limit(
            market,
            LimitOrder {
                side: Side::Buy,
                quantity: Decimal::new(10, 2),
                price: Decimal::new(12500, 2),
                time_in_force: TimeInForce::Alo,
                reduce_only,
                client_id: cid,
            },
            ts_ns,
        )
        .unwrap();
    ArcusWsSignedPost::from_signed_request(req).unwrap()
}

fn signed_place(signer: &ArcusSigner, market: &Market, cid: &str, ts_ns: u64) -> ArcusWsSignedPost {
    signed_place_with_reduce(signer, market, cid, false, ts_ns)
}

fn signed_modify(
    signer: &ArcusWsModifySigner,
    market: &Market,
    cid: &str,
    ts_ns: u64,
) -> ArcusWsSignedPost {
    signer
        .prepare_modify(
            market,
            ArcusModifyOrder {
                target: ArcusModifyTarget::ClientId(cid),
                side: Side::Buy,
                quantity: Decimal::new(12, 2),
                price: Decimal::new(12510, 2),
                time_in_force: TimeInForce::Alo,
                reduce_only: false,
                // A modify must echo the resting order's placement `goodTilTime`
                // (modify-order.md); the fixture placement uses the 40-day default.
                good_til_time_us: Some(ts_ns / 1_000 + 40 * 86_400 * 1_000_000),
            },
            ts_ns,
        )
        .unwrap()
}

fn signed_cancel(signer: &ArcusSigner, cid: &str, ts_ns: u64) -> ArcusWsSignedPost {
    let req = signer.cancel_by_client_id(15, cid, ts_ns).unwrap();
    ArcusWsSignedPost::from_signed_request(req).unwrap()
}

fn signed_cancel_all(signer: &ArcusSigner, ts_ns: u64) -> ArcusWsSignedPost {
    let req = signer.cancel_all(Some(15), ts_ns).unwrap();
    ArcusWsSignedPost::from_signed_request(req).unwrap()
}

fn signed_schedule_cancel(signer: &ArcusSigner, ts_ns: u64) -> ArcusWsSignedPost {
    let deadline_us = ts_ns / 1_000 + 30_000_000;
    let req = signer
        .schedule_cancel(Some(15), Some(deadline_us), ts_ns)
        .unwrap();
    ArcusWsSignedPost::from_signed_request(req).unwrap()
}

/// Real local `tokio_tungstenite` WebSocket server for deterministic FMEA tests.
pub struct MockWsServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockWsServer {
    pub async fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(usize, WebSocketStream<TcpStream>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut conn_idx = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                let idx = conn_idx;
                conn_idx += 1;
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Ok(ws) = accept_async(stream).await {
                        h(idx, ws).await;
                    }
                });
            }
        });
        Self { addr, task }
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.addr)
    }
}

impl Drop for MockWsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn recv_json(ws: &mut WebSocketStream<TcpStream>) -> Option<Value> {
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Text(txt) => return serde_json::from_str(txt.as_str()).ok(),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

async fn send_json(ws: &mut WebSocketStream<TcpStream>, val: &Value) {
    let _ = ws.send(Message::Text(val.to_string().into())).await;
}

#[tokio::test]
async fn shared_sequence_number_does_not_false_freeze_and_triggers_inband_get_orders() {
    let seen_get = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_get_srv = Arc::clone(&seen_get);

    let server = MockWsServer::start(move |conn_idx, mut ws| {
        let seen_get_srv = Arc::clone(&seen_get_srv);
        async move {
            if conn_idx > 0 {
                return;
            }
            send_json(
                &mut ws,
                &json!({"type": "connected", "connection_id": "conn-1"}),
            )
            .await;
            let sub = recv_json(&mut ws).await.unwrap();
            assert_eq!(sub["type"], "subscribe");
            assert_eq!(sub["channel"], "orders");
            assert_eq!(sub["id"], TEST_ADDRESS);
            assert_eq!(sub["accountIndex"], 0);

            send_json(
                &mut ws,
                &json!({
                    "type": "subscribed",
                    "channel": "orders",
                    "contents": {
                        "isSnapshot": true,
                        "lastSequenceId": 900,
                        "openOrders": [],
                        "recentClosedOrders": []
                    }
                }),
            )
            .await;

            // Normal seq 901, then jump to 910 (account/positions moved shared seq).
            send_json(
                &mut ws,
                &json!({
                    "type": "channel_data",
                    "channel": "orders",
                    "contents": {
                        "orderId": "ord-1",
                        "clientId": "cid-1",
                        "marketId": 15,
                        "side": "BUY",
                        "status": "OPEN",
                        "timeInForce": "ALO",
                        "price": "125.00",
                        "originalSize": "1.0",
                        "remainingSize": "1.0",
                        "sequenceNumber": 901
                    }
                }),
            )
            .await;

            send_json(
                &mut ws,
                &json!({
                    "type": "channel_data",
                    "channel": "orders",
                    "contents": {
                        "orderId": "ord-2",
                        "clientId": "cid-2",
                        "marketId": 15,
                        "side": "SELL",
                        "status": "OPEN",
                        "timeInForce": "GTC",
                        "price": "126.00",
                        "originalSize": "2.0",
                        "remainingSize": "2.0",
                        "sequenceNumber": 910
                    }
                }),
            )
            .await;

            // Client should send an in-band `get orders` reconciliation without freezing.
            let get_req = recv_json(&mut ws).await.unwrap();
            seen_get_srv.lock().await.push(get_req.clone());
            send_json(
                &mut ws,
                &json!({
                    "method": "orders",
                    "id": get_req["id"],
                    "status": 200,
                    "result": {
                        "openOrders": [{
                            "orderId": "ord-2",
                            "clientId": "cid-2",
                            "marketId": 15,
                            "side": "SELL",
                            "status": "OPEN",
                            "timeInForce": "GTC",
                            "price": "126.00",
                            "originalSize": "2.0",
                            "remainingSize": "2.0",
                            "sequenceNumber": 910
                        }],
                        "recentClosedOrders": []
                    }
                }),
            )
            .await;

            // Now inject a TRUE backward sequence regression -> MUST trigger StreamLost.
            send_json(
                &mut ws,
                &json!({
                    "type": "channel_data",
                    "channel": "orders",
                    "contents": {
                        "orderId": "ord-1",
                        "marketId": 15,
                        "side": "BUY",
                        "status": "CANCELED",
                        "price": "125.00",
                        "originalSize": "1.0",
                        "remainingSize": "1.0",
                        "sequenceNumber": 905
                    }
                }),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;

    let mut cfg = ArcusPrivateWsConfig::new(server.ws_url(), TEST_ADDRESS, 0).unwrap();
    cfg.channels = vec![PrivateChannel::Orders];
    cfg.auto_reconnect = false;

    let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
    let mut events = Vec::new();
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        let is_lost = matches!(ev, PrivateWsEvent::StreamLost { .. });
        events.push(ev);
        if is_lost {
            break;
        }
    }

    assert!(
        events
            .iter()
            .any(|e| matches!(e, PrivateWsEvent::OrdersSnapshot { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        PrivateWsEvent::ReconciliationRequested {
            prev_seq: 901,
            new_seq: 910,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        PrivateWsEvent::OrdersReconciled { open_orders, .. } if open_orders.len() == 1
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        PrivateWsEvent::StreamLost { reason, .. } if reason.contains("regression")
    )));

    let gets = seen_get.lock().await;
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0]["type"], "get");
    assert_eq!(gets[0]["request"]["type"], "orders");
    assert_eq!(gets[0]["request"]["payload"]["accountIndex"], 0);
    client.shutdown().await;
}

#[tokio::test]
async fn private_ws_parses_orders_separation_gtt_gtc_positions_map_vs_array_and_account_no_activity()
 {
    let server = MockWsServer::start(move |conn_idx, mut ws| async move {
        if conn_idx > 0 {
            return;
        }
        send_json(
            &mut ws,
            &json!({"type": "connected", "connection_id": "c1"}),
        )
        .await;
        for _ in 0..4 {
            let _ = recv_json(&mut ws).await;
        }

        // 1. orders snapshot with separate openOrders and recentClosedOrders, plus GTT & GTC.
        send_json(
            &mut ws,
            &json!({
                "type": "subscribed",
                "channel": "orders",
                "contents": {
                    "isSnapshot": true,
                    "lastSequenceId": 100,
                    "openOrders": [{
                        "orderId": "open-1",
                        "clientId": "a-0001-000000000001",
                        "marketId": 15,
                        "side": "BUY",
                        "status": "OPEN",
                        "timeInForce": "GTC",
                        "price": "100.5",
                        "originalSize": "2",
                        "remainingSize": "2",
                        "goodTilTime": "1803456000000000",
                        "sequenceNumber": 99
                    }],
                    "recentClosedOrders": [{
                        "orderId": "closed-1",
                        "marketId": 15,
                        "side": "SELL",
                        "status": "FILLED",
                        "timeInForce": "GTT",
                        "price": "101.0",
                        "originalSize": "1",
                        "remainingSize": "0",
                        "sequenceNumber": 98
                    }, {
                        "orderId": "closed-2",
                        "marketId": 15,
                        "side": "BUY",
                        "status": "REJECTED",
                        "rejectionReason": "POST_ONLY_WOULD_CROSS",
                        "timeInForce": "ALO",
                        "price": "102.0",
                        "originalSize": "1",
                        "remainingSize": "1",
                        "sequenceNumber": 97
                    }]
                }
            }),
        )
        .await;

        // 2. userFills snapshot + live fill with liquidation info.
        send_json(
            &mut ws,
            &json!({
                "type": "subscribed",
                "channel": "userFills",
                "contents": {
                    "isSnapshot": true,
                    "fills": []
                }
            }),
        )
        .await;
        send_json(
            &mut ws,
            &json!({
                "type": "channel_data",
                "channel": "userFills",
                "isSnapshot": false,
                "contents": {
                    "tradeId": "tr-1",
                    "orderId": "open-1",
                    "marketId": 15,
                    "marketDisplayName": "NVDA-USD",
                    "clientId": "a-0001-000000000001",
                    "side": "BUY",
                    "originalSize": "2",
                    "size": "1",
                    "price": "100.5",
                    "fee": "0.00",
                    "closedPnl": "0",
                    "role": "MAKER",
                    "remainingSize": "1",
                    "positionEffect": "OPEN_LONG",
                    "createdAt": 1800000000000000_u64,
                    "sequenceNumber": 101,
                    "liquidation": { "method": "ADL", "liquidatedUser": "0x2222" }
                }
            }),
        )
        .await;

        // 3. positions snapshot as Map {"15": {...}} then live update as Array [{...}].
        send_json(
            &mut ws,
            &json!({
                "type": "subscribed",
                "channel": "positions",
                "contents": {
                    "isSnapshot": true,
                    "lastSequenceId": 101,
                    "positions": {
                        "15": {
                            "marketId": 15,
                            "marketDisplayName": "NVDA-USD",
                            "side": "LONG",
                            "size": "1.0"
                        }
                    }
                }
            }),
        )
        .await;
        send_json(
            &mut ws,
            &json!({
                "type": "channel_data",
                "channel": "positions",
                "isSnapshot": false,
                "contents": {
                    "isSnapshot": false,
                    "positions": [{
                        "marketId": 15,
                        "marketDisplayName": "NVDA-USD",
                        "side": "LONG",
                        "size": "2.0",
                        "sequenceNumber": 102
                    }]
                }
            }),
        )
        .await;

        // 4. account noActivity sentinel + 5s full resnapshot (twice with flat lastSequenceId).
        send_json(
            &mut ws,
            &json!({
                "type": "subscribed",
                "channel": "account",
                "contents": {
                    "isSnapshot": true,
                    "noActivity": true,
                    "error": "this account has no activity yet",
                    "address": TEST_ADDRESS,
                    "accountIndex": 2
                }
            }),
        )
        .await;
        for _ in 0..2 {
            send_json(
                &mut ws,
                &json!({
                    "type": "channel_data",
                    "channel": "account",
                    "contents": {
                        "isSnapshot": true,
                        "address": TEST_ADDRESS,
                        "accountIndex": 2,
                        "accountEquity": "1000.25",
                        "freeCollateral": "950.00",
                        "netQuoteBalance": "1000.00",
                        "lastSequenceId": 102
                    }
                }),
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = ws.close(None).await;
    })
    .await;

    let mut cfg = ArcusPrivateWsConfig::new(server.ws_url(), TEST_ADDRESS, 2).unwrap();
    cfg.auto_reconnect = false;
    let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();

    let mut saw_orders = false;
    let mut saw_pos_snap = false;
    let mut saw_pos_delta = false;
    let mut saw_no_activity = false;
    let mut acct_snaps = 0usize;
    let mut saw_fill_adl = false;

    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
        match ev {
            PrivateWsEvent::OrdersSnapshot {
                open_orders,
                recent_closed_orders,
                ..
            } => {
                assert_eq!(open_orders.len(), 1);
                assert_eq!(open_orders[0].order_id, "open-1");
                assert_eq!(open_orders[0].time_in_force, Some(ArcusTimeInForce::Gtt));
                assert_eq!(recent_closed_orders.len(), 2);
                assert_eq!(
                    recent_closed_orders[0].time_in_force,
                    Some(ArcusTimeInForce::Gtt)
                );
                assert!(
                    recent_closed_orders[0]
                        .time_in_force
                        .as_ref()
                        .unwrap()
                        .is_gtt_equivalent()
                );
                saw_orders = true;
            }
            PrivateWsEvent::FillUpdates { fills, .. } => {
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].liquidation.as_ref().unwrap().method, "ADL");
                saw_fill_adl = true;
            }
            PrivateWsEvent::PositionsUpdate {
                is_snapshot,
                positions,
                ..
            } => {
                if is_snapshot {
                    assert_eq!(positions.len(), 1);
                    assert_eq!(positions[0].size, Decimal::new(1, 0));
                    saw_pos_snap = true;
                } else {
                    assert_eq!(positions.len(), 1);
                    assert_eq!(positions[0].size, Decimal::new(2, 0));
                    saw_pos_delta = true;
                }
            }
            PrivateWsEvent::AccountNoActivity { account_index, .. } => {
                assert_eq!(account_index, 2);
                saw_no_activity = true;
            }
            PrivateWsEvent::AccountSnapshot(snap) => {
                assert_eq!(snap.account_equity, Decimal::new(100025, 2));
                acct_snaps += 1;
            }
            PrivateWsEvent::StreamLost { reason, .. } => {
                // Server closed cleanly after sleep -> EOF/close only after all frames processed.
                assert!(
                    reason.contains("EOF") || reason.contains("close") || reason.contains("reset"),
                    "unexpected StreamLost reason: {reason}"
                );
                break;
            }
            _ => {}
        }
    }

    assert!(saw_orders && saw_pos_snap && saw_pos_delta && saw_no_activity && saw_fill_adl);
    assert_eq!(acct_snaps, 2);
    client.shutdown().await;
}

#[tokio::test]
async fn proactive_23h_roll_50ms_override_and_monotonic_id_reset_per_connection() {
    let conn_ids = Arc::new(Mutex::new(Vec::<(usize, u64)>::new()));
    let conn_ids_srv = Arc::clone(&conn_ids);

    let server = MockWsServer::start(move |conn_idx, mut ws| {
        let conn_ids_srv = Arc::clone(&conn_ids_srv);
        async move {
            while let Some(msg) = recv_json(&mut ws).await {
                let id = msg["id"].as_u64().unwrap();
                conn_ids_srv.lock().await.push((conn_idx, id));
                send_json(
                    &mut ws,
                    &json!({"type": "post", "id": id, "status": 202, "data": {"orderId": format!("o-{conn_idx}-{id}"), "status": "ACK"}}),
                )
                .await;
            }
        }
    })
    .await;

    // 1. Test PrivateWs proactive roll.
    let priv_server = MockWsServer::start(move |conn_idx, mut ws| async move {
        let _ = conn_idx;
        while recv_json(&mut ws).await.is_some() {}
    })
    .await;
    let mut pcfg = ArcusPrivateWsConfig::new(priv_server.ws_url(), TEST_ADDRESS, 0).unwrap();
    pcfg.channels = vec![PrivateChannel::Orders];
    pcfg.max_connection_age = Duration::from_millis(50);
    pcfg.ping_interval = Duration::from_secs(10);
    let (pclient, mut prx) = ArcusPrivateWs::spawn(pcfg).unwrap();
    let mut saw_priv_roll = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), prx.recv()).await {
        match ev {
            PrivateWsEvent::GracefulReconnect { .. } => {
                saw_priv_roll = true;
                break;
            }
            PrivateWsEvent::StreamLost { reason, .. } => {
                panic!("unexpected StreamLost during proactive private roll: {reason}");
            }
            _ => {}
        }
    }
    assert!(saw_priv_roll);
    pclient.shutdown().await;

    // 2. Test WsExecutionTransport proactive roll + per-connection id reset to 1.
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_connection_age = Duration::from_millis(55);
    cfg.ping_interval = Duration::from_secs(10);
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();

    let signer = ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let market = test_market();

    // Wait for epoch 1 Connected.
    while let Some(ev) = erx.recv().await {
        if matches!(
            ev,
            WsExecEvent::Connected {
                connection_epoch: 1
            }
        ) {
            break;
        }
    }
    exec.submit(
        signed_place(&signer, &market, "cid-e1-1", BASE_TS_NS),
        [0; 7],
    )
    .await
    .unwrap();
    exec.submit(
        signed_place(&signer, &market, "cid-e1-2", BASE_TS_NS + 1),
        [0; 7],
    )
    .await
    .unwrap();

    // Wait for GracefulRollover and epoch 2 Connected.
    let mut rolled = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
        match ev {
            WsExecEvent::StreamLost { reason, .. } => {
                panic!("unexpected StreamLost on proactive roll: {reason}");
            }
            WsExecEvent::GracefulRollover {
                connection_epoch: 1,
                ..
            } => rolled = true,
            WsExecEvent::Connected {
                connection_epoch: 2,
            } if rolled => break,
            _ => {}
        }
    }
    assert!(rolled);

    exec.submit(
        signed_place(&signer, &market, "cid-e2-1", BASE_TS_NS + 2),
        [0; 7],
    )
    .await
    .unwrap();
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), erx.recv()).await {
        if matches!(
            ev,
            WsExecEvent::PostOutcome {
                connection_epoch: 2,
                id: 1,
                ..
            }
        ) {
            break;
        }
    }
    exec.shutdown().await;

    let observed = conn_ids.lock().await.clone();
    assert!(observed.contains(&(0, 1)));
    assert!(observed.contains(&(0, 2)));
    assert!(observed.contains(&(1, 1)));
}

#[tokio::test]
async fn max_in_flight_50_backpressure_and_lane0_preemption() {
    let active_inflight = Arc::new(AtomicUsize::new(0));
    let max_observed = Arc::new(AtomicUsize::new(0));
    let wire_order = Arc::new(Mutex::new(Vec::<(u64, String, Option<String>)>::new()));
    let (release_tx, release_rx) = mpsc::channel::<()>(256);
    let release_rx = Arc::new(Mutex::new(release_rx));

    let active_srv = Arc::clone(&active_inflight);
    let max_srv = Arc::clone(&max_observed);
    let wire_srv = Arc::clone(&wire_order);
    let rel_srv = Arc::clone(&release_rx);

    let server = MockWsServer::start(move |conn_idx, mut ws| {
        if conn_idx > 0 {
            return futures::future::ready(()).boxed();
        }
        let active_srv = Arc::clone(&active_srv);
        let max_srv = Arc::clone(&max_srv);
        let wire_srv = Arc::clone(&wire_srv);
        let rel_srv = Arc::clone(&rel_srv);
        async move {
            let mut pending = Vec::<(u64, Option<String>)>::new();
            let mut rx = rel_srv.lock().await;
            loop {
                tokio::select! {
                    maybe_msg = ws.next() => {
                        match maybe_msg {
                            Some(Ok(Message::Text(txt))) => {
                                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                                let id = v["id"].as_u64().unwrap();
                                let req_type = v["request"]["type"].as_str().unwrap().to_owned();
                                let cid = v["request"]["payload"]["clientId"].as_str().map(str::to_owned);
                                wire_srv.lock().await.push((id, req_type, cid.clone()));
                                let cur = active_srv.fetch_add(1, Ordering::SeqCst) + 1;
                                max_srv.fetch_max(cur, Ordering::SeqCst);
                                pending.push((id, cid));
                            }
                            Some(Ok(Message::Ping(p))) => {
                                let _ = ws.send(Message::Pong(p)).await;
                            }
                            _ => break,
                        }
                    }
                    Some(()) = rx.recv() => {
                        if let Some((id, cid)) = pending.pop() {
                            active_srv.fetch_sub(1, Ordering::SeqCst);
                            send_json(
                                &mut ws,
                                &json!({"type": "post", "id": id, "status": 202, "data": {"orderId": format!("ord-{id}"), "clientId": cid, "status": "ACK"}}),
                            ).await;
                        }
                    }
                }
            }
        }
        .boxed()
    })
    .await;

    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 50;
    // This test pins the venue cap itself; Lane-0 headroom is covered separately.
    cfg.lane0_reserved_in_flight = 0;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();

    while let Some(ev) = erx.recv().await {
        if matches!(ev, WsExecEvent::Connected { .. }) {
            break;
        }
    }

    let signer = ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let mod_signer =
        ArcusWsModifySigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let market = test_market();

    // Submit 54 Lane 1 Place orders + 1 Lane 1 ModifyOrder -> first 50 go in-flight, 5 remain queued in Lane 1.
    for i in 0..54 {
        let cid = format!("p-{i:04}");
        exec.submit(
            signed_place(&signer, &market, &cid, BASE_TS_NS + i as u64),
            [0; 7],
        )
        .await
        .unwrap();
    }
    exec.submit(
        signed_modify(&mod_signer, &market, "p-0001", BASE_TS_NS + 54),
        [0; 7],
    )
    .await
    .unwrap();
    // Wait until server holds exactly 50 concurrent unacked frames.
    for _ in 0..50 {
        if active_inflight.load(Ordering::SeqCst) == 50 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(active_inflight.load(Ordering::SeqCst), 50);
    assert_eq!(exec.metrics().lane1_queued.load(Ordering::Relaxed), 5);

    // Submit Lane 0 ops (Cancel of an ALREADY-SENT cid `p-0000`, CancelAll, ScheduleCancel, ReduceOnly)
    // while 5 Lane 1 orders (4 Place + 1 Modify) are queued under backpressure.
    exec.submit(signed_cancel(&signer, "p-0000", BASE_TS_NS + 100), [0; 7])
        .await
        .unwrap();
    exec.submit(signed_cancel_all(&signer, BASE_TS_NS + 101), [0; 7])
        .await
        .unwrap();
    exec.submit(signed_schedule_cancel(&signer, BASE_TS_NS + 102), [0; 7])
        .await
        .unwrap();
    exec.submit(
        signed_place_with_reduce(&signer, &market, "reduce-exit-1", true, BASE_TS_NS + 103),
        [0; 7],
    )
    .await
    .unwrap();

    // Release 70 permits so all 59 total posts drain.
    for _ in 0..70 {
        let _ = release_tx.send(()).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let mut acked = 0usize;
    while acked < 59 {
        match tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            Ok(Some(WsExecEvent::PostOutcome { .. })) => acked += 1,
            Ok(Some(_)) => {}
            other => panic!("expected 59 outcomes, got {acked} ({other:?})"),
        }
    }
    exec.shutdown().await;

    assert_eq!(max_observed.load(Ordering::SeqCst), 50);
    let wire = wire_order.lock().await;
    assert_eq!(wire.len(), 59);
    // Strict monotonic id 1..=59.
    for (idx, (id, _, _)) in wire.iter().enumerate() {
        assert_eq!(*id, (idx + 1) as u64);
    }
    // Indices 50..=53 MUST be the 4 Lane 0 ops preempting the 5 queued Lane 1 orders (54..=58)!
    assert_eq!(wire[50].1, "cancelOrder");
    assert_eq!(wire[51].1, "cancelAllOrders");
    assert_eq!(wire[52].1, "scheduleCancel");
    assert_eq!(wire[53].1, "placeOrder");
    assert_eq!(wire[53].2.as_deref(), Some("reduce-exit-1"));
    assert_eq!(wire[54].1, "placeOrder");
    assert_eq!(wire[58].1, "modifyOrder");
}

#[tokio::test]
async fn local_coalescing_evicts_unsent_place_with_zero_frames_sent() {
    let seen_cids = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_srv = Arc::clone(&seen_cids);
    let (release_tx, release_rx) = mpsc::channel::<()>(16);
    let release_rx = Arc::new(Mutex::new(release_rx));

    let server = MockWsServer::start(move |conn_idx, mut ws| {
        if conn_idx > 0 {
            return futures::future::ready(()).boxed();
        }
        let seen_srv = Arc::clone(&seen_srv);
        let rel_srv = Arc::clone(&release_rx);
        async move {
            let mut rx = rel_srv.lock().await;
            let mut held = Vec::<u64>::new();
            loop {
                tokio::select! {
                    maybe_msg = ws.next() => {
                        match maybe_msg {
                            Some(Ok(Message::Text(txt))) => {
                                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                                let id = v["id"].as_u64().unwrap();
                                if let Some(cid) = v["request"]["payload"]["clientId"].as_str() {
                                    seen_srv.lock().await.push(format!("{}:{cid}", v["request"]["type"].as_str().unwrap()));
                                }
                                held.push(id);
                            }
                            Some(Ok(Message::Ping(p))) => {
                                let _ = ws.send(Message::Pong(p)).await;
                            }
                            _ => break,
                        }
                    }
                    Some(()) = rx.recv() => {
                        if let Some(id) = held.pop() {
                            send_json(
                                &mut ws,
                                &json!({"type": "post", "id": id, "status": 202, "data": {"orderId": format!("o-{id}"), "status": "ACK"}}),
                            ).await;
                        }
                    }
                }
            }
        }.boxed()
    })
    .await;

    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 1; // Saturate with 1 in-flight post so subsequent Place stays queued in Lane 1.
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();

    while let Some(ev) = erx.recv().await {
        if matches!(ev, WsExecEvent::Connected { .. }) {
            break;
        }
    }

    let signer = ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let market = test_market();

    // 1. Occupy the single in-flight slot with `cid-inflight`.
    exec.submit(
        signed_place(&signer, &market, "cid-inflight", BASE_TS_NS),
        [0; 7],
    )
    .await
    .unwrap();
    while let Some(ev) = erx.recv().await {
        if matches!(ev, WsExecEvent::PostSent { .. }) {
            break;
        }
    }

    // 2. Submit `Place("cid-coalesce")` (stays in Lane 1) and immediately `Cancel("cid-coalesce")`.
    exec.submit(
        signed_place(&signer, &market, "cid-coalesce", BASE_TS_NS + 1),
        [1; 7],
    )
    .await
    .unwrap();
    exec.submit(
        signed_cancel(&signer, "cid-coalesce", BASE_TS_NS + 2),
        [2; 7],
    )
    .await
    .unwrap();

    // 3. Also submit `Cancel("cid-inflight")` — since `cid-inflight` was ALREADY sent, it must go on wire!
    exec.submit(
        signed_cancel(&signer, "cid-inflight", BASE_TS_NS + 3),
        [3; 7],
    )
    .await
    .unwrap();

    // Release permits for the 2 wire frames (`placeOrder:cid-inflight` and `cancelOrder:cid-inflight`).
    let mut saw_coalesced = false;
    let mut outcomes = 0usize;
    for _ in 0..4 {
        let _ = release_tx.send(()).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(300), erx.recv()).await {
        match ev {
            WsExecEvent::CancelledLocally { client_id, trace } => {
                assert_eq!(client_id, "cid-coalesce");
                assert_eq!(trace[LatencyTrace::STAGE_SIGNAL], 2);
                saw_coalesced = true;
            }
            WsExecEvent::PostOutcome { .. } => {
                outcomes += 1;
                if outcomes == 2 && saw_coalesced {
                    break;
                }
            }
            _ => {}
        }
    }
    exec.shutdown().await;

    assert!(saw_coalesced);
    let sent = seen_cids.lock().await.clone();
    assert_eq!(
        sent,
        vec![
            "placeOrder:cid-inflight".to_owned(),
            "cancelOrder:cid-inflight".to_owned()
        ]
    );
}

#[tokio::test]
async fn transmission_failed_429_retry_after_ms_and_disconnect_uncertain_barrier() {
    let server = MockWsServer::start(move |conn_idx, mut ws| async move {
        if conn_idx > 0 {
            return;
        }
        // First 4 posts get TransmissionFailed, 429, ORDER_NOT_FOUND, 502 Uncertain.
        for expected in 1..=4u64 {
            let msg = recv_json(&mut ws).await.unwrap();
            let id = msg["id"].as_u64().unwrap();
            assert_eq!(id, expected);
            let reply = match id {
                1 => json!({"type": "error", "id": 1, "errorType": "Transmission", "error": "OrderTransmissionFailed"}),
                2 => json!({"type": "error", "id": 2, "status": 429, "code": "RateLimitedError", "reason": "account_partial", "retryAfterMs": 375}),
                3 => json!({"type": "error", "id": 3, "status": 404, "code": "ORDER_NOT_FOUND", "clientId": "cid-3"}),
                4 => json!({"type": "error", "id": 4, "status": 502, "message": "gateway timeout"}),
                _ => unreachable!(),
            };
            send_json(&mut ws, &reply).await;
        }

        // Next 2 posts stay unacked in flight, then server drops TCP connection abruptly.
        let _ = recv_json(&mut ws).await;
        let _ = recv_json(&mut ws).await;
        drop(ws);
    })
    .await;

    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 2; // Force remaining ops into queue when socket drops!
    cfg.lane0_reserved_in_flight = 0;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();

    while let Some(ev) = erx.recv().await {
        if matches!(ev, WsExecEvent::Connected { .. }) {
            break;
        }
    }

    let signer = ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let market = test_market();

    for i in 1..=4 {
        exec.submit(
            signed_place(&signer, &market, &format!("cid-{i}"), BASE_TS_NS + i),
            [0; 7],
        )
        .await
        .unwrap();
    }
    let mut first_four = Vec::new();
    while first_four.len() < 4 {
        if let Some(WsExecEvent::PostOutcome { id, outcome, .. }) = erx.recv().await {
            first_four.push((id, outcome));
        }
    }
    assert!(matches!(
        first_four[0],
        (1, PostOutcome::TransmissionFailed { .. })
    ));
    assert!(matches!(
        first_four[1],
        (
            2,
            PostOutcome::RateLimited429 {
                reason: RateLimitReason::AccountPartial,
                retry_after_ms: 375,
                ..
            }
        )
    ));
    assert!(matches!(
        first_four[2],
        (3, PostOutcome::OrderNotFound { .. })
    ));
    assert!(matches!(
        first_four[3],
        (
            4,
            PostOutcome::Uncertain {
                status: Some(502),
                ..
            }
        )
    ));

    // Now send 4 more: with max_in_flight=2, 2 hit wire (unacked -> Uncertain) and 2 stay queued (unsent -> TransmissionFailed).
    for i in 5..=8 {
        exec.submit(
            signed_place(&signer, &market, &format!("cid-{i}"), BASE_TS_NS + i),
            [0; 7],
        )
        .await
        .unwrap();
    }

    let mut uncertain_on_drop = 0usize;
    let mut unsent_on_drop = 0usize;
    let mut saw_stream_lost = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
        match ev {
            WsExecEvent::PostOutcome {
                outcome: PostOutcome::Uncertain { .. },
                ..
            } => uncertain_on_drop += 1,
            WsExecEvent::PostOutcome {
                outcome: PostOutcome::TransmissionFailed { .. },
                ..
            } => unsent_on_drop += 1,
            WsExecEvent::StreamLost { .. } => {
                saw_stream_lost = true;
                break;
            }
            _ => {}
        }
    }
    exec.shutdown().await;

    assert_eq!(uncertain_on_drop, 2);
    assert_eq!(unsent_on_drop, 2);
    assert!(saw_stream_lost);
}

#[tokio::test]
async fn stress_10000_op_churn_proves_zero_leaked_inflight_or_queue_buildup() {
    let server = MockWsServer::start(move |conn_idx, mut ws| async move {
        if conn_idx > 0 {
            return;
        }
        while let Some(msg) = recv_json(&mut ws).await {
            let id = msg["id"].as_u64().unwrap();
            let req_type = msg["request"]["type"].as_str().unwrap_or("");
            let reply = if req_type == "placeOrder" || req_type == "modifyOrder" {
                json!({
                    "type": "post",
                    "id": id,
                    "status": 202,
                    "data": {
                        "orderId": format!("ord-{id}"),
                        "clientId": msg["request"]["payload"]["clientId"],
                        "status": "ACK"
                    }
                })
            } else {
                json!({"type": "post", "id": id, "status": 200, "data": {"status": "canceled"}})
            };
            send_json(&mut ws, &reply).await;
        }
    })
    .await;

    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 50;
    cfg.command_channel_capacity = 2048;
    cfg.event_channel_capacity = 2048;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();

    while let Some(ev) = erx.recv().await {
        if matches!(ev, WsExecEvent::Connected { .. }) {
            break;
        }
    }

    const TOTAL_OPS: usize = 10_000;
    let signer = ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap();
    let market = test_market();

    // Consumer task drains all events concurrently so bounded event_tx never stalls producer.
    let consumer = tokio::spawn(async move {
        let mut completed = 0usize;
        let mut coalesced = 0usize;
        let mut trace_checked = 0usize;
        while completed < TOTAL_OPS {
            match erx.recv().await {
                Some(WsExecEvent::CancelledLocally { trace, .. }) => {
                    assert!(trace[LatencyTrace::STAGE_ENQUEUE] > 0);
                    // One CancelledLocally event resolves both the evicted Place and the coalescing Cancel.
                    completed += 2;
                    coalesced += 1;
                }
                Some(WsExecEvent::PostOutcome { trace, .. }) => {
                    if trace_checked < 100 {
                        assert!(trace[LatencyTrace::STAGE_ENQUEUE] > 0);
                        assert!(
                            trace[LatencyTrace::STAGE_DEQUEUE]
                                >= trace[LatencyTrace::STAGE_ENQUEUE]
                        );
                        assert!(
                            trace[LatencyTrace::STAGE_WRITE] >= trace[LatencyTrace::STAGE_ENCODE]
                        );
                        assert!(trace[LatencyTrace::STAGE_ACK] >= trace[LatencyTrace::STAGE_WRITE]);
                        trace_checked += 1;
                    }
                    completed += 1;
                }
                Some(WsExecEvent::StreamLost { reason, .. }) => {
                    panic!("unexpected StreamLost during 10k churn: {reason}");
                }
                Some(_) => {}
                None => break,
            }
        }
        (completed, coalesced)
    });

    for i in 0..TOTAL_OPS {
        let cid = format!("s-{:08x}", i);
        let op = match i % 4 {
            0 | 1 => signed_place(&signer, &market, &cid, BASE_TS_NS + i as u64),
            2 => signed_cancel(&signer, &format!("s-{:08x}", i - 1), BASE_TS_NS + i as u64),
            _ => signed_cancel_all(&signer, BASE_TS_NS + i as u64),
        };
        let mut trace = [0u64; 7];
        trace[LatencyTrace::STAGE_SIGNAL] = i as u64 + 1;
        exec.submit(op, trace).await.unwrap();
    }

    let (completed, _coalesced) = tokio::time::timeout(Duration::from_secs(15), consumer)
        .await
        .expect("10k op churn timed out")
        .unwrap();
    assert_eq!(completed, TOTAL_OPS);
    assert_eq!(exec.metrics().in_flight.load(Ordering::Relaxed), 0);
    assert_eq!(exec.metrics().lane0_queued.load(Ordering::Relaxed), 0);
    assert_eq!(exec.metrics().lane1_queued.load(Ordering::Relaxed), 0);
    exec.shutdown().await;
}

// ---------------------------------------------------------------------------
// Regression tests for transport liveness, barriers, and lane headroom. All use 127.0.0.1
// and short real-time deadlines with wide margins (paused time would auto-advance while
// socket I/O is pending and fire liveness timers spuriously).
// ---------------------------------------------------------------------------

/// Frames seen by a recording server: `(conn_idx, request type, clientId)`.
type WireLog = Arc<Mutex<Vec<(usize, String, Option<String>)>>>;

/// Server that records every post and replies `202` only when `reply` returns true.
/// It keeps reading (so it answers pings) until the client disconnects.
async fn recording_server<F>(log: WireLog, reply: F) -> MockWsServer
where
    F: Fn(usize, &str) -> bool + Send + Sync + 'static,
{
    let reply = Arc::new(reply);
    MockWsServer::start(move |conn_idx, mut ws| {
        let log = Arc::clone(&log);
        let reply = Arc::clone(&reply);
        async move {
            while let Some(msg) = recv_json(&mut ws).await {
                let id = msg["id"].as_u64().unwrap_or(0);
                let req_type = msg["request"]["type"].as_str().unwrap_or("").to_owned();
                let cid = msg["request"]["payload"]["clientId"]
                    .as_str()
                    .map(str::to_owned);
                log.lock().await.push((conn_idx, req_type.clone(), cid.clone()));
                if reply(conn_idx, &req_type) {
                    send_json(
                        &mut ws,
                        &json!({"type": "post", "id": id, "status": 202,
                                "data": {"orderId": format!("o-{conn_idx}-{id}"), "clientId": cid, "status": "ACK"}}),
                    )
                    .await;
                }
            }
        }
    })
    .await
}

async fn wait_connected(erx: &mut mpsc::Receiver<WsExecEvent>, epoch: u64) {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            Ok(Some(WsExecEvent::Connected { connection_epoch })) if connection_epoch == epoch => {
                return;
            }
            Ok(Some(_)) => {}
            other => panic!("expected Connected epoch {epoch}, got {other:?}"),
        }
    }
}

async fn wait_for_wire(log: &WireLog, n: usize) {
    for _ in 0..200 {
        if log.lock().await.len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("server saw {} frames, expected {n}", log.lock().await.len());
}

fn signer_and_market() -> (ArcusSigner, Market) {
    (
        ArcusSigner::new(SigningKey::from_bytes(&TEST_KEY), TEST_ADDRESS, 0).unwrap(),
        test_market(),
    )
}

#[tokio::test]
async fn venue_never_replies_ack_timeout_is_uncertain_and_zombies_recycle_connection() {
    let log: WireLog = Arc::default();
    let server = recording_server(Arc::clone(&log), |_, _| false).await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 1;
    cfg.ack_timeout = Duration::from_millis(150);
    cfg.zombie_stall_timeout = Duration::from_millis(150);
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    exec.submit(signed_place(&signer, &market, "ack-1", BASE_TS_NS), [0; 7])
        .await
        .unwrap();
    exec.submit(
        signed_place(&signer, &market, "ack-2", BASE_TS_NS + 1),
        [0; 7],
    )
    .await
    .unwrap();

    // Old behaviour (first): the single slot stayed occupied forever. Old behaviour (second):
    // the timeout freed the slot and `ack-2` was written while the venue still counted
    // `ack-1`. Now `ack-1` is Uncertain once, its zombie keeps the slot, and the stalled
    // connection is recycled, which fails `ack-2` as unsent.
    let mut uncertain = Vec::new();
    let mut unsent = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), erx.recv()).await {
            Ok(Some(WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::Uncertain { message, .. },
                ..
            })) => {
                assert!(message.contains("ack_timeout"), "{message}");
                uncertain.push(client_id.unwrap());
            }
            Ok(Some(WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::TransmissionFailed { .. },
                ..
            })) => unsent.push(client_id.unwrap()),
            Ok(Some(WsExecEvent::StreamLost { reason, .. })) => {
                assert!(reason.contains("zombie"), "{reason}");
                break;
            }
            Ok(Some(_)) => {}
            other => panic!("expected ack timeout and zombie recycle, got {other:?}"),
        }
    }
    assert_eq!(uncertain, vec!["ack-1".to_owned()]);
    assert_eq!(unsent, vec!["ack-2".to_owned()]);
    assert_eq!(log.lock().await.len(), 1, "ack-2 must never reach the wire");
    assert_eq!(exec.metrics().ack_timeouts.load(Ordering::Relaxed), 1);
    assert_eq!(exec.metrics().in_flight.load(Ordering::Relaxed), 0);
    exec.shutdown().await;
}

#[tokio::test]
async fn lane0_cancel_is_not_blocked_by_full_lane1() {
    let log: WireLog = Arc::default();
    let server = recording_server(Arc::clone(&log), |_, _| false).await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 3;
    cfg.lane0_reserved_in_flight = 1;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    for i in 0..5_u64 {
        exec.submit(
            signed_place(&signer, &market, &format!("q-{i}"), BASE_TS_NS + i),
            [0; 7],
        )
        .await
        .unwrap();
    }
    wait_for_wire(&log, 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Lane 1 holds at most max_in_flight - reserve = 2 slots.
    assert_eq!(log.lock().await.len(), 2);
    assert_eq!(exec.metrics().lane1_queued.load(Ordering::Relaxed), 3);

    // Old behaviour: all 3 slots held by unanswered places, so the cancel waited forever.
    exec.submit(signed_cancel(&signer, "q-0", BASE_TS_NS + 10), [0; 7])
        .await
        .unwrap();
    wait_for_wire(&log, 3).await;
    let wire = log.lock().await.clone();
    assert_eq!(wire[2].1, "cancelOrder");
    assert_eq!(wire[2].2.as_deref(), Some("q-0"));
    exec.shutdown().await;
}

#[tokio::test]
async fn shutdown_with_in_flight_runs_disconnect_barrier() {
    let log: WireLog = Arc::default();
    let server = recording_server(Arc::clone(&log), |_, _| false).await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_in_flight = 1;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    exec.submit(
        signed_place(&signer, &market, "sd-sent", BASE_TS_NS),
        [0; 7],
    )
    .await
    .unwrap();
    exec.submit(
        signed_place(&signer, &market, "sd-queued", BASE_TS_NS + 1),
        [0; 7],
    )
    .await
    .unwrap();
    wait_for_wire(&log, 1).await;
    exec.shutdown().await;

    // Old behaviour: the worker broke out of its loop and both outcomes were lost.
    let mut uncertain = Vec::new();
    let mut unsent = Vec::new();
    let mut lost = false;
    while let Some(ev) = erx.recv().await {
        match ev {
            WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::Uncertain { .. },
                ..
            } => uncertain.push(client_id.unwrap()),
            WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::TransmissionFailed { .. },
                ..
            } => unsent.push(client_id.unwrap()),
            WsExecEvent::StreamLost { .. } => lost = true,
            _ => {}
        }
    }
    assert_eq!(uncertain, vec!["sd-sent".to_owned()]);
    assert_eq!(unsent, vec!["sd-queued".to_owned()]);
    assert!(lost);
}

#[tokio::test]
async fn rollover_drain_keeps_lane0_flowing_and_times_out_to_uncertain() {
    let log: WireLog = Arc::default();
    // Connection 0 answers only cancels; the place stays unanswered through the drain.
    let server =
        recording_server(Arc::clone(&log), |conn, ty| conn > 0 || ty == "cancelOrder").await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.max_connection_age = Duration::from_millis(60);
    // Wide drain window: the assertions below use event order, not wall-clock bounds.
    cfg.graceful_drain_timeout = Duration::from_secs(3);
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    exec.submit(
        signed_place(&signer, &market, "roll-old", BASE_TS_NS),
        [0; 7],
    )
    .await
    .unwrap();
    wait_for_wire(&log, 1).await;
    // Rollover drain has started (age 60 ms elapsed); drain ends ~3 s later.
    tokio::time::sleep(Duration::from_millis(150)).await;
    exec.submit(signed_cancel(&signer, "roll-old", BASE_TS_NS + 1), [0; 7])
        .await
        .unwrap();
    exec.submit(
        signed_place(&signer, &market, "roll-new", BASE_TS_NS + 2),
        [0; 7],
    )
    .await
    .unwrap();

    // Old behaviour: dispatch was paused for the whole drain, so the cancel was written only
    // after the drain timeout (on the new connection). Deterministic check: the cancel is
    // written on connection 0 and its `PostSent` precedes the drain-timeout `Uncertain`.
    wait_for_wire(&log, 2).await;
    {
        let wire = log.lock().await;
        assert_eq!((wire[1].0, wire[1].1.as_str()), (0, "cancelOrder"));
    }

    let mut cancel_sent_during_drain = false;
    let mut saw_drain_uncertain = false;
    let mut saw_roll = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), erx.recv()).await {
            Ok(Some(WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::Uncertain { message, .. },
                ..
            })) => {
                assert_eq!(client_id.as_deref(), Some("roll-old"));
                assert!(message.contains("drain timeout"), "{message}");
                assert!(
                    cancel_sent_during_drain,
                    "cancel must be written before the drain times out"
                );
                saw_drain_uncertain = true;
            }
            Ok(Some(WsExecEvent::PostSent {
                connection_epoch: 1,
                client_id,
                lane: crate::transport::PriorityLane::Lane0High,
                ..
            })) if client_id.as_deref() == Some("roll-old") => cancel_sent_during_drain = true,
            Ok(Some(WsExecEvent::GracefulRollover { .. })) => saw_roll = true,
            Ok(Some(WsExecEvent::PostOutcome {
                connection_epoch: 2,
                client_id,
                ..
            })) if client_id.as_deref() == Some("roll-new") => break,
            Ok(Some(WsExecEvent::StreamLost { reason, .. })) => panic!("unexpected {reason}"),
            Ok(Some(_)) => {}
            other => panic!("rollover incomplete: {other:?}"),
        }
    }
    assert!(saw_drain_uncertain && saw_roll && cancel_sent_during_drain);
    // Lane-1 place submitted during the drain went out on the NEW connection only.
    let wire = log.lock().await.clone();
    assert!(wire.contains(&(1, "placeOrder".to_owned(), Some("roll-new".to_owned()))));
    assert!(
        !wire
            .iter()
            .any(|(c, _, cid)| *c == 0 && cid.as_deref() == Some("roll-new"))
    );
    exec.shutdown().await;
}

#[tokio::test]
async fn commands_submitted_after_disconnect_fail_and_are_never_sent_after_reconnect() {
    let log: WireLog = Arc::default();
    let log_srv = Arc::clone(&log);
    // Connection 0 drops after the first frame; later connections record and ack.
    let server = MockWsServer::start(move |conn_idx, mut ws| {
        let log = Arc::clone(&log_srv);
        async move {
            while let Some(msg) = recv_json(&mut ws).await {
                let cid = msg["request"]["payload"]["clientId"]
                    .as_str()
                    .map(str::to_owned);
                log.lock()
                    .await
                    .push((conn_idx, "post".to_owned(), cid.clone()));
                if conn_idx == 0 {
                    return;
                }
                send_json(
                    &mut ws,
                    &json!({"type": "post", "id": msg["id"], "status": 202,
                            "data": {"orderId": "o", "clientId": cid, "status": "ACK"}}),
                )
                .await;
            }
        }
    })
    .await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.reconnect_backoff = Duration::from_millis(400);
    cfg.reconnect_backoff_max = Duration::from_millis(400);
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    exec.submit(signed_place(&signer, &market, "dc-1", BASE_TS_NS), [0; 7])
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            Ok(Some(WsExecEvent::StreamLost { .. })) => break,
            Ok(Some(_)) => {}
            other => panic!("expected StreamLost, got {other:?}"),
        }
    }
    // Submitted while offline (during backoff): must fail as unsent, not linger.
    exec.submit(
        signed_place(&signer, &market, "dc-stale", BASE_TS_NS + 1),
        [0; 7],
    )
    .await
    .unwrap();
    let mut stale_failed = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(3), erx.recv()).await {
            Ok(Some(WsExecEvent::PostOutcome {
                client_id,
                outcome: PostOutcome::TransmissionFailed { .. },
                ..
            })) if client_id.as_deref() == Some("dc-stale") => stale_failed = true,
            Ok(Some(WsExecEvent::Connected {
                connection_epoch: 2,
            })) => break,
            Ok(Some(_)) => {}
            other => panic!("expected reconnect, got {other:?}"),
        }
    }
    assert!(stale_failed);
    exec.submit(
        signed_place(&signer, &market, "dc-fresh", BASE_TS_NS + 2),
        [0; 7],
    )
    .await
    .unwrap();
    wait_for_wire(&log, 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let wire = log.lock().await.clone();
    assert_eq!(
        wire,
        vec![
            (0, "post".to_owned(), Some("dc-1".to_owned())),
            (1, "post".to_owned(), Some("dc-fresh".to_owned())),
        ]
    );
    exec.shutdown().await;
}

#[tokio::test]
async fn liveness_timeout_without_inbound_frames_is_a_disconnect() {
    // Server accepts, then never reads (so never pongs) and never writes.
    let server = MockWsServer::start(move |_, ws| async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(ws);
    })
    .await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.ping_interval = Duration::from_millis(50);
    cfg.liveness_timeout = Duration::from_millis(250);
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();
    exec.submit(signed_place(&signer, &market, "live-1", BASE_TS_NS), [0; 7])
        .await
        .unwrap();

    let mut saw_uncertain = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            Ok(Some(WsExecEvent::PostOutcome {
                outcome: PostOutcome::Uncertain { .. },
                ..
            })) => saw_uncertain = true,
            Ok(Some(WsExecEvent::StreamLost { reason, .. })) => {
                assert!(reason.contains("liveness"), "{reason}");
                break;
            }
            Ok(Some(_)) => {}
            other => panic!("expected liveness StreamLost, got {other:?}"),
        }
    }
    assert!(saw_uncertain);
    assert_eq!(exec.metrics().liveness_timeouts.load(Ordering::Relaxed), 1);
    exec.shutdown().await;
}

#[tokio::test]
async fn stalled_event_consumer_does_not_block_lane0_and_latches_overflow() {
    let log: WireLog = Arc::default();
    let server = recording_server(Arc::clone(&log), |_, _| true).await;
    let mut cfg = WsExecutionConfig::new(server.ws_url());
    cfg.event_channel_capacity = 1;
    cfg.event_outbox_capacity = 4;
    cfg.auto_reconnect = false;
    let (exec, mut erx) = WsExecutionTransport::spawn(cfg, ArcusWsCodec).unwrap();
    wait_connected(&mut erx, 1).await;
    let (signer, market) = signer_and_market();

    // 20 acked places produce 40 events; the consumer reads none of them.
    for i in 0..20_u64 {
        exec.submit(
            signed_place(&signer, &market, &format!("bp-{i}"), BASE_TS_NS + i),
            [0; 7],
        )
        .await
        .unwrap();
    }
    wait_for_wire(&log, 20).await;
    // Old behaviour: the loop blocked in `event_tx.send().await` after 1 event, so this
    // cancel never reached the socket.
    exec.submit(signed_cancel(&signer, "bp-0", BASE_TS_NS + 100), [0; 7])
        .await
        .unwrap();
    wait_for_wire(&log, 21).await;
    assert_eq!(log.lock().await[20].1, "cancelOrder");
    assert!(exec.metrics().event_overflow.load(Ordering::Acquire));
    assert!(exec.metrics().events_dropped.load(Ordering::Relaxed) > 0);
    assert!(exec.metrics().take_event_overflow());
    assert!(!exec.metrics().event_overflow.load(Ordering::Acquire));
    exec.shutdown().await;
}
