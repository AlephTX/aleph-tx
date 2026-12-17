//! Permanent regressions for `review-9509a8dc` (P1-1 promoted duplicate valuation,
//! P1-2/P2-1 unified traded-book recording across timeout/single/future/FX/fallback paths,
//! and P2-2 out-of-range hedge jump-velocity tracking under pin-capacity overflow).

use super::*;
use crate::runtime::pair_basis_portfolio::{
    SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::strategy::basis_core::BasisToxicityGuardConfig;
use aleph_domain::VirtualClock;
use rust_decimal::prelude::ToPrimitive;

fn mk_pair_slot(
    name: &str,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let primary = mk_spec(VenueKind::Arcus, &format!("{name}-USD"), 0.0, 2.25, 0);
    let hedge = mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}"), 0.30, 0.90, 0);
    let mut cfg = mk_cfg(primary.clone(), hedge.clone(), false);
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.pair_id = format!("test_{name}");
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    cfg.max_order_usd = 50.0;
    let p = SimVenuePort::new(primary, 500.0).unwrap();
    let h = SimVenuePort::new(hedge, 500.0).unwrap();
    let c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    (c, p, h)
}

#[tokio::test]
async fn promoted_duplicate_valuation_blocks_sibling_caps_across_36_case_matrix() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for rx in [380_u64, 399, 400, 401] {
        for mode in ["same", "conflict", "new"] {
            for gate in ["portfolio", "primary", "hedge"] {
                let (mut c, p, h) = mk_pair_slot("NVDA");
                let (sib, p1, h1) = mk_pair_slot("AAPL");
                p.set_position(Decimal::new(4, 1));
                h.set_position(Decimal::new(-4, 1));
                c.reconcile_from_venues(T0 + 250).await.unwrap();

                let mut pa = book(T0 + 400, "100.10", "100.12");
                pa.bid_sz = Decimal::new(2, 1);
                pa.bids[0].1 = pa.bid_sz;
                let mut ha = book(T0 + 400, "100.00", "100.02");
                ha.source_ms = T0 + 300;
                p.set_book(pa);
                h.set_book(ha);
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);

                let mut b = book(T0 + rx, "110.00", "110.02");
                b.source_ms = T0 + 350;
                let out = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| {
                            h.set_book(b.clone());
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
                    "rx={rx} mode={mode} gate={gate}: {out:?}"
                );
                assert_eq!(p.position(), Decimal::new(2, 1));
                assert_eq!(p.position(), -h.position());
                let used = h.submitted_orders().last().unwrap().clone();
                assert!(used.reduce_only && used.is_buy);
                assert_eq!(
                    used.limit_price,
                    protective_unwind_price(&b, used.is_buy, 25.0).unwrap()
                );

                // Even immediately after partial exit (before re-poll), residual valuation reflects $110.01.
                let actual = p.position().to_f64().unwrap() * 110.01;
                assert!(
                    c.open_notional_usd() >= actual - 1e-6,
                    "rx={rx} mode={mode} gate={gate}: immediate open_notional={} < {actual}",
                    c.open_notional_usd()
                );

                let obs_before = c.metrics().valid_observations;
                b.receipt_ms = T0 + 600;
                if mode == "conflict" {
                    b.bid_sz += Decimal::ONE;
                    b.bids[0].1 = b.bid_sz;
                }
                if mode == "new" {
                    b.source_ms = T0 + 550;
                }
                p.set_book(book(T0 + 600, "110.00", "110.02"));
                h.set_book(b);
                let _ = c
                    .step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
                    .await
                    .unwrap();
                assert_eq!(p.position(), Decimal::new(2, 1));
                let seen = c.open_notional_usd();
                assert!(
                    seen >= actual - 1e-6,
                    "rx={rx} mode={mode} gate={gate}: valued={seen} < actual={actual}"
                );
                let obs_added = c.metrics().valid_observations - obs_before;
                if mode == "conflict" {
                    assert_eq!(obs_added, 0, "conflict must not add valid_observations");
                } else {
                    assert_eq!(obs_added, 1, "rx={rx} mode={mode} must record valid obs");
                }

                let mut coords = [c, sib];
                p1.set_book(book(T0 + 600, "99.98", "100.00"));
                h1.set_book(book(T0 + 600, "100.20", "100.22"));
                let s = SiblingBudgetSnapshot::capture(
                    &coords,
                    1,
                    coords[1].config().primary.venue.as_str(),
                    coords[1].config().hedge.venue.as_str(),
                );
                let sib_out = coords[1]
                    .step_live_with_valuation(&VirtualClock::new(T0 + 600), fx, |ts, v| {
                        let (win, agg, op, oh) = s.with_slot(v);
                        portfolio_notional_entry_block_reason(
                            win,
                            ts,
                            agg,
                            20.0,
                            if gate == "portfolio" { 41.0 } else { 90.0 },
                            gate != "primary" || op + 20.0 <= 41.0,
                            gate != "hedge" || oh + 20.0 <= 41.0,
                        )
                    })
                    .await
                    .unwrap();
                let orders = p1.submitted_orders().len() + h1.submitted_orders().len();
                assert_eq!(
                    orders, 0,
                    "rx={rx} mode={mode} gate={gate}: sibling breached $41 cap: {sib_out:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn promoted_duplicate_lower_price_never_drops_valuation_across_repolls_until_fresh() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let (mut c, p, h) = mk_pair_slot("NVDA");
    let (sib, p1, h1) = mk_pair_slot("AAPL");
    p.set_position(Decimal::new(4, 1));
    h.set_position(Decimal::new(-4, 1));
    c.reconcile_from_venues(T0 + 250).await.unwrap();

    let mut pa = book(T0 + 400, "100.10", "100.12");
    pa.bid_sz = Decimal::new(2, 1);
    pa.bids[0].1 = pa.bid_sz;
    let mut ha = book(T0 + 400, "100.00", "100.02");
    ha.source_ms = T0 + 300;
    p.set_book(pa);
    h.set_book(ha);
    h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    h.push_outcome(SimOrderOutcome::FillFull);

    // Lower-price TimeRegressed unwind book (mid=80.01 < 100.01, rx=380 < 400).
    let mut b = book(T0 + 380, "80.00", "80.02");
    b.source_ms = T0 + 350;
    let _ = c
        .step_live(
            &VirtualClock::new(T0 + 500),
            |_, _, ts| {
                h.set_book(b.clone());
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!((c.open_notional_usd() - 20.002).abs() < 1e-6);

    // 1st AND 2nd re-polls of earlier-received lower duplicate MUST NEVER drop valuation or extend expiry.
    for dt in [600_u64, 650] {
        let mut repoll = b.clone();
        repoll.receipt_ms = T0 + dt;
        p.set_book(book(T0 + dt, "80.00", "80.02"));
        h.set_book(repoll);
        let _ = c
            .step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
            .await
            .unwrap();
        assert!(
            (c.open_notional_usd() - 20.002).abs() < 1e-6,
            "dt={dt}: lower earlier-received duplicate dropped valuation to {}",
            c.open_notional_usd()
        );
    }

    // Genuine Fresh quote lowers valuation cleanly and frees sibling capacity under $38 cap.
    let mut fresh = book(T0 + 700, "80.00", "80.02");
    fresh.source_ms = T0 + 550;
    p.set_book(book(T0 + 700, "80.00", "80.02"));
    h.set_book(fresh);
    let _ = c
        .step_live(&VirtualClock::new(T0 + 700), fx, |_| None)
        .await
        .unwrap();
    assert!((c.open_notional_usd() - 16.002).abs() < 1e-6);

    let mut coords = [c, sib];
    p1.set_book(book(T0 + 700, "99.98", "100.00"));
    h1.set_book(book(T0 + 700, "100.20", "100.22"));
    let s = SiblingBudgetSnapshot::capture(
        &coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    let sib_out = coords[1]
        .step_live_with_valuation(&VirtualClock::new(T0 + 700), fx, |ts, v| {
            let (win, agg, _, _) = s.with_slot(v);
            portfolio_notional_entry_block_reason(win, ts, agg, 20.0, 38.0, true, true)
        })
        .await
        .unwrap();
    assert!(matches!(
        sib_out,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
}

#[tokio::test]
async fn unified_traded_book_recording_blocks_repoll_across_72_case_matrix() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for path in ["timeout", "single", "future"] {
        for hedge in [false, true] {
            for persist in [0_u64, 250] {
                let rxs: &[u64] = if path == "future" {
                    &[500, 900]
                } else {
                    &[380, 400]
                };
                for &rx in rxs {
                    for mode in ["same", "conflict", "fresh"] {
                        let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
                        let bspec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
                        let mut cfg = mk_cfg(a.clone(), bspec.clone(), false);
                        cfg.first_leg_override = Some(if hedge {
                            LegRole::Primary
                        } else {
                            LegRole::Hedge
                        });
                        cfg.persist_ms = persist;
                        cfg.post_trade_refresh_lock = true;
                        cfg.max_order_usd = 50.0;

                        let p = SimVenuePort::new(a, 500.0).unwrap();
                        let h = SimVenuePort::new(bspec, 500.0).unwrap();
                        let used = if hedge { &h } else { &p };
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
                        if path != "single" {
                            let dts: &[u64] = if persist == 0 { &[250] } else { &[0, 250] };
                            for &dt in dts {
                                p.set_book(book(T0 + dt, "99.98", "100.00"));
                                h.set_book(book(T0 + dt, "100.20", "100.22"));
                                c.step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                                    .await
                                    .unwrap();
                            }
                            assert_eq!(count(), 2);
                        }

                        let base = if path == "timeout" {
                            T0 + 3_599_800
                        } else {
                            T0
                        };
                        let mut a_book = book(base + 400, "100.00", "100.02");
                        a_book.source_ms = base + 300;
                        if path != "future" {
                            p.set_book(a_book.clone());
                            h.set_book(a_book.clone());
                            c.step_live(&VirtualClock::new(base + 400), fx, |_| None)
                                .await
                                .unwrap();
                            if path == "timeout" {
                                assert!(
                                    !p.position().is_zero(),
                                    "must still be open before timeout"
                                );
                            }
                        }
                        if path == "single" {
                            used.set_position(if hedge {
                                Decimal::new(-2, 1)
                            } else {
                                Decimal::new(2, 1)
                            });
                            c.reconcile_from_venues(base + 450).await.unwrap();
                        }

                        let mut b = if hedge {
                            book(base + rx, "100.01", "100.03")
                        } else {
                            book(base + rx, "100.09", "100.11")
                        };
                        b.source_ms = base + 350;
                        p.set_book(book(base + 500, "100.10", "100.12"));
                        h.set_book(book(base + 500, "100.00", "100.02"));
                        if path == "future" {
                            let mut pa = book(base + 400, "100.10", "100.12");
                            pa.source_ms = base + 300;
                            p.set_book(pa);
                            h.set_book(a_book);
                            used.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                            used.push_outcome(SimOrderOutcome::FillFull);
                        } else {
                            used.set_book(b.clone());
                        }
                        let obs = c.metrics().valid_observations;
                        let res = c
                            .step_live(
                                &VirtualClock::new(base + 500),
                                |_, _, ts| {
                                    if path == "future" {
                                        used.set_book(b.clone());
                                    }
                                    Some(FxQuote::new(1.0, 1.0, ts))
                                },
                                |_| None,
                            )
                            .await
                            .unwrap();
                        let pre = count();
                        assert_eq!(
                            pre,
                            match path {
                                "future" => 5,
                                "timeout" => 4,
                                _ => 1,
                            },
                            "path={path} hedge={hedge} persist={persist} rx={rx} mode={mode}: {res:?}"
                        );
                        assert!(p.position().is_zero() && h.position().is_zero());
                        assert!(used.submitted_orders().last().unwrap().reduce_only);
                        if path == "future" {
                            assert_eq!(
                                used.submitted_orders().last().unwrap().limit_price,
                                protective_unwind_price(&b, hedge, 25.0).unwrap()
                            );
                        }
                        if path != "future" && rx == 380 {
                            assert_eq!(c.metrics().valid_observations, obs);
                        }

                        let mut steps = Vec::new();
                        let repoll_dts: &[u64] = if persist == 0 { &[1000] } else { &[1000, 1250] };
                        for &dt in repoll_dts {
                            let mut q = b.clone();
                            q.receipt_ms = base + dt;
                            if mode == "fresh" {
                                q.source_ms = base + 950;
                            }
                            if mode == "conflict" {
                                q.bid_sz += Decimal::ONE;
                                q.bids[0].1 = q.bid_sz;
                            }
                            if hedge {
                                h.set_book(q);
                                p.set_book(book(base + dt, "99.78", "99.80"));
                            } else {
                                p.set_book(q);
                                h.set_book(book(base + dt, "100.32", "100.34"));
                            }
                            let out = c
                                .step_live(&VirtualClock::new(base + dt), fx, |_| None)
                                .await
                                .unwrap();
                            steps.push(match out {
                                PairStepOutcome::Hold { reason } => reason,
                                PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
                                other => format!("other:{other:?}"),
                            });
                        }

                        let after_flat = count() - pre;
                        let conflict_reason = if hedge {
                            "hedge_book_same_ms_conflict"
                        } else {
                            "primary_book_same_ms_conflict"
                        };
                        match mode {
                            "same" => {
                                assert_eq!(
                                    after_flat, 0,
                                    "path={path} hedge={hedge} persist={persist} rx={rx} mode=same reopened: {steps:?}"
                                );
                                assert!(
                                    steps.iter().all(|s| s == "awaiting_post_trade_refresh"),
                                    "path={path} hedge={hedge} persist={persist} rx={rx} mode=same steps={steps:?}"
                                );
                            }
                            "conflict" => {
                                assert_eq!(
                                    after_flat, 0,
                                    "path={path} hedge={hedge} persist={persist} rx={rx} mode=conflict reopened: {steps:?}"
                                );
                                assert!(
                                    steps.iter().all(|s| s == conflict_reason),
                                    "path={path} hedge={hedge} persist={persist} rx={rx} mode=conflict steps={steps:?}"
                                );
                            }
                            "fresh" => {
                                assert_eq!(
                                    after_flat, 2,
                                    "path={path} hedge={hedge} persist={persist} rx={rx} mode=fresh blocked: {steps:?}"
                                );
                                assert_eq!(steps.last().map(String::as_str), Some("enter"));
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn traded_book_recording_preserves_raw_fx_books_direct_future_rx_and_unwind_fallback() {
    // 1) Cross-stablecoin FX != 1.0: pinning raw primary book avoids false SameSourceConflict.
    for path in ["timeout", "single"] {
        let mut a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
        a.settlement_currency = Some("USDG".to_owned());
        let mut bspec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
        bspec.settlement_currency = Some("USDC".to_owned());
        let mut cfg = mk_cfg(a.clone(), bspec.clone(), false);
        cfg.first_leg_override = Some(LegRole::Hedge);
        cfg.max_order_usd = 50.0;
        let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0020, 1.0000, ts));
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(bspec, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        if path == "timeout" {
            p.set_book(book(T0 + 250, "99.70", "99.72"));
            h.set_book(book(T0 + 250, "100.20", "100.22"));
            let _ = c
                .step_live(&VirtualClock::new(T0 + 250), fx, |_| None)
                .await
                .unwrap();
        }
        let base = if path == "timeout" {
            T0 + 3_599_800
        } else {
            T0
        };
        let mut init = book(base + 400, "99.80", "99.82");
        init.source_ms = base + 300;
        p.set_book(init.clone());
        h.set_book(book(base + 400, "100.00", "100.02"));
        let _ = c
            .step_live(&VirtualClock::new(base + 400), fx, |_| None)
            .await
            .unwrap();
        if path == "timeout" {
            assert!(!p.position().is_zero(), "must still be open before timeout");
        }
        if path == "single" {
            p.set_position(Decimal::new(2, 1));
            c.reconcile_from_venues(base + 450).await.unwrap();
        }
        // Raw primary book has TimeRegressed receipt=380 (passes abs book_problem, fails order).
        let mut b = book(base + 380, "99.90", "99.92");
        b.source_ms = base + 350;
        p.set_book(b.clone());
        h.set_book(book(base + 500, "100.00", "100.02"));
        let out_close = c
            .step_live(&VirtualClock::new(base + 500), fx, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(
                out_close,
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
                    | PairStepOutcome::SingleLegReduced { .. }
            ),
            "path={path}: expected close on b, got {out_close:?}"
        );
        assert!(p.position().is_zero() && h.position().is_zero());

        // Exact raw re-poll MUST classify as SameSourceDuplicate -> awaiting_post_trade_refresh (NOT conflict!).
        let mut repoll = b.clone();
        repoll.receipt_ms = base + 1000;
        p.set_book(repoll);
        h.set_book(book(base + 1000, "100.32", "100.34"));
        let out_dup = c
            .step_live(&VirtualClock::new(base + 1000), fx, |_| None)
            .await
            .unwrap();
        assert_eq!(
            out_dup,
            PairStepOutcome::Hold {
                reason: "awaiting_post_trade_refresh".to_owned()
            },
            "path={path}: FX-scaled pin caused false conflict: {out_dup:?}"
        );

        // Modified raw primary book at same source_ms MUST trigger primary_book_same_ms_conflict.
        let mut conflict = b.clone();
        conflict.receipt_ms = base + 1050;
        conflict.bid_sz += Decimal::ONE;
        conflict.bids[0].1 = conflict.bid_sz;
        p.set_book(conflict);
        h.set_book(book(base + 1050, "100.32", "100.34"));
        let out_conflict = c
            .step_live(&VirtualClock::new(base + 1050), fx, |_| None)
            .await
            .unwrap();
        assert_eq!(
            out_conflict,
            PairStepOutcome::Hold {
                reason: "primary_book_same_ms_conflict".to_owned()
            },
            "path={path}: modified raw primary must conflict: {out_conflict:?}"
        );

        // Fresh raw primary frame enters cleanly.
        let mut fresh = book(base + 1100, "99.70", "99.72");
        fresh.source_ms = base + 950;
        p.set_book(fresh);
        h.set_book(book(base + 1100, "100.32", "100.34"));
        let out_fresh = c
            .step_live(&VirtualClock::new(base + 1100), fx, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(
                out_fresh,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ),
            "path={path}: fresh entry blocked: {out_fresh:?}"
        );
    }

    // 2) Orphan unwind fallback when live_rec_book is None pins TimeRegressed fallback_book.
    let (mut c, p, h) = mk_pair_slot("NVDA");
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.20", "100.22"));
    let _ = c
        .step_live(&VirtualClock::new(T0), fx, |_| None)
        .await
        .unwrap();
    let base = T0 + 3_599_550;
    let mut a = book(base + 400, "100.00", "100.02");
    a.source_ms = base + 300;
    p.set_book(a.clone());
    h.set_book(a);
    let _ = c
        .step_live(&VirtualClock::new(base + 400), fx, |_| None)
        .await
        .unwrap();
    assert!(!p.position().is_zero(), "must still be open before timeout");
    let mut fb = book(base + 380, "100.01", "100.03");
    fb.source_ms = base + 350;
    p.set_book(book(base + 500, "100.10", "100.12"));
    h.set_book(fb.clone());
    h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    h.push_outcome(SimOrderOutcome::FillFull);
    let ex = c
        .step_live(
            &VirtualClock::new(base + 500),
            |_, _, ts| {
                h.clear_book();
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        ex,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(p.position().is_zero() && h.position().is_zero());

    let mut repoll = fb;
    repoll.receipt_ms = base + 1000;
    p.set_book(book(base + 1000, "99.78", "99.80"));
    h.set_book(repoll);
    let hold = c
        .step_live(&VirtualClock::new(base + 1000), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(
        hold,
        PairStepOutcome::Hold {
            reason: "awaiting_post_trade_refresh".to_owned()
        }
    );
}

#[tokio::test]
async fn pin_overflow_keeps_out_of_range_hedge_jump_samples_across_10_case_matrix() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for n in [64_u64, 65] {
        for mode in ["flash", "normal", "expired", "no_primary", "in_range"] {
            let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
            let b_spec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, 0);
            let mut cfg = mk_cfg(a.clone(), b_spec.clone(), false);
            cfg.first_leg_override = Some(LegRole::Primary);
            cfg.persist_ms = 0;
            cfg.post_trade_refresh_lock = true;
            cfg.orphan_unwind_cooldown_ms = 0;
            cfg.max_order_usd = 50.0;
            cfg.toxicity_guard = BasisToxicityGuardConfig {
                enabled: true,
                jump_window_ms: 1_000,
                max_hedge_abs_move_bps: 50.0,
                ..BasisToxicityGuardConfig::default()
            };
            let p = SimVenuePort::new(a, 1_000.0).unwrap();
            let h = SimVenuePort::new(b_spec, 1_000.0).unwrap();
            h.set_fast_book_max_age_ms(Some(5_000));
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1_000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let future = T0 + 86_400_000;
            for i in 0..n {
                let t_in = T0 + i * 2_000;
                p.set_book(book(t_in, "99.98", "100.00"));
                h.set_book(book(t_in, "100.20", "100.22"));
                let ent = c
                    .step_live(&VirtualClock::new(t_in), fx, |_| None)
                    .await
                    .unwrap();
                assert!(matches!(
                    ent,
                    PairStepOutcome::PairedExecuted { kind: "enter", .. }
                ));

                let t_ex = t_in + 500;
                p.set_book(book(t_ex, "100.10", "100.12"));
                h.set_book(book(t_ex, "100.00", "100.02"));
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);
                let mut b = book(t_ex, "100.01", "100.03");
                b.source_ms = future + i;
                let ex = c
                    .step_live(
                        &VirtualClock::new(t_ex),
                        |_, _, ts| {
                            h.set_book(b.clone());
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    ex,
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        orphan_unwound,
                        residual,
                        ..
                    } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                ));
            }

            let t = match mode {
                "expired" => future - 2_000,
                "in_range" => future + 64,
                _ => future - 100,
            };
            let (bid, ask) = if mode == "normal" {
                ("100.20", "100.22")
            } else {
                ("101.00", "101.02")
            };
            if mode == "no_primary" {
                p.clear_book();
            } else {
                p.set_book(book(t, bid, ask));
            }
            h.set_book(book(t, bid, ask));
            let _ = c.step_live(&VirtualClock::new(t), fx, |_| None).await;
            assert!(p.position().is_zero() && h.position().is_zero());

            let t_heal = future + 66;
            p.set_book(book(t_heal, "99.98", "100.00"));
            h.set_book(book(t_heal, "100.20", "100.22"));
            let pre = p.submitted_orders().len() + h.submitted_orders().len();
            let out = c
                .step_live(&VirtualClock::new(t_heal), fx, |_| None)
                .await
                .unwrap();
            let orders = p.submitted_orders().len() + h.submitted_orders().len() - pre;
            let expect_jump_block =
                matches!(mode, "flash" | "no_primary") || (mode == "in_range" && n == 64);
            if expect_jump_block {
                assert_eq!(
                    out,
                    PairStepOutcome::Hold {
                        reason: "toxicity_hedge_jump_velocity".to_owned()
                    },
                    "n={n} mode={mode}: failed to catch jump"
                );
                assert_eq!(orders, 0);
            } else {
                assert!(
                    matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
                    "n={n} mode={mode}: unexpected block {out:?}"
                );
                assert_eq!(orders, 2);
            }
        }
    }
}
