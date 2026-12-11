use super::super::MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS;
use super::super::fills::{FillsCursorState, FillsSyncCtx, apply_arcus_fills};
use super::super::reconcile::{reconcile_pending_maker_orders, reconcile_round_weight};
use super::super::venues::ArcusFillSnap;
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{drained_ip_bucket, open_pending_cancel_oms, test_dir};
use crate::execution::ExecutionJournal;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_ORDER, IpReadBucketGuard,
};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, MAX_UNRESOLVED_EVIDENCE_ROUNDS,
    MakerOrderState, MakerPlaceSubmit, OrderSide,
};
use aleph_domain::SystemClock;
use rust_decimal::Decimal;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn venue_filled_order_without_fill_keeps_reservation_then_halts() {
    let clock = SystemClock;
    let dir = test_dir("filled_no_fill");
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
    oms.on_place_receipt(1, 202, Some("oid-f1".to_owned()), "ACK");
    oms.set_order_id(1, "oid-f1");
    assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());

    let mut init = FakeVenueState::default();
    init.arcus_order_lookup.insert(
        "oid-f1".to_owned(),
        vec![(
            200,
            json!({
                "orderId": "oid-f1",
                "clientId": cid,
                "marketId": 1,
                "side": "BUY",
                "status": "FILLED",
                "price": "100.0",
                "originalSize": "1.0",
                "remainingSize": "0",
                "updatedAt": 1,
            }),
        )],
    );
    let srv = spawn_fake_venue(init).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };

    let mut now_ms = 10_000_u64;
    let mut halted = None;
    for _ in 0..(MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS + 2) {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        match reconcile_pending_maker_orders(&mut fctx, true, now_ms, 2_000_000, &clock).await {
            Ok(()) => {
                assert!(
                    oms.get(1).is_some(),
                    "FILLED without a fill must not release"
                );
            }
            Err(err) => {
                halted = Some(err);
                break;
            }
        }
        now_ms += 1_000;
    }
    let err = halted.expect("must fail closed when the fill never appears");
    assert!(err.to_string().contains("has applied only 0"), "{err}");
    assert!(engine.is_halted());
    assert!(oms.get(1).is_some());
    assert_eq!(engine.metrics().passive_fills, 0);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn venue_filled_order_releases_after_late_fill_is_applied() {
    let clock = SystemClock;
    let dir = test_dir("filled_late_fill");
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
    oms.on_place_receipt(1, 202, Some("oid-f2".to_owned()), "ACK");
    oms.set_order_id(1, "oid-f2");
    assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());
    let mut init = FakeVenueState::default();
    init.arcus_order_lookup.insert(
        "oid-f2".to_owned(),
        vec![(
            200,
            json!({
                "orderId": "oid-f2", "clientId": cid, "marketId": 1, "side": "BUY",
                "status": "FILLED", "price": "100.0", "originalSize": "1.0",
                "remainingSize": "0", "updatedAt": 1,
            }),
        )],
    );
    let srv = spawn_fake_venue(init).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let base_us = 1_700_000_000_000_000_u64;
    let mut cursor = FillsCursorState {
        last_fill_ts_us: base_us,
        ..Default::default()
    };

    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, true, 10_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(oms.get(1).is_some());

    srv.state.lock().await.arcus_fills.push(json!({
        "tradeId": "tr-late", "orderId": "oid-f2", "clientId": cid, "marketId": 1,
        "side": "BUY", "size": "1.0", "price": "100.0", "fee": "0", "role": "MAKER",
        "createdAt": base_us + 5_000,
    }));
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, true, 11_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(oms.is_empty(), "fill path releases the order");
    assert_eq!(engine.metrics().passive_fills, 1);
    assert!((engine.metrics().arc_confirmed_pos - 1.0).abs() < 1e-9);
    assert!(!engine.is_halted());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn underfunded_reconcile_round_keeps_pending_cancel_and_sends_nothing() {
    let clock = SystemClock;
    let dir = test_dir("pc_no_direct");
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
    oms.on_place_receipt(1, 200, Some("oid-pc".to_owned()), "OPEN");
    oms.request_cancel(1, 1_000);
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = drained_ip_bucket(
        ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_ORDER + 1,
        5_000,
    );
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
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
    reconcile_pending_maker_orders(&mut fctx, false, 5_000, 2_000_000, &clock)
        .await
        .unwrap();
    let ord = oms
        .get(1)
        .expect("an unfunded round must keep the reservation");
    assert_eq!(ord.state, MakerOrderState::PendingCancel);
    assert_eq!(ord.budget_deferred_since_ms, Some(5_000));
    assert!(
        srv.state.lock().await.seen_paths.is_empty(),
        "an unfunded round must send no request"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn venue_filled_order_with_404_direct_lookup_never_releases_as_canceled() {
    let clock = SystemClock;
    for use_pending_cancel in [true, false] {
        let dir = test_dir(if use_pending_cancel {
            "filled_404_pc"
        } else {
            "filled_404_open"
        });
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
        oms.on_place_receipt(1, 200, Some("oid-404".to_owned()), "OPEN");
        if use_pending_cancel {
            oms.request_cancel(1, 1_100);
        }
        oms.set_order_id(1, "oid-404");
        assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());

        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut cursor = FillsCursorState {
            last_fill_ts_us: 1_700_000_000_000_000,
            ..Default::default()
        };

        let mut now_ms = 10_000_u64;
        let mut halted = None;
        for _ in 0..(MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS + 2) {
            let mut fctx = FillsSyncCtx {
                api: &api,
                ip_bucket: &mut ip_bucket,
                engine: &mut engine,
                oms: &mut oms,
                journal: &mut journal,
                cursor: &mut cursor,
            };
            match reconcile_pending_maker_orders(&mut fctx, true, now_ms, 2_000_000, &clock).await {
                Ok(()) => {
                    assert!(oms.get(1).is_some());
                    assert!(oms.get(1).unwrap().unapplied_fill_attempts >= 1);
                }
                Err(err) => {
                    halted = Some(err);
                    break;
                }
            }
            now_ms += 1_000;
        }
        let err = halted.expect("known FILLED 404 order must fail closed after 10 rounds");
        assert!(err.to_string().contains("has applied only 0"), "{err}");
        assert!(engine.is_halted());
        assert!(oms.get(1).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn pending_create_order_id_backfilled_from_open_orders_and_partial_fill_journal_sum() {
    let clock = SystemClock;
    let dir = test_dir("oid_backfill_partial");
    let jpath = dir.join("journal.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = ArcusMakerOms::new();

    let cid1 = "a-0001-000000000001";
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: cid1.to_owned(),
        intent_id: cid1.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    oms.request_cancel(1, 1_100);
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_open_orders: vec![json!({
            "orderId": "oid-from-open",
            "clientId": cid1,
            "marketId": 1,
            "side": "BUY",
            "status": "OPEN",
            "price": "100.0",
            "originalSize": "1.0",
            "remainingSize": "1.0",
            "updatedAt": 1
        })],
        next_cancel_responses: vec![(400, json!({ "error": "ORDER_NOT_FOUND" }))].into(),
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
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
    assert_eq!(
        oms.get(1).and_then(|o| o.order_id.as_deref()),
        Some("oid-from-open")
    );

    {
        let mut s = srv.state.lock().await;
        s.arcus_open_orders.clear();
        s.arcus_order_lookup.insert(
            "oid-from-open".to_owned(),
            vec![(
                200,
                json!({
                    "orderId": "oid-from-open", "clientId": cid1, "marketId": 1,
                    "side": "BUY", "status": "CANCELED", "price": "100.0",
                    "originalSize": "1.0", "remainingSize": "1.0", "updatedAt": 2
                }),
            )],
        );
    }
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 6_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(oms.get(1).is_none());

    let cid2 = "a-0001-000000000002";
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 2,
        side: OrderSide::Buy,
        client_id: cid2.to_owned(),
        intent_id: cid2.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 2_000,
    });
    for (idx, q) in [(1, 0.4), (2, 0.6)] {
        let f = ArcusFillSnap {
            trade_id: format!("tr-p-{idx}"),
            order_id: "oid-p2".to_owned(),
            client_id: Some(cid2.to_owned()),
            market_id: 1,
            side: OrderSide::Buy,
            role: "MAKER".into(),
            qty: Decimal::try_from(q).unwrap(),
            price: Decimal::from(100),
            fee_usd: None,
            created_at_us: 1_700_000_000_100_000 + idx * 1_000,
        };
        apply_arcus_fills(
            1,
            [f.clone()],
            &mut engine,
            &mut oms,
            &mut journal,
            &mut cursor,
            &clock,
        )
        .unwrap();
    }
    let jraw = fs::read_to_string(&jpath).unwrap();
    let last_line = jraw.lines().last().unwrap();
    let val: serde_json::Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(val["event"], "intent_terminal");
    assert_eq!(val["status"], "filled");
    let filled: f64 = val["filled_qty"].as_str().unwrap().parse().unwrap();
    assert!((filled - 1.0).abs() < 1e-9);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pending_cancel_404_and_absence_waits_for_history_row_then_halts() {
    let clock = SystemClock;
    let dir = test_dir("pc_404_history");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let cid = "a-0001-000000000001";
    let mut oms = open_pending_cancel_oms(cid, "oid-h", 1_000);
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    let mut now_ms = 10_000_u64;
    macro_rules! round {
        ($now:expr, $oms:expr) => {{
            let mut fctx = FillsSyncCtx {
                api: &api,
                ip_bucket: &mut ip_bucket,
                engine: &mut engine,
                oms: $oms,
                journal: &mut journal,
                cursor: &mut cursor,
            };
            reconcile_pending_maker_orders(&mut fctx, false, $now, 2_000_000, &clock).await
        }};
    }
    round!(now_ms, &mut oms).unwrap();
    let ord = oms.get(1).expect("404 + absence must keep the reservation");
    assert_eq!(ord.state, MakerOrderState::PendingCancel);
    assert_eq!(ord.unresolved_evidence_rounds, 1);
    {
        let st = srv.state.lock().await;
        assert!(
            st.seen_paths
                .iter()
                .any(|p| p.starts_with("GET /v1/orders"))
        );
        assert!(!st.seen_paths.iter().any(|p| p.starts_with("GET /v1/fills")));
    }

    srv.state.lock().await.arcus_order_history = vec![json!({
        "orderId": "oid-h", "clientId": cid, "marketId": 1, "side": "BUY",
        "status": "CANCELED", "price": "100.0", "originalSize": "1.0",
        "remainingSize": "1.0", "updatedAt": 1_700_000_000_000_000_u64,
    })];
    now_ms += 61_000;
    round!(now_ms, &mut oms).unwrap();
    assert!(oms.is_empty());
    assert!(!engine.is_halted());

    let mut oms = open_pending_cancel_oms(cid, "oid-h2", 1_000);
    srv.state.lock().await.arcus_order_history.clear();
    let mut halted = None;
    for _ in 0..=MAX_UNRESOLVED_EVIDENCE_ROUNDS {
        now_ms += 61_000;
        if let Err(err) = round!(now_ms, &mut oms) {
            halted = Some(err);
            break;
        }
        assert!(oms.get(1).is_some());
    }
    let err = halted.expect("no evidence must halt");
    assert!(
        err.to_string().contains("without authoritative evidence"),
        "{err}"
    );
    assert!(engine.is_halted());
    assert!(oms.get(1).is_some());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reconcile_round_reserves_worst_case_list_charges_at_the_threshold() {
    let clock = SystemClock;
    assert_eq!(reconcile_round_weight(1), 252);
    let dir = test_dir("round_threshold");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut oms = open_pending_cancel_oms("a-0001-000000000001", "oid-t", 1_000);
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    let mut short = drained_ip_bucket(reconcile_round_weight(1) - 1, 5_000);
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut short,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 5_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(srv.state.lock().await.seen_paths.is_empty());
    assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, Some(5_000));

    let mut exact = drained_ip_bucket(reconcile_round_weight(1), 6_000);
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut exact,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 6_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(!srv.state.lock().await.seen_paths.is_empty());
    assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, None);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn terminal_evidence_widens_the_same_rounds_backfill_window() {
    let clock = SystemClock;
    let dir = test_dir("evidence_window");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let cid = "a-0001-000000000001";
    let created_ms = 1_700_000_000_000_u64;
    let mut oms = open_pending_cancel_oms(cid, "oid-w", created_ms);
    let mut init = FakeVenueState::default();
    init.arcus_order_lookup.insert(
        "oid-w".to_owned(),
        vec![(
            200,
            json!({
                "orderId": "oid-w", "clientId": cid, "marketId": 1, "side": "BUY",
                "status": "FILLED", "price": "100.0", "originalSize": "1.0",
                "remainingSize": "0", "updatedAt": 1,
            }),
        )],
    );
    init.arcus_fills.push(json!({
        "tradeId": "tr-old", "orderId": "oid-w", "clientId": cid, "marketId": 1,
        "side": "BUY", "size": "1.0", "price": "100.0", "fee": "0", "role": "MAKER",
        "createdAt": created_ms * 1_000 + 500_000,
    }));
    let srv = spawn_fake_venue(init).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: (created_ms + 100_000) * 1_000,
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
    reconcile_pending_maker_orders(&mut fctx, false, created_ms + 5_000, 2_000_000, &clock)
        .await
        .unwrap();
    assert!(oms.is_empty());
    assert_eq!(engine.metrics().passive_fills, 1);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn uncertain_alo_dispatch_retains_ledger_reservation_until_terminal_reconcile() {
    use crate::execution::types::JournalNs;
    use crate::runtime::live_dispatch::{
        RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
        dispatch_journaled_with_transport_outcome_async,
    };
    use crate::runtime::live_gateway::LiveVenueGateway;
    use aleph_domain::{Bps, Clock, LatencyTrace, PriceTicks, SizeLots, VenueId, VenueMarketId};
    use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
    use std::collections::HashMap;
    use std::sync::Arc;

    let clock = SystemClock;
    let dir = test_dir("uncertain_alo_res");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let cfg = ArcusRhTurnoverConfig::default();
    let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
    let mut oms = ArcusMakerOms::new();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let mut risk = crate::execution::PreTradeRiskPipeline::new(1_000.0).unwrap();
    let rel_clock = RelativeMonotonicClock::new(&clock, clock.now_monotonic_ns().0);

    let cid = "a-0001-000000000099";
    let reserved = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: cid.to_owned(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(1),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(100),
            tick_size: rust_decimal::Decimal::new(1, 2),
            lot_size: rust_decimal::Decimal::new(1, 2),
            slippage_bps: Bps::ZERO,
            intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
            projected_exposure_usd: 100.0,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: true,
            trace: LatencyTrace::new(),
        },
        &mut risk,
        &ledger,
        &rel_clock,
    )
    .unwrap();
    let journaled = reserved
        .journal_with_kind(&mut journal, "arcus", JournalNs(1), Some("alo"))
        .unwrap();
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 99,
        side: OrderSide::Buy,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    let mut active_reservations = HashMap::new();
    let mut trace = LatencyTrace::new();
    let (dispatched, outcome) = dispatch_journaled_with_transport_outcome_async(
        journaled,
        None::<&LiveVenueGateway<SystemClock>>,
        &mut trace,
        &clock,
        async { Err::<(), anyhow::Error>(anyhow::anyhow!("http request timeout")) },
    )
    .await;
    assert!(outcome.is_err());
    active_reservations.insert(99_u64, dispatched);
    oms.request_cancel(99, 1_100);
    // Uncertain submit MUST retain ledger reservation until reconciliation proves terminal state.
    assert_eq!(ledger.reserved_lots(), SizeLots::new(100));

    let srv = spawn_fake_venue(FakeVenueState {
        arcus_open_orders: vec![json!({
            "orderId": "oid-u99",
            "clientId": cid,
            "marketId": 1,
            "side": "BUY",
            "status": "OPEN",
            "price": "100.0",
            "originalSize": "1.0",
            "remainingSize": "1.0",
            "updatedAt": 1,
        })],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut ip_bucket = IpReadBucketGuard::default();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 2_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(
        oms.get(99).is_some(),
        "still open/canceling -> keep reservation"
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(100));

    {
        let mut s = srv.state.lock().await;
        s.arcus_open_orders.clear();
        s.arcus_order_lookup.insert(
            "oid-u99".to_owned(),
            vec![(
                200,
                json!({
                    "orderId": "oid-u99", "clientId": cid, "marketId": 1,
                    "side": "BUY", "status": "CANCELED", "price": "100.0",
                    "originalSize": "1.0", "remainingSize": "1.0", "updatedAt": 2
                }),
            )],
        );
    }
    {
        let mut fctx = FillsSyncCtx {
            api: &api,
            ip_bucket: &mut ip_bucket,
            engine: &mut engine,
            oms: &mut oms,
            journal: &mut journal,
            cursor: &mut cursor,
        };
        reconcile_pending_maker_orders(&mut fctx, false, 3_000, 2_000_000, &clock)
            .await
            .unwrap();
    }
    assert!(oms.get(99).is_none());
    if oms.get(99).is_none()
        && let Some(disp) = active_reservations.remove(&99)
    {
        let _ = disp.release_terminal("arcus_alo_terminal");
    }
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn classify_cancel_receipt_handles_202_acks_rejections_and_not_found() {
    use super::super::venues::LiveVenueApi;
    use crate::exchanges::arcus::OrderReceipt;
    use crate::strategy::arcus_rh_turnover::CancelRpcOutcome::{
        Accepted202, GatewayTerminal, OrderNotFound, Uncertain,
    };

    let classify = |http_status, status: &str, reason: Option<&str>| {
        LiveVenueApi::classify_cancel_receipt(OrderReceipt {
            http_status,
            status: status.to_owned(),
            order_id: None,
            client_id: None,
            rejection_reason: reason.map(str::to_owned),
        })
    };
    assert_eq!(classify(202, "CANCEL_ACKNOWLEDGED", None), Accepted202);
    assert_eq!(classify(200, "CANCEL_ACKNOWLEDGED", None), Accepted202);
    assert_eq!(
        classify(200, "CANCELED", None),
        GatewayTerminal {
            status: "canceled".to_owned()
        }
    );
    assert!(matches!(classify(202, "REJECTED", None), Uncertain { .. }));
    assert_eq!(classify(202, "ACK", Some("ORDER_NOT_FOUND")), OrderNotFound);
    assert!(matches!(
        classify(202, "ACK", Some("ENGINE_BUSY")),
        Uncertain { .. }
    ));
}
