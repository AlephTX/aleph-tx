use super::*;
use crate::exchanges::arcus::private_ws::PrivateOrderSide;
use crate::runtime::venue_port::{OrderTimeInForce, VenueOrderReq, VenueOrderStatus};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::str::FromStr;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

const TEST_ADDR: &str = "0x1111111111111111111111111111111111111111";

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn sample_req(
    cid: &str,
    tif: OrderTimeInForce,
    is_buy: bool,
    qty: &str,
    px: &str,
) -> VenueOrderReq {
    VenueOrderReq {
        client_order_id: cid.to_owned(),
        is_buy,
        qty: dec(qty),
        limit_price: dec(px),
        tif,
        reduce_only: true,
    }
}

fn q<'a>(
    req: &'a VenueOrderReq,
    oid: Option<&'a str>,
    market_id: u16,
    submitted_at: Instant,
    require_complete_fills: bool,
) -> PassiveOrderQuery<'a> {
    PassiveOrderQuery {
        req,
        expected_order_id: oid,
        market_id,
        qty: req.qty,
        price: req.limit_price,
        submitted_at,
        require_complete_fills,
    }
}

#[allow(clippy::too_many_arguments)]
fn ws_order(
    oid: &str,
    cid: Option<&str>,
    market_id: u16,
    side: PrivateOrderSide,
    status: &str,
    orig: &str,
    rem: &str,
    px: &str,
    seq: u64,
) -> ArcusWsOrder {
    ArcusWsOrder {
        order_id: oid.to_owned(),
        client_id: cid.map(str::to_owned),
        market_id,
        market_display_name: Some("TEST-USD".to_owned()),
        side,
        status: status.to_owned(),
        time_in_force: None,
        price: dec(px),
        original_size: dec(orig),
        remaining_size: dec(rem),
        reduce_only: Some(true),
        good_til_time: None,
        cancel_reason: None,
        rejection_reason: None,
        sequence_number: Some(seq),
        created_at: Some(1_700_000_000_000),
        updated_at: Some(1_700_000_000_050),
    }
}

fn ws_fill(
    tid: &str,
    oid: &str,
    market_id: u16,
    side: PrivateOrderSide,
    sz: &str,
    px: &str,
    seq: u64,
) -> ArcusWsFill {
    ArcusWsFill {
        trade_id: tid.to_owned(),
        order_id: oid.to_owned(),
        market_id,
        market_display_name: Some("TEST-USD".to_owned()),
        client_id: None,
        side,
        original_size: None,
        size: dec(sz),
        price: dec(px),
        fee: dec("0.01"),
        closed_pnl: None,
        role: "TAKER".to_owned(),
        remaining_size: None,
        position_effect: None,
        created_at: 1_700_000_000_040,
        sequence_number: Some(seq),
        liquidation: None,
    }
}

fn primed_ledger(t0: Instant) -> ArcusPassiveWsLedger {
    let mut ledger = ArcusPassiveWsLedger::new(TEST_ADDR, 1);
    ledger.on_event(
        PrivateWsEvent::Connected {
            connection_epoch: 1,
        },
        1_000,
        t0,
    );
    ledger.on_event(
        PrivateWsEvent::OrdersSnapshot {
            open_orders: vec![],
            recent_closed_orders: vec![],
            sequence_number: Some(10),
        },
        1_001,
        t0,
    );
    assert!(!ledger.is_continuous(), "must wait for fills snapshot too");
    ledger.on_event(
        PrivateWsEvent::FillsSnapshot {
            fills: vec![],
            sequence_number: None,
        },
        1_002,
        t0,
    );
    assert!(ledger.is_continuous());
    ledger
}

