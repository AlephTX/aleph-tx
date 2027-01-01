//! Offline tests for [`super::ws_state`] (`SharedHlPrivateWs`,
//! `EntropyLighterWsBundle`, and `EntropyLighterConfig` static precision).

use super::ws_state::{EntropyLighterWsBundle, SharedHlPrivateWs};
use crate::exchanges::hyperliquid::{
    LocatedOrder, OpenOrder, UserFill, private_ws::HyperliquidPrivateWsEvent,
};
use crate::exchanges::lighter::{
    private_ws::{
        LighterPrivateWsEvent, LighterRestFallbackHint, LighterWsOrder, LighterWsPosition,
    },
    rest_guard::LighterMarketPrecision,
    trading::{LighterDomain, LighterTrading},
    ws_codec::{LighterWsCodec, LighterWsOp},
    ws_session::LighterWsSession,
};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use aleph_domain::SystemClock;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

#[tokio::test]
async fn hl_private_ws_cache_wakes_immediately_on_order_update_and_dedups_fills() {
    let (tx, rx) = mpsc::channel(16);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");

    let notified = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::Ready {
        connection_epoch: 1,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified)
        .await
        .unwrap();
    assert!(hl_ws.is_ready());

    let notified_fill = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::OrderUpdate {
        connection_epoch: 1,
        is_snapshot: false,
        orders: vec![LocatedOrder {
            order: OpenOrder {
                coin: "io:NVDA".to_owned(),
                side: "B".to_owned(),
                limit_px: "130.5".to_owned(),
                sz: "0.0".to_owned(),
                oid: 901,
                timestamp: 1_000,
                cloid: Some("0x0001".to_owned()),
                original_size: Some("0.1".to_owned()),
            },
            status: "filled".to_owned(),
            status_timestamp: 1_005,
        }],
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified_fill)
        .await
        .unwrap();

    let loc = hl_ws.lookup_order("0x0001", 901).unwrap();
    assert_eq!(loc.status, "filled");

    // Duplicate fill tid across StreamLost / Reconnected is deduplicated cleanly.
    let fill = UserFill {
        coin: "io:NVDA".to_owned(),
        px: "130.5".to_owned(),
        sz: "0.1".to_owned(),
        side: "B".to_owned(),
        time: 1_005,
        oid: 901,
        tid: 7_777,
        fee: "0.01".to_owned(),
        fee_token: Some("USDC".to_owned()),
        crossed: false,
        cloid: Some("0x0001".to_owned()),
        closed_pnl: None,
    };
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![fill.clone()],
    })
    .await
    .unwrap();
    tx.send(HyperliquidPrivateWsEvent::StreamLost {
        connection_epoch: 1,
        reason: "eof".to_owned(),
    })
    .await
    .unwrap();
    tx.send(HyperliquidPrivateWsEvent::Reconnected {
        connection_epoch: 2,
    })
    .await
    .unwrap();
    let oid_only_fill = UserFill {
        tid: 7_778,
        cloid: None,
        ..fill.clone()
    };
    let notified_oid = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 2,
        is_snapshot: true,
        fills: vec![fill, oid_only_fill],
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified_oid)
        .await
        .unwrap();

    assert_eq!(hl_ws.stream_lost_count(), 1);
    let tids: Vec<u64> = hl_ws
        .fills_for("0x0001", 901)
        .into_iter()
        .map(|f| f.tid)
        .collect();
    assert_eq!(tids, vec![7_777, 7_778]);
}

