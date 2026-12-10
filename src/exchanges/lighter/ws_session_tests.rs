//! Offline deterministic fault-injection tests for [`super::ws_session`]
//! covering Orbit R41 Item 3 safety invariants:
//! 1. Nonce monotonicity + Reconciling lock on ambiguous WS send
//! 2. Watermark proof + fill dedup + entry_blocked gating across StreamLost
//! 3. HTTP 405 / AWS WAF circuit breaker (zero retries) + fail-closed when WS down
//! 4. Static precision bounds validation + zero-REST failure without metadata

use super::private_ws::{
    LighterPrivateWsEvent, LighterRestFallbackHint, LighterWsFill, LighterWsOrder,
    LighterWsPosition,
};
use super::trading::{LighterDomain, LighterTrading};
use super::ws_codec::{LighterWsCodec, LighterWsOp};
use super::ws_session::{
    LaneNonceState, LighterMarketPrecision, LighterWsSession, LighterWsTxOutcome,
    RestWafCircuitBreaker,
};
use crate::exchange::{OrderParams, OrderType, Side};
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn make_ws_order(
    order_index: i64,
    coi: i64,
    market_index: i64,
    status: &str,
    nonce: Option<i64>,
    api_key_index: Option<i64>,
) -> LighterWsOrder {
    LighterWsOrder {
        order_index,
        client_order_index: coi,
        order_id: order_index.to_string(),
        market_index,
        owner_account_index: Some(42),
        initial_base_amount: Decimal::new(10, 2),
        price: Decimal::new(13000, 2),
        remaining_base_amount: if status == "filled" {
            Decimal::ZERO
        } else {
            Decimal::new(10, 2)
        },
        filled_base_amount: if status == "filled" {
            Some(Decimal::new(10, 2))
        } else {
            Some(Decimal::ZERO)
        },
        filled_quote_amount: if status == "filled" {
            Some(Decimal::new(1300, 2))
        } else {
            None
        },
        is_ask: false,
        side: Some("buy".to_owned()),
        order_type: Some("ioc".to_owned()),
        time_in_force: Some("immediate-or-cancel".to_owned()),
        reduce_only: Some(false),
        status: status.to_owned(),
        nonce,
        api_key_index,
        timestamp: Some(1_000),
        created_at: Some(1_000),
        updated_at: Some(1_000),
        transaction_time: Some(1_000),
    }
}

fn make_ws_pos(market_id: i64, qty: Decimal, tx_time: u64) -> LighterWsPosition {
    LighterWsPosition {
        market_id,
        symbol: "NVDA".to_owned(),
        sign: if qty < Decimal::ZERO { -1 } else { 1 },
        size: qty.abs(),
        signed_position: qty,
        avg_entry_price: Some(Decimal::new(13000, 2)),
        position_value: None,
        unrealized_pnl: None,
        realized_pnl: None,
        liquidation_price: None,
        transaction_time: Some(tx_time),
    }
}

fn make_ws_fill(trade_id: i64, market_id: i64, tx_time: u64) -> LighterWsFill {
    LighterWsFill {
        trade_id,
        tx_hash: Some(format!("0x{trade_id:x}")),
        trade_type: Some("trade".to_owned()),
        market_id,
        size: Decimal::new(10, 2),
        price: Decimal::new(13000, 2),
        usd_amount: Some(Decimal::new(1300, 2)),
        ask_id: 1,
        bid_id: 2,
        ask_account_id: Some(99),
        bid_account_id: Some(42),
        ask_client_id: Some(1),
        bid_client_id: Some(2),
        is_maker_ask: true,
        block_height: Some(100),
        timestamp: 1_000,
        taker_fee: Some(0),
        maker_fee: Some(0),
        transaction_time: Some(tx_time),
    }
}

async fn spawn_http_405_mock(hits: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = "<html><script src=\"https://captcha.awswaf.com/challenge.js\">AwsWafIntegration</script></html>";
            let resp = format!(
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    format!("http://{addr}")
}

async fn spawn_ws_exec_mock(stall_first: bool) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_c = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let ws = accept_async(stream).await.unwrap();
            let (mut write, mut read) = ws.split();
            let seen_inner = Arc::clone(&seen_c);
            tokio::spawn(async move {
                while let Some(Ok(Message::Text(txt))) = read.next().await {
                    let val: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                    let id = val
                        .get("data")
                        .and_then(|d| d.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("1")
                        .to_owned();
                    let n = seen_inner.fetch_add(1, Ordering::SeqCst);
                    if stall_first && n == 0 {
                        continue; // Force ACK timeout -> Uncertain/Ambiguous
                    }
                    let reply = json!({
                        "type": "jsonapi/sendtx",
                        "data": {
                            "id": id,
                            "code": 200,
                            "tx_hash": format!("0xtx{n}")
                        }
                    });
                    let _ = write.send(Message::Text(reply.to_string().into())).await;
                }
            });
        }
    });
    (format!("ws://{addr}"), seen)
}

