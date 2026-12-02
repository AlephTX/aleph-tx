use super::tests_core::{dec, fill, test_oms_with_open};
use super::*;
use aleph_domain::{LatencyTrace, RejectEffect};

#[test]
fn fill_identity_mismatch_is_refused_and_hedge_side_follows_order() {
    let cid = "a-0001-000000000090";
    let mut oms = test_oms_with_open(cid, "oid-90", dec(100, 2));

    let mut wrong_side = fill("t-90", Some(cid), Some("oid-90"), dec(10, 2));
    wrong_side.side = OmsSide::Sell;
    assert!(matches!(
        oms.on_fill(wrong_side),
        Err(OmsError::FillIdentityMismatch { .. })
    ));
    let mut wrong_mkt = fill("t-90", Some(cid), Some("oid-90"), dec(10, 2));
    wrong_mkt.market_id = VenueMarketId(99);
    assert!(matches!(
        oms.on_fill(wrong_mkt),
        Err(OmsError::FillIdentityMismatch { .. })
    ));
    let mut wrong_venue = fill("t-90", Some(cid), None, dec(10, 2));
    wrong_venue.venue_id = VenueId::LIGHTER_CORE;
    assert!(matches!(
        oms.on_fill(wrong_venue),
        Err(OmsError::FillIdentityMismatch { .. })
    ));
    assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, Decimal::ZERO);
    assert_eq!(oms.seen_trade_count(), 0);

    let ok = oms
        .on_fill(fill("t-90", Some(cid), Some("oid-90"), dec(10, 2)))
        .unwrap();
    assert_eq!(ok.hedge_demand.unwrap().hedge_side, OmsSide::Sell);
}

#[test]
fn overfill_is_reported_not_silently_clamped() {
    let cid = "a-0001-000000000091";
    let mut oms = test_oms_with_open(cid, "oid-91", dec(100, 2));
    let out = oms
        .on_fill(fill("t-91", Some(cid), Some("oid-91"), dec(130, 2)))
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::Filled));
    assert_eq!(out.overfill_qty, Some(dec(30, 2)));
    assert!(out.reconcile_required);
    assert_eq!(out.hedge_demand.unwrap().qty, dec(130, 2));
    assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(130, 2));
}

#[test]
fn cancel_locally_after_pre_open_request_cancel_releases_reserve_only_without_venue_evidence() {
    let mut oms = UnifiedOms::new();
    for cid in ["a-0001-0000000000a0", "a-0001-0000000000a1"] {
        oms.submit_create(OmsCreateRequest {
            client_id: cid.into(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: dec(10000, 2),
            qty: dec(100, 2),
            trace: LatencyTrace::new(),
        })
        .unwrap();
        oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    }
    let ev = oms.cancel_locally("a-0001-0000000000a0").unwrap();
    assert_eq!(ev.state, Some(OmsOrderState::CancelledLocally));
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

    oms.on_gateway_accepted_202("a-0001-0000000000a1", None)
        .unwrap();
    assert!(oms.cancel_locally("a-0001-0000000000a1").is_err());
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
}

fn modify_to(oms: &mut UnifiedOms, cid: &str, total: Decimal) {
    oms.request_modify(
        OmsOrderIdRef::ClientId(cid),
        dec(9990, 2),
        total,
        None,
        None,
    )
    .unwrap();
}

fn reject(
    oms: &mut UnifiedOms,
    cid: &str,
    request: OmsRejectedRequest,
    effect: RejectEffect,
    reason: &str,
    venue_filled: Option<Decimal>,
) -> OmsEventOutcome {
    oms.on_exchange_rejected(
        OmsOrderIdRef::ClientId(cid),
        request,
        effect,
        reason,
        venue_filled,
    )
    .unwrap()
}

#[test]
fn p0_modify_reject_unknown_keeps_max_old_new_reserved() {
    let cid = "a-0001-000000000101";
    let mut oms = test_oms_with_open(cid, "oid-101", dec(100, 2));
    modify_to(&mut oms, cid, dec(250, 2));
    let out = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Modify,
        RejectEffect::Unknown,
        "ORDER_NOT_FOUND_FOR_MODIFY",
        None,
    );
    assert_eq!(out.state, Some(OmsOrderState::PendingModify));
    assert!(out.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(250, 2));
    let open = oms
        .on_exchange_open(
            OmsOrderIdRef::ClientId(cid),
            None,
            dec(9990, 2),
            dec(250, 2),
        )
        .unwrap();
    assert_eq!(open.state, Some(OmsOrderState::Open));
    assert_eq!(oms.total_reserved_qty(None, None), dec(250, 2));
}

