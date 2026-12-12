use super::super::classify_rate_limit_error;
use super::super::fills::{
    CancelBudgetRef, FillsCursorState, WsEventCtx, apply_arcus_fills, handle_cancel_rpc_outcome,
};
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::CanaryLoopOptions;
use super::super::reconcile::apply_ws_order_update;
use super::super::venues::{ArcusFillSnap, LiveVenueApi};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::exchanges::arcus::{ExecutionError, private_ws::ArcusWsOrder};
use crate::execution::ExecutionJournal;
use crate::order_budget::{ArcusColdStartPacerConfig, ArcusThreePoolBudget};
use crate::strategy::arcus_rh_turnover::{
    ARCUS_JOURNAL_VENUE, ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine,
    CancelRpcOutcome, MakerPlaceSubmit, OrderSide, QuoteActionKind, TurnoverIntentOpenInput,
    VenueBook, format_arcus_client_id, turnover_intent_open_record,
};
use aleph_domain::{Clock, VirtualClock};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::json;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn advance_virtual_clock_stepped(clock: &VirtualClock, total_ms: u64, step_ms: u64) {
    let mut remaining = total_ms;
    while remaining > 0 {
        let step = remaining.min(step_ms);
        tokio::time::sleep(Duration::from_millis(step)).await;
        clock.advance_ms(step);
        remaining -= step;
    }
}

