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

// A receipt lost after placement cannot be reconstructed from a contradictory
// private fill. Exercise every ordering, including fills with no client ID.
fn conflicting_ioc_fill(mutate: impl Fn(&mut ArcusWsFill)) {
    for before_order in [true, false] {
        for has_cid in [true, false] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
            assert!(book.record_submission(53, &wire, t));
            let mut row = order("CANCELED", "0.5");
            row.time_in_force = Some(ArcusTimeInForce::Ioc);
            let mut trade = fill("99");
            if has_cid {
                trade.client_id = Some("c".into());
            }
            mutate(&mut trade);
            if before_order {
                book.ingest_fill(trade);
                book.ingest_order(row, 1100, t);
            } else {
                book.ingest_order(row, 1100, t);
                book.ingest_fill(trade);
            }
            assert!(book.conflicts.blocks(53, Some("o"), Some("c")));
            assert!(!matches!(
                book.lookup_order(TEST_ADDR, 1, q(&wire, None, 53, t, true)),
                PassiveTerminalOutcome::Terminal(_)
            ));
            assert!(
                book.lookup_recorded_fill_vwap(TEST_ADDR, 1, 53, "o", dec("0.5"))
                    .is_none()
            );
            book.break_continuity();
            assert!(!book.confirm_result(53, &result(VenueOrderStatus::PartialFill, "0.5")));
            assert!(book.allows_submission(54, &wire));
        }
    }
}

#[test]
fn ioc_witness_refuses_maker_execution() {
    conflicting_ioc_fill(|fill| fill.role = "MAKER".into());
}

#[test]
fn reducing_ioc_witness_refuses_open_or_opposite_close() {
    for effect in ["OPEN_LONG", "CLOSE_LONG"] {
        conflicting_ioc_fill(|fill| fill.position_effect = Some(effect.into()));
    }
}

#[test]
fn ioc_witness_refuses_a_trade_beyond_the_limit() {
    conflicting_ioc_fill(|fill| fill.price = dec("100.01"));
}

#[test]
fn ioc_witness_refuses_forced_venue_execution() {
    conflicting_ioc_fill(|fill| {
        fill.liquidation = Some(crate::exchanges::arcus::private_ws::ArcusLiquidationInfo {
            method: "ADL".into(),
            liquidated_user: "unrelated".into(),
        });
    });
}

#[test]
fn ioc_witness_refuses_snapshot_fill_older_than_submission_even_without_cid() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    book.on_event(
        PrivateWsEvent::FillUpdates {
            fills: vec![fill("99")],
            sequence_number: Some(12),
        },
        1010,
        t,
    );
    let sent = t + std::time::Duration::from_millis(20);
    let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.record_submission(53, &wire, sent));
    book.ingest_order(order("CANCELED", "0.5"), 1100, sent);
    assert!(!matches!(
        book.lookup_order(TEST_ADDR, 1, q(&wire, None, 53, sent, true)),
        PassiveTerminalOutcome::Terminal(_)
    ));
    assert!(!book.confirm_result(53, &result(VenueOrderStatus::PartialFill, "0.5")));
}

impl ArcusPassiveWsLedger {
    pub(super) fn ingest_fill(&mut self, fill: ArcusWsFill) {
        self.ingest_fill_at(fill, Instant::now());
    }
}

#[test]
fn ioc_witness_checks_each_slice_and_the_receipt_even_when_order_update_is_lost() {
    for buy in [true, false] {
        for violation in [false, true] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let wire = sample_req("c", OrderTimeInForce::Ioc, buy, "1", "100");
            assert!(book.record_submission(53, &wire, t));
            let side = if buy {
                PrivateOrderSide::Buy
            } else {
                PrivateOrderSide::Sell
            };
            let better = if buy { "98" } else { "102" };
            let worst = if !violation {
                "100"
            } else if buy {
                "101"
            } else {
                "99"
            };
            for (tid, px) in [("t", better), ("u", worst)] {
                let mut trade = ws_fill(tid, "o", 53, side, "0.5", px, 13);
                trade.role = "taker".into();
                trade.position_effect = Some(if buy { "CLOSE_SHORT" } else { "CLOSE_LONG" }.into());
                book.ingest_fill_at(trade, t);
            }
            assert_eq!(book.bind_order(53, "c", "o"), !violation);
            book.break_continuity();
            assert_eq!(
                book.confirm_result(53, &result(VenueOrderStatus::Filled, "1")),
                !violation
            );
        }
    }
}

