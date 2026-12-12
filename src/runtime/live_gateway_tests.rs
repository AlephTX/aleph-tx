use super::*;
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::transport::{
    http_rest::RateLimitReason,
    mock_ws_server::MockWsServer,
    ws_exec::{WsExecutionConfig, WsPostCodec, WsRpcReply},
};
use aleph_domain::{
    JournalNs, LatencyTrace, PipelineLatencyStage, SizeLots, SystemClock, VirtualClock,
};
use aleph_exec::{
    DraftIntent, ExecutionIntentKind, ExecutionJournal, OmsSide, PreTradeRiskPipeline,
};
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use tokio_tungstenite::tungstenite::Message;

struct MockBackend(Mutex<VecDeque<RestOutcome>>);
impl MockBackend {
    fn new(outcomes: Vec<RestOutcome>) -> Self {
        Self(Mutex::new(outcomes.into_iter().collect()))
    }
}

#[async_trait]
impl LiveGatewayBackend for MockBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        self.0.lock().pop_front().unwrap_or(RestOutcome::Uncertain {
            status: None,
            message: "empty".into(),
        })
    }
    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        Ok(ReconcileSnapshot {
            venue_id: VenueId::ARCUS,
            market_id,
            observed_unix_ns: 1_800_000_000_000_000_000,
            open_orders: vec![],
            fill_watermark_unix_ns: 1_800_000_000_000_000_000,
        })
    }
}

struct TestLiveWsCodec;
impl WsPostCodec<LiveGatewayOp> for TestLiveWsCodec {
    fn encode_post(&self, id: u64, op: &LiveGatewayOp) -> Result<String> {
        Ok(json!({ "id": id, "cid": op.client_id().unwrap_or("") }).to_string())
    }
    fn classify_response(&self, frame_text: &str) -> WsRpcReply {
        let Ok(v) = serde_json::from_str::<Value>(frame_text) else {
            return WsRpcReply::NonRpcFrame;
        };
        let Some(id) = v.get("id").and_then(Value::as_u64) else {
            return WsRpcReply::NonRpcFrame;
        };
        if v["status"] == 400 {
            return WsRpcReply::Outcome {
                id: Some(id),
                outcome: PostOutcome::Rejected {
                    status: Some(400),
                    code: None,
                    message: "synthetic cancel rejection".into(),
                    effect: RejectEffect::OriginalSurvives,
                },
            };
        }
        WsRpcReply::Outcome {
            id: Some(id),
            outcome: PostOutcome::Confirmed200 {
                order_id: Some(format!("ws-oid-{id}")),
                client_id: v.get("cid").and_then(Value::as_str).map(str::to_owned),
                status: "OK".to_owned(),
            },
        }
    }
    fn is_place_for(&self, op: &LiveGatewayOp, cid: &str) -> bool {
        matches!(op, LiveGatewayOp::SubmitQuote(req) if req.client_id == cid)
    }
    fn is_cancel_for<'a>(&self, op: &'a LiveGatewayOp) -> Option<&'a str> {
        match op {
            LiveGatewayOp::CancelOrder { client_id, .. } => Some(client_id.as_str()),
            _ => None,
        }
    }
    fn lane_of(&self, op: &LiveGatewayOp) -> PriorityLane {
        op.lane()
    }
    fn client_id_of<'a>(&self, op: &'a LiveGatewayOp) -> Option<&'a str> {
        op.client_id()
    }
}

fn sample_req(cid: &str, side: OmsSide) -> OrderSubmitRequest {
    OrderSubmitRequest {
        client_id: cid.into(),
        market_id: VenueMarketId(15),
        side,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: Decimal::new(10_000, 2),
        qty: Decimal::new(2, 0),
    }
}

