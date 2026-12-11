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

#[tokio::test]
async fn w6_2_drain_events_and_submit_retain_late_post_outcome_evidence() {
    use crate::exchanges::lighter::ws_session::LighterWsTxOutcome;
    use crate::transport::{
        PriorityLane,
        ws_exec::{PostOutcome, WsExecEvent},
    };
    use aleph_domain::{Clock, LatencyStage, LatencyTrace, SystemClock};

    let (exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (exec_tx, exec_mock_rx) = mpsc::channel(16);
    drop(exec_rx);
    let (_priv_tx, priv_rx) = mpsc::channel(8);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_mock_rx,
        RestWafCircuitBreaker::new(),
    );

    exec_tx
        .send(WsExecEvent::LatePostOutcome {
            connection_epoch: 1,
            id: 7,
            client_id: Some("cid-late-drain".to_owned()),
            outcome: PostOutcome::Confirmed200 {
                order_id: Some("0xlate1".to_owned()),
                client_id: Some("cid-late-drain".to_owned()),
                status: "ok".to_owned(),
            },
            trace: [0_u64; 7],
        })
        .await
        .unwrap();
    exec_tx
        .send(WsExecEvent::PostOutcome {
            reply_at: Some(std::time::Instant::now()),
            connection_epoch: 1,
            id: 8,
            client_id: Some("cid-unsolicited".to_owned()),
            outcome: PostOutcome::Accepted202 {
                order_id: Some("0xlate2".to_owned()),
                client_id: Some("cid-unsolicited".to_owned()),
            },
            trace: [0_u64; 7],
        })
        .await
        .unwrap();

    let s1 = session.drain_events(1_000);
    assert_eq!(s1.late_post_outcomes.len(), 2);
    assert_eq!(
        s1.late_post_outcomes[0].client_id.as_deref(),
        Some("cid-late-drain")
    );
    assert_eq!(
        s1.late_post_outcomes[1].client_id.as_deref(),
        Some("cid-unsolicited")
    );
    assert_eq!(session.recent_late_outcomes().len(), 2);

    // LatePostOutcome arriving mid-submit must be buffered rather than dropped.
    let exec_tx_mid = exec_tx.clone();
    let _ = SystemClock.now_monotonic_ns();
    let written_at = std::time::Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // The preceding call timed out locally before the actor's ACK deadline.
        // Its normal outcome can arrive between this submit and its PostSent.
        exec_tx_mid
            .send(WsExecEvent::PostOutcome {
                reply_at: Some(std::time::Instant::now()),
                connection_epoch: 1,
                id: 88,
                client_id: Some("older".into()),
                outcome: PostOutcome::TransmissionFailed {
                    message: "unrelated".into(),
                },
                trace: [0; 7],
            })
            .await
            .unwrap();
        exec_tx_mid
            .send(WsExecEvent::PostSent {
                written_at,
                connection_epoch: 1,
                id: 1,
                client_id: Some("sendtx/1".into()),
                lane: PriorityLane::Lane0High,
                trace: [0_u64; 7],
            })
            .await
            .unwrap();
        exec_tx_mid
            .send(WsExecEvent::LatePostOutcome {
                connection_epoch: 1,
                id: 99,
                client_id: Some("cid-mid-submit".to_owned()),
                outcome: PostOutcome::Confirmed200 {
                    order_id: Some("0xlate99".to_owned()),
                    client_id: Some("cid-mid-submit".to_owned()),
                    status: "ok".to_owned(),
                },
                trace: [0_u64; 7],
            })
            .await
            .unwrap();
        exec_tx_mid
            .send(WsExecEvent::PostOutcome {
                reply_at: Some(std::time::Instant::now()),
                connection_epoch: 1,
                id: 1,
                client_id: Some("sendtx/1".into()),
                outcome: PostOutcome::Confirmed200 {
                    order_id: Some("0xcur1".to_owned()),
                    client_id: None,
                    status: "ok".to_owned(),
                },
                trace: [0_u64; 7],
            })
            .await
            .unwrap();
    });

    let mut trace = LatencyTrace::new();
    let res = session
        .submit_single_tx_traced(
            3,
            1,
            14,
            "{\"nonce\":1}".to_owned(),
            false,
            None,
            2_000,
            Some(&mut trace),
        )
        .await
        .unwrap();
    // Both events were delivered together. Use their transport times for the duration.
    assert!(
        trace
            .stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck)
            .is_some_and(|elapsed| elapsed >= 10_000_000)
    );
    assert_eq!(
        res,
        LighterWsTxOutcome::Confirmed {
            tx_hash_or_id: Some("0xcur1".to_owned()),
        }
    );
    let s2 = session.drain_events(2_000);
    assert_eq!(s2.late_post_outcomes.len(), 2);
    assert_eq!(s2.late_post_outcomes[0].client_id.as_deref(), Some("older"));
    assert_eq!(
        s2.late_post_outcomes[1].client_id.as_deref(),
        Some("cid-mid-submit")
    );
    assert_eq!(session.recent_late_outcomes().len(), 4);
}

