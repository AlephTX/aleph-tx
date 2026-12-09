//! Regression coverage for the live runner's post-Leg-1 action dispatch.
//!
//! The live loop used to consume `next_act` with `if let SequentialAction::DispatchLeg2 { .. }`,
//! which silently dropped every other variant. When the engine answered a Leg 1 terminal with an
//! already-armed `DispatchOrphanUnwind`, the order was never sent, `active_unwind_client_id` was
//! never cleared, and the engine stayed pinned on `Hold { reason: "awaiting_orphan_unwind_fill" }`.

use super::live::resolve_orphan_tail;
use crate::daily_loss::DailyLossGuard;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput, SessionBandsConfig,
};
use aleph_exec::OmsTimeInForce;
use rust_decimal::Decimal;

fn book(ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let five = Decimal::new(5, 0);
    NormalizedLegBook::from_l1(
        ms,
        ms,
        bid.parse().unwrap(),
        five,
        ask.parse().unwrap(),
        five,
    )
    .unwrap()
}

fn test_config() -> EntropyLighterConfig {
    let mut cfg = EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        session_bands: SessionBandsConfig {
            enabled: false,
            ..SessionBandsConfig::default()
        },
        entropy_maker_fee_bps: Some(0.30),
        slippage_bps: 2.0,
        ..EntropyLighterConfig::default()
    };
    cfg.orphan_unwind.unwind_delay_ms = 1;
    cfg.orphan_unwind.max_recovery_window_ms = 500;
    cfg
}

/// `entropy` step 0.001 vs `lighter` step 0.01 lets a 0.005 Leg 1 fill quantize to zero on the
/// hedge leg (forcing the orphan state) while still being dispatchable on the first leg.
fn test_constraints() -> SequentialLegConstraints {
    SequentialLegConstraints {
        entropy_sz_decimals: 3,
        lighter_size_decimals: 2,
        ..SequentialLegConstraints::default()
    }
}

fn terminal<'a>(
    ms: u64,
    cid: &'a str,
    filled: Decimal,
    px: Decimal,
    books: (&'a NormalizedLegBook, &'a NormalizedLegBook),
    guard: &'a DailyLossGuard,
) -> SequentialLegTerminalInput<'a> {
    SequentialLegTerminalInput {
        now_ms: ms,
        mono_ns: ms * 1_000,
        client_id: cid,
        venue_order_id: Some("v"),
        filled_qty: filled,
        avg_fill_px: px,
        fee_usd: 0.0,
        status_label: if filled.is_zero() { "missed" } else { "filled" },
        entropy_book: books.0,
        lighter_book: books.1,
        daily_loss: guard,
    }
}

fn engine_with_entry() -> (
    SequentialBasisEngine,
    DailyLossGuard,
    NormalizedLegBook,
    NormalizedLegBook,
    String,
    Decimal,
) {
    let mut engine =
        SequentialBasisEngine::new(test_config(), test_constraints(), 120_001, 1).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
    let (e, l) = (
        book(1_000, "99.99", "100.00"),
        book(1_000, "100.20", "100.21"),
    );
    let act = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_000,
            mono_ns: 1_000_000,
            entropy_book: &e,
            lighter_book: &l,
            daily_loss: &guard,
            reference_oracle_px: None,
        },
        Default::default(),
    );
    let SequentialAction::DispatchLeg1 {
        leg,
        client_id,
        qty,
        ..
    } = act
    else {
        panic!("expected DispatchLeg1, got {act:?}");
    };
    assert_eq!(leg, SequentialLeg::Entropy, "fixture must enter on Entropy");
    (engine, guard, e, l, client_id, qty)
}

