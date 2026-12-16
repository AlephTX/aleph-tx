//! End-to-end regressions for:
//! 1. Retaining multiple overlapping future-skewed `traded_pins` across consecutive orphan unwinds
//!    (ascending and out-of-order `source_ms`, verifying pruning once surpassed and allowing fresh
//!    quotes through).
//! 2. Enforcing `KalmanBasisConfig::max_hold_ms_cap` as a hard time stop even when FX or quote
//!    order entry gates skip Kalman filter updates, without mutating Kalman filter state or
//!    bypassing absolute book validity guards.

use super::*;
use crate::daily_loss::DailyLossGuard;
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, SessionRegime};
use aleph_domain::VirtualClock;

#[tokio::test]
async fn overlapping_unwind_source_pins_block_repolled_compensations_and_allow_fresh() {
    for first in [LegRole::Primary, LegRole::Hedge] {
        for (mode, schedule) in [
            (
                "old_compensation",
                [(0_u64, 250, 500, 1_300_u64), (600, 850, 1_050, 1_700)],
            ),
            (
                "last_compensation",
                [(0, 250, 500, 1_300), (600, 850, 1_050, 1_700)],
            ),
            (
                "old_then_last",
                [(0, 250, 500, 1_300), (600, 850, 1_050, 1_700)],
            ),
            (
                "reverse_pins_old",
                [(0, 250, 500, 1_700), (600, 850, 1_050, 1_400)],
            ),
            ("fresh", [(0, 250, 500, 1_300), (600, 850, 1_050, 1_700)]),
        ] {
            let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
            let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
            let mut cfg = mk_cfg(a.clone(), b.clone(), false);
            cfg.first_leg_override = Some(first);
            cfg.persist_ms = 250;
            cfg.max_venue_clock_skew_ms = 250;
            cfg.post_trade_refresh_lock = true;
            cfg.orphan_unwind_cooldown_ms = 30_000;
            cfg.max_order_usd = 50.0;
            let slip = cfg.orphan_unwind_slippage_bps;
            let p = SimVenuePort::new(a, 500.0).unwrap();
            let h = SimVenuePort::new(b, 500.0).unwrap();
            let hedge = first == LegRole::Primary;
            let recovery = if hedge { &h } else { &p };
            recovery.set_fast_book_max_age_ms(Some(5_000));
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1_000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let count = || p.submitted_orders().len() + h.submitted_orders().len();
            let mut used_books = Vec::new();
            for (arming, entry, exit_time, ahead_source) in schedule {
                for dt in [arming, entry] {
                    p.set_book(book(T0 + dt, "99.98", "100.00"));
                    h.set_book(book(T0 + dt, "100.20", "100.22"));
                    c.step_live(
                        &VirtualClock::new(T0 + dt),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
                }
                assert!(!p.position().is_zero() && !h.position().is_zero());
                let primary = book(T0 + exit_time - 50, "100.10", "100.12");
                let hedge_book = book(T0 + exit_time - 50, "100.00", "100.02");
                p.set_book(primary.clone());
                h.set_book(hedge_book.clone());
                recovery.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                recovery.push_outcome(SimOrderOutcome::FillFull);
                let mut b = if hedge {
                    book(T0 + exit_time, "100.01", "100.03")
                } else {
                    book(T0 + exit_time, "100.09", "100.11")
                };
                b.source_ms = T0 + ahead_source;
                assert!(b.source_ms > T0 + exit_time + 250);
                let out = c
                    .step_live(
                        &VirtualClock::new(T0 + exit_time),
                        |_, _, ts| {
                            recovery.set_book(b.clone());
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert!(
                    matches!(
                        out,
                        PairStepOutcome::PairedExecuted {
                            kind: "exit",
                            orphan_unwound,
                            residual,
                            ..
                        } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                    ),
                    "first={first:?} mode={mode} out={out:?}"
                );
                assert!(p.position().is_zero() && h.position().is_zero());
                let orders = recovery.submitted_orders();
                let unwind = orders.last().unwrap();
                assert!(unwind.reduce_only);
                assert_eq!(
                    unwind.limit_price,
                    protective_unwind_price(&b, unwind.is_buy, slip).unwrap()
                );
                used_books.push(b);
            }
            assert_eq!(count(), 10);

            let probes: Vec<(u64, NormalizedLegBook)> = match mode {
                "old_compensation" => vec![
                    (1_500, used_books[0].clone()),
                    (1_750, used_books[0].clone()),
                ],
                "last_compensation" => vec![
                    (1_500, used_books[1].clone()),
                    (1_750, used_books[1].clone()),
                ],
                "old_then_last" => vec![
                    (1_500, used_books[0].clone()),
                    (1_750, used_books[1].clone()),
                    (2_000, used_books[1].clone()),
                ],
                "reverse_pins_old" => vec![
                    // Re-poll second unwind (source=1400) first, then first unwind (source=1700).
                    (1_500, used_books[1].clone()),
                    (1_750, used_books[0].clone()),
                    (2_000, used_books[0].clone()),
                ],
                "fresh" => {
                    let mut q1 = used_books[1].clone();
                    q1.source_ms = T0 + 1_750;
                    let mut q2 = used_books[1].clone();
                    q2.source_ms = T0 + 1_800;
                    vec![(1_500, q1), (1_750, q2)]
                }
                _ => unreachable!(),
            };

            for (dt, mut q) in probes {
                q.receipt_ms = T0 + dt;
                if hedge {
                    p.set_book(book(T0 + dt, "99.78", "99.80"));
                    h.set_book(q);
                } else {
                    h.set_book(book(T0 + dt, "100.32", "100.34"));
                    p.set_book(q);
                }
                let _ = c
                    .step_live(
                        &VirtualClock::new(T0 + dt),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
            }

            if mode == "fresh" {
                assert_eq!(count(), 12, "fresh quotes must enter (first={first:?})");
                assert!(!p.position().is_zero() && !h.position().is_zero());
            } else {
                assert_eq!(
                    count(),
                    10,
                    "re-polled pinned unwind quotes must stay blocked (first={first:?}, mode={mode})"
                );
                assert!(p.position().is_zero() && h.position().is_zero());
            }
        }
    }
}

#[test]
fn kalman_hold_cap_survives_entry_and_quote_order_gates_without_mutating_filter() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
    let daily_loss = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(t0)).unwrap();

    for mode in [
        "ordered",
        "fx_block",
        "quote_block",
        "invalid_book",
        "no_filter",
    ] {
        for held_ms in [999_u64, 1_000, 1_001] {
            let mut cfg = mk_cfg(a.clone(), b.clone(), false).to_basis_core_config();
            cfg.max_hold_ms = 300_000;
            cfg.max_notional_usd = 20.0;
            cfg.max_total_notional_usd = 20.0;
            cfg.kalman_basis = (mode != "no_filter").then_some(KalmanBasisConfig {
                max_hold_ms_cap: 1_000,
                ..KalmanBasisConfig::default()
            });
            let mut engine = BasisCoreEngine::new(cfg, BasisLegConstraints::default()).unwrap();
            let init_primary = book(t0, "99.98", "100.00");
            let init_hedge = book(t0, "99.98", "100.00");
            let setup = BasisCoreBooksInput {
                now_ms: t0,
                primary: &init_primary,
                hedge: &init_hedge,
                daily_loss: &daily_loss,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            };
            let _ = engine.on_books_with_context(setup, BasisMarketContext::default());
            engine.reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);
            let prior_snap = engine.last_kalman_snapshot();

            let now = t0 + held_ms;
            let primary = book(now, "99.98", "100.00");
            let mut hedge = book(now, "100.20", "100.22");
            if mode == "invalid_book" {
                hedge.receipt_ms = 0;
            }
            let action = engine.on_books_with_context(
                BasisCoreBooksInput {
                    now_ms: now,
                    primary: &primary,
                    hedge: &hedge,
                    ..setup
                },
                BasisMarketContext {
                    entry_block_reason: (mode == "fx_block")
                        .then_some("cross_stablecoin_fx_blocked"),
                    quote_block_reason: (mode == "quote_block")
                        .then_some("hedge_book_time_regressed"),
                    ..BasisMarketContext::default()
                },
            );

            let expect_exit =
                matches!(mode, "ordered" | "fx_block" | "quote_block") && held_ms >= 1_000;
            if expect_exit {
                assert!(
                    matches!(
                        action,
                        BasisCoreAction::ExitPairIoc {
                            timed_out: true,
                            ..
                        }
                    ),
                    "expected timed-out exit for mode={mode} held_ms={held_ms}, got {action:?}"
                );
            } else {
                assert!(
                    matches!(action, BasisCoreAction::Hold { .. }),
                    "expected hold for mode={mode} held_ms={held_ms}, got {action:?}"
                );
            }
            if matches!(mode, "fx_block" | "quote_block" | "invalid_book") {
                assert_eq!(
                    engine.last_kalman_snapshot(),
                    prior_snap,
                    "blocked/invalid frame must not mutate Kalman filter (mode={mode} held_ms={held_ms})"
                );
            }
        }
    }
}