#[tokio::test]
async fn w6_3_exec_stream_lost_blocks_ready_and_entry_until_exec_reconnected() {
    use crate::transport::ws_exec::WsExecEvent;

    let (exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
        WsExecutionConfig::new("ws://127.0.0.1:9"),
        LighterWsCodec::new(),
    )
    .unwrap();
    let (exec_tx, exec_mock_rx) = mpsc::channel(16);
    drop(exec_rx);
    let (priv_tx, priv_rx) = mpsc::channel(8);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        Some(exec_ws),
        exec_mock_rx,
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

    assert!(session.drain_events(1_000).entry_blocked);
    assert!(!session.can_submit_via_ws());
    exec_tx
        .send(WsExecEvent::Connected {
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let s1 = session.drain_events(1_000);
    assert!(session.is_ws_ready());
    assert!(session.exec_stream_healthy());
    assert!(session.can_submit_via_ws());
    assert!(!s1.entry_blocked);

    // Exec-WS disconnects while private-WS stays connected -> must gate readiness & WS submission.
    exec_tx
        .send(WsExecEvent::StreamLost {
            connection_epoch: 1,
            reason: "eof".to_owned(),
        })
        .await
        .unwrap();
    let s2 = session.drain_events(1_100);
    assert!(!session.exec_stream_healthy());
    assert!(!session.is_ws_ready());
    assert!(session.entry_blocked());
    assert!(s2.entry_blocked);
    assert!(!session.can_submit_via_ws());
    assert_eq!(s2.stream_lost_events, 1);

    // Exec-WS reconnect recovers readiness cleanly while private snapshots remain valid.
    exec_tx
        .send(WsExecEvent::Connected {
            connection_epoch: 2,
        })
        .await
        .unwrap();
    let s3 = session.drain_events(1_200);
    assert!(session.exec_stream_healthy());
    assert!(session.is_ws_ready());
    assert!(!session.entry_blocked());
    assert!(!s3.entry_blocked);
    assert!(session.can_submit_via_ws());

    // Exec-WS ConnectFailed gates readiness too.
    exec_tx
        .send(WsExecEvent::ConnectFailed {
            last_connection_epoch: 2,
            reason: "dns timeout".to_owned(),
        })
        .await
        .unwrap();
    let s4 = session.drain_events(1_300);
    assert!(!session.exec_stream_healthy());
    assert!(!session.is_ws_ready());
    assert!(s4.entry_blocked);
    assert!(!session.can_submit_via_ws());

    // Read-only session without exec transport ignores unattached exec_rx ConnectFailed.
    let (ro_exec_tx, ro_exec_rx) = mpsc::channel(8);
    let (ro_priv_tx, ro_priv_rx) = mpsc::channel(8);
    let mut ro = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        ro_priv_rx,
        None,
        ro_exec_rx,
        RestWafCircuitBreaker::new(),
    );
    for ev in [
        LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".to_owned(),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".to_owned(),
            is_snapshot: true,
            positions: vec![make_ws_pos(110, Decimal::ZERO, 1_000)],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        },
    ] {
        ro_priv_tx.send(ev).await.unwrap();
    }
    ro_exec_tx
        .send(WsExecEvent::ConnectFailed {
            last_connection_epoch: 0,
            reason: "unused".to_owned(),
        })
        .await
        .unwrap();
    let ro_drain = ro.drain_events(1_400);
    assert!(ro.is_ws_ready());
    assert!(!ro_drain.entry_blocked);

    // M3 regression: closed exec_ws submit channel must fail Definitively (unconsumed)
    // and mark exec_stream_healthy = false so NonceReuseWatchdog releases the nonce.
    let (_closed_exec_tx, closed_exec_rx) = mpsc::channel(1);
    let (_closed_priv_tx, closed_priv_rx) = mpsc::channel(1);
    let (driver, _) = crate::transport::ws_exec::test_support::fake_driver();
    driver
        .fail_connects
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let mut cfg = WsExecutionConfig::new("ws://127.0.0.1:9");
    cfg.auto_reconnect = false;
    let (closed_ws, mut closed_events) =
        WsExecutionTransport::spawn_with_driver(cfg, LighterWsCodec::new(), driver).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while closed_events.recv().await.is_some() {}
    })
    .await
    .expect("the failed one-shot connection must close its event channel");
    let mut s_closed = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        closed_priv_rx,
        Some(closed_ws),
        closed_exec_rx,
        RestWafCircuitBreaker::new(),
    );
    let mut trace = aleph_domain::LatencyTrace::new();
    let closed_res = s_closed
        .submit_single_tx_traced(
            3,
            1,
            7,
            "{\"nonce\":7}".to_owned(),
            false,
            None,
            2_000,
            Some(&mut trace),
        )
        .await
        .unwrap();
    assert!(matches!(
        closed_res,
        crate::exchanges::lighter::ws_session::LighterWsTxOutcome::DefinitiveRejectedUnconsumed { .. }
    ));
    assert!(!s_closed.exec_stream_healthy());
    assert!(s_closed.entry_blocked());
    assert_eq!(trace.get(aleph_domain::LatencyStage::VenueAck), 0);

    // P2-1 regression: GracefulRollover drains must also mark exec_stream_healthy = false
    // and block new entries immediately.
    let (rollover_tx, rollover_rx) = mpsc::channel(4);
    let (_p_tx, p_rx) = mpsc::channel(4);
    let (driver2, _) = crate::transport::ws_exec::test_support::fake_driver();
    let mut cfg2 = WsExecutionConfig::new("ws://127.0.0.1:9");
    cfg2.auto_reconnect = false;
    let (ws2, _) =
        WsExecutionTransport::spawn_with_driver(cfg2, LighterWsCodec::new(), driver2).unwrap();
    let mut s_rollover = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        p_rx,
        Some(ws2),
        rollover_rx,
        RestWafCircuitBreaker::new(),
    );
    rollover_tx
        .send(crate::transport::ws_exec::WsExecEvent::Connected {
            connection_epoch: 1,
        })
        .await
        .unwrap();
    let _ = s_rollover.drain_events(3_000);
    assert!(s_rollover.exec_stream_healthy());
    rollover_tx
        .send(crate::transport::ws_exec::WsExecEvent::GracefulRollover {
            connection_epoch: 1,
            reason: "scheduled 23h rollover",
        })
        .await
        .unwrap();
    let _ = s_rollover.drain_events(3_001);
    assert!(!s_rollover.exec_stream_healthy());
    assert!(s_rollover.entry_blocked());
}