#[tokio::test]
async fn ws_private_fills_skip_steady_state_rest_and_stream_lost_falls_back_to_rest() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("ws_private_fills");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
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
    cfg.poll_interval_ms = 20;

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 1.0,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let st_for_ws = server.state.clone();
    let fills_during_ws = Arc::new(AtomicUsize::new(0));
    let fills_during_ws_clone = fills_during_ws.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}");

    let ws_clock = clock.clone();
    let ws_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-test-1" })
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
                        "type": "subscribed",
                        "channel": "orders",
                        "contents": {
                            "isSnapshot": true,
                            "lastSequenceId": 100,
                            "openOrders": [],
                            "recentClosedOrders": []
                        }
                    }),
                    "userFills" => json!({
                        "type": "subscribed",
                        "channel": "userFills",
                        "contents": { "isSnapshot": true, "fills": [] }
                    }),
                    "positions" => json!({
                        "type": "subscribed",
                        "channel": "positions",
                        "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                    }),
                    _ => json!({
                        "type": "subscribed",
                        "channel": "account",
                        "contents": {
                            "isSnapshot": true,
                            "accountIndex": 0,
                            "accountEquity": "250.0",
                            "freeCollateral": "250.0",
                            "netQuoteBalance": "250.0",
                            "lastSequenceId": 100
                        }
                    }),
                };
                let _ = ws.send(Message::Text(ack.to_string().into())).await;
            }
        }

        advance_virtual_clock_stepped(&ws_clock, 60, 10).await;
        let snap_baseline = {
            let s = st_for_ws.lock().await;
            s.seen_paths
                .iter()
                .filter(|p| p.starts_with("GET /v1/fills"))
                .count()
        };
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_pos = 1.0;
        }
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "orders",
                    "isSnapshot": false,
                    "contents": [{
                        "orderId": "oid-ws-1",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "status": "OPEN",
                        "timeInForce": "ALO",
                        "price": "99.99",
                        "originalSize": "1.0",
                        "remainingSize": "1.0",
                        "sequenceNumber": 101
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-ws-1",
                        "orderId": "oid-ws-1",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "size": "1.0",
                        "price": "99.99",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": now_ns / 1_000,
                        "sequenceNumber": 102
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        advance_virtual_clock_stepped(&ws_clock, 80, 10).await;
        {
            let mut s = st_for_ws.lock().await;
            s.arcus_pos = 0.0;
        }
        let _ = ws
            .send(Message::Text(
                json!({
                    "type": "channel_data",
                    "channel": "userFills",
                    "isSnapshot": false,
                    "contents": [{
                        "tradeId": "tr-ws-2",
                        "orderId": "oid-ws-2",
                        "clientId": "a-0001-000000000002",
                        "marketId": 1,
                        "side": "SELL",
                        "size": "1.0",
                        "price": "100.01",
                        "fee": "0",
                        "role": "MAKER",
                        "createdAt": now_ns / 1_000 + 1,
                        "sequenceNumber": 103
                    }]
                })
                .to_string()
                .into(),
            ))
            .await;
        advance_virtual_clock_stepped(&ws_clock, 120, 10).await;

        let fills_now = {
            let s = st_for_ws.lock().await;
            s.seen_paths
                .iter()
                .filter(|p| p.starts_with("GET /v1/fills"))
                .count()
        };
        fills_during_ws_clone.store(fills_now.saturating_sub(snap_baseline), Ordering::SeqCst);
        let _ = ws.close(None).await;
    });

    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone());

    let missing_terminal = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 10,
            hedge_verify_max_attempts: 2,
            hedge_verify_retry_ms: 5,
            max_ticks: Some(25),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("missing per-order terminal history must block clean shutdown");
    assert!(
        missing_terminal
            .to_string()
            .contains("without terminal evidence")
    );

    let _ = ws_task.await;
    let steady_state_fills = fills_during_ws.load(Ordering::SeqCst);
    assert_eq!(
        steady_state_fills, 0,
        "steady-state REST /v1/fills polls must be 0 while ArcusPrivateWs is healthy"
    );
    let st = server.state.lock().await;
    let send_tx_count = st
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("POST /api/v1/sendTx"))
        .count();
    assert!(
        send_tx_count >= 2,
        "WS Maker fills must dispatch RH IOC hedges without needing REST /v1/fills: {:?}",
        st.seen_paths
    );
    let expected_backfill = format!("GET /v1/fills?from={}", now_ns / 1_000 + 1 - 1_000_000);
    assert!(
        st.seen_paths
            .iter()
            .any(|p| p.starts_with(&expected_backfill)),
        "expected StreamLost fallback to resume REST /v1/fills at WS watermark, paths={:?}",
        st.seen_paths
    );
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rate_limited_variant_and_transmission_failed_classified_safely() {
    let rl_err: anyhow::Error = ExecutionError::RateLimited {
        path: "/v1/placeOrder",
        reason: "account_empty".to_owned(),
        retry_after_ms: Some(1_500),
        client_id: None,
        client_ids: Vec::new(),
        message: "pool exhausted".to_owned(),
    }
    .into();
    assert_eq!(classify_rate_limit_error(&rl_err), Some(Some(1_500)));

    for (text, expected) in [
        (r#"HTTP 429: {"retryAfterMs":1800}"#, Some(Some(1800))),
        (
            r#"HTTP 429: {"retryAfterMs":null,"orderId":9000}"#,
            Some(None),
        ),
        ("HTTP 429: retryAfterMs=-400", Some(None)),
        ("rejected order id=90429 with price 405.1", None),
    ] {
        assert_eq!(
            classify_rate_limit_error(&anyhow::anyhow!("{text}")),
            expected
        );
    }

    let cancel_rl = LiveVenueApi::classify_cancel_error(
        ExecutionError::RateLimited {
            path: "/v1/cancelOrder",
            reason: "ip".to_owned(),
            retry_after_ms: Some(2_000),
            client_id: None,
            client_ids: Vec::new(),
            message: "ip rate-limited".to_owned(),
        }
        .into(),
    );
    assert!(matches!(
        cancel_rl,
        CancelRpcOutcome::RateLimited {
            retry_after_ms: Some(2_000),
            ..
        }
    ));

    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 9,
        side: OrderSide::Buy,
        client_id: "a-0001-000000000009".to_owned(),
        intent_id: "i9".to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    let mut budget =
        ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
    let err = handle_cancel_rpc_outcome(
        9,
        cancel_rl,
        CancelBudgetRef::ThreePool(&mut budget),
        &mut engine,
        &mut oms,
        VirtualClock::new(1_704_067_200_000).now_unix_ms(),
        "test cancel",
    )
    .unwrap_err();
    assert!(err.to_string().contains("rate-limited"), "err={err}");
    assert!(engine.is_halted());
    assert!(oms.get(9).is_some(), "slot must stay reserved on 429");

    let tx_fail: anyhow::Error = ExecutionError::TransmissionFailed {
        path: "/v1/placeOrder",
        message: "OrderTransmissionFailed".to_owned(),
    }
    .into();
    assert_eq!(classify_rate_limit_error(&tx_fail), None);
    assert!(matches!(
        tx_fail.downcast_ref::<ExecutionError>(),
        Some(ExecutionError::TransmissionFailed { .. })
    ));
}

#[tokio::test]
async fn apply_arcus_fills_and_ws_terminal_refuse_cross_order_identity_conflict() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("oms_p1_conflict");
    let jpath = dir.join("j.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let cfg = ArcusRhTurnoverConfig {
        entry_edge_bps: -1.0,
        fx_drag_bps: 0.0,
        ..Default::default()
    };
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut budget =
        ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::with_clock(srv.base_url.clone(), clock.clone());

    let step = engine
        .on_book(
            1_000,
            VenueBook {
                bid_px: 99.98,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 1_000,
                receipt_ms: 1_000,
            },
            VenueBook {
                bid_px: 99.99,
                ask_px: 100.01,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 1_000,
                receipt_ms: 1_000,
            },
        )
        .unwrap();
    let mut buy_seq = None;
    let mut sell_seq = None;
    for act in step.quote_slice().iter().flatten() {
        if let QuoteActionKind::PlacePostOnly {
            side,
            price,
            qty,
            order_seq,
        } = *act
        {
            let cid = format_arcus_client_id(1, order_seq).unwrap();
            journal
                .append(
                    &turnover_intent_open_record(TurnoverIntentOpenInput {
                        intent_id: &cid,
                        venue: ARCUS_JOURNAL_VENUE,
                        market_id: 1,
                        kind: "arcus_alo_maker",
                        side,
                        qty,
                        price,
                        journal_ms: 1_000,
                    })
                    .unwrap(),
                )
                .unwrap();
            oms.on_place_submit(MakerPlaceSubmit {
                order_seq,
                side,
                client_id: cid.clone(),
                intent_id: cid,
                price,
                qty,
                now_ms: 1_000,
            });
            match side {
                OrderSide::Buy => {
                    oms.on_place_receipt(order_seq, 200, Some("ord-A".to_owned()), "OPEN");
                    buy_seq = Some((order_seq, qty, price));
                }
                OrderSide::Sell => {
                    oms.on_place_receipt(order_seq, 202, None, "ACK");
                    sell_seq = Some((order_seq, qty, price));
                }
            }
        }
    }
    let (seq_a, qty_a, px_a) = buy_seq.expect("buy slot A");
    let (seq_b, qty_b, _px_b) = sell_seq.expect("sell slot B");
    let cid_a = oms.get(seq_a).unwrap().client_id.clone();
    let cid_b = oms.get(seq_b).unwrap().client_id.clone();

    let (worst_long_before, worst_short_before) = engine.arc_worst_case_bounds();
    assert!((worst_long_before - qty_a).abs() < 1e-9);
    assert!((worst_short_before + qty_b).abs() < 1e-9);

    let mut cursor = FillsCursorState::default();
    apply_arcus_fills(
        1,
        [ArcusFillSnap {
            trade_id: "tr-conflict-1".to_owned(),
            order_id: "ord-A".to_owned(),
            client_id: Some(cid_b.clone()),
            market_id: 1,
            side: OrderSide::Buy,
            role: "MAKER".into(),
            qty: Decimal::try_from(qty_a).unwrap(),
            price: Decimal::try_from(px_a).unwrap(),
            fee_usd: Some(Decimal::ZERO),
            created_at_us: 1_700_000_000_000_000,
        }],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut cursor,
        &clock,
    )
    .unwrap();

    assert_eq!(oms.len(), 2);
    assert!(oms.reserved_qty(seq_a).is_some_and(|r| r > Decimal::ZERO));
    assert!(oms.reserved_qty(seq_b).is_some_and(|r| r > Decimal::ZERO));
    assert!(oms.needs_reconciliation(seq_a));
    assert!(oms.needs_reconciliation(seq_b));
    assert_eq!(oms.due_reconcile_seqs(2_000, true), vec![seq_a, seq_b]);

    let jraw = fs::read_to_string(&jpath).unwrap();
    assert!(!jraw.contains("intent_terminal"));

    assert!((engine.metrics().arc_confirmed_pos - qty_a).abs() < 1e-9);
    assert_eq!(engine.metrics().pending_hedge_count, 1);
    let (worst_long_after, worst_short_after) = engine.arc_worst_case_bounds();
    assert!((worst_long_after - 2.0 * qty_a).abs() < 1e-9);
    assert!((worst_short_after - (qty_a - qty_b)).abs() < 1e-9);

    let ws_conflict: ArcusWsOrder = serde_json::from_value(json!({
        "orderId": "ord-A", "clientId": cid_b, "marketId": 1, "side": "BUY",
        "status": "CANCELED", "price": "100.0",
        "originalSize": "1.0", "remainingSize": "1.0",
    }))
    .unwrap();
    let mut ws_state = Default::default();
    {
        let mut wctx = WsEventCtx {
            api: &api,
            arcus_budget: &mut budget,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
            ws_state: &mut ws_state,
        };
        apply_ws_order_update(&mut wctx, &ws_conflict, 3_000, false, &clock)
            .await
            .unwrap();
    }
    assert_eq!(oms.len(), 2);
    let jraw2 = fs::read_to_string(&jpath).unwrap();
    assert!(!jraw2.contains("intent_terminal"));

    apply_arcus_fills(
        1,
        [ArcusFillSnap {
            trade_id: "tr-clean-a".to_owned(),
            order_id: "ord-A".to_owned(),
            client_id: Some(cid_a),
            market_id: 1,
            side: OrderSide::Buy,
            role: "MAKER".into(),
            qty: Decimal::try_from(qty_a).unwrap(),
            price: Decimal::try_from(px_a).unwrap(),
            fee_usd: Some(Decimal::ZERO),
            created_at_us: 1_700_000_000_001_000,
        }],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut cursor,
        &clock,
    )
    .unwrap();
    assert!(oms.get(seq_a).is_none());

    let ws_clean_b: ArcusWsOrder = serde_json::from_value(json!({
        "orderId": "ord-B", "clientId": cid_b, "marketId": 1, "side": "SELL",
        "status": "CANCELED", "price": "100.01",
        "originalSize": format!("{qty_b}"), "remainingSize": format!("{qty_b}"),
    }))
    .unwrap();
    {
        let mut wctx = WsEventCtx {
            api: &api,
            arcus_budget: &mut budget,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
            ws_state: &mut ws_state,
        };
        apply_ws_order_update(&mut wctx, &ws_clean_b, 4_000, false, &clock)
            .await
            .unwrap();
    }
    assert!(oms.is_empty());
    let jraw3 = fs::read_to_string(&jpath).unwrap();
    assert_eq!(jraw3.matches("\"intent_terminal\"").count(), 2);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn configured_ws_blocks_entries_until_initial_snapshots_then_places_quotes() {
    let clock = VirtualClock::new(1_704_067_200_000);
    let dir = test_dir("ws_startup_gate");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.poll_interval_ms = 20;

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        ..Default::default()
    })
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());
    let st_ws = server.state.clone();
    let places_before_snap = Arc::new(AtomicUsize::new(0));
    let places_before_snap_ws = places_before_snap.clone();
    let ws_clock = clock.clone();
    let ws_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        for _ in 0..4 {
            let _ = ws.next().await;
        }
        // Hold off sending OrdersSnapshot/FillsSnapshot for ~90ms while ticks and VirtualClock advance.
        advance_virtual_clock_stepped(&ws_clock, 90, 10).await;
        places_before_snap_ws.store(st_ws.lock().await.seen_arcus_places.len(), Ordering::SeqCst);
        for msg in [
            json!({
                "type": "subscribed", "channel": "orders",
                "contents": { "isSnapshot": true, "lastSequenceId": 10, "openOrders": [], "recentClosedOrders": [] }
            }),
            json!({
                "type": "subscribed", "channel": "userFills",
                "contents": { "isSnapshot": true, "fills": [] }
            }),
        ] {
            let _ = ws.send(Message::Text(msg.to_string().into())).await;
        }
        advance_virtual_clock_stepped(&ws_clock, 120, 10).await;
        let _ = ws.close(None).await;
    });

    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone());
    let _ = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 3_000,
            max_ticks: Some(12),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await;
    let _ = ws_task.await;
    assert_eq!(
        places_before_snap.load(Ordering::SeqCst),
        0,
        "must not submit entries while ArcusPrivateWs snapshots are pending"
    );
    let places_after = server.state.lock().await.seen_arcus_places.len();
    assert!(
        places_after > 0,
        "expected entries once OrdersSnapshot + FillsSnapshot mark WS healthy"
    );
    let _ = fs::remove_dir_all(&dir);
}