#[test]
fn p0_modify_reject_original_survives_restores_partially_filled_reserve() {
    let cid = "a-0001-000000000102";
    let mut oms = test_oms_with_open(cid, "oid-102", dec(100, 2));
    oms.on_fill(fill("t-102", Some(cid), Some("oid-102"), dec(30, 2)))
        .unwrap();
    modify_to(&mut oms, cid, dec(200, 2));
    assert_eq!(oms.total_reserved_qty(None, None), dec(170, 2));
    let out = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Modify,
        RejectEffect::OriginalSurvives,
        "MODIFY_TPSL_NOT_SUPPORTED",
        None,
    );
    assert_eq!(out.state, Some(OmsOrderState::PartiallyFilled));
    assert_eq!(oms.total_reserved_qty(None, None), dec(70, 2));
    assert_eq!(oms.get_by_client_id(cid).unwrap().original_qty, dec(100, 2));
}

#[test]
fn p0_modify_reject_original_removed_waits_for_fill_coverage() {
    let cid = "a-0001-000000000103";
    let mut oms = test_oms_with_open(cid, "oid-103", dec(100, 2));
    modify_to(&mut oms, cid, dec(150, 2));
    let out = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Modify,
        RejectEffect::OriginalRemoved,
        "MODIFY_SIZE_ALREADY_FILLED",
        Some(dec(40, 2)),
    );
    assert_eq!(out.state, Some(OmsOrderState::Rejected));
    assert!(out.fill_coverage_pending);
    assert_eq!(oms.total_reserved_qty(None, None), dec(40, 2));
    let f = oms
        .on_fill(fill("t-103", Some(cid), Some("oid-103"), dec(40, 2)))
        .unwrap();
    assert!(f.hedge_demand.is_some());
    assert!(!f.fill_coverage_pending);
    assert!(!f.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn p0_modify_superseded_reject_routes_to_pending_cancel() {
    let cid = "a-0001-000000000104";
    let mut oms = test_oms_with_open(cid, "oid-104", dec(100, 2));
    modify_to(&mut oms, cid, dec(180, 2));
    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    let out = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Modify,
        RejectEffect::Unknown,
        "MODIFY_SUPERSEDED_BY_CANCEL",
        None,
    );
    assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(180, 2));
}

#[test]
fn p0_cancel_reject_survives_returns_to_open_and_unknown_keeps_pending_cancel() {
    let cid = "a-0001-000000000105";
    let mut oms = test_oms_with_open(cid, "oid-105", dec(100, 2));
    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    let unknown = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Cancel,
        RejectEffect::Unknown,
        "cancel refused",
        None,
    );
    assert_eq!(unknown.state, Some(OmsOrderState::PendingCancel));
    assert!(unknown.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

    let survives = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Cancel,
        RejectEffect::OriginalSurvives,
        "bad request",
        None,
    );
    assert_eq!(survives.state, Some(OmsOrderState::Open));
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    let stray = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Cancel,
        RejectEffect::OriginalRemoved,
        "stray",
        None,
    );
    assert_eq!(stray.state, Some(OmsOrderState::Open));
    assert!(stray.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
}

#[test]
fn p0_cancel_reject_survives_with_modify_in_flight_returns_to_pending_modify() {
    let cid = "a-0001-000000000106";
    let mut oms = test_oms_with_open(cid, "oid-106", dec(100, 2));
    modify_to(&mut oms, cid, dec(160, 2));
    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    let out = reject(
        &mut oms,
        cid,
        OmsRejectedRequest::Cancel,
        RejectEffect::OriginalSurvives,
        "bad request",
        None,
    );
    assert_eq!(out.state, Some(OmsOrderState::PendingModify));
    assert_eq!(oms.total_reserved_qty(None, None), dec(160, 2));
}

