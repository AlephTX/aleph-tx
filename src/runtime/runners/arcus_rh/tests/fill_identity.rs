use super::super::fills::{
    FillsCursorState, FillsSyncCtx, PollFillsReq, PrivateWsRecoveryState, WsEventCtx,
    apply_arcus_fills, poll_arcus_fills_paginated,
};
use super::super::reconcile::handle_private_ws_event;
use super::super::venues::{ArcusFillSnap, CanaryVenueApi};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use crate::exchanges::arcus::private_ws::{ArcusWsFill, PrivateWsEvent};
use crate::execution::ExecutionJournal;
use crate::order_budget::{ArcusColdStartPacerConfig, ArcusThreePoolBudget};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverEngine, MAX_PENDING_HEDGES, OrderSide,
};
use aleph_domain::{Clock, VirtualClock};
use rust_decimal::Decimal;
use serde_json::{Value, json};

const TS: u64 = 1_700_000_000_000_000;

fn wire_fill(order: &str, trade: &str, market: u16, ts: u64) -> Value {
    json!({"tradeId": trade, "orderId": order, "marketId": market, "side":"BUY",
           "size":"1","price":"100","fee":"0.02","role":"MAKER","createdAt":ts})
}

fn parsed(row: Value) -> ArcusFillSnap {
    ArcusFillSnap::from(serde_json::from_value::<ArcusWsFill>(row).unwrap())
}

