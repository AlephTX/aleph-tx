use super::super::fills::{FillsCursorState, FillsSyncCtx};
use super::super::reconcile::reconcile_pending_maker_orders;
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{open_pending_cancel_oms, test_dir};
use crate::execution::ExecutionJournal;
use crate::order_budget::IpReadBucketGuard;
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, OrderIdentityLookup,
};
use aleph_domain::SystemClock;
use serde_json::json;

#[tokio::test]
async fn a_matching_client_id_cannot_change_the_bound_venue_order_during_recovery() {
    let cid = "synthetic-maker";
    let mut oms = open_pending_cancel_oms(cid, "original", 1_000);
    assert_eq!(
        oms.lookup_order_identity(Some(cid), Some("unrelated")),
        OrderIdentityLookup::RetiredConflict { by_client_id: 1 }
    );
    assert!(oms.mark_open(Some(cid), Some("unrelated")).is_none());
    assert!(
        oms.on_trade_fill_observed("synthetic-trade", Some(cid), Some("unrelated"), 1.0)
            .is_none()
    );
    assert_eq!(oms.get(1).unwrap().remaining_qty, 1.0);

    let row = |oid: &str| {
        json!({
            "orderId": oid, "clientId": cid, "marketId": 1, "side": "BUY", "status": "CANCELED",
            "price": "100", "originalSize": "1", "remainingSize": "1", "updatedAt": 1_700_000_000_000_000_u64,
        })
    };
    // The first row alone would support release, the second contradicts its identity.
    let srv = spawn_fake_venue(FakeVenueState {
        arcus_order_history: vec![row("original"), row("unrelated")],
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let dir = test_dir("split_order_identity");
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
    let mut cursor = FillsCursorState {
        last_fill_ts_us: 1_700_000_000_000_000,
        ..Default::default()
    };
    let mut budget = IpReadBucketGuard::default();
    let mut ctx = FillsSyncCtx {
        api: &api,
        ip_bucket: &mut budget,
        engine: &mut engine,
        oms: &mut oms,
        journal: &mut journal,
        cursor: &mut cursor,
    };
    reconcile_pending_maker_orders(&mut ctx, false, 10_000, 2_000_000, &SystemClock)
        .await
        .unwrap();
    assert_eq!(
        ctx.oms.get(1).unwrap().order_id.as_deref(),
        Some("original")
    );
    assert_eq!(ctx.oms.get(1).unwrap().unresolved_evidence_rounds, 1);
    let mut partial = row("original");
    partial["remainingSize"] = json!("0");
    for (i, rows) in [
        vec![row("original"), partial.clone()],
        vec![partial, row("original")],
    ]
    .into_iter()
    .enumerate()
    {
        srv.state.lock().await.arcus_order_history = rows;
        reconcile_pending_maker_orders(
            &mut ctx,
            false,
            71_000 + i as u64 * 61_000,
            2_000_000,
            &SystemClock,
        )
        .await
        .unwrap();
        assert!(ctx.oms.get(1).unwrap().terminal_status.is_none());
    }
    srv.state.lock().await.arcus_order_history = vec![row("original"), row("original")];
    reconcile_pending_maker_orders(&mut ctx, false, 193_000, 2_000_000, &SystemClock)
        .await
        .unwrap();
    assert!(ctx.oms.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_malformed_terminal_quantity_keeps_the_cancel_reservation_until_proven() {
    use super::super::arcus_filled_qty;
    use rust_decimal::Decimal;

    for (original, remaining) in [
        (Decimal::ONE, Decimal::TWO),
        (Decimal::ZERO, Decimal::ZERO),
        (Decimal::MAX, -Decimal::ONE),
    ] {
        let mut oms = open_pending_cancel_oms("synthetic-maker", "original", 1_000);
        let total = arcus_filled_qty(original, remaining);
        assert_eq!(total, None);
        assert!(oms.on_venue_terminal(1, "CANCELED", total, 2_000).is_none());
        assert!(oms.fill_total_unknown(1));
        let corrected = arcus_filled_qty(Decimal::ONE, Decimal::ONE);
        assert!(
            oms.on_venue_terminal(1, "CANCELED", corrected, 3_000)
                .is_some()
        );
    }
}

#[test]
fn filled_status_with_a_zero_reported_total_still_requires_the_full_trade() {
    let cid = "synthetic-maker";
    let mut oms = open_pending_cancel_oms(cid, "original", 1_000);
    assert!(
        oms.on_venue_terminal(1, "FILLED", Some(0.0), 2_000)
            .is_none()
    );
    assert!(oms.get(1).unwrap().terminal_status.is_none());
    assert!(oms.needs_reconciliation(1));
    let mut corrected = open_pending_cancel_oms(cid, "original", 1_000);
    assert!(
        corrected
            .on_venue_terminal(1, "FILLED", Some(0.0), 2_000)
            .is_none()
    );
    assert!(
        corrected
            .on_venue_terminal(1, "CANCELED", Some(0.0), 3_000)
            .is_some()
    );
    assert!(
        oms.on_trade_fill_observed("t1", Some(cid), Some("original"), 0.4)
            .is_none()
    );
    assert!(
        oms.on_trade_fill_observed("t2", Some(cid), Some("original"), 0.6)
            .is_some()
    );
}

#[tokio::test]
async fn malformed_private_order_updates_cannot_spend_cancel_budget_or_release_the_slot() {
    use super::super::fills::WsEventCtx;
    use super::super::reconcile::apply_ws_order_update;
    use crate::order_budget::{ArcusColdStartPacerConfig, ArcusThreePoolBudget};

    let cid = "synthetic-maker";
    let srv = spawn_fake_venue(FakeVenueState::default()).await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let dir = test_dir("malformed_private_order");
    let mut ctx = WsEventCtx {
        api: &api,
        arcus_budget: &mut ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default())
            .unwrap(),
        engine: &mut ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap(),
        oms: &mut open_pending_cancel_oms(cid, "original", 1_000),
        journal: &mut ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap(),
        cursor: &mut FillsCursorState::default(),
        ws_state: &mut Default::default(),
    };
    let order = |oid: &str, status: &str, remaining: &str| {
        serde_json::from_value(json!({
            "orderId": oid, "clientId": cid, "marketId": 1, "side": "BUY",
            "status": status, "price": "100", "originalSize": "1", "remainingSize": remaining
        }))
        .unwrap()
    };
    for update in [
        order("original", "OPEN", "2"),
        order("", "PARTIALLY_FILLED", "0.5"),
        order("original", "OPEN", "0"),
        order("original", "PARTIALLY_FILLED", "1"),
        order(" ", "CANCELED", "1"),
    ] {
        apply_ws_order_update(&mut ctx, &update, 2_000, false, &SystemClock)
            .await
            .unwrap();
        assert_eq!(ctx.arcus_budget.cancel_pool().used, 0);
        assert!(ctx.oms.needs_reconciliation(1));
        assert_eq!(
            ctx.oms.get(1).unwrap().order_id.as_deref(),
            Some("original")
        );
    }
    apply_ws_order_update(
        &mut ctx,
        &order("original", "OPEN", "1"),
        3_000,
        false,
        &SystemClock,
    )
    .await
    .unwrap();
    assert_eq!(ctx.arcus_budget.cancel_pool().used, 1);
    std::fs::remove_dir_all(dir).unwrap();
}
