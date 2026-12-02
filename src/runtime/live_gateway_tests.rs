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

    // 3. Uncertain timeout returns (CancelledOrRejected, GatewayError::UncertainTimeout) with 0 leaked lots.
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
    assert_eq!(cancelled_tmo.released_lots, SizeLots::new(15));
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    gw.shutdown().await;
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}