#[tokio::test]
async fn bundle_entry_gate_blocks_on_stream_lost_and_waf_trip_until_full_snapshot() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(32);
    let mut bundle = EntropyLighterWsBundle::disabled();
    let session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(session)));

    assert!(bundle.drain_and_gate_entry(1_000).await);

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
            positions: vec![LighterWsPosition {
                market_id: 110,
                symbol: "NVDA".to_owned(),
                sign: 0,
                size: Decimal::ZERO,
                signed_position: Decimal::ZERO,
                avg_entry_price: None,
                position_value: None,
                unrealized_pnl: None,
                realized_pnl: None,
                liquidation_price: None,
                transaction_time: Some(1_000),
            }],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    assert!(!bundle.drain_and_gate_entry(1_010).await);

    // Healthy WS continues trading even when REST fallback is WAF-latched (zero REST allowed).
    bundle.waf_breaker.trip("HTTP 405", 1_015);
    assert!(!bundle.drain_and_gate_entry(1_015).await);
    assert!(bundle.waf_breaker.ensure_rest_allowed().is_err());

    priv_tx
        .send(LighterPrivateWsEvent::StreamLost {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
            reason: "rst".to_owned(),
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
    assert!(bundle.drain_and_gate_entry(1_020).await);

    // Absent WS + tripped WAF breaker also fails closed.
    bundle.lighter_ws = None;
    assert!(bundle.drain_and_gate_entry(1_030).await);
}

#[test]
fn entropy_lighter_config_validates_lighter_static_precision() {
    let mut cfg = EntropyLighterConfig::default();
    assert!(cfg.ws_first_execution);
    assert!(cfg.validate().is_ok());

    cfg.lighter_static_precision = Some(LighterMarketPrecision {
        symbol: "NVDA".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
    });
    assert!(cfg.validate().is_ok());

    cfg.lighter_static_precision = Some(LighterMarketPrecision {
        symbol: "META".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
    });
    assert!(cfg.validate().is_err());
}

#[tokio::test]
async fn hl_private_ws_cache_bounds_order_and_fill_maps() {
    let (tx, rx) = mpsc::channel(4_200);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");
    let mut orders = Vec::with_capacity(4_120);
    let mut fills = Vec::with_capacity(4_120);
    for idx in 1..=4_120_u64 {
        let cloid = format!("0x{idx:04x}");
        orders.push(LocatedOrder {
            order: OpenOrder {
                coin: "io:NVDA".to_owned(),
                side: "B".to_owned(),
                limit_px: "130.0".to_owned(),
                sz: "0.0".to_owned(),
                oid: idx,
                timestamp: 1_000 + idx,
                cloid: Some(cloid.clone()),
                original_size: Some("0.1".to_owned()),
            },
            status: "filled".to_owned(),
            status_timestamp: 1_000 + idx,
        });
        fills.push(UserFill {
            coin: "io:NVDA".to_owned(),
            px: "130.0".to_owned(),
            sz: "0.1".to_owned(),
            side: "B".to_owned(),
            time: 1_000 + idx,
            oid: idx,
            tid: 10_000 + idx,
            fee: "0.01".to_owned(),
            fee_token: Some("USDC".to_owned()),
            crossed: false,
            cloid: Some(cloid),
            closed_pnl: None,
        });
    }
    let notified = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::OrderUpdate {
        connection_epoch: 1,
        is_snapshot: false,
        orders,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified)
        .await
        .unwrap();

    let notified_fills = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified_fills)
        .await
        .unwrap();

    let (o_c, o_i, f_c, f_i) = hl_ws.cache_counts();
    assert!(o_c <= 4_096 && o_i <= 4_096 && f_c <= 4_096 && f_i <= 4_096);
    assert!(hl_ws.lookup_order("0x0001", 1).is_none());
    assert!(
        hl_ws
            .lookup_order(&format!("0x{:04x}", 4_120_u64), 4_120)
            .is_some()
    );
    assert!(hl_ws.fills_for("0x0001", 1).is_empty());
    assert_eq!(
        hl_ws
            .fills_for(&format!("0x{:04x}", 4_120_u64), 4_120)
            .len(),
        1
    );
}

