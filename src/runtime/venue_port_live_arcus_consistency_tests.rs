//! Contradictory evidence must survive loss of the optional fast path.
use super::*;
use crate::exchanges::arcus::private_ws::ArcusTimeInForce;

fn order(status: &str, left: &str) -> ArcusWsOrder {
    ws_order(
        "o",
        Some("c"),
        53,
        PrivateOrderSide::Buy,
        status,
        "1",
        left,
        "100",
        11,
    )
}

fn fill(price: &str) -> ArcusWsFill {
    ws_fill("t", "o", 53, PrivateOrderSide::Buy, "0.5", price, 12)
}

#[test]
fn different_fill_for_the_same_trade_blocks_fallback_even_after_a_gap() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    book.ingest_order(order("CANCELED", "0.5"), 1_050, t);
    book.ingest_fill(fill("98"));
    book.ingest_fill(fill("98"));
    assert!(!book.conflicts.blocks(53, Some("o"), Some("c")));
    book.ingest_fill(fill("99"));
    book.break_continuity();
    assert!(book.conflicts.blocks(53, Some("o"), None));
    assert!(book.conflicts.blocks(53, None, Some("c")));
    assert!(!book.conflicts.blocks(53, Some("other"), Some("different")));
}

#[test]
fn a_missing_update_field_must_not_erase_an_earlier_constraint() {
    let t = Instant::now();
    for change_tif in [true, false] {
        let mut book = primed_ledger(t);
        let mut first = order("OPEN", "1");
        first.time_in_force = Some(ArcusTimeInForce::Alo);
        book.ingest_order(first, 1_050, t);
        let mut sparse = order("OPEN", "1");
        sparse.reduce_only = None;
        book.ingest_order(sparse, 1_060, t);
        let mut last = order("FILLED", "0");
        if change_tif {
            last.time_in_force = Some(ArcusTimeInForce::Ioc);
        } else {
            last.reduce_only = Some(false);
        }
        book.ingest_order(last, 1_070, t);
        assert!(book.conflicts.blocks(53, Some("o"), Some("c")));
    }
}

fn result(status: VenueOrderStatus, qty: &str) -> VenueOrderResult {
    VenueOrderResult {
        client_order_id: "c".into(),
        exchange_order_id: Some("o".into()),
        status,
        filled_qty: dec(qty),
        avg_fill_price: None,
        reason: None,
    }
}

#[test]
fn gap_allows_fallback_but_does_not_erase_known_fill_floor() {
    let t = Instant::now();
    for (orders, trades) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut book = primed_ledger(t);
        if trades {
            book.ingest_fill(fill("98"));
        }
        if orders {
            book.ingest_order(order("OPEN", "0.5"), 1_100, t);
        }
        book.break_continuity();
        let canceled = result(VenueOrderStatus::Rejected, "0");
        let consistent = !orders && !trades;
        assert_eq!(book.confirm_result(53, &canceled), consistent);
        assert_eq!(book.conflicts.blocks(53, Some("o"), None), !consistent);
        assert_eq!(book.conflicts.blocks(53, None, Some("c")), !consistent);
    }
}

#[test]
fn delayed_trade_details_can_corroborate_but_never_reverse_the_terminal() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    let filled = result(VenueOrderStatus::Filled, "1");
    book.ingest_order(order("FILLED", "0"), 1_100, t);
    book.ingest_fill(fill("98"));
    assert!(book.confirm_result(53, &filled));
    book.break_continuity();
    assert!(!book.confirm_result(53, &result(VenueOrderStatus::PartialFill, "0.5")));
    assert!(!book.confirm_result(53, &filled));
}

