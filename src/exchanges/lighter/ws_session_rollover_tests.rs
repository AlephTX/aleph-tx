use super::private_ws::{LighterPrivateWsEvent, LighterRestFallbackHint, LighterWsPosition};
use super::trading::LighterDomain;
use super::ws_codec::{LighterWsCodec, LighterWsOp};
use super::ws_session::{LighterWsSession, RestWafCircuitBreaker};
use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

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

#[tokio::test]
async fn rollover_snapshot_without_tx_time_preserves_same_position_watermark() {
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
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let _ = session.drain_events(1_010);
    assert_eq!(
        session.position_evidence().and_then(|e| e.transaction_time),
        Some(1_000)
    );

    priv_tx
        .send(LighterPrivateWsEvent::StreamLost {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
            reason: "scheduled rollover".to_owned(),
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
            transaction_time: None,
        })
        .await
        .unwrap();
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![],
            transaction_time: None,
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
    let _ = session.drain_events(2_000);
    assert_eq!(
        session.position_evidence().and_then(|e| e.transaction_time),
        Some(1_000)
    );

    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: false,
            positions: vec![LighterWsPosition {
                transaction_time: None,
                ..make_ws_pos(110, Decimal::new(2, 2), 0)
            }],
            transaction_time: None,
        })
        .await
        .unwrap();
    let _ = session.drain_events(2_010);
    assert_eq!(
        session.position_evidence().and_then(|e| e.transaction_time),
        None
    );
}

#[tokio::test]
async fn sibling_market_all_positions_delta_does_not_zero_our_position() {
    let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (priv_tx, priv_rx) = mpsc::channel(16);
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
    priv_tx
        .send(LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let s1 = session.drain_events(1_000);
    assert!(!s1.entry_blocked);
    let ev1 = session.position_evidence().unwrap();
    assert_eq!(ev1.position, Decimal::ZERO);
    assert_eq!(ev1.transaction_time, Some(1_000));

    let short_nvda = Decimal::new(-151, 3);
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: false,
            positions: vec![make_ws_pos(110, short_nvda, 2_000)],
            transaction_time: Some(2_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(2_000);
    let ev2 = session.position_evidence().unwrap();
    assert_eq!(ev2.position, short_nvda);
    assert_eq!(ev2.transaction_time, Some(2_000));

    // Sibling market delta (e.g. MU market_id=164) must NOT overwrite NVDA/110 with 0.
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: false,
            positions: vec![make_ws_pos(164, Decimal::new(-274, 4), 3_000)],
            transaction_time: Some(3_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(3_000);
    let ev3 = session.position_evidence().unwrap();
    assert_eq!(ev3.position, short_nvda);
    assert_eq!(ev3.transaction_time, Some(2_000));

    // Explicit update for NVDA/110 closing to 0 must still apply cleanly.
    priv_tx
        .send(LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: false,
            positions: vec![make_ws_pos(110, Decimal::ZERO, 4_000)],
            transaction_time: Some(4_000),
        })
        .await
        .unwrap();
    let _ = session.drain_events(4_000);
    let ev4 = session.position_evidence().unwrap();
    assert_eq!(ev4.position, Decimal::ZERO);
    assert_eq!(ev4.transaction_time, Some(4_000));
}