#[tokio::test]
async fn reconcile_lighter_passive_cancel_confirms_via_ws_even_when_waf_tripped() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });

    let lt = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{addr}"),
        42,
        4,
        Some(5),
        Some(6),
    );
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(32);
    let mut bundle = EntropyLighterWsBundle::disabled();
    let session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(session)));

    let open_ord = LighterWsOrder {
        order_index: 888,
        client_order_index: 555,
        order_id: "888".to_owned(),
        market_index: 110,
        owner_account_index: Some(42),
        initial_base_amount: Decimal::new(1, 1),
        price: Decimal::new(130, 0),
        remaining_base_amount: Decimal::new(1, 1),
        filled_base_amount: Some(Decimal::ZERO),
        filled_quote_amount: Some(Decimal::ZERO),
        is_ask: false,
        side: Some("buy".to_owned()),
        order_type: Some("limit".to_owned()),
        time_in_force: Some("post-only".to_owned()),
        reduce_only: Some(false),
        status: "open".to_owned(),
        nonce: Some(1),
        api_key_index: Some(4),
        timestamp: Some(1_000),
        created_at: Some(1_000),
        updated_at: Some(1_000),
        transaction_time: Some(1_000),
    };
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![open_ord.clone()],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![LighterWsPosition {
                market_id: 110,
                symbol: "NVDA".to_owned(),
                sign: 0,
                size: Decimal::ZERO,
                signed_position: Decimal::ZERO,
                avg_entry_price: None,
                position_value: None,
                unrealized_pnl: None,
                realized_pnl: None,
                liquidation_price: None,
                transaction_time: Some(1_000),
            }],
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

    assert!(!bundle.drain_and_gate_entry(1_005).await);
    bundle.waf_breaker.trip("405 test", 1_006);

    let priv_tx_bg = priv_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let mut canceled_ord = open_ord;
        canceled_ord.remaining_base_amount = Decimal::ZERO;
        canceled_ord.status = "canceled".to_owned();
        canceled_ord.transaction_time = Some(1_050);
        let _ = priv_tx_bg
            .send(LighterPrivateWsEvent::Orders {
                domain: LighterDomain::CoreMainnet,
                channel: "account_all_orders/42".to_owned(),
                is_snapshot: false,
                orders: vec![canceled_ord],
                transaction_time: Some(1_050),
            })
            .await;
        let _ = priv_tx_bg
            .send(LighterPrivateWsEvent::Positions {
                domain: LighterDomain::CoreMainnet,
                channel: "account_all_positions/42".to_owned(),
                is_snapshot: false,
                positions: vec![LighterWsPosition {
                    market_id: 110,
                    symbol: "NVDA".to_owned(),
                    sign: 0,
                    size: Decimal::ZERO,
                    signed_position: Decimal::ZERO,
                    avg_entry_price: None,
                    position_value: None,
                    unrealized_pnl: None,
                    realized_pnl: None,
                    liquidation_price: None,
                    transaction_time: Some(1_050),
                }],
                transaction_time: Some(1_050),
            })
            .await;
    });

    let conf = bundle
        .reconcile_lighter_order_ws_or_rest(
            &lt,
            "c555",
            555,
            true,
            Decimal::ZERO,
            Decimal::new(1, 1),
            Some(Duration::from_millis(30)),
            &SystemClock,
        )
        .await
        .expect("post-cancel WS confirmation must succeed even when WAF breaker is tripped");
    assert!(conf.filled_qty.is_zero());
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn shutdown_ws_helpers_handle_open_orders_cancel_and_history_under_waf_latch() {
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                .await;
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
                let reply = json!({"type": "jsonapi/sendtx", "data": {"id": id, "code": 200, "tx_hash": "0xshutdowncancel"}});
                let _ = write.send(Message::Text(reply.to_string().into())).await;
            }
        }
    });

    let lt = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{addr}"),
        42,
        4,
        Some(5),
        Some(6),
    );
    let (exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new(format!("ws://{ws_addr}")),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(32);
    let mut bundle = EntropyLighterWsBundle::disabled();
    let session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(session)));

    let open_ord = LighterWsOrder {
        order_index: 888,
        client_order_index: 555,
        order_id: "888".to_owned(),
        market_index: 110,
        owner_account_index: Some(42),
        initial_base_amount: Decimal::new(1, 1),
        price: Decimal::new(130, 0),
        remaining_base_amount: Decimal::new(1, 1),
        filled_base_amount: Some(Decimal::ZERO),
        filled_quote_amount: Some(Decimal::ZERO),
        is_ask: false,
        side: Some("buy".to_owned()),
        order_type: Some("limit".to_owned()),
        time_in_force: Some("post-only".to_owned()),
        reduce_only: Some(false),
        status: "open".to_owned(),
        nonce: Some(5),
        api_key_index: Some(5),
        timestamp: Some(1_000),
        created_at: Some(1_000),
        updated_at: Some(1_000),
        transaction_time: Some(1_000),
    };
    let hist_ord = LighterWsOrder {
        order_index: 889,
        client_order_index: 556,
        order_id: "889".to_owned(),
        market_index: 110,
        owner_account_index: Some(42),
        initial_base_amount: Decimal::new(1, 1),
        price: Decimal::new(131, 0),
        remaining_base_amount: Decimal::ZERO,
        filled_base_amount: Some(Decimal::new(1, 1)),
        filled_quote_amount: Some(Decimal::new(131, 1)),
        is_ask: false,
        side: Some("buy".to_owned()),
        order_type: Some("ioc".to_owned()),
        time_in_force: Some("immediate-or-cancel".to_owned()),
        reduce_only: Some(false),
        status: "filled".to_owned(),
        nonce: Some(1),
        api_key_index: Some(6),
        timestamp: Some(1_000),
        created_at: Some(1_000),
        updated_at: Some(1_000),
        transaction_time: Some(1_000),
    };
    priv_tx
        .send(LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![open_ord, hist_ord],
            transaction_time: Some(1_000),
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![LighterWsPosition {
                market_id: 110,
                symbol: "NVDA".to_owned(),
                sign: 1,
                size: Decimal::new(1, 1),
                signed_position: Decimal::new(1, 1),
                avg_entry_price: None,
                position_value: None,
                unrealized_pnl: None,
                realized_pnl: None,
                liquidation_price: None,
                transaction_time: Some(1_000),
            }],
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
        bundle
            .wait_for_lighter_ws_ready(Duration::from_secs(2), &SystemClock)
            .await
    );
    assert!(!bundle.drain_and_gate_entry(1_005).await);
    bundle.waf_breaker.trip("405 test", 1_006);

    let open = bundle
        .lighter_open_orders_ws_or_rest(&lt, 1_010)
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].order_index, 888);

    let (source, result) = bundle
        .lighter_history_with_route(&lt, &[556, 999], 1_010)
        .await;
    assert_eq!(source.diagnostic(&result, &[556, 999], 42, 110), "ws_gap");
    let hist = result.unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].client_order_index, 556);
    assert_eq!(hist[0].filled_base_amount, Decimal::new(1, 1));

    let pos = bundle
        .lighter_position_ws_or_rest(&lt, 1_010)
        .await
        .unwrap();
    assert_eq!(pos.position, Decimal::new(1, 1));

    // Even when Taker lane (6) enters Reconciling, cancel_lighter_orders_ws_or_rest uses WS exec.
    bundle
        .lighter_ws
        .as_ref()
        .unwrap()
        .lock()
        .await
        .mark_lane_ambiguous(6, 1, 1_015);
    bundle
        .cancel_lighter_orders_ws_or_rest(&lt, &open, 1_020)
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // A reconciling lane also disqualifies an otherwise warm WS cache.
    let (source, result) = bundle.lighter_history_with_route(&lt, &[556], 1_021).await;
    assert!(result.is_err());
    assert_eq!(source.diagnostic(&result, &[556], 42, 110), "rest_blocked");
    // When WS is absent and WAF is tripped, historical lookup fails closed without HTTP hits.
    bundle.lighter_ws = None;
    assert!(
        bundle
            .lighter_historical_orders_ws_or_rest(&lt, &[556], 1_030)
            .await
            .is_err()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resolve_lighter_market_detail_uses_static_precision_with_zero_http_under_waf() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let cfg = EntropyLighterConfig {
        lighter_symbol: "NVDA".to_owned(),
        lighter_static_precision: Some(LighterMarketPrecision {
            symbol: "NVDA".to_owned(),
            size_decimals: 3,
            price_decimals: 2,
        }),
        ..EntropyLighterConfig::default()
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let breaker = crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker::new();
    breaker.trip("405 test", 1_000);

    let detail = super::venues::resolve_lighter_market_detail(
        &client,
        &format!("http://{addr}"),
        &cfg,
        Some(&breaker),
        1_010,
    )
    .await
    .unwrap();
    assert_eq!(detail.symbol, "NVDA");
    assert_eq!(detail.size_decimals, 3);
    assert_eq!(detail.price_decimals, 2);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[test]
fn should_replace_hl_order_enforces_monotonic_remaining_size_at_same_timestamp() {
    let mk = |sz: &str, ts: u64, status: &str| LocatedOrder {
        order: OpenOrder {
            coin: "io:NVDA".to_owned(),
            side: "B".to_owned(),
            limit_px: "130.0".to_owned(),
            sz: sz.to_owned(),
            oid: 42,
            timestamp: 1_000,
            cloid: Some("0x0042".to_owned()),
            original_size: Some("1.0".to_owned()),
        },
        status: status.to_owned(),
        status_timestamp: ts,
    };
    let partial = mk("0.4", 2_000, "open");
    let stale_full = mk("1.0", 2_000, "open");
    let further_partial = mk("0.2", 2_000, "open");
    assert!(!super::ws_state::should_replace_hl_order(
        &partial,
        &stale_full
    ));
    assert!(super::ws_state::should_replace_hl_order(
        &partial,
        &further_partial
    ));
    assert!(super::ws_state::should_replace_hl_order(
        &partial,
        &mk("0.0", 2_000, "filled")
    ));
}

mod markout;
