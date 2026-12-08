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