struct Fixture {
    engine: ArcusRhTurnoverEngine,
    oms: ArcusMakerOms,
    journal: ExecutionJournal,
    cursor: FillsCursorState,
    clock: VirtualClock,
    dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = super::test_dir("arcus_fill_evidence");
        Self {
            engine: ArcusRhTurnoverEngine::new(Default::default()).unwrap(),
            oms: ArcusMakerOms::new(),
            journal: ExecutionJournal::open_and_check_restart(&dir.join("journal.ndjson")).unwrap(),
            cursor: FillsCursorState {
                last_fill_ts_us: TS - 1,
                ..Default::default()
            },
            clock: VirtualClock::new(TS / 1_000 + 60_000),
            dir,
        }
    }

    fn apply(&mut self, row: ArcusFillSnap) -> anyhow::Result<()> {
        apply_arcus_fills(
            1,
            [row],
            &mut self.engine,
            &mut self.oms,
            &mut self.journal,
            &mut self.cursor,
            &self.clock,
        )
    }
    async fn rest(
        &mut self,
        api: &dyn CanaryVenueApi,
        budget: &mut ArcusThreePoolBudget,
    ) -> anyhow::Result<()> {
        poll_arcus_fills_paginated(
            &mut FillsSyncCtx {
                api,
                ip_bucket: &mut budget.ip_read,
                engine: &mut self.engine,
                oms: &mut self.oms,
                journal: &mut self.journal,
                cursor: &mut self.cursor,
            },
            self.clock.now_unix_ms(),
            PollFillsReq {
                force_poll: true,
                ..Default::default()
            },
            &self.clock,
        )
        .await
        .map(|_| ())
    }

    async fn ws(
        &mut self,
        api: &dyn CanaryVenueApi,
        budget: &mut ArcusThreePoolBudget,
        state: &mut PrivateWsRecoveryState,
        event: PrivateWsEvent,
    ) -> anyhow::Result<()> {
        handle_private_ws_event(
            &mut WsEventCtx {
                api,
                arcus_budget: budget,
                engine: &mut self.engine,
                oms: &mut self.oms,
                journal: &mut self.journal,
                cursor: &mut self.cursor,
                ws_state: state,
            },
            event,
            self.clock.now_unix_ms(),
            2_000_000,
            &self.clock,
        )
        .await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn opaque_identifiers_are_unambiguous_and_optional_evidence_is_checked_exactly() {
    let mut f = Fixture::new();
    let mut first = parsed(wire_fill("order:A", "trade", 1, TS));
    first.fee_usd = None;
    f.apply(first.clone()).unwrap();
    f.oms
        .on_place_submit(crate::strategy::arcus_rh_turnover::MakerPlaceSubmit {
            order_seq: 1,
            side: OrderSide::Buy,
            client_id: "synthetic-client".into(),
            intent_id: "synthetic-client".into(),
            price: 100.0,
            qty: 2.0,
            now_ms: f.clock.now_unix_ms(),
        });
    let mut enriched = first.clone();
    enriched.client_id = Some("synthetic-client".into());
    enriched.fee_usd = Some(Decimal::new(-2, 2));
    f.apply(enriched.clone()).unwrap();
    assert!(f.oms.needs_reconciliation(1));
    assert_eq!(f.oms.get(1).unwrap().applied_fill_qty(), 0.0);
    f.apply(first.clone()).unwrap();
    f.apply(parsed(wire_fill("order", "A:trade", 1, TS + 1)))
        .unwrap();
    assert_eq!(f.cursor.applied.len(), 2);
    assert_eq!(f.engine.metrics().arc_confirmed_pos, 2.0);
    assert_eq!(f.engine.metrics().pending_hedge_count, 2);
    let mut contradictions = vec![enriched.clone(); 7];
    contradictions[0].side = OrderSide::Sell;
    contradictions[1].qty = "1.00000000000000000001".parse().unwrap();
    contradictions[2].price = "100.00000000000000000001".parse().unwrap();
    contradictions[3].created_at_us += 10_000;
    contradictions[4].client_id = Some("other".into());
    contradictions[5].fee_usd = Some(Decimal::new(2, 2));
    contradictions[6].role = "TAKER".into();
    for changed in contradictions {
        let mut case = Fixture::new();
        case.apply(first.clone()).unwrap();
        case.apply(enriched.clone()).unwrap();
        assert!(
            case.apply(changed)
                .unwrap_err()
                .to_string()
                .contains("conflicting observations")
        );
        assert!(case.apply(enriched.clone()).is_err());
        assert_eq!(case.cursor.last_fill_ts_us, TS);
        assert_eq!(case.engine.metrics().passive_fills, 1);
        assert_eq!(case.engine.metrics().pending_hedge_count, 1);
        assert!(case.engine.is_halted());
        // A separate fill can still reduce the actual exposure during shutdown;
        // its timestamp cannot skip the unresolved identity in the next backfill.
        let mut other = parsed(wire_fill("different", "clean", 1, TS + 10_000));
        other.side = OrderSide::Sell;
        assert!(case.apply(other).is_err());
        assert_eq!(case.engine.metrics().arc_confirmed_pos, 0.0);
        assert_eq!(case.cursor.last_fill_ts_us, TS);
    }
}

#[test]
fn clean_retry_of_a_malformed_batch_advances_already_applied_fill_without_rehedging() {
    let mut f = Fixture::new();
    let good = parsed(wire_fill("ord", "good", 1, TS));
    let mut bad = parsed(wire_fill("ord", "bad", 1, TS + 1));
    bad.qty = Decimal::ZERO;
    apply_arcus_fills(
        1,
        [good.clone(), bad],
        &mut f.engine,
        &mut f.oms,
        &mut f.journal,
        &mut f.cursor,
        &f.clock,
    )
    .unwrap_err();
    assert_eq!(f.engine.metrics().passive_fills, 1);
    assert_eq!(f.cursor.last_fill_ts_us, TS - 1);
    f.apply(good).unwrap();
    assert_eq!(f.cursor.last_fill_ts_us, TS);
    assert_eq!(f.engine.metrics().arc_confirmed_pos, 1.0);
    assert_eq!(f.engine.metrics().pending_hedge_count, 1);
}

#[test]
fn queue_exhaustion_after_position_change_is_never_replayed_as_a_success() {
    let mut f = Fixture::new();
    for i in 0..MAX_PENDING_HEDGES {
        f.apply(parsed(wire_fill("order", &i.to_string(), 1, TS + i as u64)))
            .unwrap();
    }
    let last_confirmed = f.cursor.last_fill_ts_us;
    let row = parsed(wire_fill("order", "over-limit", 1, last_confirmed + 1));
    assert!(
        f.apply(row.clone())
            .unwrap_err()
            .to_string()
            .contains("hedge queue full")
    );
    assert!(
        f.apply(row)
            .unwrap_err()
            .to_string()
            .contains("application incomplete")
    );
    assert_eq!(f.cursor.last_fill_ts_us, last_confirmed);
    assert_eq!(f.cursor.applied.len(), MAX_PENDING_HEDGES);
    assert_eq!(
        f.engine.metrics().arc_confirmed_pos,
        (MAX_PENDING_HEDGES + 1) as f64
    );
    assert_eq!(
        usize::try_from(f.engine.metrics().pending_hedge_count).unwrap(),
        MAX_PENDING_HEDGES
    );
}

#[tokio::test]
async fn foreign_and_invalid_ws_fills_preserve_the_rest_backfill_window() {
    let mut f = Fixture::new();
    let foreign = wire_fill("foreign", "later", 99, TS + 500_000_000);
    let mut valid = wire_fill("target", "first", 1, TS);
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_fills: vec![valid.clone(), foreign.clone()],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::with_clock(srv.base_url.clone(), f.clock.clone());
    let mut budget =
        ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
    let mut ws_state = PrivateWsRecoveryState::new(TS - 1);
    for n in 0..2 {
        f.rest(&api, &mut budget).await.unwrap();
        assert_eq!(f.cursor.last_fill_ts_us, TS + n);
        valid["clientId"] = json!("synthetic-client");
        let rows = [foreign.clone(), valid.clone()]
            .into_iter()
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        let event = if n == 0 {
            PrivateWsEvent::FillsSnapshot {
                fills: rows,
                sequence_number: None,
            }
        } else {
            PrivateWsEvent::FillUpdates {
                fills: rows,
                sequence_number: None,
            }
        };
        f.ws(&api, &mut budget, &mut ws_state, event).await.unwrap();
        assert_eq!(f.cursor.last_fill_ts_us, TS + n);
        srv.state
            .lock()
            .await
            .arcus_fills
            .push(wire_fill("target", "second", 1, TS + 1));
    }
    assert!(ws_state.seen_fills_snapshot);
    assert_eq!(f.cursor.applied.len(), 2);
    assert_eq!(f.engine.metrics().arc_confirmed_pos, 2.0);
    let mut conflicting = valid.clone();
    conflicting["price"] = json!("100.00000000000000000001");
    srv.state.lock().await.arcus_fills = vec![
        valid.clone(),
        conflicting,
        wire_fill("target", "independent", 1, TS + 2),
    ];

    let err = f.rest(&api, &mut budget).await.unwrap_err();
    assert!(err.to_string().contains("conflicting"));
    assert_eq!(f.engine.metrics().passive_fills, 3);
    assert_eq!(f.cursor.last_fill_ts_us, TS + 1);
    for corrupt in [
        json!({"price":"0"}),
        json!({"tradeId":""}),
        json!({"createdAt":u64::MAX}),
    ] {
        let mut invalid = wire_fill("target", "invalid", 1, TS + 123);
        invalid
            .as_object_mut()
            .unwrap()
            .extend(corrupt.as_object().unwrap().clone());
        let event = PrivateWsEvent::FillUpdates {
            fills: vec![serde_json::from_value(invalid).unwrap()],
            sequence_number: None,
        };
        f.ws(&api, &mut budget, &mut ws_state, event)
            .await
            .unwrap_err();
        assert_eq!(f.cursor.last_fill_ts_us, TS + 1);
        assert_eq!(f.engine.metrics().passive_fills, 3);
    }
}

#[tokio::test]
async fn wrong_order_detail_and_foreign_history_do_not_prove_order_absence() {
    let order = |id: &str, market: u16| {
        json!({"orderId":id, "marketId": market, "side":"BUY", "status":"FILLED",
           "price":"100","originalSize":"1","remainingSize":"0", "updatedAt":TS})
    };
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_order_lookup: [(
            "target".into(),
            vec![
                (200, order("target", 2)),
                (200, order("other", 1)),
                (200, order("target", 1)),
            ],
        )]
        .into(),
        arcus_order_history: vec![order("target", 2)],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    assert!(api.arcus_order("missing").await.unwrap().is_none());
    assert!(
        api.arcus_order("target")
            .await
            .unwrap_err()
            .to_string()
            .contains("foreign market")
    );
    assert!(
        api.arcus_order("target")
            .await
            .unwrap_err()
            .to_string()
            .contains("different order ID")
    );
    assert_eq!(
        api.arcus_order("target").await.unwrap().unwrap().order_id,
        "target"
    );
    assert!(
        api.arcus_order_history(TS - 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("foreign market")
    );
}
