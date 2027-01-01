//! Regression tests for Arcus timestamp domain separation:
//! matching-engine `updatedAt`/`fill.createdAt` vs persistence-layer `order.createdAt`.

use super::*;
use crate::exchanges::arcus::private_ws::ArcusTimeInForce;

#[test]
fn accepts_arcus_persistence_created_at_after_engine_updated_at() {
    let t0 = Instant::now();

    // Synthetic unfilled IOC CANCELED where persistence `createdAt` (+3,764 us)
    // is recorded after matching-engine `updatedAt`.
    let req_cancel = sample_req("ioc-cancel", OrderTimeInForce::Ioc, true, "1", "100");
    let mut ledger = primed_ledger(t0);
    assert!(ledger.record_submission(53, &req_cancel, t0));
    let mut ord = ws_order(
        "oid-cancel",
        Some("ioc-cancel"),
        53,
        PrivateOrderSide::Buy,
        "CANCELED",
        "1",
        "1",
        "100",
        11,
    );
    ord.time_in_force = Some(ArcusTimeInForce::Ioc);
    ord.reduce_only = None;
    ord.created_at = Some(1_700_000_000_003_764);
    ord.updated_at = Some(1_700_000_000_000_000);
    ledger.ingest_order(ord, 1_100, t0);
    assert!(
        !ledger
            .conflicts
            .blocks(53, Some("oid-cancel"), Some("ioc-cancel"))
    );
    let PassiveTerminalOutcome::Terminal(w) = ledger.lookup_order(
        TEST_ADDR,
        1,
        q(&req_cancel, Some("oid-cancel"), 53, t0, true),
    ) else {
        panic!("expected clean zero-fill terminal");
    };
    assert_eq!(w.result.status, VenueOrderStatus::Rejected);
    assert_eq!(w.result.filled_qty, Decimal::ZERO);
    assert!(ledger.confirm_result(53, &w.result));

    // Synthetic filled IOC where `fill.createdAt == order.updatedAt < order.createdAt`
    // (+8,785 us) in both WS frame arrival orders.
    for fill_first in [false, true] {
        let req_fill = sample_req("ioc-fill", OrderTimeInForce::Ioc, true, "1", "100");
        let mut book = primed_ledger(t0);
        assert!(book.record_submission(53, &req_fill, t0));
        let mut ord = ws_order(
            "oid-fill",
            Some("ioc-fill"),
            53,
            PrivateOrderSide::Buy,
            "FILLED",
            "1",
            "0",
            "100",
            12,
        );
        ord.time_in_force = Some(ArcusTimeInForce::Ioc);
        ord.reduce_only = None;
        ord.created_at = Some(1_700_000_000_008_785);
        ord.updated_at = Some(1_700_000_000_000_000);
        let mut trade = ws_fill(
            "t-1",
            "oid-fill",
            53,
            PrivateOrderSide::Buy,
            "1",
            "99.9",
            12,
        );
        trade.client_id = Some("ioc-fill".into());
        trade.created_at = 1_700_000_000_000_000;
        if fill_first {
            book.ingest_fill_at(trade, t0);
            book.ingest_order(ord, 1_100, t0);
        } else {
            book.ingest_order(ord, 1_100, t0);
            book.ingest_fill_at(trade, t0);
        }
        assert!(
            !book
                .conflicts
                .blocks(53, Some("oid-fill"), Some("ioc-fill"))
        );
        let PassiveTerminalOutcome::Terminal(w) =
            book.lookup_order(TEST_ADDR, 1, q(&req_fill, Some("oid-fill"), 53, t0, true))
        else {
            panic!("expected filled terminal (fill_first={fill_first})");
        };
        assert_eq!(w.result.status, VenueOrderStatus::Filled);
        assert_eq!(w.result.avg_fill_price, Some(dec("99.9")));
        assert_eq!(
            book.lookup_recorded_fill_vwap(TEST_ADDR, 1, 53, "oid-fill", dec("1")),
            Some(dec("99.9"))
        );
        assert!(book.confirm_result(53, &w.result));
    }
}

#[test]
fn still_rejects_mutated_created_at_or_regressed_updated_at() {
    let t0 = Instant::now();
    for mutate_created in [true, false] {
        let mut ledger = primed_ledger(t0);
        let mut first = ws_order(
            "o",
            Some("c"),
            53,
            PrivateOrderSide::Buy,
            "OPEN",
            "1",
            "1",
            "100",
            11,
        );
        first.created_at = Some(1_700_000_000_003_764);
        first.updated_at = Some(1_700_000_000_000_000);
        ledger.ingest_order(first.clone(), 1_050, t0);
        assert!(!ledger.conflicts.blocks(53, Some("o"), Some("c")));
        let mut next = first;
        if mutate_created {
            next.created_at = Some(1_700_000_000_003_765);
        } else {
            next.updated_at = Some(1_699_999_999_999_999);
        }
        ledger.ingest_order(next, 1_060, t0);
        assert!(ledger.conflicts.blocks(53, Some("o"), Some("c")));
    }
}