#[test]
fn native_trade_must_be_inside_the_order_lifetime_even_if_delivered_late() {
    for ts in [1_699_999_999_999, 1_700_000_000_051] {
        conflicting_ioc_fill(|trade| trade.created_at = ts);
    }
}

#[test]
fn remainder_must_fit_both_the_original_and_terminal_quantity() {
    for left in ["-0.1", "0", "0.6"] {
        conflicting_ioc_fill(|trade| trade.remaining_size = Some(dec(left)));
    }
}

#[test]
fn overlapping_or_mutating_slices_cannot_be_aggregated_across_replays() {
    for violation in ["overlap", "time", "remaining", "valid"] {
        let t = Instant::now();
        let mut book = primed_ledger(t);
        let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
        assert!(book.record_submission(53, &wire, t));
        let mut a = fill("99");
        a.remaining_size = Some(Decimal::ZERO);
        let mut b = fill("99");
        b.trade_id = "b".into();
        b.remaining_size = Some(dec(if violation == "overlap" {
            "0.25"
        } else {
            "0.5"
        }));
        book.ingest_fill(fill("99")); // replay enriches missing remainder
        book.ingest_fill(a.clone());
        book.ingest_fill(b);
        if violation == "time" {
            a.created_at += 1;
        }
        if violation == "remaining" {
            a.remaining_size = Some(dec("0.5"));
        }
        book.ingest_fill(a);
        book.ingest_order(order("FILLED", "0"), 1100, t);
        book.break_continuity();
        assert_eq!(
            book.confirm_result(53, &result(VenueOrderStatus::Filled, "1")),
            violation == "valid"
        );
    }
}

#[test]
fn anonymous_order_is_validated_on_receipt_binding_before_and_after_a_gap() {
    for receipt_first in [false, true] {
        for field in ["tif", "reduce", "valid"] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
            assert!(book.record_submission(53, &wire, t));
            if receipt_first {
                assert!(book.bind_order(53, "c", "o"));
            }
            let mut row = order("CANCELED", "0.5");
            row.client_id = None;
            row.time_in_force = Some(if field == "tif" {
                ArcusTimeInForce::Alo
            } else {
                ArcusTimeInForce::Ioc
            });
            row.reduce_only = Some(field != "reduce");
            book.ingest_order(row, 1100, t);
            book.break_continuity();
            assert_eq!(
                book.confirm_result(53, &result(VenueOrderStatus::PartialFill, "0.5")),
                field == "valid"
            );
        }
    }
}

#[test]
fn rejected_action_does_not_prove_the_original_ioc_filled_zero() {
    for reason in [
        "MODIFY_SIZE_ALREADY_FILLED",
        "ORDER_NOT_FOUND_FOR_CANCEL",
        "DUPLICATE_CLIENT_ID",
        "UNKNOWN",
        "IOC_CANCELED",
    ] {
        for seen_open in [false, true] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
            assert!(book.record_submission(53, &wire, t));
            if seen_open {
                book.ingest_order(order("OPEN", "1"), 1000, t);
            }
            let mut row = order("REJECTED", "1");
            row.rejection_reason = Some(reason.into());
            book.ingest_order(row, 1100, t);
            book.break_continuity();
            assert_eq!(
                book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")),
                !seen_open && reason == "IOC_CANCELED"
            );
        }
    }
}