/// Core regression: a Leg 1 terminal that arms `active_unwind_client_id` must reach the orphan
/// driver, otherwise the only clearing point is never called and the engine holds forever.
#[test]
fn leg1_terminal_orphan_dispatch_clears_active_unwind_client_id() {
    let (mut engine, guard, e, l, cid1, _qty) = engine_with_entry();
    // Adverse hedge venue forces `AbortAndFlattenFirstLeg` instead of waiting out `unwind_delay_ms`.
    let (e_adv, l_adv) = (
        book(1_010, "99.99", "100.00"),
        book(1_010, "99.00", "99.01"),
    );

    let next_act = engine
        .on_leg1_terminal(terminal(
            1_010,
            &cid1,
            Decimal::new(5, 3),
            Decimal::new(10_000, 2),
            (&e_adv, &l_adv),
            &guard,
        ))
        .unwrap();

    let SequentialAction::DispatchOrphanUnwind {
        client_id: uw_cid,
        qty: uw_qty,
        limit_price: uw_px,
        ..
    } = &next_act
    else {
        panic!("expected DispatchOrphanUnwind from leg1 terminal, got {next_act:?}");
    };

    // Until the armed unwind order is actually sent and settled, the engine is wedged.
    let stuck = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_020,
            mono_ns: 1_020_000,
            entropy_book: &e,
            lighter_book: &l,
            daily_loss: &guard,
            reference_oracle_px: None,
        },
        Default::default(),
    );
    assert_eq!(
        stuck,
        SequentialAction::Hold {
            reason: "awaiting_orphan_unwind_fill"
        }
    );

    // Only the dispatched order's own client_id can clear it.
    assert!(
        engine
            .on_orphan_unwind_terminal(terminal(
                1_025,
                "not-the-armed-order",
                Decimal::ZERO,
                Decimal::ZERO,
                (&e, &l),
                &guard,
            ))
            .is_err()
    );

    let settled = engine
        .on_orphan_unwind_terminal(terminal(1_030, uw_cid, *uw_qty, *uw_px, (&e, &l), &guard))
        .unwrap();
    assert_eq!(
        settled,
        SequentialAction::Hold {
            reason: "orphan_resolved"
        }
    );

    let after = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_040,
            mono_ns: 1_040_000,
            entropy_book: &e,
            lighter_book: &l,
            daily_loss: &guard,
            reference_oracle_px: None,
        },
        Default::default(),
    );
    assert_ne!(
        after,
        SequentialAction::Hold {
            reason: "awaiting_orphan_unwind_fill"
        },
        "orphan unwind must no longer wedge the engine"
    );
}

/// The happy path must keep dispatching Leg 2.
#[test]
fn leg1_terminal_still_dispatches_leg2_on_a_full_fill() {
    let (mut engine, guard, e, l, cid1, qty) = engine_with_entry();
    let next_act = engine
        .on_leg1_terminal(terminal(
            1_010,
            &cid1,
            qty,
            Decimal::new(10_000, 2),
            (&e, &l),
            &guard,
        ))
        .unwrap();
    assert!(
        matches!(
            next_act,
            SequentialAction::DispatchLeg2 {
                leg: SequentialLeg::Lighter,
                ..
            }
        ),
        "expected DispatchLeg2, got {next_act:?}"
    );
}

/// `HaltAndFlatten` (and every other leftover variant) must fail closed, never be dropped.
#[test]
fn orphan_tail_halt_and_flatten_is_not_swallowed() {
    assert!(
        resolve_orphan_tail(SequentialAction::Hold {
            reason: "orphan_resolved"
        })
        .is_ok()
    );

    let halt = resolve_orphan_tail(SequentialAction::HaltAndFlatten {
        net_delta_base: 0.005,
        elapsed_ms: 1_200,
        reason: "orphan_unwind_max_retries_exceeded".to_owned(),
    })
    .unwrap_err();
    assert!(
        format!("{halt:#}")
            .contains("HaltAndFlatten triggered (orphan_unwind_max_retries_exceeded)"),
        "unexpected error: {halt:#}"
    );

    let leftovers = [
        SequentialAction::DispatchOrphanUnwind {
            intent_id: "i".to_owned(),
            leg: SequentialLeg::Entropy,
            client_id: "c".to_owned(),
            is_buy: false,
            qty: Decimal::new(5, 3),
            limit_price: Decimal::new(9_984, 2),
            time_in_force: OmsTimeInForce::Ioc,
            passive_post_only_qty: Decimal::ZERO,
            passive_limit_price: None,
            reduce_only: true,
            is_abort_flatten: true,
            reason: "r".to_owned(),
        },
        SequentialAction::DispatchLeg1 {
            intent_id: "i".to_owned(),
            leg: SequentialLeg::Entropy,
            client_id: "c".to_owned(),
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::new(10_000, 2),
            is_entry: true,
            is_exit: false,
            reduce_only: false,
            time_in_force: OmsTimeInForce::Ioc,
        },
        SequentialAction::DispatchLeg2 {
            intent_id: "i".to_owned(),
            leg: SequentialLeg::Lighter,
            client_id: "c".to_owned(),
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::new(10_000, 2),
            is_entry: true,
            is_exit: false,
            reduce_only: false,
        },
        SequentialAction::EmergencyReduceLeg {
            leg: SequentialLeg::Lighter,
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::new(10_000, 2),
            reduce_only: true,
        },
    ];
    for leftover in leftovers {
        assert!(
            resolve_orphan_tail(leftover.clone()).is_err(),
            "leftover {leftover:?} must fail closed"
        );
    }
}