#[test]
fn ledger_resolves_complete_fill_with_exact_decimal_vwap_and_handles_out_of_order_frames() {
    let t0 = Instant::now();
    let mut ledger = primed_ledger(t0);
    let req = sample_req("cid-1", OrderTimeInForce::Ioc, true, "1.0", "101.00");

    ledger.on_event(
        PrivateWsEvent::OrderUpdates {
            orders: vec![ws_order(
                "ord-1",
                Some("cid-1"),
                53,
                PrivateOrderSide::Buy,
                "FILLED",
                "1.0",
                "0.0",
                "101.00",
                11,
            )],
            sequence_number: Some(11),
        },
        1_050,
        t0,
    );
    assert_eq!(
        ledger.lookup_order(TEST_ADDR, 1, q(&req, Some("ord-1"), 53, t0, true)),
        PassiveTerminalOutcome::NotReady
    );
    match ledger.lookup_order(TEST_ADDR, 1, q(&req, Some("ord-1"), 53, t0, false)) {
        PassiveTerminalOutcome::Terminal(w) => {
            assert_eq!(w.result.status, VenueOrderStatus::Filled);
            assert_eq!(w.result.filled_qty, dec("1.0"));
            assert_eq!(w.result.avg_fill_price, None);
        }
        other => panic!("expected urgent terminal, got {other:?}"),
    }

    ledger.on_event(
        PrivateWsEvent::FillUpdates {
            fills: vec![
                ws_fill(
                    "t1",
                    "ord-1",
                    53,
                    PrivateOrderSide::Buy,
                    "0.4",
                    "100.00",
                    12,
                ),
                ws_fill(
                    "t1",
                    "ord-1",
                    53,
                    PrivateOrderSide::Buy,
                    "0.4",
                    "100.00",
                    12,
                ),
                ws_fill(
                    "t2",
                    "ord-1",
                    53,
                    PrivateOrderSide::Buy,
                    "0.6",
                    "100.50",
                    13,
                ),
            ],
            sequence_number: Some(13),
        },
        1_060,
        t0,
    );
    // Client-id-only lookup (without exchange_order_id) also proves exact terminal fill & VWAP.
    match ledger.lookup_order(TEST_ADDR, 1, q(&req, None, 53, t0, true)) {
        PassiveTerminalOutcome::Terminal(w) => {
            assert_eq!(w.result.exchange_order_id.as_deref(), Some("ord-1"));
            assert_eq!(w.result.status, VenueOrderStatus::Filled);
            assert_eq!(w.result.filled_qty, dec("1.0"));
            assert_eq!(w.result.avg_fill_price, Some(dec("100.3")));
            assert_eq!(w.proof.trade_count, 2);
            assert_eq!(w.proof.connection_epoch, 1);
            assert_eq!(w.proof.order_seq, Some(11));
            assert_eq!(w.proof.max_fill_seq, Some(13));
        }
        other => panic!("expected terminal witness, got {other:?}"),
    }
}

#[test]
fn modify_cancel_never_proves_a_terminal_or_vwap_even_with_an_identical_replacement() {
    for (reason, rem) in [
        ("MODIFY_CANCELED", "1"),
        ("MODIFY_CANCELED", "0.5"),
        ("UNKNOWN_CANCEL", "1"),
    ] {
        let t0 = Instant::now();
        let mut ledger = primed_ledger(t0);
        let req = sample_req("cid", OrderTimeInForce::PostOnly, true, "1", "100");
        ledger.record_submission(53, &req, t0);
        let order = |status, seq| {
            ws_order(
                "oid",
                Some("cid"),
                53,
                PrivateOrderSide::Buy,
                status,
                "1",
                rem,
                "100",
                seq,
            )
        };
        let mut cancel = order("CANCELED", 11);
        cancel.cancel_reason = Some(reason.into());
        assert_eq!(classify_ws_order_terminal(&cancel), None);
        if rem != "1" {
            ledger.ingest_fill(ws_fill(
                "t",
                "oid",
                53,
                PrivateOrderSide::Buy,
                "0.5",
                "100",
                11,
            ));
        }
        for update in [cancel, order("OPEN", 12), order("CANCELED", 13)] {
            ledger.ingest_order(update, 1_100, t0);
            for strict in [false, true] {
                assert!(matches!(
                    ledger.lookup_order(TEST_ADDR, 1, q(&req, Some("oid"), 53, t0, strict)),
                    PassiveTerminalOutcome::Discontinuous(_)
                ));
                assert!(matches!(
                    ledger.lookup_recorded_order_fast(TEST_ADDR, 1, 53, "cid", None, strict),
                    PassiveTerminalOutcome::Discontinuous(_)
                ));
            }
            assert_eq!(
                ledger.lookup_recorded_fill_vwap(TEST_ADDR, 1, 53, "oid", dec("0.5")),
                None
            );
        }
        let mut halt = ws_order(
            "other",
            Some("other-cid"),
            53,
            PrivateOrderSide::Buy,
            "CANCELED",
            "1",
            "1",
            "100",
            14,
        );
        halt.cancel_reason = Some("MARKET_HALTED".into());
        assert_eq!(
            classify_ws_order_terminal(&halt),
            Some((VenueOrderStatus::Rejected, Decimal::ZERO))
        );
        ledger.ingest_order(halt, 1_101, t0);
        let other = sample_req("other-cid", OrderTimeInForce::PostOnly, true, "1", "100");
        assert!(matches!(
            ledger.lookup_order(TEST_ADDR, 1, q(&other, Some("other"), 53, t0, true)),
            PassiveTerminalOutcome::Terminal(_)
        ));
    }
}

