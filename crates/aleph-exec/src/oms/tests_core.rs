use super::*;
use aleph_domain::{LatencyTrace, RejectEffect};

pub(super) fn dec(v: i64, scale: u32) -> Decimal {
    Decimal::new(v, scale)
}

pub(super) fn test_oms_with_open(cid: &str, oid: &str, qty: Decimal) -> UnifiedOms {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty,
        trace: LatencyTrace::new(),
    })
    .unwrap();
    let ack = oms.on_gateway_accepted_202(cid, Some(oid)).unwrap();
    assert_eq!(ack.state, Some(OmsOrderState::GatewayAccepted202));
    let open = oms
        .on_exchange_open(OmsOrderIdRef::ClientId(cid), Some(oid), dec(10000, 2), qty)
        .unwrap();
    assert_eq!(open.state, Some(OmsOrderState::Open));
    oms
}

pub(super) fn fill(trade_id: &str, cid: Option<&str>, oid: Option<&str>, qty: Decimal) -> OmsFill {
    OmsFill {
        trade_id: trade_id.into(),
        order_id: oid.map(str::to_owned),
        client_id: cid.map(str::to_owned),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        fill_qty: qty,
        fill_price: dec(10000, 2),
        fee: Decimal::ZERO,
        timestamp_ns: 1,
    }
}

#[test]
fn pending_create_local_cancel_releases_reserve_and_202_forbids_modify() {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000001".into(),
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
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

    assert!(matches!(
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000001"),
            dec(10001, 2),
            dec(100, 2),
            Some(dec(9999, 2)),
            Some(dec(10005, 2)),
        ),
        Err(OmsError::ModifyForbiddenInState(
            OmsOrderState::PendingCreate
        ))
    ));

    let evicted = oms.cancel_locally("a-0001-000000000001").unwrap();
    assert_eq!(evicted.state, Some(OmsOrderState::CancelledLocally));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000002".into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(200, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_gateway_accepted_202("a-0001-000000000002", Some("oid-2"))
        .unwrap();
    assert!(matches!(
        oms.request_modify(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-2"),
            dec(10001, 2),
            dec(200, 2),
            Some(dec(9999, 2)),
            Some(dec(10005, 2)),
        ),
        Err(OmsError::ModifyForbiddenInState(
            OmsOrderState::GatewayAccepted202
        ))
    ));
    assert!(oms.cancel_locally("a-0001-000000000002").is_err());
}

