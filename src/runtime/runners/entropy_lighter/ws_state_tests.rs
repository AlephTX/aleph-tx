//! Offline tests for [`super::ws_state`] (`SharedHlPrivateWs`,
//! `EntropyLighterWsBundle`, and `EntropyLighterConfig` static precision).

use super::ws_state::{EntropyLighterWsBundle, SharedHlPrivateWs};
use crate::exchanges::hyperliquid::{
    LocatedOrder, OpenOrder, UserFill, private_ws::HyperliquidPrivateWsEvent,
};
use crate::exchanges::lighter::{
    private_ws::{LighterPrivateWsEvent, LighterRestFallbackHint, LighterWsPosition},
    rest_guard::LighterMarketPrecision,
    trading::LighterDomain,
    ws_codec::{LighterWsCodec, LighterWsOp},
    ws_session::LighterWsSession,
};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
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
    let notified_dup = hl_ws.notified();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 2,
        is_snapshot: true,
        fills: vec![fill],
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), notified_dup)
        .await
        .unwrap();

    assert_eq!(hl_ws.stream_lost_count(), 1);
    assert_eq!(hl_ws.fills_for("0x0001", 901).len(), 1);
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