#[test]
fn ledger_fails_closed_on_stream_loss_contradictions_and_identity_mismatches() {
    let t0 = Instant::now();
    let mut ledger = primed_ledger(t0);
    let req = sample_req("cid-2", OrderTimeInForce::Ioc, false, "2.0", "50.00");

    ledger.on_event(
        PrivateWsEvent::OrderUpdates {
            orders: vec![ws_order(
                "ord-2",
                Some("cid-2"),
                53,
                PrivateOrderSide::Sell,
                "CANCELED",
                "2.0",
                "1.0",
                "50.00",
                11,
            )],
            sequence_number: Some(11),
        },
        1_100,
        t0,
    );
    ledger.on_event(
        PrivateWsEvent::FillUpdates {
            fills: vec![
                ws_fill(
                    "t-dup",
                    "ord-2",
                    53,
                    PrivateOrderSide::Sell,
                    "1.0",
                    "50.10",
                    12,
                ),
                ws_fill(
                    "t-dup",
                    "ord-2",
                    53,
                    PrivateOrderSide::Sell,
                    "1.0",
                    "50.20",
                    13,
                ),
            ],
            sequence_number: Some(13),
        },
        1_105,
        t0,
    );
    assert_eq!(
        ledger.lookup_order(TEST_ADDR, 1, q(&req, Some("ord-2"), 53, t0, false)),
        PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_fills_tainted")
    );

    let req_rej = sample_req("cid-rej", OrderTimeInForce::Ioc, true, "1.0", "10.00");
    ledger.on_event(
        PrivateWsEvent::OrderUpdates {
            orders: vec![ws_order(
                "ord-rej",
                Some("cid-rej"),
                53,
                PrivateOrderSide::Buy,
                "REJECTED",
                "1.0",
                "1.0",
                "10.00",
                14,
            )],
            sequence_number: Some(14),
        },
        1_110,
        t0,
    );
    assert!(matches!(
        ledger.lookup_order(TEST_ADDR, 1, q(&req_rej, Some("ord-rej"), 53, t0, true)),
        PassiveTerminalOutcome::Terminal(w)
            if w.result.status == VenueOrderStatus::Rejected && w.result.filled_qty.is_zero()
    ));
    assert_eq!(
        ledger.lookup_order(TEST_ADDR, 2, q(&req_rej, Some("ord-rej"), 53, t0, true)),
        PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_account_mismatch")
    );
    assert_eq!(
        ledger.lookup_order(TEST_ADDR, 1, q(&req_rej, Some("ord-rej"), 99, t0, true)),
        PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_intent_mismatch")
    );

    ledger.on_event(
        PrivateWsEvent::StreamLost {
            connection_epoch: 1,
            reason: "gap".to_owned(),
        },
        1_200,
        t0,
    );
    assert!(!ledger.is_continuous());
    assert_eq!(ledger.discontinuities(), 1);
    assert_eq!(
        ledger.lookup_order(TEST_ADDR, 1, q(&req_rej, Some("ord-rej"), 53, t0, true)),
        PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_not_continuous")
    );
}