#[test]
fn p0_place_reject_releases_only_when_definitive_and_no_venue_evidence() {
    let mut oms = UnifiedOms::new();
    for cid in ["a-0001-000000000107", "a-0001-000000000108"] {
        oms.submit_create(OmsCreateRequest {
            client_id: cid.into(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: dec(10000, 2),
            qty: dec(100, 2),
            trace: LatencyTrace::new(),
        })
        .unwrap();
    }
    let unknown = reject(
        &mut oms,
        "a-0001-000000000107",
        OmsRejectedRequest::Place,
        RejectEffect::Unknown,
        "?",
        None,
    );
    assert_eq!(unknown.state, Some(OmsOrderState::PendingCreate));
    assert!(unknown.reconcile_required);
    let definitive = reject(
        &mut oms,
        "a-0001-000000000107",
        OmsRejectedRequest::Place,
        RejectEffect::OriginalSurvives,
        "INVALID_SIGNATURE",
        None,
    );
    assert_eq!(definitive.state, Some(OmsOrderState::Rejected));
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    oms.on_exchange_open(
        OmsOrderIdRef::ClientId("a-0001-000000000108"),
        Some("oid-108"),
        dec(10000, 2),
        dec(100, 2),
    )
    .unwrap();
    let contradicted = reject(
        &mut oms,
        "a-0001-000000000108",
        OmsRejectedRequest::Place,
        RejectEffect::OriginalRemoved,
        "late",
        None,
    );
    assert_eq!(contradicted.state, Some(OmsOrderState::Open));
    assert!(contradicted.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
}

#[test]
fn p0_superseded_by_cancel_without_local_cancel_keeps_reserve() {
    let cid = "a-0001-000000000109";
    let mut oms = test_oms_with_open(cid, "oid-109", dec(100, 2));
    modify_to(&mut oms, cid, dec(120, 2));
    let out = oms
        .on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(cid))
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(120, 2));
}

#[test]
fn p0_canceled_with_unapplied_venue_fill_keeps_reserve_until_fill_arrives() {
    let cid = "a-0001-000000000110";
    let mut oms = test_oms_with_open(cid, "oid-110", dec(100, 2));
    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    let out = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(dec(25, 2)))
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::Canceled));
    assert!(out.fill_coverage_pending);
    assert_eq!(out.reserved_qty, dec(25, 2));
    assert_eq!(oms.fill_coverage_pending_count(), 1);
    assert_eq!(oms.active_order_count(), 0);

    let f1 = oms
        .on_fill(fill("t-110-1", Some(cid), Some("oid-110"), dec(10, 2)))
        .unwrap();
    assert_eq!(f1.state, Some(OmsOrderState::Canceled));
    assert_eq!(oms.total_reserved_qty(None, None), dec(15, 2));
    assert!(!f1.reconcile_required);
    let f2 = oms
        .on_fill(fill("t-110-2", Some(cid), Some("oid-110"), dec(15, 2)))
        .unwrap();
    assert!(!f2.fill_coverage_pending);
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    assert_eq!(oms.fill_coverage_pending_count(), 0);
    assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(25, 2));
}

#[test]
fn p0_canceled_with_unknown_fill_keeps_remaining_until_confirm_fill_coverage() {
    let cid = "a-0001-000000000111";
    let mut oms = test_oms_with_open(cid, "oid-111", dec(100, 2));
    oms.on_fill(fill("t-111-1", Some(cid), Some("oid-111"), dec(20, 2)))
        .unwrap();
    let out = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::Canceled));
    assert_eq!(out.reserved_qty, dec(80, 2));
    let dup = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
        .unwrap();
    assert_eq!(dup.reserved_qty, dec(80, 2));
    let conf = oms
        .confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(50, 2))
        .unwrap();
    assert_eq!(conf.reserved_qty, dec(30, 2));
    let stale = oms
        .confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(20, 2))
        .unwrap();
    assert_eq!(stale.reserved_qty, dec(30, 2));
    oms.on_fill(fill("t-111-2", Some(cid), Some("oid-111"), dec(30, 2)))
        .unwrap();
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

    let other = "a-0001-000000000112";
    oms.submit_create(OmsCreateRequest {
        client_id: other.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    assert!(matches!(
        oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(other), Decimal::ZERO),
        Err(OmsError::InvalidTransition { .. })
    ));
}