#[tokio::test]
async fn nonce_monotonicity_enters_reconciling_on_ambiguous_send_and_never_reuses() {
    let (ws_url, sent_cnt) = spawn_ws_exec_mock(true).await;
    let mut exec_cfg = WsExecutionConfig::new(ws_url);
    exec_cfg.ack_timeout = Duration::from_millis(80);
    let (exec_ws, exec_rx) = WsExecutionTransport::spawn(exec_cfg, LighterWsCodec::new()).unwrap();

    let (priv_tx, priv_rx) = mpsc::channel(64);
    let breaker = RestWafCircuitBreaker::new();
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_rx,
        breaker,
    );
    session.set_ws_submit_timeout(Duration::from_millis(120));

    // Bring WS private stream to ready
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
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
    assert!(
        session
            .wait_until_ready(Duration::from_secs(2))
            .await
            .unwrap()
    );
    let s = session.drain_events(1_000);
    assert!(!s.entry_blocked);

    // 1. Ambiguous WS sendtx at nonce 7 -> lane transitions to Reconciling & entry_blocked=true
    let res = session
        .submit_single_tx(
            6,
            7,
            14,
            r#"{"Nonce":7}"#.to_owned(),
            false,
            Some(1001),
            2_000,
        )
        .await
        .unwrap();
    assert!(matches!(res, LighterWsTxOutcome::Ambiguous { .. }));
    assert_eq!(sent_cnt.load(Ordering::SeqCst), 1);
    assert_eq!(
        session.lane_state(6),
        LaneNonceState::Reconciling {
            ambiguous_nonce: 7,
            since_ms: 2_000
        }
    );
    assert!(session.entry_blocked());

    // 2. New entry while Reconciling MUST fail cleanly with zero wire send
    let blocked = session
        .submit_single_tx(
            6,
            7,
            14,
            r#"{"Nonce":7}"#.to_owned(),
            false,
            Some(1002),
            2_100,
        )
        .await
        .unwrap();
    assert!(matches!(blocked, LighterWsTxOutcome::Ambiguous { .. }));
    assert_eq!(sent_cnt.load(Ordering::SeqCst), 1);

    // 3. Cannot clear Reconciling with same or lower nonce (<= 7)
    assert!(session.try_clear_reconciling(6, 7).is_err());
    assert!(session.try_clear_reconciling(6, 6).is_err());

    // 4. Reconnect snapshot reports high_water_nonce = 7 -> sync advances monotonically to 8 (> 7)
    let trading =
        LighterTrading::mock_multi_lane_test_client("http://127.0.0.1:9", 110, 4, Some(5), Some(6));
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![make_ws_order(99, 1001, 110, "filled", Some(7), Some(6))],
            transaction_time: Some(3_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(3_000);
    let recovered = trading
        .sync_lane_nonce_from_ws_or_rest(
            super::trading::ws_ext::LighterLaneKind::Taker,
            Some(&mut session),
            3_100,
        )
        .await
        .unwrap();
    assert_eq!(recovered, 8);
    assert_eq!(session.lane_state(6), LaneNonceState::Ready);
    assert!(!session.entry_blocked());
}