#[test]
fn live_gateway_http_only_lifecycle_errors_and_cooldown() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let backend = Arc::new(MockBackend::new(vec![
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "oid-1", "fills": [] }).to_string(),
        },
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "oid-1", "fills": [] }).to_string(),
        },
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "oid-1", "venue_filled_qty": "0" }).to_string(),
        },
        RestOutcome::Rejected {
            status: 400,
            message: "post_only_would_cross".into(),
        },
        RestOutcome::Uncertain {
            status: None,
            message: "timeout".into(),
        },
        RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            retry_after_ms: 250,
            message: "ip-429".into(),
        },
    ]));
    let mut gw = LiveVenueGateway::http_only(VenueId::ARCUS, clock.clone(), backend).unwrap();
    assert_eq!(gw.venue_id(), VenueId::ARCUS);
    assert_eq!(gw.clock().now_unix_ms(), 1_800_000_000_000);

    let ack = gw
        .submit_quote(&sample_req("a-0001-000000000001", OmsSide::Buy))
        .unwrap();
    assert_eq!(ack.order_id, "oid-1");
    assert_eq!(gw.open_order_count(), 1);
    assert!(gw.reconcile_open_orders(VenueMarketId(15)).is_ok());
    assert_eq!(gw.open_order_count(), 0);

    let ack2 = gw
        .submit_quote(&sample_req("a-0001-000000000001", OmsSide::Buy))
        .unwrap();
    clock.advance_ms(5);
    let cancel = gw
        .cancel_order(
            VenueMarketId(15),
            "a-0001-000000000001",
            Some(&ack2.order_id),
        )
        .unwrap();
    assert_eq!(cancel.order_id.as_deref(), Some("oid-1"));
    assert_eq!(gw.open_order_count(), 0);
    assert_eq!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::DecisionToAck)
            .count,
        3
    );

    let req = sample_req("a-0001-000000000002", OmsSide::Sell);
    assert!(matches!(
        gw.submit_quote(&req),
        Err(GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            ..
        })
    ));
    assert_eq!(gw.submit_quote(&req), Err(GatewayError::UncertainTimeout));
    assert_eq!(
        gw.submit_quote(&req),
        Err(GatewayError::RateLimited {
            retry_after_ms: 250
        })
    );
    assert!(gw.is_in_ip_cooldown());
    assert_eq!(
        gw.submit_quote(&req),
        Err(GatewayError::RateLimited {
            retry_after_ms: 250
        })
    );
    assert_eq!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::DecisionToAck)
            .count,
        5
    );
    assert_eq!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::WireToAck)
            .count,
        0
    );
    clock.advance_ms(251);
    assert!(!gw.is_in_ip_cooldown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_gateway_ws_preferred_and_system_clock_async() {
    let ws_server = MockWsServer::start(move |conn_idx, mut ws| async move {
        if conn_idx > 0 {
            return;
        }
        while let Some(Ok(Message::Text(txt))) = ws.next().await {
            let v: Value = serde_json::from_str(txt.as_str()).unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "id": v["id"], "status": 200 }).to_string().into(),
                ))
                .await;
        }
    })
    .await;

    let mut ws_cfg = WsExecutionConfig::new(ws_server.ws_url());
    ws_cfg.auto_reconnect = false;
    let (ws, ws_rx) = WsExecutionTransport::spawn(ws_cfg, TestLiveWsCodec).unwrap();
    let mut gw = LiveVenueGateway::new(
        VenueId::ARCUS,
        SystemClock,
        DualExecConfig::new(TransportMode::WsPreferred),
        Some((ws, ws_rx)),
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();
    assert!(gw.wait_ws_connected(Duration::from_secs(2)).await);

    let ack = gw
        .submit_quote_async(&sample_req("a-0001-000000000003", OmsSide::Buy))
        .await
        .unwrap();
    assert!(ack.order_id.starts_with("ws-oid-"));
    assert!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::DecisionToAck)
            .count
            >= 1
    );
    assert_eq!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::WireToAck)
            .count,
        1
    );
    gw.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_journaled_intent_async_conserves_exposure_across_ack_reject_and_timeout() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let backend = Arc::new(MockBackend::new(vec![
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "oid-ok", "fills": [] }).to_string(),
        },
        RestOutcome::Rejected {
            status: 400,
            message: "would_cross".into(),
        },
        RestOutcome::Uncertain {
            status: None,
            message: "timeout".into(),
        },
    ]));
    let mut gw = LiveVenueGateway::http_only(VenueId::ARCUS, clock.clone(), backend).unwrap();

    let dir = std::env::temp_dir().join(format!("aleph_lgw_ts_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let jpath = dir.join("j.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "test", "NVDA-USD", JournalNs(1))
        .unwrap();

    let ledger = default_live_exposure_ledger();
    let mut risk = PreTradeRiskPipeline::new(50_000.0).unwrap();
    let tick_size = Decimal::new(1, 2); // 0.01
    let lot_size = Decimal::new(1, 2); // 0.01

    let mk_journaled =
        |cid: &str, lots: u64, journal: &mut ExecutionJournal, risk: &mut PreTradeRiskPipeline| {
            let draft = DraftIntent {
                client_id: cid.into(),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(15),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
                price: Decimal::new(12_500, 2),
                qty: Decimal::from(lots) * lot_size,
                lots: SizeLots::new(lots),
                intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                projected_exposure_usd: 125.0,
                trace: LatencyTrace::new(),
            };
            let reserved = draft
                .reserve_risk(risk, &ledger, false, true, true, &clock)
                .unwrap();
            reserved
                .journal_with_kind(journal, "arcus", JournalNs(2), Some("alo"))
                .unwrap()
        };

    // 1. Accepted intent returns DispatchedOrder holding lots until terminal release.
    let j1 = mk_journaled("cid-ok", 35, &mut journal, &mut risk);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(35));
    let (dispatched, ack) = gw
        .submit_journaled_intent_async(
            j1,
            PriceTicks::new(12_500),
            tick_size,
            lot_size,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap();
    assert_eq!(ack.order_id, "oid-ok");
    assert_eq!(ledger.reserved_lots(), SizeLots::new(35));
    let term = dispatched.release_terminal("settled");
    assert_eq!(term.released_lots, SizeLots::new(35));
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    // 2. Rejected intent returns (CancelledOrRejected, GatewayError::Rejected) with 0 leaked lots.
    let j2 = mk_journaled("cid-rej", 20, &mut journal, &mut risk);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(20));
    let (cancelled_rej, err_rej) = gw
        .submit_journaled_intent_async(
            j2,
            PriceTicks::new(12_500),
            tick_size,
            lot_size,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(err_rej, GatewayError::Rejected { .. }));
    assert_eq!(cancelled_rej.client_id, "cid-rej");
    assert_eq!(cancelled_rej.released_lots, SizeLots::new(20));
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    // 3. Uncertain timeout MUST retain reserved exposure (0 lots released) for WAL/OMS reconciliation.
    let j3 = mk_journaled("cid-tmo", 15, &mut journal, &mut risk);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(15));
    let (cancelled_tmo, err_tmo) = gw
        .submit_journaled_intent_async(
            j3,
            PriceTicks::new(12_500),
            tick_size,
            lot_size,
            OmsTimeInForce::Ioc,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(err_tmo, GatewayError::UncertainTimeout);
    assert_eq!(cancelled_tmo.released_lots, SizeLots::ZERO);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(15));

    gw.shutdown().await;
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn local_cooldown_coalesce_unsent_and_transport_errors_do_not_increment_ack_histogram() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let mut gw = LiveVenueGateway::http_only(
        VenueId::ARCUS,
        clock.clone(),
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();
    for outcome in [
        DualDispatchOutcome::CoalescedLocally,
        DualDispatchOutcome::BlockedByIpCooldown {
            retry_after_ms: 5,
            cooldown_until_ns: 5000,
        },
        DualDispatchOutcome::DeferredByIpCooldown {
            retry_after_ms: 5,
            cooldown_until_ns: 5000,
        },
        DualDispatchOutcome::NotSentEvictionUnconfirmed,
        DualDispatchOutcome::ExecutedHttp(RestOutcome::Uncertain {
            status: None,
            message: "timeout".into(),
        }),
        DualDispatchOutcome::ExecutedHttp(RestOutcome::Rejected {
            status: 501,
            message: "unsupported local executor".into(),
        }),
    ] {
        let (trace, _) = gw.build_initial_trace();
        let _ = gw.resolve_dispatch_outcome(outcome, "local", trace).await;
    }
    let hist = gw.latency_histogram();
    assert_eq!(hist.snapshot(PipelineLatencyStage::DecisionToRisk).count, 6);
    assert_eq!(hist.snapshot(PipelineLatencyStage::DecisionToAck).count, 0);
    assert_eq!(hist.snapshot(PipelineLatencyStage::WireToAck).count, 0);

    let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
    gw.event_rx = event_rx;
    let (decision, _) = gw.build_initial_trace();
    let trace = [0; 7];
    event_tx
        .send(DualExecEvent::CancelledLocally {
            client_id: "coalesced".into(),
            trace,
        })
        .await
        .unwrap();
    assert_eq!(
        gw.resolve_dispatch_outcome(DualDispatchOutcome::DispatchedWs, "coalesced", decision)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        gw.latency_histogram()
            .snapshot(PipelineLatencyStage::DecisionToAck)
            .count,
        0
    );
}