#[test]
fn rejected_order_requires_a_reason_consistent_with_the_submitted_wire() {
    use OrderTimeInForce::{Gtc, Ioc, PostOnly};
    for (tif, reduce_only, reason, valid) in [
        (Ioc, true, "POST_ONLY_WOULD_CROSS", false),
        (PostOnly, true, "IOC_CANCELED", false),
        (Gtc, true, "IOC_CANCELED", false),
        (Gtc, true, "POST_ONLY_WOULD_CROSS", false),
        (Ioc, false, "REDUCE_ONLY_WOULD_INCREASE", false),
        (Ioc, true, "REDUCE_ONLY_WOULD_INCREASE", true),
        (PostOnly, false, "POST_ONLY_WOULD_CROSS", true),
        (Ioc, true, "IOC_CANCELED", true),
    ] {
        for with_cid in [true, false] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let mut wire = sample_req("c", tif, true, "1", "100");
            wire.reduce_only = reduce_only;
            assert!(book.record_submission(53, &wire, t));
            let mut row = order("REJECTED", "1");
            row.client_id = with_cid.then(|| "c".to_owned());
            row.reduce_only = None;
            row.rejection_reason = Some(reason.into());
            book.ingest_order(row.clone(), 1100, t);
            // A sparse retransmission before the REST binding cannot erase the reason.
            row.rejection_reason = None;
            book.ingest_order(row, 1101, t);
            if with_cid {
                let outcome = book.lookup_recorded_order_fast(TEST_ADDR, 1, 53, "c", None, true);
                assert_eq!(
                    matches!(outcome, PassiveTerminalOutcome::Terminal(_)),
                    valid
                );
            }
            book.break_continuity();
            assert_eq!(
                book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")),
                valid
            );
            assert_eq!(book.conflicts.blocks(53, Some("o"), None), !valid);
            assert_eq!(book.conflicts.blocks(53, None, Some("c")), !valid);
        }
    }
}