#[tokio::test]
async fn passive_only_ws_sends_zero_get_orders_on_gap_and_resolves_live_terminal_fills() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let get_orders_seen = Arc::new(AtomicUsize::new(0));
    let get_orders_seen_srv = Arc::clone(&get_orders_seen);
    let (submitted_tx, submitted_rx) = tokio::sync::oneshot::channel();
    let (verified_tx, verified_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        stream.set_nodelay(true).unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        for _ in 0..2 {
            let Some(Ok(Message::Text(txt))) = ws.next().await else {
                return;
            };
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(v["type"], "subscribe");
        }
        for msg in [
            json!({
                "type": "subscribed", "channel": "orders", "id": TEST_ADDR, "accountIndex": 1,
                "contents": {"isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": []}
            }),
            json!({
                "type": "subscribed", "channel": "userFills", "id": TEST_ADDR, "accountIndex": 1,
                "contents": {"isSnapshot": true, "fills": []}
            }),
        ] {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }
        // Never let the terminal predate the client's submission timestamp.
        submitted_rx.await.unwrap();
        for msg in [
            json!({
                "type": "channel_data", "channel": "orders",
                "contents": {"isSnapshot": false, "orders": [{
                    "orderId": "ord-live-1", "clientId": "cid-live-1", "marketId": 53,
                    "side": "BUY", "status": "FILLED", "price": "100.50",
                    "originalSize": "0.50", "remainingSize": "0.00", "sequenceNumber": 101
                }]}
            }),
            json!({
                "type": "channel_data", "channel": "userFills",
                "contents": {"isSnapshot": false, "fills": [{
                    "tradeId": "tr-1", "orderId": "ord-live-1", "marketId": 53,
                    "side": "BUY", "size": "0.50", "price": "100.25", "fee": "0.01",
                    "role": "TAKER", "createdAt": 1700000000100u64, "sequenceNumber": 102
                }]}
            }),
        ] {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }
        // A gap invalidates the ledger, so inject it only after the complete fill was verified.
        verified_rx.await.unwrap();
        let gap_msg = json!({
            "type": "channel_data", "channel": "orders",
            "contents": {"isSnapshot": false, "orders": [{
                "orderId": "ord-gap", "clientId": "cid-gap", "marketId": 53,
                "side": "BUY", "status": "FILLED", "price": "100.50",
                "originalSize": "0.50", "remainingSize": "0.00", "sequenceNumber": 109
            }]}
        });
        let _ = ws.send(Message::Text(gap_msg.to_string().into())).await;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(txt) = msg
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt)
                && v.get("type").and_then(|t| t.as_str()) == Some("get")
            {
                get_orders_seen_srv.fetch_add(1, Ordering::SeqCst);
            }
        }
    });

    let witness = Arc::new(ArcusPassiveWsWitness::spawn_with_url(url, TEST_ADDR, 1).unwrap());
    assert!(witness.wait_continuous(Duration::from_secs(2)).await);
    let submitted_at = Instant::now();
    let req = sample_req("cid-live-1", OrderTimeInForce::Ioc, true, "0.50", "100.50");
    submitted_tx.send(()).unwrap();

    match witness
        .wait_for_outcome(
            TEST_ADDR,
            1,
            q(&req, Some("ord-live-1"), 53, submitted_at, true),
            Duration::from_secs(2),
        )
        .await
    {
        PassiveTerminalOutcome::Terminal(w) => {
            assert_eq!(w.result.status, VenueOrderStatus::Filled);
            assert_eq!(w.result.filled_qty, dec("0.50"));
            assert_eq!(w.result.avg_fill_price, Some(dec("100.25")));
            assert_eq!(w.proof.trade_count, 1);
        }
        other => panic!("expected live passive terminal witness, got {other:?}"),
    }

    let req_gap = sample_req("cid-gap", OrderTimeInForce::Ioc, true, "0.50", "100.50");
    verified_tx.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if !witness.is_continuous() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "passive witness must lose continuity on uncovered orders gap"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(matches!(
        witness.lookup_order(
            TEST_ADDR,
            1,
            q(&req_gap, Some("ord-gap"), 53, submitted_at, false)
        ),
        PassiveTerminalOutcome::Discontinuous(_)
    ));
    assert_eq!(
        get_orders_seen.load(Ordering::SeqCst),
        0,
        "passive_only mode must never transmit in-band get orders RPCs"
    );
    server.abort();
}