#[tokio::test]
async fn websocket_legacy_wall_stages_cannot_turn_an_unsent_failure_into_an_ack() {
    let clock = SystemClock;
    let mut gw =
        LiveVenueGateway::http_only(VenueId::ARCUS, clock, Arc::new(MockBackend::new(vec![])))
            .unwrap();
    let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
    gw.event_rx = event_rx;
    let (initial, _) = gw.build_initial_trace();
    event_tx
        .send(DualExecEvent::WsOutcome {
            connection_epoch: 1,
            id: 17,
            client_id: Some("never-sent".into()),
            outcome: PostOutcome::TransmissionFailed {
                message: "synthetic encode failure".into(),
            },
            reply_at: None,
            trace: [clock.now_unix_ns(); 7],
        })
        .await
        .unwrap();
    assert!(
        gw.resolve_dispatch_outcome(DualDispatchOutcome::DispatchedWs, "never-sent", initial)
            .await
            .is_err()
    );
    let hist = gw.latency_histogram();
    assert_eq!(hist.snapshot(PipelineLatencyStage::DecisionToAck).count, 0);
    assert_eq!(hist.snapshot(PipelineLatencyStage::WireToAck).count, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_place_response_cannot_ack_same_cid_cancel_or_retry() {
    for cancel in [true, false] {
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::channel(2);
        let ws_server = MockWsServer::start(move |_, mut ws| {
            let seen = seen_tx.clone();
            async move {
                let mut first_id = None;
                while let Some(Ok(Message::Text(frame))) = ws.next().await {
                    let v: Value = serde_json::from_str(frame.as_str()).unwrap();
                    assert_eq!(v["cid"], "same-cid");
                    let id = v["id"].as_u64().unwrap();
                    seen.send(id).await.unwrap();
                    if let Some(old) = first_id {
                        for (target, status) in [(old, 200), (id, if cancel { 400 } else { 200 })] {
                            ws.send(Message::Text(
                                json!({"id":target,"status":status}).to_string().into(),
                            ))
                            .await
                            .unwrap();
                        }
                        break;
                    }
                    first_id = Some(id);
                }
            }
        })
        .await;
        let mut cfg = WsExecutionConfig::new(ws_server.ws_url());
        cfg.auto_reconnect = false;
        let (ws, rx) = WsExecutionTransport::spawn(cfg, TestLiveWsCodec).unwrap();
        let mut gateway = LiveVenueGateway::new(
            VenueId::ARCUS,
            SystemClock,
            DualExecConfig::new(TransportMode::WsOnly),
            Some((ws, rx)),
            Arc::new(MockBackend::new(vec![])),
        )
        .unwrap();
        assert!(gateway.wait_ws_connected(Duration::from_secs(2)).await);
        gateway.ws_outcome_timeout = Duration::from_millis(75);
        let req = sample_req("same-cid", OmsSide::Buy);
        assert_eq!(
            gateway.submit_quote_async(&req).await,
            Err(GatewayError::UncertainTimeout)
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
                .await
                .unwrap(),
            Some(1)
        );
        gateway.ws_outcome_timeout = Duration::from_secs(2);
        if cancel {
            let result = gateway
                .cancel_order_async(req.market_id, "same-cid", None)
                .await;
            assert!(matches!(result, Err(GatewayError::Rejected { .. })));
        } else {
            assert_eq!(
                gateway.submit_quote_async(&req).await.unwrap().order_id,
                "ws-oid-2"
            );
        }
        let evidence = gateway.take_reconciliation_events();
        assert!(evidence.iter().any(|e| matches!(
            e,
            DualExecEvent::WsOutcome {
                id: 1,
                outcome: PostOutcome::Confirmed200 { .. },
                ..
            }
        )));
        assert_eq!(
            gateway
                .latency_histogram()
                .snapshot(PipelineLatencyStage::DecisionToAck)
                .count,
            1
        );
        gateway.shutdown().await;
    }
}

#[tokio::test]
async fn delayed_sent_and_reply_from_old_connection_with_reused_wire_id_remain_reconcilable() {
    let mut gateway = LiveVenueGateway::http_only(
        VenueId::ARCUS,
        SystemClock,
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();
    let old = gateway
        .next_request_tag("same-cid", VenueMarketId(15))
        .unwrap();
    let current = gateway
        .next_request_tag("same-cid", VenueMarketId(15))
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    gateway.event_rx = rx;
    let (decision, _) = gateway.build_initial_trace();
    for (epoch, tag) in [(1, old.clone()), (2, current.clone())] {
        tx.send(DualExecEvent::WsPostSent {
            written_at: std::time::Instant::now(),
            connection_epoch: epoch,
            id: 1,
            client_id: Some(tag.clone()),
            lane: PriorityLane::Lane1Normal,
            trace: [0; 7],
        })
        .await
        .unwrap();
        tx.send(DualExecEvent::WsOutcome {
            reply_at: Some(std::time::Instant::now()),
            connection_epoch: epoch,
            id: 1,
            client_id: Some(tag),
            outcome: PostOutcome::Confirmed200 {
                order_id: Some(format!("epoch-{epoch}")),
                client_id: Some("same-cid".into()),
                status: "ok".into(),
            },
            trace: [0; 7],
        })
        .await
        .unwrap();
    }
    let body = gateway
        .resolve_dispatch_outcome(DualDispatchOutcome::DispatchedWs, &current, decision)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["order_id"],
        "epoch-2"
    );
    let pending = gateway.take_reconciliation_events();
    assert_eq!(pending.len(), 2);
    assert!(
        matches!(&pending[0],DualExecEvent::WsPostSent{connection_epoch:1,id:1,client_id:Some(t),..} if t == &old)
    );
    assert!(
        matches!(&pending[1],DualExecEvent::WsOutcome{connection_epoch:1,id:1,client_id:Some(t),..} if t == &old)
    );
}

#[tokio::test]
async fn hedge_stage_trace_consumes_once_and_feeds_latency_budget_gate() {
    use crate::daily_loss::DailyLossGuard;
    use crate::strategy::basis_core::wp1_shared_fixtures::{
        SharedTickInput, shared_basis_core_config, shared_constraints, to_normalized_books,
    };
    use crate::strategy::basis_core::{
        BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisMarketContext,
        session_regime_at,
    };
    use aleph_domain::{LatencyStage, MonotonicNs};

    let gw = Arc::new(
        LiveVenueGateway::http_only(
            VenueId::LIGHTER_CORE,
            SystemClock,
            Arc::new(MockBackend::new(vec![])),
        )
        .unwrap(),
    );

    // Traces without VenueAck must never populate cached hedge RTT.
    let mut unacked = LatencyTrace::new();
    unacked.set_strategy_decision(MonotonicNs(1_000_000));
    unacked.set_wire_sent(MonotonicNs(2_000_000));
    gw.record_hedge_stage_trace(&unacked);
    assert_eq!(gw.take_last_hedge_rtt_ms(), None);

    // Fallback to DecisionToAck when WireSent is absent, consumed once.
    let mut fallback = LatencyTrace::new();
    fallback.set_strategy_decision(MonotonicNs(10_000_000));
    fallback.set_venue_ack(MonotonicNs(35_000_000));
    gw.record_hedge_stage_trace(&fallback);
    assert_eq!(gw.take_last_hedge_rtt_ms(), Some(25.0));
    assert_eq!(gw.take_last_hedge_rtt_ms(), None);

    // WireToAck takes precedence over DecisionToAck when both exist.
    let mut wired = LatencyTrace::new();
    wired.set_strategy_decision(MonotonicNs(10_000_000));
    wired.set_wire_sent(MonotonicNs(20_000_000));
    wired.set_venue_ack(MonotonicNs(470_000_000));
    gw.record_hedge_stage_trace(&wired);
    assert_eq!(
        wired.stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck),
        Some(450_000_000)
    );
    let rtt_ms = gw.take_last_hedge_rtt_ms();
    assert_eq!(rtt_ms, Some(450.0));
    assert_eq!(gw.take_last_hedge_rtt_ms(), None);

    // Consumed hedge RTT activates BasisCoreEngine latency_budget gate.
    let mut cfg = shared_basis_core_config();
    cfg.latency_budget.enabled = true;
    cfg.latency_budget.target_rtt_ms = 50.0;
    cfg.latency_budget.max_entry_rtt_ms = 200.0;
    let mut engine = BasisCoreEngine::new(cfg, shared_constraints()).unwrap();
    let dl = DailyLossGuard::open(None, 0.05, 500.0, 20261211).unwrap();
    let (p_book, h_book) = to_normalized_books(SharedTickInput {
        now_ms: 10_000,
        primary_source_ms: 10_000,
        primary_receipt_ms: 10_000,
        primary_bid: "100.00",
        primary_bid_sz: "10",
        primary_ask: "100.01",
        primary_ask_sz: "10",
        hedge_source_ms: 10_000,
        hedge_receipt_ms: 10_000,
        hedge_bid: "100.25",
        hedge_bid_sz: "10",
        hedge_ask: "100.26",
        hedge_ask_sz: "10",
    });
    let action = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 10_000,
            primary: &p_book,
            hedge: &h_book,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: session_regime_at(10_000),
        },
        BasisMarketContext {
            hedge_rtt_ms: rtt_ms,
            ..BasisMarketContext::default()
        },
    );
    assert!(matches!(
        action,
        BasisCoreAction::Hold {
            reason: "latency_budget_exceeded"
        }
    ));
}

#[path = "live_gateway/evidence_tests.rs"]
mod evidence_tests;
#[path = "live_gateway/uncertain_receipt_tests.rs"]
mod uncertain_receipt_tests;
