use super::super::fills::{
    FillsCursorState, FillsPollOutcome, FillsSyncCtx, PollFillsReq, WsEventCtx, apply_arcus_fills,
    poll_arcus_fills_paginated,
};
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::CanaryLoopOptions;
use super::super::reconcile::{apply_ws_order_update, reconcile_pending_maker_orders};
use super::super::venues::ArcusFillSnap;
use super::super::{
    FILLS_BACKFILL_MAX_WEIGHT, FILLS_MAX_PAGES, MAX_FILLS_BUDGET_WAIT_MS, rh_size_step,
    validate_lot_size_steps,
};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, drained_ip_bucket, test_dir, write_test_shm_file};
use crate::exchanges::arcus::private_ws::ArcusWsOrder;
use crate::execution::ExecutionJournal;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_ORDER, ArcusColdStartPacerConfig,
    ArcusThreePoolBudget, IpReadBucketGuard,
};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, MAX_UNRESOLVED_EVIDENCE_ROUNDS,
    MakerOrderState, MakerPlaceSubmit, OrderSide,
};
use aleph_domain::{Clock, SystemClock, VirtualClock};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::json;
use std::fs;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn uncertain_pending_cancel_order_respects_25_weight_per_sec_over_5_min_simulated_clock() {
    let dir = test_dir("reconcile_5min_budget");
    let jpath = dir.join("journal.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: "a-0001-000000000001".to_owned(),
        intent_id: "a-0001-000000000001".to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    oms.request_cancel(1, 1_000);

    let base_ts = 1_700_000_000_000_000_u64;
    let fills: Vec<serde_json::Value> = (0..50_u64)
        .map(|i| {
            json!({
                "tradeId": format!("tr-m99-{i}"),
                "orderId": "oid-m99",
                "clientId": "c-m99",
                "marketId": 99,
                "side": "BUY",
                "size": "0.01",
                "price": "100.0",
                "fee": "0",
                "role": "MAKER",
                "createdAt": base_ts + i * 1_000,
            })
        })
        .collect();
    let server = spawn_fake_venue(FakeVenueState {
        arcus_fills: fills,
        ..Default::default()
    })
    .await;
    let vclock = VirtualClock::new(10_000);
    let api = HttpFakeVenueApi::with_clock(server.base_url.clone(), vclock.clone());

    let mut ip_bucket = IpReadBucketGuard::new(1_500, 25, 10_000, 1).unwrap();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: base_ts + 49 * 1_000,
        ..Default::default()
    };

    let start_ms = vclock.now_unix_ms();
    let end_ms = start_ms + 300_000;
    let mut halted = None;
    while vclock.now_unix_ms() <= end_ms {
        let now_ms = vclock.now_unix_ms();
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        if let Err(err) =
            reconcile_pending_maker_orders(&mut fctx, false, now_ms, 2_000_000, &vclock).await
        {
            halted = Some((err, now_ms));
            break;
        }
        vclock.advance_ms(100);
    }

    let (err, halted_at_ms) = halted.expect("an unresolvable uncertain placement must halt");
    assert!(
        err.to_string().contains("without authoritative evidence"),
        "err={err}"
    );
    assert!(engine.is_halted());
    let ord = oms
        .get(1)
        .expect("the reservation is kept through the halt");
    assert_eq!(ord.state, MakerOrderState::PendingCancel);
    assert_eq!(
        ord.unresolved_evidence_rounds,
        MAX_UNRESOLVED_EVIDENCE_ROUNDS
    );
    let elapsed_s = (halted_at_ms - start_ms) / 1_000 + 1;

    let st = server.state.lock().await;
    let count = |prefix: &str| {
        st.seen_paths
            .iter()
            .filter(|p| p.starts_with(prefix))
            .count()
    };
    let fills_calls = count("GET /v1/fills");
    let open_orders_calls = count("GET /v1/openOrders");
    let history_calls = count("GET /v1/orders");
    let order_calls = count("GET /v1/order/");
    let official_total_weight =
        fills_calls * 70 + open_orders_calls * 20 + history_calls * 20 + order_calls * 2;
    assert!(
        official_total_weight as u64 <= 25 * elapsed_s,
        "official weight {official_total_weight} exceeded the {elapsed_s}s budget"
    );
    assert_eq!(
        open_orders_calls as u32, MAX_UNRESOLVED_EVIDENCE_ROUNDS,
        "one openOrders read per backed-off round"
    );
    assert_eq!(
        history_calls, open_orders_calls,
        "one history read per round"
    );
    assert_eq!(order_calls, 0, "no order_id to look up");
    assert_eq!(fills_calls, 0, "no terminal evidence, so no backfill");
    assert!(ip_bucket.available_tokens(halted_at_ms) > 1_400);
    drop(st);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn underfunded_fills_backfill_defers_without_reading_or_moving_watermark() {
    let clock = SystemClock;
    let dir = test_dir("fills_deferred");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let base_ts = 1_700_000_000_000_000_u64;
    let fills: Vec<serde_json::Value> = (0..60_u64)
        .map(|i| {
            json!({
                "tradeId": format!("tr-{i:03}"), "orderId": "oid-x", "clientId": "c-x",
                "marketId": if i == 58 { 1 } else { 99 }, "side": "BUY", "size": "0.01", "price": "100.0",
                "fee": "0", "role": "MAKER", "createdAt": base_ts + i * 1_000,
            })
        })
        .collect();
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_fills: fills,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = drained_ip_bucket(FILLS_BACKFILL_MAX_WEIGHT - 1, 1_000);
    let mut cursor = FillsCursorState {
        last_fill_ts_us: base_ts,
        ..Default::default()
    };
    let req = PollFillsReq {
        force_poll: true,
        min_interval_ms: 0,
        from_us_override: None,
    };
    let mut fctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut ip_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    let out = poll_arcus_fills_paginated(&mut fctx, 1_000, req, &clock)
        .await
        .unwrap();
    assert_eq!(out, FillsPollOutcome::Deferred);
    assert_eq!(cursor.last_fill_ts_us, base_ts);
    assert_eq!(cursor.last_fills_poll_ms, 0);
    assert!(cursor.applied.is_empty());
    assert!(
        !srv.state
            .lock()
            .await
            .seen_paths
            .iter()
            .any(|p| p.starts_with("GET /v1/fills")),
        "a deferred poll must not spend IP weight on a partial read"
    );

    let mut big_bucket = IpReadBucketGuard::default();
    let mut fctx2 = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut big_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    let out = poll_arcus_fills_paginated(&mut fctx2, 2_000, req, &clock)
        .await
        .unwrap();
    assert_eq!(out, FillsPollOutcome::Complete);
    assert_eq!(cursor.last_fill_ts_us, base_ts + 58 * 1_000);
    assert_eq!(cursor.applied.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fills_backfill_defers_on_low_budget_and_halts_on_oversized_window() {
    let clock = SystemClock;
    let dir = test_dir("fills_defer_halt");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let cid = "a-0001-000000000001";
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    oms.on_place_receipt(1, 200, Some("oid-td".to_owned()), "OPEN");
    oms.request_cancel(1, 1_100);
    let srv_a = spawn_fake_venue(FakeVenueState::default()).await;
    let api_a = HttpFakeVenueApi::new(srv_a.base_url.clone());
    let round_weight =
        ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_ORDER + FILLS_BACKFILL_MAX_WEIGHT;
    let mut ip_bucket = IpReadBucketGuard::new(1_500, 1, 10_000, 5).unwrap();
    let shortfall = u32::try_from(MAX_FILLS_BUDGET_WAIT_MS / 1_000).unwrap() + 10;
    assert!(
        ip_bucket
            .try_acquire(5_000, 1_500 - (round_weight - shortfall))
            .is_allowed()
    );
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    {
        let mut fctx = FillsSyncCtx {
            api: &api_a,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 5_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(oms.get(1).is_some());
    assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, Some(5_000));
    assert!(srv_a.state.lock().await.seen_paths.is_empty());

    let err = {
        let mut fctx = FillsSyncCtx {
            api: &api_a,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(
            &mut fctx,
            false,
            5_000 + MAX_FILLS_BUDGET_WAIT_MS + 1,
            2_000_000,
            &clock,
        )
        .await
        .expect_err("a release deferred past the budget wait must fail closed")
    };
    assert!(err.to_string().contains("without IP budget"), "err={err}");
    assert!(engine.is_halted());
    assert!(oms.get(1).is_some());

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
    cfg.poll_interval_ms = 5;
    let fills: Vec<serde_json::Value> = (0..2_005_u64)
        .map(|i| {
            json!({
                "tradeId": format!("tr-big-{i:04}"),
                "orderId": "oid-m99",
                "clientId": "c-m99",
                "marketId": 99,
                "side": "BUY",
                "size": "0.01",
                "price": "100.0",
                "fee": "0",
                "role": "MAKER",
                "createdAt": now_us + 50_000 + i * 10,
            })
        })
        .collect();
    let srv_b = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        arcus_fills: fills,
        ..Default::default()
    })
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());
    let ws_task = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let _ = ws
            .send(Message::Text(
                json!({ "type": "connected", "connection_id": "conn-tr" })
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
                        "contents": {
                            "isSnapshot": true,
                            "lastSequenceId": 100,
                            "positions": {
                                "1": { "marketId": 1, "marketDisplayName": "NVDA-USD", "side": "LONG", "size": "1.0" }
                            }
                        }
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
        tokio::time::sleep(Duration::from_millis(2_000)).await;
    });
    let api_b = HttpFakeVenueApi::new(srv_b.base_url.clone());
    let j2 = dir.join("j_loop.ndjson");
    let mut cfg2 = cfg.clone();
    cfg2.journal_path = j2;
    let err = run_canary_live_with_api(
        &cfg2,
        true,
        &api_b,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(8),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("an oversized fills window must halt the canary");
    ws_task.abort();
    assert!(err.to_string().contains("exceeds"), "err={err}");
    let st_b = srv_b.state.lock().await;
    let fills_reqs = st_b
        .seen_paths
        .iter()
        .filter(|p| p.starts_with("GET /v1/fills"))
        .count();
    assert_eq!(fills_reqs, FILLS_MAX_PAGES as usize);
    drop(st_b);
    assert!(ExecutionJournal::check_clean_restart(&cfg2.journal_path).is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fills_cursor_stalled_on_one_microsecond_halts_instead_of_completing() {
    let clock = SystemClock;
    let dir = test_dir("exact_cursor_stall");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let base_ts = 1_700_000_000_000_000_u64;
    let exact_from_us = base_ts - 1_000_000;
    let fills: Vec<serde_json::Value> = (0..1_005_u64)
        .map(|i| {
            json!({
                "tradeId": format!("tr-eq-{i:04}"), "orderId": "oid-eq", "clientId": "c-eq",
                "marketId": 99, "side": "BUY", "size": "0.01", "price": "100.0",
                "fee": "0", "role": "MAKER", "createdAt": exact_from_us,
            })
        })
        .collect();
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_fills: fills,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: base_ts,
        ..Default::default()
    };
    let mut fctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut ip_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    let err = poll_arcus_fills_paginated(
        &mut fctx,
        1_000,
        PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: None,
        },
        &clock,
    )
    .await
    .expect_err("a stalled fills cursor must fail closed");
    assert!(
        err.to_string().contains("cursor cannot advance"),
        "err={err}"
    );
    assert!(engine.is_halted());
    assert_eq!(cursor.last_fill_ts_us, base_ts);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fills_pagination_exclusive_to_retrieves_boundary_fills_via_min_ts_plus_one() {
    let clock = SystemClock;
    let dir = test_dir("exclusive_to");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut ip_bucket = IpReadBucketGuard::default();

    let base_ts = 1_700_000_000_000_000_u64;
    let boundary_ts = base_ts + 50_000;
    let mut fills = Vec::new();
    for i in 0..15_u64 {
        fills.push(json!({
            "tradeId": format!("tr-old-{i:02}"), "orderId": "oid-old", "clientId": "c-old",
            "marketId": 99, "side": "BUY", "size": "0.01", "price": "100.0",
            "fee": "0", "role": "MAKER", "createdAt": base_ts + 1_000 + i * 1_000,
        }));
    }
    for i in 0..12_u64 {
        fills.push(json!({
            "tradeId": format!("tr-bnd-{i:02}"), "orderId": "oid-bnd",
            "clientId": format!("c-bnd-{i:02}"),
            "marketId": 1, "side": "BUY", "size": "0.01", "price": "100.0",
            "fee": "0", "role": "MAKER", "createdAt": boundary_ts,
        }));
    }
    for i in 0..995_u64 {
        let market_id = if i < 12 { 1 } else { 99 };
        fills.push(json!({
            "tradeId": format!("tr-new-{i:03}"), "orderId": "oid-new", "clientId": "c-new",
            "marketId": market_id, "side": "BUY", "size": "0.01", "price": "100.0",
            "fee": "0", "role": "MAKER", "createdAt": boundary_ts + 1_000 + i * 1_000,
        }));
    }

    let srv = spawn_fake_venue(FakeVenueState {
        arcus_fills: fills,
        exclusive_fills_to: true,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(server_url(&srv));
    let mut cursor = FillsCursorState {
        last_fill_ts_us: base_ts,
        ..Default::default()
    };
    let mut fctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut ip_bucket,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    let out = poll_arcus_fills_paginated(
        &mut fctx,
        1_000,
        PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: None,
        },
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(out, FillsPollOutcome::Complete);
    assert_eq!(cursor.applied.len(), 24);
    assert_eq!(engine.metrics().passive_fills, 24);
    let _ = fs::remove_dir_all(&dir);
}

fn server_url(srv: &super::fake_server::FakeVenueHandle) -> String {
    srv.base_url.clone()
}

#[tokio::test]
async fn ws_canceled_with_unapplied_partial_fill_keeps_reservation_until_fill_applies() {
    let clock = SystemClock;
    let dir = test_dir("ws_cancel_partial");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut budget =
        ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
    let cid = "a-0001-000000000001";
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    oms.on_place_receipt(1, 200, Some("oid-cp".to_owned()), "OPEN");
    oms.request_cancel(1, 1_100);
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());

    let canceled: ArcusWsOrder = serde_json::from_value(json!({
        "orderId": "oid-cp", "clientId": cid, "marketId": 1, "side": "BUY",
        "status": "CANCELED", "price": "100.0",
        "originalSize": "1.0", "remainingSize": "0.6",
    }))
    .unwrap();
    let mut cursor = FillsCursorState::default();
    let mut ws_state = Default::default();
    let mut wctx = WsEventCtx {
        api: &api,
        arcus_budget: &mut budget,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
        ws_state: &mut ws_state,
    };
    apply_ws_order_update(&mut wctx, &canceled, 2_000, false, &clock)
        .await
        .unwrap();
    let ord = oms
        .get(1)
        .expect("CANCELED with an unapplied fill must stay reserved");
    assert!((ord.unapplied_venue_fill_qty() - 0.4).abs() < 1e-12);
    assert_eq!(oms.due_reconcile_seqs(2_300, true), vec![1]);

    apply_arcus_fills(
        1,
        [ArcusFillSnap {
            trade_id: "tr-cp".to_owned(),
            order_id: "oid-cp".to_owned(),
            client_id: Some(cid.to_owned()),
            market_id: 1,
            side: OrderSide::Buy,
            role: "MAKER".into(),
            qty: Decimal::new(4, 1),
            price: Decimal::from(100),
            fee_usd: None,
            created_at_us: 1_700_000_000_000_000,
        }],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut cursor,
        &clock,
    )
    .unwrap();
    assert!(oms.is_empty());
    assert!((engine.metrics().arc_confirmed_pos - 0.4).abs() < 1e-9);
    assert_eq!(engine.metrics().pending_hedge_count, 1);
    let journal_text = fs::read_to_string(dir.join("j.ndjson")).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(journal_text.lines().last().unwrap()).unwrap();
    assert_eq!(last["event"], "intent_terminal");
    assert_eq!(last["status"], "canceled");
    let filled: f64 = last["filled_qty"].as_str().unwrap().parse().unwrap();
    assert!((filled - 0.4).abs() < 1e-12);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unparsable_fill_fails_closed_and_dedup_keys_on_order_and_trade() {
    let clock = SystemClock;
    let dir = test_dir("fill_parse_dedup");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();
    let mut seen = Default::default();
    let mut fill = ArcusFillSnap {
        trade_id: "tr-1".to_owned(),
        order_id: "oid-a".to_owned(),
        client_id: None,
        market_id: 1,
        side: OrderSide::Buy,
        role: "MAKER".into(),
        qty: Decimal::ZERO,
        price: Decimal::from(100),
        fee_usd: None,
        created_at_us: 1_700_000_000_000_000,
    };
    let err = apply_arcus_fills(
        1,
        [fill.clone()],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut seen,
        &clock,
    )
    .expect_err("an unparsable fill must fail closed");
    assert!(err.to_string().contains("unusable size/price"), "{err}");
    assert!(engine.is_halted());
    assert!(seen.applied.is_empty());

    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    fill.qty = Decimal::new(1, 1);
    apply_arcus_fills(
        1,
        [fill.clone()],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut seen,
        &clock,
    )
    .unwrap();
    apply_arcus_fills(
        1,
        [fill.clone()],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut seen,
        &clock,
    )
    .unwrap();
    let other_side = ArcusFillSnap {
        order_id: "oid-b".to_owned(),
        ..fill.clone()
    };
    apply_arcus_fills(
        1,
        [other_side.clone()],
        &mut engine,
        &mut oms,
        &mut journal,
        &mut seen,
        &clock,
    )
    .unwrap();
    assert_eq!(engine.metrics().passive_fills, 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lot_size_must_be_a_multiple_of_both_venue_steps() {
    let rh = rh_size_step(2).unwrap();
    assert_eq!(rh, Decimal::new(1, 2));
    validate_lot_size_steps(0.01, Decimal::new(1, 3), rh).unwrap();
    validate_lot_size_steps(0.05, Decimal::new(1, 2), rh).unwrap();
    assert!(validate_lot_size_steps(0.015, Decimal::new(1, 3), rh).is_err());
    assert!(validate_lot_size_steps(0.01, Decimal::new(1, 1), rh).is_err());
    assert!(rh_size_step(13).is_err());
}