#[test]
fn p0_canceled_zero_fill_releases_and_tolerance_and_late_fill_flags_reconcile() {
    let cid = "a-0001-000000000113";
    let mut oms = test_oms_with_open(cid, "oid-113", dec(100, 2));
    oms.on_fill(fill("t-113-1", Some(cid), Some("oid-113"), dec(30, 2)))
        .unwrap();
    let venue = dec(30, 2) + Decimal::new(1, 12);
    let out = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(venue))
        .unwrap();
    assert!(!out.fill_coverage_pending);
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    let late = oms
        .on_fill(fill("t-113-2", Some(cid), Some("oid-113"), dec(10, 2)))
        .unwrap();
    assert!(late.hedge_demand.is_some());
    assert!(late.reconcile_required);
    assert_eq!(oms.get_by_client_id(cid).unwrap().filled_qty, dec(40, 2));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    assert!(
        oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), dec(-1, 2))
            .is_err()
    );
}

#[test]
fn p0_reconciled_absent_requires_fill_coverage() {
    let cid = "a-0001-000000000114";
    let mut oms = test_oms_with_open(cid, "oid-114", dec(100, 2));
    let out = oms
        .on_reconciled_absent(OmsOrderIdRef::ClientId(cid), dec(100, 2))
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::Filled));
    assert_eq!(out.reserved_qty, dec(100, 2));
    oms.on_fill(fill("t-114", Some(cid), Some("oid-114"), dec(100, 2)))
        .unwrap();
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn modify_202_receipt_is_accepted_and_keeps_max_reserve() {
    let cid = "a-0001-000000000115";
    let mut oms = test_oms_with_open(cid, "oid-115", dec(100, 2));
    modify_to(&mut oms, cid, dec(140, 2));
    let ack = oms.on_gateway_accepted_202(cid, Some("oid-115")).unwrap();
    assert_eq!(ack.state, Some(OmsOrderState::PendingModify));
    assert_eq!(ack.reserved_qty, dec(140, 2));
    let order = oms.get_by_client_id(cid).unwrap();
    assert!(order.pending_modify.as_ref().unwrap().gateway_ack_seen);
}

#[test]
fn on_exchange_open_on_terminal_order_mutates_nothing() {
    let cid = "a-0001-000000000116";
    let mut oms = UnifiedOms::with_capacities(16, 16);
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.cancel_locally(cid).unwrap();
    let before = oms.get_by_client_id(cid).unwrap().clone();
    assert!(matches!(
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId(cid),
            Some("oid-116"),
            dec(10000, 2),
            dec(100, 2),
        ),
        Err(OmsError::InvalidTransition { .. })
    ));
    assert_eq!(oms.get_by_client_id(cid).unwrap(), &before);
    assert!(oms.get_by_order_id(VenueId::ARCUS, "oid-116").is_none());
    assert!(oms.on_gateway_accepted_202(cid, Some("oid-116")).is_err());
    assert!(oms.get_by_order_id(VenueId::ARCUS, "oid-116").is_none());
}

