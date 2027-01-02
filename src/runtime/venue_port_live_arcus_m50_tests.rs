use super::super::passive_ws::{ArcusPassiveWsLedger, PassiveOrderQuery, PassiveTerminalOutcome};
use crate::exchanges::arcus::arcus_terminal_reason_matches_intent;
use crate::exchanges::arcus::private_ws::{
    ArcusTimeInForce, ArcusWsFill, ArcusWsOrder, PrivateOrderSide, PrivateWsEvent,
};
use crate::runtime::venue_port::{OrderTimeInForce, VenueOrderReq, VenueOrderStatus};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::time::Instant;

const TEST_ADDR: &str = "0x1111111111111111111111111111111111111111";

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn primed_ledger(t0: Instant) -> ArcusPassiveWsLedger {
    let mut ledger = ArcusPassiveWsLedger::new(TEST_ADDR, 1);
    ledger.on_event(
        PrivateWsEvent::Connected {
            connection_epoch: 1,
        },
        1_000,
        t0,
    );
    ledger.on_event(
        PrivateWsEvent::OrdersSnapshot {
            open_orders: vec![],
            recent_closed_orders: vec![],
            sequence_number: Some(1),
        },
        1_001,
        t0,
    );
    ledger.on_event(
        PrivateWsEvent::FillsSnapshot {
            fills: vec![],
            sequence_number: None,
        },
        1_002,
        t0,
    );
    assert!(ledger.is_continuous());
    ledger
}

