use super::super::live::run_canary_live_with_api;
use super::super::live_ops::CanaryLoopOptions;
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::execution::ExecutionJournal;
use crate::strategy::arcus_rh_turnover::MAX_UNRESOLVED_EVIDENCE_ROUNDS;
use aleph_domain::{Clock, MonotonicNs, SystemClock, VirtualClock};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

// Exercise real loopback delays and reconnects against a single synthetic
// venue timeline. A wall-clock correction on the test host is a separate
// failure mode, covered by the explicit regression test below.
#[derive(Clone, Copy)]
struct ReconnectClock {
    origin: Instant,
    unix_ns: u64,
}

impl Clock for ReconnectClock {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        SystemClock.now_monotonic_ns()
    }

    fn monotonic_at(&self, instant: Instant) -> Option<MonotonicNs> {
        SystemClock.monotonic_at(instant)
    }

    fn now_unix_ns(&self) -> u64 {
        self.unix_ns + u64::try_from(self.origin.elapsed().as_nanos()).unwrap()
    }
}

#[test]
fn backward_wall_clock_still_halts_before_maker_release() {
    use crate::strategy::arcus_rh_turnover::{
        ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, HaltReason, OrderSide,
    };

    let clock = VirtualClock::new(5_000);
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    engine
        .reconcile_positions(clock.now_unix_ms(), 0.0, 0.0)
        .unwrap();
    clock.set_ms(4_560);
    let error = engine
        .on_cancel_ack(clock.now_unix_ms(), OrderSide::Buy, None)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "monotonic clock regression: now_ms=4560 < last_callback_ms=5000"
    );
    assert_eq!(engine.halt_reason(), Some(HaltReason::ClockRegression));
    assert_eq!(engine.metrics().last_callback_ms, 5_000);
}