#[tokio::test]
async fn watermark_proof_and_fill_dedup_latch_entry_block_across_stream_lost_until_full_snapshot() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(64);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::RobinhoodMainnet,
        42,
        15,
        None,
        priv_rx,
        None,
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    assert!(session.entry_blocked());

    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::RobinhoodMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    // Orders snapshot alone MUST NOT unblock entries without position snapshot!
    let s1 = session.drain_events(1_000);
    assert!(s1.entry_blocked);

    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![make_ws_pos(15, Decimal::ZERO, 1_000)],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    // Duplicate trade_id=777 across channels deduplicated cleanly
    priv_tx
        .send(LighterPrivateWsEvent::Fills {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_trades/42".to_owned(),
            is_snapshot: false,
            fills: vec![make_ws_fill(777, 15, 1_005), make_ws_fill(777, 15, 1_005)],
            high_water_block_height: Some(100),
            transaction_time: Some(1_005),
        })
        .await
        .unwrap();
    let s2 = session.drain_events(1_005);
    assert!(!s2.entry_blocked);
    assert_eq!(s2.new_fills.len(), 1);

    // StreamLost latches entry_blocked immediately
    priv_tx
        .send(LighterPrivateWsEvent::StreamLost {
            domain: LighterDomain::RobinhoodMainnet,
            connection_epoch: 1,
            reason: "eof".to_owned(),
            fallback_hint: LighterRestFallbackHint {
                domain: LighterDomain::RobinhoodMainnet,
                account_index: 42,
                requires_get_active_orders: true,
                requires_position_evidence: true,
                requires_trades_backfill: true,
                use_http_send_tx: true,
                trades_backfill_from_transaction_time: Some(1_005),
                fill_watermarks: BTreeMap::from([(15, 1_005)]),
                position_watermarks: BTreeMap::from([(15, 1_000)]),
                all_markets_position_watermark: Some(1_000),
                high_water_nonces: BTreeMap::new(),
                high_water_block_height: Some(100),
            },
        })
        .await
        .unwrap();
    let s3 = session.drain_events(1_100);
    assert!(s3.entry_blocked);
    assert_eq!(s3.stream_lost_events, 1);

    // Reconnect: Connected + snapshot fills/orders + snapshot positions clears entry_blocked
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::RobinhoodMainnet,
            connection_epoch: 2,
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Fills {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_trades/42".to_owned(),
            is_snapshot: true,
            fills: vec![make_ws_fill(777, 15, 1_005), make_ws_fill(778, 15, 1_150)],
            high_water_block_height: Some(101),
            transaction_time: Some(1_150),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![make_ws_order(101, 2002, 15, "filled", Some(1), Some(4))],
            transaction_time: Some(1_150),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![make_ws_pos(15, Decimal::new(10, 2), 1_150)],
            transaction_time: Some(1_150),
        })
        .await
        .unwrap();
    let s4 = session.drain_events(1_160);
    assert!(!s4.entry_blocked);
    assert_eq!(s4.new_fills.len(), 1);
    assert_eq!(s4.new_fills[0].trade_id, 778);
    assert_eq!(
        session.position_evidence().unwrap().position,
        Decimal::new(10, 2)
    );
    assert!(session.terminal_historical_order(2002).is_some());
}

#[tokio::test]
async fn waf_http_405_circuit_breaker_latches_off_with_zero_retries_and_fail_closes_if_ws_down() {
    let hits = Arc::new(AtomicUsize::new(0));
    let url = spawn_http_405_mock(Arc::clone(&hits)).await;
    let breaker = RestWafCircuitBreaker::new();

    let trading = LighterTrading::mock_multi_lane_test_client(&url, 110, 4, Some(5), Some(6));
    let (_priv_tx, priv_rx) = mpsc::channel(8);
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&breaker),
    );

    // 1. First REST attempt hits HTTP 405 WAF -> trips breaker immediately with ZERO retries
    let err1 = trading
        .sync_lane_nonce_from_ws_or_rest(
            super::trading::ws_ext::LighterLaneKind::Maker,
            Some(&mut session),
            1_000,
        )
        .await
        .unwrap_err();
    assert!(breaker.is_tripped());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(RestWafCircuitBreaker::is_waf_or_405(
        None,
        &format!("{err1:#}")
    ));

    // 2. Subsequent REST fallback attempt while WS is down fails closed immediately with ZERO HTTP requests!
    let err2 = trading
        .place_order_ws_preferred(
            OrderParams {
                size: 0.1,
                price: 130.0,
                side: Side::Buy,
                order_type: OrderType::Ioc,
                reduce_only: false,
            },
            Some(&mut session),
            1_050,
            |_| Ok(()),
        )
        .await
        .unwrap_err();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(format!("{err2:?}").contains("circuit breaker"));
}