#[test]
fn retired_orders_are_pruned_and_reserved_total_is_incremental() {
    let mut oms = UnifiedOms::with_capacities(1024, 2);
    let mut ids = Vec::new();
    for i in 0..5 {
        let cid = format!("a-0001-0000000002{i:02}");
        let oid = format!("oid-2{i:02}");
        oms.submit_create(OmsCreateRequest {
            client_id: cid.clone(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: if i % 2 == 0 {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            },
            time_in_force: OmsTimeInForce::Gtt,
            reduce_only: false,
            price: dec(10000, 2),
            qty: dec(100, 2),
            trace: LatencyTrace::new(),
        })
        .unwrap();
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId(&cid),
            Some(&oid),
            dec(10000, 2),
            dec(100, 2),
        )
        .unwrap();
        ids.push((cid, oid));
    }
    assert_eq!(oms.total_reserved_qty(None, None), dec(500, 2));
    assert_eq!(
        oms.total_reserved_qty(None, Some(OmsSide::Sell)),
        dec(200, 2)
    );
    assert_eq!(
        oms.total_reserved_qty(Some(VenueMarketId(16)), None),
        Decimal::ZERO
    );
    assert_eq!(oms.active_order_count(), 5);

    for (cid, _) in &ids {
        oms.on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(Decimal::ZERO))
            .unwrap();
    }
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
    assert_eq!(oms.active_order_count(), 0);
    assert_eq!(oms.retained_order_count(), 2);
    assert!(oms.get_by_client_id(&ids[0].0).is_none());
    assert!(oms.get_by_order_id(VenueId::ARCUS, &ids[0].1).is_none());
    assert!(oms.get_by_client_id(&ids[4].0).is_some());
    let dup = oms
        .on_exchange_canceled(
            OmsOrderIdRef::ClientId(&ids[4].0),
            None,
            Some(Decimal::ZERO),
        )
        .unwrap();
    assert_eq!(dup.state, Some(OmsOrderState::Canceled));
    let orphan = oms
        .on_fill(fill("t-late", None, Some(&ids[0].1), dec(10, 2)))
        .unwrap();
    assert_eq!(orphan.state, None);
    assert!(orphan.hedge_demand.is_some());
}

#[test]
fn terminal_awaiting_coverage_is_not_pruned() {
    let mut oms = UnifiedOms::with_capacities(1024, 0);
    let cid = "a-0001-000000000300";
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Gtt,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_exchange_open(
        OmsOrderIdRef::ClientId(cid),
        Some("oid-300"),
        dec(10000, 2),
        dec(100, 2),
    )
    .unwrap();
    oms.on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, None)
        .unwrap();
    assert_eq!(oms.retained_order_count(), 1);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    oms.confirm_fill_coverage(OmsOrderIdRef::ClientId(cid), Decimal::ZERO)
        .unwrap();
    assert_eq!(oms.retained_order_count(), 0);
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn order_id_bound_to_another_order_is_never_rebound_and_cross_fill_is_refused() {
    let a = "a-0001-00000000000a";
    let b = "a-0001-00000000000b";
    let mut oms = test_oms_with_open(a, "oid-a", dec(100, 2));
    oms.submit_create(OmsCreateRequest {
        client_id: b.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_gateway_accepted_202(b, Some("oid-b")).unwrap();
    let reserved_before = oms.total_reserved_qty(None, None);

    assert!(matches!(
        oms.on_gateway_accepted_202(b, Some("oid-a")),
        Err(OmsError::OrderIdConflict { .. })
    ));
    assert!(matches!(
        oms.on_exchange_open(
            OmsOrderIdRef::ClientId(b),
            Some("oid-a"),
            dec(10000, 2),
            dec(100, 2)
        ),
        Err(OmsError::OrderIdConflict { .. })
    ));
    assert_eq!(
        oms.get_by_order_id(VenueId::ARCUS, "oid-a")
            .unwrap()
            .client_id,
        a
    );

    let cross = fill("t-x", Some(a), Some("oid-b"), dec(40, 2));
    assert!(matches!(
        oms.on_fill(cross.clone()),
        Err(OmsError::OrderIdConflict { .. })
    ));
    assert_eq!(oms.seen_trade_count(), 0);
    assert_eq!(oms.total_reserved_qty(None, None), reserved_before);
    assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, Decimal::ZERO);
    assert_eq!(oms.get_by_client_id(b).unwrap().filled_qty, Decimal::ZERO);
    assert_eq!(
        oms.get_by_order_id(VenueId::ARCUS, "oid-b")
            .unwrap()
            .client_id,
        b
    );

    oms.on_fill(fill("t-b", None, Some("oid-b"), dec(40, 2)))
        .unwrap();
    assert_eq!(oms.get_by_client_id(b).unwrap().filled_qty, dec(40, 2));
    assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, Decimal::ZERO);
    oms.on_fill(fill("t-a", Some(a), Some("oid-a"), dec(30, 2)))
        .unwrap();
    assert_eq!(oms.get_by_client_id(a).unwrap().filled_qty, dec(30, 2));
}