#[test]
fn m50_arcus_terminal_reason_classifier_matrix() {
    for ok in [
        "IOC_CANCELED",
        "SELF_TRADE",
        "SELF_TRADE_PREVENTION",
        "UNDERCOLLATERALIZED",
        "INSUFFICIENT_MARGIN",
        "COULD_NOT_FILL",
        "INSUFFICIENT_LIQUIDITY",
        "FOK_FAILED",
        "MIN_NOTIONAL",
        "MAX_POSITION_EXCEEDED",
        "POSITION_SIZE_CAP_EXCEEDED",
        "OPEN_INTEREST_CAP_EXCEEDED",
        "OPEN_ORDER_CAP_EXCEEDED",
        "TOO_MANY_CLIENT_IDS",
        "PRICE_BAND",
        "FILL_WILL_EXCEED_TRADING_BOUND",
        "PRICE_WILL_EXCEED_MAXIMUM_OUTSIDE_RTH_TRADING_BOUND",
        "ORDER_WILL_TAKE_LIQUIDITY_DURING_MARKET_HALT",
        "MARKET_POST_ONLY",
        "MARKET_HALTED",
        "EXPIRED",
    ] {
        assert!(
            arcus_terminal_reason_matches_intent(
                "CANCELED",
                Some(ok),
                Some(true),
                Some(false),
                Some(false),
            ),
            "IOC CANCELED should accept {ok}"
        );
        assert!(
            arcus_terminal_reason_matches_intent(
                "REJECTED",
                Some(ok),
                Some(true),
                Some(false),
                Some(false),
            ),
            "IOC REJECTED should accept {ok}"
        );
    }
    assert!(!arcus_terminal_reason_matches_intent(
        "CANCELED",
        Some("POST_ONLY_WOULD_CROSS"),
        Some(true),
        Some(false),
        Some(false),
    ));
    assert!(arcus_terminal_reason_matches_intent(
        "CANCELED",
        Some("POST_ONLY_WOULD_CROSS"),
        Some(false),
        Some(true),
        Some(false),
    ));
    assert!(!arcus_terminal_reason_matches_intent(
        "CANCELED",
        Some("IOC_CANCELED"),
        Some(false),
        Some(true),
        Some(false),
    ));
    assert!(arcus_terminal_reason_matches_intent(
        "REJECTED",
        Some("REDUCE_ONLY_WOULD_INCREASE"),
        Some(true),
        Some(false),
        Some(true),
    ));
    assert!(!arcus_terminal_reason_matches_intent(
        "REJECTED",
        Some("REDUCE_ONLY_WOULD_INCREASE"),
        Some(true),
        Some(false),
        Some(false),
    ));
    // Carbon P0-1: Routine USER_CANCELED & SCHEDULED_CANCEL accepted ONLY for CANCELED non-IOC.
    for cancel_ok in ["USER_CANCELED", "SCHEDULED_CANCEL"] {
        assert!(arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(cancel_ok),
            Some(false),
            Some(true),
            Some(true),
        ));
        assert!(arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(cancel_ok),
            None,
            None,
            None,
        ));
        assert!(!arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(cancel_ok),
            Some(true),
            Some(false),
            Some(false),
        ));
        assert!(!arcus_terminal_reason_matches_intent(
            "REJECTED",
            Some(cancel_ok),
            Some(false),
            Some(true),
            Some(false),
        ));
    }
    // Official Arcus OpenAPI CancelReason values for IOC cancellations.
    for ioc_cancel_ok in ["IOC_UNFILLED", "IOC_PARTIALLY_FILLED"] {
        assert!(arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(ioc_cancel_ok),
            Some(true),
            Some(false),
            Some(false),
        ));
        assert!(arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(ioc_cancel_ok),
            None,
            None,
            None,
        ));
        assert!(!arcus_terminal_reason_matches_intent(
            "CANCELED",
            Some(ioc_cancel_ok),
            Some(false),
            Some(true),
            Some(false),
        ));
        assert!(!arcus_terminal_reason_matches_intent(
            "REJECTED",
            Some(ioc_cancel_ok),
            Some(true),
            Some(false),
            Some(false),
        ));
    }
    for bad in [
        "MODIFY_CANCELED",
        "MODIFY_ZERO_SIZE",
        "MODIFY_CHANGED_IMMUTABLE_FIELD",
        "MODIFY_SIZE_ALREADY_FILLED",
        "ORDER_NOT_FOUND",
        "ORDER_NOT_FOUND_FOR_MODIFY",
        "AMEND_REJECTED",
        "DUPLICATE_CLIENT_ID",
        "ORDER_NOT_FOUND_FOR_CANCEL",
        "POSITION_TPSL_ALREADY_EXISTS",
        "future_reason",
        "",
    ] {
        assert!(
            !arcus_terminal_reason_matches_intent(
                "CANCELED",
                Some(bad),
                Some(true),
                Some(false),
                Some(true),
            ),
            "must reject {bad}"
        );
        assert!(
            !arcus_terminal_reason_matches_intent(
                "REJECTED",
                Some(bad),
                Some(false),
                Some(true),
                Some(true),
            ),
            "must reject {bad}"
        );
    }
}