#[test]
fn static_precision_validation_enforces_bounds_and_symbol_match() {
    let ok = LighterMarketPrecision {
        symbol: "NVDA".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
    };
    assert!(ok.validate(Some("nvda")).is_ok());

    let bad_empty = LighterMarketPrecision {
        symbol: "  ".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
    };
    assert!(bad_empty.validate(None).is_err());

    let bad_mismatch = LighterMarketPrecision {
        symbol: "META".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
    };
    assert!(bad_mismatch.validate(Some("NVDA")).is_err());

    let bad_zero_dec = LighterMarketPrecision {
        symbol: "NVDA".to_owned(),
        size_decimals: 0,
        price_decimals: 2,
    };
    assert!(bad_zero_dec.validate(None).is_err());

    let bad_huge_dec = LighterMarketPrecision {
        symbol: "NVDA".to_owned(),
        size_decimals: 4,
        price_decimals: 9,
    };
    assert!(bad_huge_dec.validate(None).is_err());
}

#[tokio::test]
async fn snapshots_delivered_before_connected_clear_entry_blocked_and_stream_lost_resets() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(32);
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
    assert!(session.entry_blocked());
    assert!(!session.has_exec_transport());

    // Private WS emits initial Orders + Positions snapshots prior to Connected.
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
            positions: vec![make_ws_pos(110, Decimal::ZERO, 1_000)],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    let s1 = session.drain_events(1_000);
    assert!(s1.entry_blocked);

    // Connected arrives after snapshots -> entry_blocked must clear immediately.
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let s2 = session.drain_events(1_010);
    assert!(!s2.entry_blocked);
    assert!(session.is_ws_ready());

    // StreamLost resets snapshot flags & blocks entries until fresh snapshots arrive.
    priv_tx
        .send(LighterPrivateWsEvent::StreamLost {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
            reason: "socket closed".to_owned(),
            fallback_hint: LighterRestFallbackHint {
                domain: LighterDomain::CoreMainnet,
                account_index: 42,
                requires_get_active_orders: true,
                requires_position_evidence: true,
                requires_trades_backfill: true,
                use_http_send_tx: true,
                trades_backfill_from_transaction_time: None,
                fill_watermarks: BTreeMap::new(),
                position_watermarks: BTreeMap::new(),
                all_markets_position_watermark: None,
                high_water_nonces: BTreeMap::new(),
                high_water_block_height: None,
            },
        })
        .await
        .unwrap();
    let s3 = session.drain_events(1_020);
    assert!(s3.entry_blocked);
    assert!(!session.is_ws_ready());
}

#[tokio::test]
async fn empty_reconnect_orders_snapshot_clears_stale_active_orders_while_preserving_coi_history() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(32);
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

    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![make_ws_order(10, 500, 110, "open", Some(1), Some(4))],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![make_ws_pos(110, Decimal::ZERO, 1_000)],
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
    let s1 = session.drain_events(1_010);
    assert!(!s1.entry_blocked);
    assert_eq!(session.active_orders_detail().len(), 1);

    // Order disappears while disconnected (filled/cancelled), reconnect returns empty snapshot.
    priv_tx
        .send(LighterPrivateWsEvent::StreamLost {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
            reason: "disconnect".to_owned(),
            fallback_hint: LighterRestFallbackHint {
                domain: LighterDomain::CoreMainnet,
                account_index: 42,
                requires_get_active_orders: true,
                requires_position_evidence: true,
                requires_trades_backfill: true,
                use_http_send_tx: true,
                trades_backfill_from_transaction_time: None,
                fill_watermarks: BTreeMap::new(),
                position_watermarks: BTreeMap::new(),
                all_markets_position_watermark: None,
                high_water_nonces: BTreeMap::new(),
                high_water_block_height: None,
            },
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(1_050),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![make_ws_pos(110, Decimal::ZERO, 1_050)],
            transaction_time: Some(1_050),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 2,
        })
        .await
        .unwrap();
    let s2 = session.drain_events(1_060);
    assert!(!s2.entry_blocked);
    assert!(session.active_orders_detail().is_empty());
}

#[tokio::test]
async fn orders_by_coi_cache_is_bounded_fifo() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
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
        None,
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    let orders: Vec<LighterWsOrder> = (1_i64..=8_220_i64)
        .map(|idx| make_ws_order(idx, idx, 110, "filled", Some(idx), Some(4)))
        .collect();
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: false,
            orders,
            transaction_time: Some(2_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(2_000);
    assert_eq!(session.cached_coi_orders_len(), 8_192);
    assert!(session.terminal_historical_order(1).is_none());
    assert!(session.terminal_historical_order(28).is_none());
    assert!(session.terminal_historical_order(29).is_some());
    assert!(session.terminal_historical_order(8_220).is_some());
}