#[tokio::test]
async fn private_ws_reconnect_recovers_outage_fills_and_positions_mismatch_blocks_quotes() {
    let clock = ReconnectClock {
        origin: Instant::now(),
        unix_ns: SystemClock.now_unix_ns(),
    };
    let dir = test_dir("ws_reconnect_outage");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    let now_us = now_ns / 1_000;
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.hedge_delay_ms = 20;
    cfg.poll_interval_ms = 15;

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 0.25,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let st_for_ws = server.state.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}");

    let t0_us = now_us + 50_000;
    let t_outage_ws_us = t0_us + 5_000;
    let t_outage_rest_us = t0_us + 10_000;
    let t_live_after_us = t0_us + 200_000;

    let saw_nfills_500 = Arc::new(AtomicBool::new(false));
    let saw_nfills_clone = saw_nfills_500.clone();

    let ws_task = tokio::spawn(async move {
        let Ok((stream1, _)) = listener.accept().await else {
            return;
        };
        let mut ws1 = accept_async(stream1).await.unwrap();
        let _ = ws1
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-1" })
                    .to_string()
                    .into(),
            ))
            .await;
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws1.next().await {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let ch = v["channel"].as_str().unwrap_or("");
                if ch == "userFills"
                    && v["nFills"].as_u64() == Some(500)
                    && v.get("snapshot").is_none()
                {
                    saw_nfills_clone.store(true, Ordering::SeqCst);
                }
                let ack = match ch {
                    "orders" => json!({
                        "type": "subscribed", "channel": "orders",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                    }),
                    "userFills" => json!({
                        "type": "subscribed", "channel": "userFills",
                        "contents": { "isSnapshot": true, "fills": [] }
                    }),
                    "positions" => json!({
                        "type": "subscribed", "channel": "positions",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                    }),
                    _ => json!({
                        "type": "subscribed", "channel": "account",
                        "contents": {
                            "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                            "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                        }
                    }),
                };
                let _ = ws1.send(Message::Text(ack.to_string().into())).await;
            }
        }
        // Private and REST fills carry the venue order ID returned by the
        // fake placement endpoint for the same client order.
        tokio::time::sleep(Duration::from_millis(40)).await;
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_pos = 0.25;
            s.arcus_fills.push(json!({
                "tradeId": "tr-before-ws",
                "orderId": "oid-a-0001-000000000001",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "size": "0.25",
                "price": "99.99",
                "fee": "0",
                "role": "MAKER",
                "createdAt": t0_us
            }));
        }
        let _ = ws1
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-before-ws",
                        "orderId": "oid-a-0001-000000000001",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "size": "0.25",
                        "price": "99.99",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": t0_us,
                        "sequenceNumber": 101
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        {
            let mut s = st_for_ws.lock().await;
            s.arcus_fills.push(json!({
                "tradeId": "tr-outage-ws",
                "orderId": "oid-a-0001-000000000002",
                "clientId": "a-0001-000000000002",
                "marketId": 1,
                "side": "BUY",
                "size": "0.25",
                "price": "99.99",
                "fee": "0",
                "role": "MAKER",
                "createdAt": t_outage_ws_us
            }));
            s.arcus_fills.push(json!({
                "tradeId": "tr-outage-rest",
                "orderId": "oid-a-0001-000000000003",
                "clientId": "a-0001-000000000003",
                "marketId": 1,
                "side": "SELL",
                "size": "0.25",
                "price": "100.01",
                "fee": "0",
                "role": "MAKER",
                "createdAt": t_outage_rest_us
            }));
            // Net after tr-before-ws (+0.25), tr-outage-ws (+0.25), and tr-outage-rest (-0.25)
            // is +0.25 until tr-live-after (-0.25) is emitted on ws2.
            s.arcus_pos = 0.25;
        }
        let _ = ws1.close(None).await;
        drop(ws1);

        let Ok((stream2, _)) = listener.accept().await else {
            return;
        };
        let mut ws2 = accept_async(stream2).await.unwrap();
        let _ = ws2
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-2" })
                    .to_string()
                    .into(),
            ))
            .await;
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws2.next().await {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let ch = v["channel"].as_str().unwrap_or("");
                let ack = match ch {
                    "orders" => json!({
                        "type": "subscribed", "channel": "orders",
                        "contents": {
                            "isSnapshot": true,
                            "lastSequenceId": 110,
                            "openOrders": [],
                            "recentClosedOrders": [{
                                "orderId": "oid-a-0001-000000000003",
                                "clientId": "a-0001-000000000003",
                                "marketId": 1,
                                "side": "SELL",
                                "status": "FILLED",
                                "timeInForce": "ALO",
                                "price": "100.01",
                                "originalSize": "0.25",
                                "remainingSize": "0",
                                "createdAt": t_outage_rest_us,
                                "sequenceNumber": 109
                            }]
                        }
                    }),
                    "userFills" => json!({
                        "type": "subscribed", "channel": "userFills",
                        "contents": {
                            "isSnapshot": true,
                            "fills": [{
                                "tradeId": "tr-outage-ws",
                                "orderId": "oid-a-0001-000000000002",
                                "clientId": "a-0001-000000000002",
                                "marketId": 1,
                                "side": "BUY",
                                "size": "0.25",
                                "price": "99.99",
                                "fee": "0",
                                "role": "MAKER",
                                "createdAt": t_outage_ws_us,
                                "sequenceNumber": 108
                            }]
                        }
                    }),
                    "positions" => json!({
                        "type": "subscribed", "channel": "positions",
                        "contents": {
                            "isSnapshot": true,
                            "lastSequenceId": 110,
                            "positions": [{
                                "marketId": 1,
                                "marketDisplayName": "NVDA-USD",
                                "side": "LONG",
                                "size": "0.25",
                                "sequenceNumber": 110
                            }]
                        }
                    }),
                    _ => json!({
                        "type": "subscribed", "channel": "account",
                        "contents": {
                            "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                            "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 110
                        }
                    }),
                };
                let _ = ws2.send(Message::Text(ack.to_string().into())).await;
            }
        }
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_fills.push(json!({
                "tradeId": "tr-live-after",
                "orderId": "oid-a-0001-000000000004",
                "clientId": "a-0001-000000000004",
                "marketId": 1,
                "side": "SELL",
                "size": "0.25",
                "price": "100.01",
                "fee": "0",
                "role": "MAKER",
                "createdAt": t_live_after_us
            }));
            s.arcus_pos = 0.0;
        }
        let _ = ws2
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-live-after",
                        "orderId": "oid-a-0001-000000000004",
                        "clientId": "a-0001-000000000004",
                        "marketId": 1,
                        "side": "SELL",
                        "size": "0.25",
                        "price": "100.01",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": t_live_after_us,
                        "sequenceNumber": 111
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        let _ = ws2
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "positions",
                    "isSnapshot": false,
                    "contents": {
                        "lastSequenceId": 111,
                        "positions": []
                    }
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    });

    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock);
    let missing_terminal = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 5,
            hedge_verify_initial_delay_ms: Some(0),
            hedge_verify_max_attempts: 2,
            hedge_verify_retry_ms: 5,
            max_ticks: Some(40),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("missing per-order terminal history must block clean shutdown");
    let restart_err = ExecutionJournal::check_clean_restart(&cfg.journal_path)
        .expect_err("a missing maker terminal must leave the journal dirty")
        .to_string();
    let pending = crate::runtime::RecoveryJournal::inspect_recovery(&cfg.journal_path)
        .unwrap()
        .unresolved;
    assert!(!pending.is_empty());
    assert!(restart_err.contains(&format!("unresolved intents ({})", pending.len())));
    assert!(pending.keys().all(|id| !restart_err.contains(id)));
    // The live loop and shutdown verification both consume reconciliation rounds.
    // Which one reaches its limit first depends on when the socket reconnects.
    let reason = missing_terminal.to_string();
    if let Some((client_id, detail)) = reason
        .strip_prefix("Arcus order ")
        .and_then(|message| message.split_once(" unresolved "))
    {
        assert_eq!(
            detail,
            format!(
                "without authoritative evidence after {MAX_UNRESOLVED_EVIDENCE_ROUNDS} reconcile rounds: absent from /v1/openOrders, /v1/order and /v1/orders"
            )
        );
        assert!(
            pending.contains_key(client_id),
            "missing unresolved maker intent"
        );
    } else {
        assert_eq!(
            reason,
            "cancel-all left maker reservations or unresolved order intents without terminal evidence"
        );
    }
    let _ = ws_task.await;
    assert!(
        saw_nfills_500.load(Ordering::SeqCst),
        "must subscribe userFills with snapshot enabled and nFills=500"
    );
    let st = server.state.lock().await;
    let send_tx_count = st
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert_eq!(
        send_tx_count, 4,
        "all 4 fills must hedge once each: {:?}",
        st.seen_paths
    );
    assert!(
        st.seen_paths.iter().any(|p| p.starts_with("GET /v1/fills")),
        "reconnect barrier must run REST /v1/fills backfill before restoring healthy state"
    );
    assert!(st.rh_pos.abs() < 1e-9, "rh_pos={} must end flat", st.rh_pos);
    drop(st);
    let _ = fs::remove_dir_all(&dir);

    let dir2 = test_dir("ws_pos_drift");
    let shm2 = dir2.join("bbo.shm");
    write_test_shm_file(
        &shm2,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let cfg2 = base_live_test_cfg(&dir2, &shm2);
    let srv2 = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        ..Default::default()
    })
    .await;
    let st2_ws = srv2.state.clone();
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws2_url = format!("ws://{}", listener2.local_addr().unwrap());
    let ws2_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener2.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-pos" })
                    .to_string()
                    .into(),
            ))
            .await;
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                let ch = v["channel"].as_str().unwrap_or("");
                let ack = match ch {
                    "orders" => json!({
                        "type": "subscribed", "channel": "orders",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                    }),
                    "userFills" => json!({
                        "type": "subscribed", "channel": "userFills",
                        "contents": { "isSnapshot": true, "fills": [] }
                    }),
                    "positions" => json!({
                        "type": "subscribed", "channel": "positions",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                    }),
                    _ => json!({
                        "type": "subscribed", "channel": "account",
                        "contents": {
                            "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                            "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                        }
                    }),
                };
                let _ = ws.send(Message::Text(ack.to_string().into())).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let mut s = st2_ws.lock().await;
            s.arcus_pos = 1.5;
        }
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "positions",
                    "isSnapshot": false,
                    "contents": {
                        "positions": [{
                            "marketId": 1,
                            "marketDisplayName": "NVDA-USD",
                            "side": "LONG",
                            "size": "1.5",
                            "sequenceNumber": 105
                        }]
                    }
                })
                .to_string()
                .into(),
            ))
            .await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    });

    let api2 = HttpFakeVenueApi::with_clock(srv2.base_url.clone(), clock);
    let err = run_canary_live_with_api(
        &cfg2,
        true,
        &api2,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(40),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws2_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .unwrap_err();
    let _ = ws2_task.await;
    assert!(
        err.to_string().contains("position drift"),
        "expected fail-closed position drift halt, got: {err}"
    );
    let _ = fs::remove_dir_all(&dir2);
}