#[test]
fn rejected_order_preserves_conflicts_before_a_submission_is_bound() {
    use ArcusTimeInForce::{Alo, Ioc};
    for (reason, tif, reduce_only) in [
        ("POST_ONLY_WOULD_CROSS", Some(Ioc), None),
        ("IOC_CANCELED", Some(Alo), None),
        ("REDUCE_ONLY_WOULD_INCREASE", None, Some(false)),
    ] {
        for sparse in [true, false] {
            let t = Instant::now();
            let mut book = primed_ledger(t);
            let mut row = order("REJECTED", "1");
            row.reduce_only = None;
            row.rejection_reason = Some(reason.into());
            if sparse {
                book.ingest_order(row.clone(), 1100, t);
                row.rejection_reason = None;
            }
            row.time_in_force = tif.clone();
            row.reduce_only = reduce_only;
            book.ingest_order(row, 1101, t);
            book.break_continuity();
            assert!(!book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
            assert!(book.conflicts.blocks(53, None, Some("c")));
            assert!(!book.conflicts.blocks(53, None, Some("other")));
        }
    }
}

#[test]
fn changing_a_rejection_reason_after_a_sparse_replay_blocks_fallback() {
    let t = Instant::now();
    let mut book = primed_ledger(t);
    let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    assert!(book.record_submission(53, &wire, t));
    for reason in [
        Some("IOC_CANCELED"),
        None,
        Some("REDUCE_ONLY_WOULD_INCREASE"),
    ] {
        let mut row = order("REJECTED", "1");
        row.rejection_reason = reason.map(str::to_owned);
        book.ingest_order(row, 1100, t);
    }
    assert!(book.conflicts.blocks(53, None, Some("c")));
    book.break_continuity();
    assert!(!book.confirm_result(53, &result(VenueOrderStatus::Rejected, "0")));
}

#[test]
fn fenced_ioc_snapshot_only_matches_the_exact_continuous_submission() {
    use crate::runtime::venue_port::{FencedIoc, FencedObservation};
    let t = Instant::now();
    let later = t + std::time::Duration::from_millis(1);
    let wire = sample_req("c", OrderTimeInForce::Ioc, true, "1", "100");
    for (status, left, expected) in [
        ("FILLED", "0", Some(FencedObservation::Filled)),
        ("CANCELED", "0.5", Some(FencedObservation::Partial)),
        ("CANCELED", "1", Some(FencedObservation::CanceledZero)),
        ("CANCELED", "0", None),
        ("REJECTED", "1", None),
    ] {
        let mut book = primed_ledger(t);
        let mut query = FencedIoc {
            wire: wire.clone(),
            market: 53,
            oid: None,
            reported_average: None,
            reported_fill: Decimal::ZERO,
            submission: t..=t,
        };
        let read = |book: &ArcusPassiveWsLedger, q: &FencedIoc| {
            book.fenced_snapshot(TEST_ADDR, 1, q, |_, _| true)
        };
        assert!(book.record_submission(53, &wire, t));
        let mut update = order(status, left);
        update.time_in_force = Some(ArcusTimeInForce::Ioc);
        book.ingest_order(update, 1050, later);
        if left != "1" {
            assert_eq!(read(&book, &query), None);
            let mut trade = fill("99");
            trade.size = Decimal::ONE - dec(left);
            book.ingest_fill_at(trade, later);
        }
        assert_eq!(read(&book, &query), expected);
        query.oid = Some("o".into());
        assert_eq!(read(&book, &query), expected);
        assert_eq!(
            book.fenced_snapshot(TEST_ADDR, 1, &query, |_, _| false),
            None
        );
        assert_eq!(
            book.fenced_snapshot(TEST_ADDR, 2, &query, |_, _| true),
            None
        );
        query.oid = Some("bad".into());
        assert_eq!(read(&book, &query), None);
        query.oid = None;
        query.submission = later..=later;
        assert_eq!(read(&book, &query), None);
        query.submission = t..=t;
        query.wire.limit_price = dec("101");
        assert_eq!(read(&book, &query), None);
        query.wire = wire.clone();
        query.reported_fill = Decimal::ONE;
        if left != "0" {
            assert_eq!(read(&book, &query), None);
        }
        query.reported_fill = Decimal::ZERO;
        book.break_continuity();
        assert_eq!(read(&book, &query), None);
    }
}

#[test]
fn fenced_ioc_sparse_or_changed_sequence_is_never_complete() {
    use crate::runtime::venue_port::FencedIoc;
    let t = Instant::now();
    let later = t + std::time::Duration::from_millis(1);
    let query = FencedIoc {
        wire: sample_req("c", OrderTimeInForce::Ioc, true, "1", "100"),
        market: 53,
        oid: None,
        reported_average: None,
        reported_fill: Decimal::ZERO,
        submission: t..=t,
    };
    for fault in [
        "thin",
        "no_reduce",
        "no_order_seq",
        "order_seq_change",
        "early",
        "no_seq",
        "seq_changed",
        "fill_tie",
    ] {
        let mut book = primed_ledger(t);
        assert!(book.record_submission(53, &query.wire, t));
        let mut row = order("CANCELED", "0.5");
        if fault != "thin" {
            row.time_in_force = Some(ArcusTimeInForce::Ioc);
        }
        if fault == "no_reduce" {
            row.reduce_only = None;
        }
        if fault == "no_order_seq" {
            row.sequence_number = None;
        }
        if matches!(fault, "no_order_seq" | "order_seq_change") {
            book.ingest_order(row.clone(), 1049, later);
            row.sequence_number = Some(13);
        }
        book.ingest_order(row, 1050, if fault == "early" { t } else { later });
        let mut delta = fill("99");
        if fault == "no_seq" {
            delta.sequence_number = None;
        }
        book.ingest_fill_at(delta, if fault == "fill_tie" { t } else { later });
        if fault == "seq_changed" {
            let mut replay = fill("99");
            replay.sequence_number = Some(19);
            book.ingest_fill_at(replay, later);
        }
        assert_eq!(
            book.fenced_snapshot(TEST_ADDR, 1, &query, |_, _| true),
            None,
            "{fault}"
        );
    }
}