#[test]
fn repeated_trades_are_idempotent_and_timing_does_not_change_the_vwap() {
    let t = Instant::now();
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    for trades_first in [true, false] {
        let mut book = primed_ledger(t);
        book.record_submission(53, &req, t);
        if !trades_first {
            book.ingest_order(order("FILLED", "0"), 1_100, t);
        }
        book.ingest_fill(fill("98"));
        let mut replay = fill("98");
        replay.sequence_number = Some(42);
        replay.client_id = Some("c".into());
        book.ingest_fill(replay);
        let mut second = fill("100");
        second.trade_id = "u".into();
        second.sequence_number = Some(13);
        book.ingest_fill(second);
        if trades_first {
            book.ingest_order(order("FILLED", "0"), 1_100, t);
        }
        let fast = book.lookup_recorded_order_fast(TEST_ADDR, 1, 53, "c", None, true);
        assert_eq!(
            fast,
            book.lookup_order(TEST_ADDR, 1, q(&req, Some("o"), 53, t, true))
        );
        let PassiveTerminalOutcome::Terminal(w) = fast else {
            panic!("expected a terminal")
        };
        assert_eq!(w.proof.trade_count, 2);
        assert_eq!(w.proof.max_fill_seq, Some(13));
        assert_eq!(w.result.avg_fill_price, Some(dec("99")));
        assert!(book.confirm_result(53, &w.result));
        let mut changed = w.result;
        changed.avg_fill_price = Some(dec("98"));
        assert!(!book.confirm_result(53, &changed));
    }
}

#[test]
fn both_fast_paths_enforce_the_original_quantized_wire() {
    let t = Instant::now();
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    for mutate in 0..5 {
        let mut book = primed_ledger(t);
        book.record_submission(53, &req, t);
        let mut row = order("CANCELED", "1");
        match mutate {
            0 => row.reduce_only = Some(false),
            1 => row.time_in_force = Some(ArcusTimeInForce::Alo),
            2 => row.side = PrivateOrderSide::Sell,
            3 => row.price = dec("99"),
            _ => row.original_size = dec("2"),
        }
        book.ingest_order(row, 1_100, t);
        assert!(book.conflicts.blocks(53, Some("o"), Some("c")));
        assert!(matches!(
            book.lookup_recorded_order_fast(TEST_ADDR, 1, 53, "c", None, false),
            PassiveTerminalOutcome::Discontinuous(_)
        ));
        assert!(matches!(
            book.lookup_order(TEST_ADDR, 1, q(&req, Some("o"), 53, t, false)),
            PassiveTerminalOutcome::Discontinuous(_)
        ));
        assert!(!book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
    }
}

#[test]
fn bad_or_overflowing_trades_fail_closed_in_either_arrival_order() {
    let t = Instant::now();
    for early in [true, false] {
        for problem in 0..7 {
            let mut book = primed_ledger(t);
            if !early {
                book.ingest_order(order("CANCELED", "0.5"), 1_100, t);
            }
            let mut trade = fill("98");
            match problem {
                0 => trade.client_id = Some("wrong".into()),
                1 => trade.original_size = Some(dec("2")),
                2 => trade.size = dec("0.6"),
                3 => trade.side = PrivateOrderSide::Sell,
                4 => trade.market_id = 54,
                5 => trade.trade_id.clear(),
                _ => trade.size = Decimal::MAX,
            }
            book.ingest_fill(trade);
            if early {
                book.ingest_order(order("CANCELED", "0.5"), 1_100, t);
            }
            assert!(book.conflicts.blocks(53, Some("o"), None));
            assert!(book.conflicts.blocks(53, None, Some("c")));
        }
    }
}

#[test]
fn registering_a_submission_is_atomic_and_cannot_replace_the_first_intent() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    let mut req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.allows_submission(53, &req));
    assert!(book.record_submission(53, &req, t));
    assert!(!book.record_submission(53, &req, t));
    req.is_buy = false;
    assert!(!book.record_submission(53, &req, t));
    book.ingest_order(order("CANCELED", "1"), 1_100, t);
    assert!(matches!(
        book.lookup_recorded_order_fast(TEST_ADDR, 1, 53, "c", None, true),
        PassiveTerminalOutcome::Terminal(_)
    ));
}