#[tokio::test]
async fn arcus_live_port_submit_resolves_via_passive_ws_with_zero_rest_receipt_or_fill_polls() {
    use super::super::super::verification::tests::mock_exchange;
    use super::super::ArcusLivePort;
    use crate::exchanges::arcus::{
        Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Network as ArcusNetwork,
    };
    use crate::runtime::venue_port::VenuePort;
    use ed25519_dalek::SigningKey;

    let rest_polls = Arc::new(AtomicUsize::new(0));
    let rest_polls_srv = Arc::clone(&rest_polls);
    let placed = Arc::new(tokio::sync::Notify::new());
    let placed_http = Arc::clone(&placed);
    let http_url = mock_exchange(move |path, _| {
        if path == "/v1/placeOrder" {
            // notify_one retains the permit even if the WS task has not started waiting.
            placed_http.notify_one();
            return json!({"status": "accepted", "orderId": "ord-e2e-1", "clientId": "cid-e2e-1"});
        }
        rest_polls_srv.fetch_add(1, Ordering::SeqCst);
        json!({"error": "unexpected rest poll"})
    })
    .await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());
    let ws_srv = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        stream.set_nodelay(true).unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        for _ in 0..2 {
            let _ = ws.next().await;
        }
        for msg in [
            json!({
                "type": "subscribed", "channel": "orders", "id": TEST_ADDR, "accountIndex": 1,
                "contents": {"isSnapshot": true, "lastSequenceId": 10, "openOrders": [], "recentClosedOrders": []}
            }),
            json!({
                "type": "subscribed", "channel": "userFills", "id": TEST_ADDR, "accountIndex": 1,
                "contents": {"isSnapshot": true, "fills": []}
            }),
        ] {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }
        placed.notified().await;
        for msg in [
            json!({
                "type": "channel_data", "channel": "orders",
                "contents": {"isSnapshot": false, "orders": [{
                    "orderId": "ord-e2e-1", "clientId": "cid-e2e-1", "marketId": 53,
                    "side": "BUY", "status": "FILLED", "price": "100.00",
                    "originalSize": "1.00", "remainingSize": "0.00", "sequenceNumber": 11
                }]}
            }),
            json!({
                "type": "channel_data", "channel": "userFills",
                "contents": {"isSnapshot": false, "fills": [{
                    "tradeId": "tr-e2e-1", "orderId": "ord-e2e-1", "marketId": 53,
                    "side": "BUY", "size": "1.00", "price": "99.80", "fee": "0.01",
                    "role": "TAKER", "createdAt": 1700000000200u64, "sequenceNumber": 12
                }]}
            }),
        ] {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }
        while ws.next().await.is_some() {}
    });

    let witness = Arc::new(ArcusPassiveWsWitness::spawn_with_url(ws_url, TEST_ADDR, 1).unwrap());
    assert!(witness.wait_continuous(Duration::from_secs(2)).await);

    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), TEST_ADDR, 1).unwrap();
    let port = ArcusLivePort::for_test(
        serde_json::from_value(json!({
            "venue": "arcus", "market": "TEST-USD", "maker_fee_bps": 0, "taker_fee_bps": 2.25
        }))
        .unwrap(),
        ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(http_url.clone()),
        Some(Arc::new(
            ArcusTrading::new(ArcusNetwork::Testnet, signer)
                .unwrap()
                .with_test_url(http_url),
        )),
        ArcusAccount::new(TEST_ADDR, 1).unwrap(),
    )
    .with_passive_witness(witness);

    assert!(port.has_passive_witness());
    let req = sample_req("cid-e2e-1", OrderTimeInForce::Ioc, true, "1.00", "100.00");
    let res = port.submit_order(&req).await.unwrap();
    assert_eq!(res.status, VenueOrderStatus::Filled);
    assert_eq!(res.exchange_order_id.as_deref(), Some("ord-e2e-1"));
    assert_eq!(res.filled_qty, dec("1.00"));
    assert_eq!(res.avg_fill_price, Some(dec("99.80")));
    assert_eq!(
        rest_polls.load(Ordering::SeqCst),
        0,
        "passive WS must resolve fill + VWAP with zero REST /order or /fills polls"
    );
    ws_srv.abort();
}

#[test]
fn strict_terminal_rejects_conflicting_time_in_force_and_reduce_only() {
    use crate::exchanges::arcus::private_ws::ArcusTimeInForce;
    let t0 = Instant::now();
    let req = sample_req("client", OrderTimeInForce::Ioc, true, "1", "100");
    for (tif, reduce) in [
        (ArcusTimeInForce::Alo, true),
        (ArcusTimeInForce::Ioc, false),
    ] {
        let mut ledger = primed_ledger(t0);
        let mut ord = ws_order(
            "oid",
            Some("client"),
            53,
            PrivateOrderSide::Buy,
            "CANCELED",
            "1",
            "1",
            "100",
            11,
        );
        ord.time_in_force = Some(tif);
        ord.reduce_only = Some(reduce);
        ledger.ingest_order(ord, 1_100, t0);
        assert!(matches!(
            ledger.lookup_order(TEST_ADDR, 1, q(&req, Some("oid"), 53, t0, false)),
            PassiveTerminalOutcome::Discontinuous(_)
        ));
    }
}

#[path = "venue_port_live_arcus_consistency_tests.rs"]
mod consistency;

#[path = "venue_port_live_arcus_timestamp_tests.rs"]
mod timestamp_tests;