#[test]
fn post_202_cancel_order_not_found_stays_pending_until_open_and_triggers_recancel() {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000010".into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10000, 2),
        qty: dec(150, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_gateway_accepted_202("a-0001-000000000010", Some("oid-10"))
        .unwrap();

    let pc = oms
        .request_cancel(OmsOrderIdRef::ClientId("a-0001-000000000010"))
        .unwrap();
    assert_eq!(pc.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

    let onf = oms
        .on_cancel_order_not_found(OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"))
        .unwrap();
    assert_eq!(onf.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));
    assert!(!onf.recancel_required);

    let open = oms
        .on_exchange_open(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"),
            None,
            dec(10000, 2),
            dec(150, 2),
        )
        .unwrap();
    assert_eq!(open.state, Some(OmsOrderState::PendingCancel));
    assert!(open.recancel_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

    let done = oms
        .on_exchange_canceled(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-10"),
            None,
            Some(Decimal::ZERO),
        )
        .unwrap();
    assert_eq!(done.state, Some(OmsOrderState::Canceled));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn modify_sync_400_keeps_open_async_reject_removes_original() {
    let mut oms = test_oms_with_open("a-0001-000000000020", "oid-20", dec(100, 2));
    let pm = oms
        .request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000020"),
            dec(10002, 2),
            dec(200, 2),
            Some(dec(9999, 2)),
            Some(dec(10005, 2)),
        )
        .unwrap();
    assert_eq!(pm.state, Some(OmsOrderState::PendingModify));
    assert_eq!(oms.total_reserved_qty(None, None), dec(200, 2));

    let mc = oms
        .on_exchange_canceled(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
            Some("MODIFY_CANCELED"),
            None,
        )
        .unwrap();
    assert_eq!(mc.state, Some(OmsOrderState::PendingModify));
    assert_eq!(oms.total_reserved_qty(None, None), dec(200, 2));

    let rev = oms
        .on_exchange_rejected(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
            OmsRejectedRequest::Modify,
            RejectEffect::OriginalSurvives,
            "bad tick",
            None,
        )
        .unwrap();
    assert_eq!(rev.state, Some(OmsOrderState::Open));
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));
    assert_eq!(
        oms.get_by_order_id(VenueId::ARCUS, "oid-20").unwrap().price,
        dec(10000, 2)
    );

    oms.request_modify(
        OmsOrderIdRef::ClientId("a-0001-000000000020"),
        dec(10003, 2),
        dec(150, 2),
        Some(dec(9999, 2)),
        Some(dec(10005, 2)),
    )
    .unwrap();
    let async_rej = oms
        .on_exchange_rejected(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-20"),
            OmsRejectedRequest::Modify,
            RejectEffect::OriginalRemoved,
            "POST_ONLY_WOULD_CROSS",
            Some(Decimal::ZERO),
        )
        .unwrap();
    assert_eq!(async_rej.state, Some(OmsOrderState::Rejected));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);

    let mut oms2 = test_oms_with_open("a-0001-000000000021", "oid-21", dec(100, 2));
    oms2.request_modify(
        OmsOrderIdRef::ClientId("a-0001-000000000021"),
        dec(10002, 2),
        dec(150, 2),
        Some(dec(9999, 2)),
        Some(dec(10005, 2)),
    )
    .unwrap();
    let sup = oms2
        .on_exchange_canceled(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-21"),
            Some("MODIFY_SUPERSEDED_BY_CANCEL"),
            None,
        )
        .unwrap();
    assert_eq!(sup.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms2.total_reserved_qty(None, None), dec(150, 2));
    let done = oms2
        .on_exchange_canceled(
            OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-21"),
            None,
            Some(Decimal::ZERO),
        )
        .unwrap();
    assert_eq!(done.state, Some(OmsOrderState::Canceled));
    assert_eq!(oms2.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn crossing_or_underfilled_modify_rejected_locally_and_fills_have_priority_and_dedup() {
    let mut oms = test_oms_with_open("a-0001-000000000030", "oid-30", dec(100, 2));

    assert!(matches!(
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000030"),
            dec(10005, 2),
            dec(100, 2),
            Some(dec(10000, 2)),
            Some(dec(10005, 2)),
        ),
        Err(OmsError::AloModifyWouldCross { .. })
    ));

    oms.request_cancel(OmsOrderIdRef::OrderId(VenueId::ARCUS, "oid-30"))
        .unwrap();
    let f1 = oms
        .on_fill(fill("t-1", None, Some("oid-30"), dec(40, 2)))
        .unwrap();
    assert!(!f1.duplicate_fill);
    assert_eq!(f1.hedge_demand.as_ref().unwrap().qty, dec(40, 2));
    assert_eq!(f1.hedge_demand.as_ref().unwrap().hedge_side, OmsSide::Sell);
    assert_eq!(f1.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(60, 2));

    let dup = oms
        .on_fill(fill("t-1", None, Some("oid-30"), dec(40, 2)))
        .unwrap();
    assert!(dup.duplicate_fill);
    assert!(dup.hedge_demand.is_none());

    let f2 = oms
        .on_fill(fill(
            "t-2",
            Some("a-0001-000000000030"),
            Some("oid-30"),
            dec(60, 2),
        ))
        .unwrap();
    assert_eq!(f2.state, Some(OmsOrderState::Filled));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn fill_during_pending_create_and_pending_modify_is_never_dropped() {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000040".into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Sell,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(10010, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    let f = oms
        .on_fill(OmsFill {
            trade_id: "t-pc-1".into(),
            order_id: Some("oid-40".into()),
            client_id: Some("a-0001-000000000040".into()),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(15),
            side: OmsSide::Sell,
            fill_qty: dec(30, 2),
            fill_price: dec(10010, 2),
            fee: Decimal::ZERO,
            timestamp_ns: 10,
        })
        .unwrap();
    assert_eq!(f.state, Some(OmsOrderState::PartiallyFilled));
    assert_eq!(f.hedge_demand.unwrap().hedge_side, OmsSide::Buy);

    assert!(matches!(
        oms.request_modify(
            OmsOrderIdRef::ClientId("a-0001-000000000040"),
            dec(10012, 2),
            dec(30, 2),
            Some(dec(10000, 2)),
            Some(dec(10015, 2)),
        ),
        Err(OmsError::ModifyQtyAlreadyFilled { .. })
    ));
}

#[test]
fn pending_modify_then_cancel_keeps_pending_cancel_reserve_on_modify_canceled() {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000050".into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(9990, 2),
        qty: dec(100, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_exchange_open(
        OmsOrderIdRef::ClientId("a-0001-000000000050"),
        Some("oid-50"),
        dec(9990, 2),
        dec(100, 2),
    )
    .unwrap();
    oms.request_modify(
        OmsOrderIdRef::ClientId("a-0001-000000000050"),
        dec(9995, 2),
        dec(150, 2),
        None,
        None,
    )
    .unwrap();
    oms.request_cancel(OmsOrderIdRef::ClientId("a-0001-000000000050"))
        .unwrap();

    let mod_cancel = oms
        .on_exchange_canceled(
            OmsOrderIdRef::ClientId("a-0001-000000000050"),
            Some("MODIFY_CANCELED"),
            None,
        )
        .unwrap();
    assert_eq!(mod_cancel.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(mod_cancel.reserved_qty, dec(150, 2));
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

    let sup = oms
        .on_exchange_canceled(
            OmsOrderIdRef::ClientId("a-0001-000000000050"),
            Some("MODIFY_SUPERSEDED_BY_CANCEL"),
            None,
        )
        .unwrap();
    assert_eq!(sup.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));
    let done = oms
        .on_exchange_canceled(
            OmsOrderIdRef::ClientId("a-0001-000000000050"),
            None,
            Some(Decimal::ZERO),
        )
        .unwrap();
    assert_eq!(done.state, Some(OmsOrderState::Canceled));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn pending_modify_ignores_stale_pre_modify_open_until_modify_confirmed() {
    let mut oms = UnifiedOms::new();
    oms.submit_create(OmsCreateRequest {
        client_id: "a-0001-000000000060".into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: dec(9990, 2),
        qty: dec(200, 2),
        trace: LatencyTrace::new(),
    })
    .unwrap();
    oms.on_exchange_open(
        OmsOrderIdRef::ClientId("a-0001-000000000060"),
        Some("oid-60"),
        dec(9990, 2),
        dec(200, 2),
    )
    .unwrap();
    oms.request_modify(
        OmsOrderIdRef::ClientId("a-0001-000000000060"),
        dec(9995, 2),
        dec(100, 2),
        None,
        None,
    )
    .unwrap();

    let stale = oms
        .on_exchange_open(
            OmsOrderIdRef::ClientId("a-0001-000000000060"),
            Some("oid-60"),
            dec(9990, 2),
            dec(200, 2),
        )
        .unwrap();
    assert_eq!(stale.state, Some(OmsOrderState::PendingModify));
    assert_eq!(stale.reserved_qty, dec(200, 2));

    let fresh = oms
        .on_exchange_open(
            OmsOrderIdRef::ClientId("a-0001-000000000060"),
            Some("oid-60"),
            dec(9995, 2),
            dec(100, 2),
        )
        .unwrap();
    assert_eq!(fresh.state, Some(OmsOrderState::Open));
    assert_eq!(fresh.reserved_qty, dec(100, 2));
}

#[test]
fn pending_cancel_with_pending_modify_fill_keeps_max_old_new_remaining() {
    let cid = "a-0001-000000000070";
    let mut oms = test_oms_with_open(cid, "oid-70", dec(100, 2));
    oms.request_modify(
        OmsOrderIdRef::ClientId(cid),
        dec(9990, 2),
        dec(150, 2),
        None,
        None,
    )
    .unwrap();
    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    assert_eq!(oms.total_reserved_qty(None, None), dec(150, 2));

    let f = oms
        .on_fill(fill("t-70-1", Some(cid), Some("oid-70"), dec(20, 2)))
        .unwrap();
    assert_eq!(f.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(f.reserved_qty, dec(130, 2));
    assert_eq!(oms.total_reserved_qty(None, None), dec(130, 2));

    let f2 = oms
        .on_fill(fill("t-70-2", Some(cid), Some("oid-70"), dec(80, 2)))
        .unwrap();
    assert_eq!(f2.state, Some(OmsOrderState::PendingCancel));
    assert_eq!(f2.reserved_qty, dec(50, 2));
    assert!(f2.overfill_qty.is_none());

    let f3 = oms
        .on_fill(fill("t-70-3", Some(cid), Some("oid-70"), dec(50, 2)))
        .unwrap();
    assert_eq!(f3.state, Some(OmsOrderState::Filled));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn stray_modify_canceled_is_never_terminal_outside_pending_modify() {
    let cid = "a-0001-000000000071";
    let mut oms = test_oms_with_open(cid, "oid-71", dec(100, 2));
    let out = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), Some("MODIFY_CANCELED"), None)
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::Open));
    assert!(out.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

    oms.request_cancel(OmsOrderIdRef::ClientId(cid)).unwrap();
    let out = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), Some("MODIFY_CANCELED"), None)
        .unwrap();
    assert_eq!(out.state, Some(OmsOrderState::PendingCancel));
    assert!(out.reconcile_required);
    assert_eq!(oms.total_reserved_qty(None, None), dec(100, 2));

    let done = oms
        .on_exchange_canceled(OmsOrderIdRef::ClientId(cid), None, Some(Decimal::ZERO))
        .unwrap();
    assert_eq!(done.state, Some(OmsOrderState::Canceled));
    assert_eq!(oms.total_reserved_qty(None, None), Decimal::ZERO);
}

#[test]
fn same_trade_id_on_other_venue_or_market_is_a_distinct_fill() {
    let mut oms = UnifiedOms::new();
    for (cid, venue) in [
        ("a-0001-000000000080", VenueId::ARCUS),
        ("h-0001-000000000080", VenueId::HYPERLIQUID),
    ] {
        oms.submit_create(OmsCreateRequest {
            client_id: cid.into(),
            venue_id: venue,
            market_id: VenueMarketId(15),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Gtt,
            reduce_only: false,
            price: dec(10000, 2),
            qty: dec(100, 2),
            trace: LatencyTrace::new(),
        })
        .unwrap();
        oms.on_gateway_accepted_202(cid, Some("42")).unwrap();
    }
    assert_eq!(
        oms.get_by_order_id(VenueId::ARCUS, "42").unwrap().client_id,
        "a-0001-000000000080"
    );
    assert_eq!(
        oms.get_by_order_id(VenueId::HYPERLIQUID, "42")
            .unwrap()
            .client_id,
        "h-0001-000000000080"
    );

    let a = oms
        .on_fill(fill("777", None, Some("42"), dec(10, 2)))
        .unwrap();
    assert!(!a.duplicate_fill);
    assert_eq!(a.client_id.as_deref(), Some("a-0001-000000000080"));

    let mut hl = fill("777", None, Some("42"), dec(10, 2));
    hl.venue_id = VenueId::HYPERLIQUID;
    let h = oms.on_fill(hl).unwrap();
    assert!(!h.duplicate_fill);
    assert_eq!(h.client_id.as_deref(), Some("h-0001-000000000080"));
    assert!(h.hedge_demand.is_some());

    let mut other_mkt = fill("777", None, None, dec(10, 2));
    other_mkt.market_id = VenueMarketId(16);
    assert!(!oms.on_fill(other_mkt).unwrap().duplicate_fill);

    assert!(
        oms.on_fill(fill("777", None, Some("42"), dec(10, 2)))
            .unwrap()
            .duplicate_fill
    );
    assert_eq!(oms.seen_trade_count(), 3);
}

#[test]
fn trade_dedup_window_is_bounded_fifo() {
    let mut oms = UnifiedOms::with_trade_dedup_capacity(2);
    for t in ["t-1", "t-2", "t-3"] {
        assert!(
            !oms.on_fill(fill(t, None, None, dec(1, 2)))
                .unwrap()
                .duplicate_fill
        );
    }
    assert_eq!(oms.seen_trade_count(), 2);
    assert!(
        oms.on_fill(fill("t-3", None, None, dec(1, 2)))
            .unwrap()
            .duplicate_fill
    );
    assert!(
        !oms.on_fill(fill("t-1", None, None, dec(1, 2)))
            .unwrap()
            .duplicate_fill
    );
}