#[test]
fn a_dormant_zero_size_trigger_cannot_block_an_unrelated_submission() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    let mut trigger = order("UNTRIGGERED", "0");
    trigger.original_size = Decimal::ZERO;
    book.ingest_order(trigger.clone(), 1_100, t);
    assert!(!book.conflicts.blocks(53, Some("o"), Some("c")));
    assert_eq!(book.orders.len(), 0);
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.record_submission(53, &req, t));
    book.ingest_order(trigger, 1_100, t);
    assert!(book.conflicts.blocks(53, Some("o"), Some("c")));
}

#[test]
fn another_markets_modify_storm_never_unblocks_or_freezes_this_markets_reductions() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    for i in 0..513 {
        let mut changed = order("CANCELED", "1");
        changed.market_id = 54;
        changed.order_id = format!("other-{i}");
        changed.client_id = Some(format!("other-cid-{i}"));
        changed.cancel_reason = Some("MODIFY_CANCELED".to_owned());
        book.ingest_order(changed, 1_100, t);
    }
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(!book.allows_submission(54, &req));
    assert!(book.record_submission(53, &req, t));
    let mut changed = order("CANCELED", "1");
    changed.cancel_reason = Some("MODIFY_CANCELED".to_owned());
    book.ingest_order(changed, 1_100, t);
    book.break_continuity();
    assert!(!book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
    let unrelated = sample_req("different", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.allows_submission(53, &unrelated));
}

#[test]
fn a_seen_order_or_trade_disallows_negative_recovery_and_a_second_order_id() {
    let t = Instant::now();
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    for registered in [true, false] {
        for fill_only in [true, false] {
            let mut book = primed_ledger(t);
            if registered {
                assert!(book.record_submission(53, &req, t));
            }
            assert!(book.permits_negative_lookup(53, "c"));
            if fill_only {
                let mut f = fill("98");
                f.client_id = Some("c".into());
                book.ingest_fill(f);
            } else {
                book.ingest_order(order("FILLED", "0"), 1_100, t);
            }
            book.break_continuity();
            assert!(!book.permits_negative_lookup(53, "c"));
            assert!(book.permits_negative_lookup(54, "c"));
            let mut replacement = result(VenueOrderStatus::Rejected, "0");
            replacement.exchange_order_id = Some("different".into());
            assert!(!book.confirm_result(53, &replacement));
            for id in ["o", "different"] {
                assert!(book.conflicts.blocks(53, Some(id), None));
            }
            assert!(book.conflicts.blocks(53, None, Some("c")));
        }
    }
}

#[test]
fn a_receipt_without_any_ws_frames_still_binds_the_order_and_first_terminal() {
    let t = Instant::now();
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    let mut book = primed_ledger(t);
    assert!(book.record_submission(53, &req, t));
    assert!(book.bind_order(53, "c", "o"));
    assert!(!book.permits_negative_lookup(53, "c"));
    for _ in 0..2 {
        assert!(book.confirm_result(53, &result(VenueOrderStatus::Filled, "1")));
    }
    assert!(!book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
}

#[test]
fn an_existing_order_or_fill_prevents_reusing_its_client_id() {
    let t = Instant::now();
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    for trade in [false, true] {
        let mut book = primed_ledger(t);
        if trade {
            let mut f = fill("98");
            f.client_id = Some("c".into());
            book.ingest_fill(f);
        } else {
            book.ingest_order(order("OPEN", "1"), 1_100, t);
        }
        assert!(!book.allows_submission(53, &req));
        assert!(!book.record_submission(53, &req, t));
        assert!(book.record_submission(54, &req, t));
    }
}

#[test]
fn fill_only_stream_cannot_reverse_a_zero_fill_receipt() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    let req = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.record_submission(53, &req, t));
    assert!(book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
    let mut f = fill("98");
    f.client_id = Some("c".into());
    book.ingest_fill(f);
    book.break_continuity();
    assert!(book.conflicts.blocks(53, None, Some("c")));
    assert!(book.conflicts.blocks(53, Some("o"), None));
}