#[test]
fn m50_passive_ws_ledger_accepts_ioc_cancelled_and_rejects_modify_or_mismatched_reasons() {
    let t0 = Instant::now();
    let req = VenueOrderReq {
        client_order_id: "cid-ioc-1".to_owned(),
        is_buy: true,
        qty: dec("0.072"),
        limit_price: dec("345.00"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let mk_ord = |cancel_reason: Option<&str>, rejection_reason: Option<&str>| ArcusWsOrder {
        order_id: "008f86329e2a4973".to_owned(),
        client_id: Some("cid-ioc-1".to_owned()),
        market_id: 33,
        market_display_name: Some("WDC-USD".to_owned()),
        side: PrivateOrderSide::Buy,
        status: "CANCELED".to_owned(),
        time_in_force: Some(ArcusTimeInForce::Ioc),
        price: dec("345.00"),
        original_size: dec("0.072"),
        remaining_size: dec("0.072"),
        reduce_only: Some(false),
        good_til_time: None,
        cancel_reason: cancel_reason.map(str::to_owned),
        rejection_reason: rejection_reason.map(str::to_owned),
        sequence_number: Some(2),
        // Exact incident clock skew pattern: createdAt > updatedAt by +3,764 us.
        created_at: Some(1_767_302_411_003_764),
        updated_at: Some(1_767_302_411_000_000),
    };
    let q = PassiveOrderQuery {
        req: &req,
        expected_order_id: Some("008f86329e2a4973"),
        market_id: 33,
        qty: req.qty,
        price: req.limit_price,
        submitted_at: t0,
        require_complete_fills: false,
    };

    // Valid IOC_CANCELED with createdAt > updatedAt resolves cleanly as Rejected (0 fill).
    let mut ok_ledger = primed_ledger(t0);
    assert!(ok_ledger.record_submission(33, &req, t0));
    ok_ledger.on_event(
        PrivateWsEvent::OrderUpdates {
            orders: vec![mk_ord(Some("IOC_CANCELED"), None)],
            sequence_number: Some(2),
        },
        1_010,
        t0,
    );
    match ok_ledger.lookup_order(TEST_ADDR, 1, q) {
        PassiveTerminalOutcome::Terminal(w) => {
            assert_eq!(w.result.status, VenueOrderStatus::Rejected);
            assert_eq!(w.result.filled_qty, Decimal::ZERO);
        }
        other => panic!("valid IOC_CANCELED must resolve cleanly, got {other:?}"),
    }

    // Mismatched POST_ONLY_WOULD_CROSS on IOC or MODIFY_CANCELED must fail closed!
    for (cr, rr) in [
        (Some("POST_ONLY_WOULD_CROSS"), None),
        (Some("MODIFY_CANCELED"), None),
        (None, Some("POST_ONLY_WOULD_CROSS")),
    ] {
        let mut bad_ledger = primed_ledger(t0);
        assert!(bad_ledger.record_submission(33, &req, t0));
        bad_ledger.on_event(
            PrivateWsEvent::OrderUpdates {
                orders: vec![mk_ord(cr, rr)],
                sequence_number: Some(2),
            },
            1_010,
            t0,
        );
        assert_eq!(
            bad_ledger.lookup_order(TEST_ADDR, 1, q),
            PassiveTerminalOutcome::Discontinuous("arcus_order_lineage_conflict"),
            "must fail closed for cancel_reason={cr:?} rejection_reason={rr:?}"
        );
    }
}

#[test]
fn m50_evidence_enforces_position_effect_side_consistency_on_open_orders() {
    let t0 = Instant::now();
    let req = VenueOrderReq {
        client_order_id: "cid-buy-open".to_owned(),
        is_buy: true,
        qty: dec("0.10"),
        limit_price: dec("100.00"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let q = PassiveOrderQuery {
        req: &req,
        expected_order_id: Some("oid-buy-1"),
        market_id: 33,
        qty: req.qty,
        price: req.limit_price,
        submitted_at: t0,
        require_complete_fills: true,
    };
    let run_with_pe = |pe: &str| {
        let mut ledger = primed_ledger(t0);
        assert!(ledger.record_submission(33, &req, t0));
        ledger.on_event(
            PrivateWsEvent::OrderUpdates {
                orders: vec![ArcusWsOrder {
                    order_id: "oid-buy-1".to_owned(),
                    client_id: Some("cid-buy-open".to_owned()),
                    market_id: 33,
                    market_display_name: Some("WDC-USD".to_owned()),
                    side: PrivateOrderSide::Buy,
                    status: "FILLED".to_owned(),
                    time_in_force: Some(ArcusTimeInForce::Ioc),
                    price: dec("100.00"),
                    original_size: dec("0.10"),
                    remaining_size: Decimal::ZERO,
                    reduce_only: Some(false),
                    good_til_time: None,
                    cancel_reason: None,
                    rejection_reason: None,
                    sequence_number: Some(2),
                    created_at: Some(1_700_000_000_000),
                    updated_at: Some(1_700_000_000_010),
                }],
                sequence_number: Some(2),
            },
            1_010,
            t0,
        );
        ledger.on_event(
            PrivateWsEvent::FillUpdates {
                fills: vec![ArcusWsFill {
                    trade_id: "t1".to_owned(),
                    order_id: "oid-buy-1".to_owned(),
                    market_id: 33,
                    market_display_name: Some("WDC-USD".to_owned()),
                    client_id: Some("cid-buy-open".to_owned()),
                    side: PrivateOrderSide::Buy,
                    original_size: Some(dec("0.10")),
                    size: dec("0.10"),
                    price: dec("100.00"),
                    fee: dec("0.01"),
                    closed_pnl: None,
                    role: "TAKER".to_owned(),
                    remaining_size: Some(Decimal::ZERO),
                    position_effect: Some(pe.to_owned()),
                    created_at: 1_700_000_000_005,
                    sequence_number: Some(3),
                    liquidation: None,
                }],
                sequence_number: Some(3),
            },
            1_015,
            t0,
        );
        ledger.lookup_order(TEST_ADDR, 1, q)
    };
    for ok_pe in ["OPEN_LONG", "ADD_LONG", "CLOSE_SHORT", "FLIP_SHORT_TO_LONG"] {
        assert!(
            matches!(run_with_pe(ok_pe), PassiveTerminalOutcome::Terminal(_)),
            "Buy must accept {ok_pe}"
        );
    }
    // Carbon P2-1: reject opposite-side, empty, and unknown position_effect even when reduce_only=false.
    for bad_pe in [
        "OPEN_SHORT",
        "ADD_SHORT",
        "CLOSE_LONG",
        "FLIP_LONG_TO_SHORT",
        "",
        "UNKNOWN_EFFECT",
    ] {
        assert_eq!(
            run_with_pe(bad_pe),
            PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_fills_tainted"),
            "Buy must reject invalid {bad_pe:?}"
        );
    }
}

#[test]
fn m50_1_mainnet_arcus_trading_bound_reject_and_add_short_reduce_only_guard() {
    let t0 = Instant::now();
    // Mainnet replay 1: reduce-only IOC BUY rejected with FILL_WILL_EXCEED_TRADING_BOUND.
    let ro_req = VenueOrderReq {
        client_order_id: "cid-bound-1".to_owned(),
        is_buy: true,
        qty: dec("0.038"),
        limit_price: dec("403.57"),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    let mut ledger = primed_ledger(t0);
    assert!(ledger.record_submission(29, &ro_req, t0));
    ledger.on_event(
        PrivateWsEvent::OrderUpdates {
            orders: vec![ArcusWsOrder {
                order_id: "c03970b123334016".to_owned(),
                client_id: Some("cid-bound-1".to_owned()),
                market_id: 29,
                market_display_name: Some("SNDK-USD".to_owned()),
                side: PrivateOrderSide::Buy,
                status: "REJECTED".to_owned(),
                time_in_force: Some(ArcusTimeInForce::Ioc),
                price: dec("403.57"),
                original_size: dec("0.038"),
                remaining_size: dec("0.038"),
                reduce_only: Some(true),
                good_til_time: None,
                cancel_reason: None,
                rejection_reason: Some("FILL_WILL_EXCEED_TRADING_BOUND".to_owned()),
                sequence_number: Some(2),
                created_at: Some(1_797_822_495_147_130),
                updated_at: Some(1_797_822_495_142_171),
            }],
            sequence_number: Some(2),
        },
        1_010,
        t0,
    );
    let q_ro = PassiveOrderQuery {
        req: &ro_req,
        expected_order_id: Some("c03970b123334016"),
        market_id: 29,
        qty: ro_req.qty,
        price: ro_req.limit_price,
        submitted_at: t0,
        require_complete_fills: false,
    };
    match ledger.lookup_order(TEST_ADDR, 1, q_ro) {
        PassiveTerminalOutcome::Terminal(w) => {
            assert_eq!(w.result.status, VenueOrderStatus::Rejected);
            assert_eq!(w.result.filled_qty, Decimal::ZERO);
        }
        other => panic!("FILL_WILL_EXCEED_TRADING_BOUND must resolve cleanly, got {other:?}"),
    }

    // Mainnet replay 2: non-reduce-only SELL with ADD_SHORT succeeds, while reduce-only SELL
    // receiving ADD_SHORT or FLIP_LONG_TO_SHORT still fails closed.
    for (reduce_only, pe, expect_ok) in [
        (false, "ADD_SHORT", true),
        (false, "FLIP_LONG_TO_SHORT", true),
        (true, "CLOSE_LONG", true),
        (true, "ADD_SHORT", false),
        (true, "FLIP_LONG_TO_SHORT", false),
    ] {
        let req = VenueOrderReq {
            client_order_id: format!("cid-sell-{reduce_only}-{pe}"),
            is_buy: false,
            qty: dec("0.08"),
            limit_price: dec("142.47"),
            tif: OrderTimeInForce::Ioc,
            reduce_only,
        };
        let mut l = primed_ledger(t0);
        assert!(l.record_submission(85, &req, t0));
        let oid = format!("oid-{reduce_only}-{pe}");
        l.on_event(
            PrivateWsEvent::OrderUpdates {
                orders: vec![ArcusWsOrder {
                    order_id: oid.clone(),
                    client_id: Some(req.client_order_id.clone()),
                    market_id: 85,
                    market_display_name: Some("MU-USD".to_owned()),
                    side: PrivateOrderSide::Sell,
                    status: "FILLED".to_owned(),
                    time_in_force: Some(ArcusTimeInForce::Ioc),
                    price: dec("142.47"),
                    original_size: dec("0.08"),
                    remaining_size: Decimal::ZERO,
                    reduce_only: Some(reduce_only),
                    good_til_time: None,
                    cancel_reason: None,
                    rejection_reason: None,
                    sequence_number: Some(2),
                    created_at: Some(1_797_660_079_893_257),
                    updated_at: Some(1_797_660_079_890_324),
                }],
                sequence_number: Some(2),
            },
            1_010,
            t0,
        );
        l.on_event(
            PrivateWsEvent::FillUpdates {
                fills: vec![ArcusWsFill {
                    trade_id: format!("t-{reduce_only}-{pe}"),
                    order_id: oid.clone(),
                    market_id: 85,
                    market_display_name: Some("MU-USD".to_owned()),
                    client_id: Some(req.client_order_id.clone()),
                    side: PrivateOrderSide::Sell,
                    original_size: Some(dec("0.08")),
                    size: dec("0.08"),
                    price: dec("142.58"),
                    fee: dec("0.005"),
                    closed_pnl: None,
                    role: "TAKER".to_owned(),
                    remaining_size: Some(Decimal::ZERO),
                    position_effect: Some(pe.to_owned()),
                    created_at: 1_797_660_079_890_324,
                    sequence_number: Some(3),
                    liquidation: None,
                }],
                sequence_number: Some(3),
            },
            1_015,
            t0,
        );
        let q = PassiveOrderQuery {
            req: &req,
            expected_order_id: Some(&oid),
            market_id: 85,
            qty: req.qty,
            price: req.limit_price,
            submitted_at: t0,
            require_complete_fills: true,
        };
        let res = l.lookup_order(TEST_ADDR, 1, q);
        if expect_ok {
            assert!(
                matches!(res, PassiveTerminalOutcome::Terminal(_)),
                "reduce_only={reduce_only} pe={pe} should resolve cleanly, got {res:?}"
            );
        } else {
            assert!(
                matches!(res, PassiveTerminalOutcome::Discontinuous(_)),
                "reduce_only={reduce_only} pe={pe} must fail closed, got {res:?}"
            );
        }
    }
}