#[tokio::test]
async fn closed_private_event_channel_retires_ready_snapshot_and_preserves_fallback_cursor_once() {
    let (_exec_tx, exec_rx) = mpsc::channel(4);
    let (priv_tx, priv_rx) = mpsc::channel(4);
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
    for ev in [
        LighterPrivateWsEvent::Orders {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_orders/42".into(),
            is_snapshot: true,
            orders: vec![],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Positions {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_positions/42".into(),
            is_snapshot: true,
            positions: vec![make_ws_pos(110, Decimal::ONE, 1_000)],
            transaction_time: Some(1_000),
        },
        LighterPrivateWsEvent::Connected {
            domain: LighterDomain::CoreMainnet,
            connection_epoch: 1,
        },
    ] {
        priv_tx.send(ev).await.unwrap();
    }
    assert!(!session.drain_events(1_001).entry_blocked);
    assert!(session.is_ws_ready());
    drop(priv_tx);
    let lost = session.drain_events(1_002);
    assert!(lost.entry_blocked);
    assert!(!session.is_ws_ready());
    assert_eq!(lost.stream_lost_events, 1);
    assert_eq!(
        session
            .last_fallback_hint()
            .unwrap()
            .position_watermarks
            .get(&110),
        Some(&1_000)
    );
    assert_eq!(session.drain_events(1_003).stream_lost_events, 0);
}
