//! Adversarial regressions for Milestone 9:
//! - Pillar 9A: Size-aware multi-level L2 VWAP passive-exit supervision (`hedge_book_allows_exit`
//!   & `book_crossing_vwap_within_limit` across blocking & non-blocking supervision).
//! - Pillar 9B: Zero-blocking pre-dispatch voluntary-exit (`!timed_out`) SHM fast-book & live FX
//!   revalidation (`ExitGuard`) for both IOC and initial Passive `PostOnly` exits, while keeping
//!   mandatory `timed_out`, `forced_residual_exit`, and Priority 0 reductions 100% exempt.

use super::*;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{OrderTimeInForce, VenueKind, VenueOrderStatus};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::passive::nonblocking::{
    ActivePassiveExit, poll_passive_exit_once,
};
use crate::strategy::pair_basis::passive::supervise_resting_passive_leg1;
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome, test_support};
use aleph_domain::VirtualClock;
use aleph_exec::journal::ExecutionJournal;
use std::str::FromStr;
use std::time::Duration;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "10", ask, "10")
}

fn mk_l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let bids_v: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, s)| (d(p), d(s))).collect();
    let asks_v: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, s)| (d(p), d(s))).collect();
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: bids_v[0].0,
        bid_sz: bids_v[0].1,
        ask_px: asks_v[0].0,
        ask_sz: asks_v[0].1,
        bids: bids_v,
        asks: asks_v,
    }
}

fn make_pair(
    cross_stablecoin: bool,
    tweak: impl FnOnce(&mut PairBasisConfig),
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut a = test_support::test_spec(VenueKind::Arcus, "NVDA-USD");
    a.settlement_currency = Some(if cross_stablecoin { "USDG" } else { "USDC" }.into());
    a.maker_fee_bps = 0.0;
    a.taker_fee_bps = 1.0;
    a.step_size = d("0.01");
    a.min_order_size = d("0.01");
    a.min_order_notional_usd = 10.0;
    let mut b = test_support::test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    b.settlement_currency = Some("USDC".into());
    b.maker_fee_bps = 0.3;
    b.taker_fee_bps = 0.9;
    b.step_size = d("0.01");
    b.min_order_size = d("0.01");
    b.min_order_notional_usd = 10.0;
    let mut cfg = test_support::test_cfg("m9_exit_guard", a.clone(), b.clone());
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.entry_bp = 10.0;
    cfg.exit_bp = 5.0;
    cfg.slippage_bps = 80.0;
    cfg.orphan_unwind_slippage_bps = 100.0;
    cfg.max_order_usd = 100.0;
    cfg.max_notional_usd = 150.0;
    cfg.max_total_notional_usd = 150.0;
    cfg.clip_usd = 50.0;
    cfg.persist_ms = 0;
    cfg.post_trade_refresh_lock = false;
    cfg.max_hold_ms = 60_000;
    cfg.passive_exit_wait_ms = 0;
    cfg.passive_exit_cancel_edge_floor_bps = 2.0;
    cfg.leg2_liquidity_guard.enabled = false;
    tweak(&mut cfg);
    let p = SimVenuePort::new(a, 1_000.0).unwrap();
    let h = SimVenuePort::new(b, 1_000.0).unwrap();
    let coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 2_000.0, 20_800, None).unwrap();
    (coord, p, h)
}

#[test]
fn l2_vwap_passive_exit_guard_rejects_dust_l1_stub_thin_depth_and_unsorted_books() {
    let ts = 1_797_400_000_000_u64;
    // 1. Dust L1 bid stub (`0.01 @ 100.15`, +15bp vs limit 100.00) backed by gapped L2
    //    (`20.0 @ 99.50`, -50bp): for qty=1.0 VWAP is ~99.5065 (-49.35bp < 3.0bp) -> FALSE!
    let stub_bids = mk_l2_book(
        ts,
        &[("100.15", "0.01"), ("99.50", "20.0")],
        &[("100.17", "10.0")],
    );
    assert!(!hedge_book_allows_exit(
        &stub_bids,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        d("1.00"),
        3.0,
    ));
    // A smaller unhedged target qty=0.01 fully covered by L1 clears the threshold -> TRUE!
    assert!(hedge_book_allows_exit(
        &stub_bids,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        d("0.01"),
        3.0,
    ));

    // 2. Mirror sell-Leg-1 / buy-Leg-2 asks dust stub (`0.01 @ 99.85`, +15bp vs limit 100.00)
    //    backed by gapped L2 (`20.0 @ 100.50`, -50bp), including LegRole::Hedge FX scaling.
    let stub_asks = mk_l2_book(
        ts,
        &[("99.83", "10.0")],
        &[("99.85", "0.01"), ("100.50", "20.0")],
    );
    assert!(!hedge_book_allows_exit(
        &stub_asks,
        LegRole::Hedge,
        d("1.001"),
        false,
        d("100.10"),
        d("1.00"),
        3.0,
    ));
    assert!(hedge_book_allows_exit(
        &stub_asks,
        LegRole::Hedge,
        d("1.001"),
        false,
        d("100.10"),
        d("0.01"),
        3.0,
    ));

    // 3. Insufficient total displayed L2 depth (`0.50 < 1.00`) AND L1-only (`bids = []`) fail closed.
    let thin_l2 = mk_l2_book(
        ts,
        &[("100.20", "0.25"), ("100.15", "0.25")],
        &[("100.22", "10.0")],
    );
    assert!(!hedge_book_allows_exit(
        &thin_l2,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        d("1.00"),
        3.0,
    ));
    let mut thin_l1_only = mk_book(ts, "100.20", "100.22");
    thin_l1_only.bid_sz = d("0.50");
    thin_l1_only.bids.clear();
    assert!(!hedge_book_allows_exit(
        &thin_l1_only,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        d("1.00"),
        3.0,
    ));
    assert!(hedge_book_allows_exit(
        &thin_l1_only,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        d("0.50"),
        3.0,
    ));

    // 4. Unsorted / BBO-violating L2 levels fail closed (cannot inflate VWAP).
    let mut corrupt_bids = mk_l2_book(
        ts,
        &[("100.00", "0.10"), ("105.00", "10.0")],
        &[("100.02", "10.0")],
    );
    corrupt_bids.bid_px = d("100.00");
    assert_eq!(
        book_crossing_vwap_within_limit(&corrupt_bids, false, None, d("1.00")),
        None
    );
    let mut corrupt_asks = mk_l2_book(
        ts,
        &[("99.98", "10.0")],
        &[("100.02", "0.10"), ("99.50", "10.0")],
    );
    corrupt_asks.ask_px = d("100.02");
    assert_eq!(
        book_crossing_vwap_within_limit(&corrupt_asks, true, None, d("1.00")),
        None
    );

    // 5. Zero remaining_qty, non-positive scale, and overflow fail closed without panic.
    assert!(!hedge_book_allows_exit(
        &stub_bids,
        LegRole::Primary,
        Decimal::ONE,
        true,
        d("100.00"),
        Decimal::ZERO,
        3.0,
    ));
    assert!(!hedge_book_allows_exit(
        &stub_bids,
        LegRole::Hedge,
        Decimal::ZERO,
        true,
        d("100.00"),
        d("0.01"),
        3.0,
    ));
    let mut huge = mk_book(ts, "100.00", "100.02");
    huge.ask_px = Decimal::MAX;
    huge.asks[0].0 = Decimal::MAX;
    assert!(!hedge_book_allows_exit(
        &huge,
        LegRole::Hedge,
        d("1.002"),
        false,
        d("100.00"),
        d("0.10"),
        0.0,
    ));
}

#[tokio::test]
async fn blocking_and_nonblocking_passive_supervision_cancel_on_l1_dust_stub_and_respect_partial_fill()
 {
    let t0 = 1_797_400_000_000_u64;
    let spec = |v: VenueKind, m: &str| {
        let mut s = test_support::test_spec(v, m);
        s.settlement_currency = Some("USDC".into());
        s
    };

    // Blocking supervision cancels immediately on both zero-fill and unhedged 0.49/0.50 partial
    // fill when `second_leg` depth behind a 0.01 L1 stub cannot profitably cover full `req.qty`.
    for initial_filled in [Decimal::ZERO, d("0.49")] {
        let p = SimVenuePort::new(spec(VenueKind::TradeXyz, "xyz:NVDA"), 500.0).unwrap();
        let h = SimVenuePort::new(spec(VenueKind::Entropy, "io:NVDA"), 500.0).unwrap();
        h.set_fast_book_max_age_ms(Some(5_000));
        h.set_book(mk_l2_book(
            t0,
            &[("99.83", "10.0")],
            &[("99.85", "0.01"), ("100.60", "20.0")],
        ));
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: if initial_filled > Decimal::ZERO {
                d("0.98")
            } else {
                Decimal::ZERO
            },
        });
        let req = VenueOrderReq {
            client_order_id: "m9-block-stub".into(),
            is_buy: false,
            qty: d("0.50"),
            limit_price: d("100.00"),
            tif: OrderTimeInForce::PostOnly,
            reduce_only: true,
        };
        let mut initial = p.submit_order(&req).await.unwrap();
        initial.filled_qty = initial_filled;
        let settled = supervise_resting_passive_leg1(
            &p,
            &h,
            initial,
            &req,
            LegRole::Primary,
            Decimal::ONE,
            2_000,
            5.0,
            2.0,
            t0,
        )
        .await
        .unwrap();
        assert_eq!(
            settled.status,
            if initial_filled > Decimal::ZERO {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Rejected
            }
        );
        assert_eq!(
            p.cancel_calls(),
            1,
            "initial_filled={initial_filled}: unhedged 0.50 exposure must cancel immediately: {settled:?}"
        );
    }

    // Non-blocking supervision (Carbon R7 P1-1): an unhedged 0.49/0.50 resting partial fill MUST
    // still evaluate L2 VWAP over full unhedged `req.qty = 0.50` — canceling immediately on a 0.01
    // L1 stub + gapped L2 (or thin 0.01 total depth), and staying resting only when full 0.50 is
    // profitably covered on `second_leg`.
    let req = VenueOrderReq {
        client_order_id: "m9-nb-stub".into(),
        is_buy: false,
        qty: d("0.50"),
        limit_price: d("100.00"),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    };
    let now_mono = std::time::Instant::now();
    for (label, hedge_asks, expect_cancel) in [
        (
            "dust_stub_gapped_l2",
            vec![("99.85", "0.01"), ("100.60", "20.0")],
            true,
        ),
        ("thin_total_depth_lt_filled", vec![("99.85", "0.01")], true),
        (
            "healthy_full_depth",
            vec![("99.85", "0.50"), ("99.86", "10.0")],
            false,
        ),
    ] {
        let p2 = SimVenuePort::new(spec(VenueKind::TradeXyz, "xyz:NVDA"), 500.0).unwrap();
        let h2 = SimVenuePort::new(spec(VenueKind::Entropy, "io:NVDA"), 500.0).unwrap();
        h2.set_fast_book_max_age_ms(Some(5_000));
        h2.set_book(mk_l2_book(t0, &[("99.83", "10.0")], &hedge_asks));
        p2.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: d("0.98"),
        });
        let init2 = p2.submit_order(&req).await.unwrap();
        let mut partial_state = ActivePassiveExit::new(
            req.clone(),
            VenueOrderResult {
                filled_qty: d("0.49"),
                ..init2
            },
            LegRole::Primary,
            Decimal::ONE,
            2_000,
            5.0,
            2.0,
            now_mono,
            true,
        );
        let step = poll_passive_exit_once(&mut partial_state, &p2, &h2, t0 + 10, now_mono)
            .await
            .unwrap();
        if expect_cancel {
            assert_eq!(
                p2.cancel_calls(),
                1,
                "{label}: unhedged 0.49/0.50 partial fill must cancel immediately: {step:?}"
            );
        } else {
            assert!(
                matches!(
                    step,
                    crate::strategy::pair_basis::passive::nonblocking::PassiveStepResult::StillActive { .. }
                ),
                "{label}: healthy full 0.50 depth must stay resting: {step:?}"
            );
            assert_eq!(p2.cancel_calls(), 0, "{label}");
        }
    }
}

#[tokio::test]
async fn pre_dispatch_voluntary_ioc_exit_blocks_on_shm_decay_dust_l1_gap_and_fx_loss() {
    let t0 = 1_797_400_000_000_u64;

    // Cases A..D: Same-currency SHM fast-book shifts between decision and IOC wire send.
    for (label, expected_reason, fresh_hedge) in [
        (
            "edge_evaporated",
            "pre_dispatch_exit_edge_evaporated",
            mk_book(t0 + 210, "100.07", "100.09"),
        ),
        (
            "dust_l1_gapped_l2",
            "pre_dispatch_exit_edge_evaporated",
            mk_l2_book(
                t0 + 210,
                &[("99.96", "10.0")],
                &[("99.98", "0.01"), ("100.40", "20.0")],
            ),
        ),
        (
            "leg2_thin_book",
            "pre_dispatch_exit_leg2_thin_book",
            mk_l2_book(t0 + 210, &[("99.96", "10.0")], &[("99.98", "0.10")]),
        ),
        ("same_source_conflict", "hedge_book_same_ms_conflict", {
            let mut conflict = mk_book(t0 + 200, "100.04", "100.06");
            conflict.source_ms = t0 + 200;
            conflict
        }),
    ] {
        let (mut coord, p, h) = make_pair(true, |_| {});
        p.set_position(d("0.50"));
        h.set_position(d("-0.50"));
        coord.reconcile_from_venues(t0).await.unwrap();
        p.set_fast_book_max_age_ms(Some(5_000));
        h.set_fast_book_max_age_ms(Some(5_000));

        // Decision books show +10bp exit edge (sell Primary 100.10, buy Hedge 100.00).
        p.set_book(mk_book(t0 + 200, "100.10", "100.12"));
        h.set_book(mk_book(t0 + 200, "99.98", "100.00"));
        let swapped = std::sync::atomic::AtomicBool::new(false);
        let out = coord
            .step_live(
                &VirtualClock::new(t0 + 210),
                |_, _, ts| {
                    if swapped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        h.set_book(fresh_hedge.clone());
                    }
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            PairStepOutcome::Hold {
                reason: expected_reason.to_owned()
            },
            "{label}: expected {expected_reason}, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty(), "{label}: zero wire orders");
        assert!(h.submitted_orders().is_empty(), "{label}: zero wire orders");
        assert!(!coord.core().in_flight(), "{label}: in_flight cleared");
        assert_eq!(p.position(), d("0.50"), "{label}");
        assert_eq!(h.position(), d("-0.50"), "{label}");
    }

    // Case E: Cross-stablecoin live FX drops out (`None`) between decision and IOC wire send.
    let (mut coord, p, h) = make_pair(true, |_| {});
    p.set_position(d("0.50"));
    h.set_position(d("-0.50"));
    coord.reconcile_from_venues(t0).await.unwrap();
    p.set_book(mk_book(t0 + 200, "100.10", "100.12"));
    h.set_book(mk_book(t0 + 200, "99.98", "100.00"));
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let out = coord
        .step_live(
            &VirtualClock::new(t0 + 210),
            |_, _, ts| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Some(FxQuote::new(1.0, 1.0, ts))
                } else {
                    None
                }
            },
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "voluntary_exit_fx_untrusted".to_owned()
        }
    );
    assert!(p.submitted_orders().is_empty());
    assert!(!coord.core().in_flight());
}

#[tokio::test]
async fn pre_dispatch_voluntary_passive_exit_blocks_crossed_bbo_gapped_l2_and_stale_book_both_modes()
 {
    let t0 = 1_797_400_000_000_u64;

    for nonblocking in [false, true] {
        for (label, expected_reason) in [
            ("crossed_leg1", "pre_dispatch_passive_leg1_crossed"),
            (
                "gapped_leg2_l2",
                "pre_dispatch_passive_exit_edge_evaporated",
            ),
            ("stale_leg2_shm", "pre_dispatch_passive_book_stale"),
        ] {
            let jpath = std::env::temp_dir().join(format!(
                "aleph_m9_exit_guard_{nonblocking}_{label}_{}_{}.jsonl",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            let journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
            let (mut coord, p, h) = make_pair(true, |c| {
                c.passive_exit_wait_ms = 2_000;
                c.non_blocking_passive_supervision = nonblocking;
                c.passive_exit_cancel_edge_floor_bps = 2.0;
            });
            coord.journal = Some(journal);
            p.set_position(d("0.50"));
            h.set_position(d("-0.50"));
            coord.reconcile_from_venues(t0).await.unwrap();
            p.set_fast_book_max_age_ms(Some(5_000));
            h.set_fast_book_max_age_ms(Some(5_000));

            p.set_book(mk_book(t0 + 200, "100.10", "100.14"));
            h.set_book(mk_book(t0 + 200, "99.98", "100.00"));
            let tick = std::sync::atomic::AtomicUsize::new(0);
            let out = coord
                .step_live(
                    &VirtualClock::new(t0 + 210),
                    |_, _, ts| {
                        let n = tick.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n == 1 {
                            match label {
                                "crossed_leg1" => {
                                    // Planned PostOnly sell at 100.14 now crosses live bid 100.15!
                                    p.set_book(mk_book(t0 + 210, "100.15", "100.17"));
                                }
                                "gapped_leg2_l2" => {
                                    h.set_book(mk_l2_book(
                                        t0 + 210,
                                        &[("99.96", "10.0")],
                                        &[("99.98", "0.01"), ("100.60", "20.0")],
                                    ));
                                }
                                "stale_leg2_shm" => {
                                    h.set_fast_book_max_age_ms(Some(1));
                                }
                                _ => unreachable!(),
                            }
                        }
                        Some(FxQuote::new(1.0, 1.0, ts))
                    },
                    |_| None,
                )
                .await
                .unwrap();
            assert_eq!(
                out,
                PairStepOutcome::Hold {
                    reason: expected_reason.to_owned()
                },
                "nonblocking={nonblocking} {label}: got {out:?}"
            );
            assert!(p.submitted_orders().is_empty(), "{nonblocking} {label}");
            assert!(!coord.has_active_passive_exit(), "{nonblocking} {label}");
            assert!(!coord.core().in_flight(), "{nonblocking} {label}");
            assert!(!coord.is_halted(), "{nonblocking} {label}");
            assert_eq!(coord.journal.as_ref().unwrap().unresolved_count(), 0);
            let _ = std::fs::remove_file(&jpath);
        }
    }
}

#[tokio::test]
async fn mandatory_timed_out_forced_residual_and_p0_reductions_bypass_exit_guard() {
    let t0 = 1_797_400_000_000_u64;

    // 1. Mandatory `timed_out` exit bypasses ExitGuard even when SHM book gaps AND live FX drops!
    let (mut coord, p, h) = make_pair(true, |c| {
        c.max_hold_ms = 60_000;
        c.passive_exit_wait_ms = 0;
    });
    p.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_book(mk_book(t0, "100.20", "100.22"));
    assert!(matches!(
        coord
            .step(t0, Some(FxQuote::new(1.0, 1.0, t0)), SessionRegime::UsRth)
            .await
            .unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    let t_exp = t0 + 61_000;
    p.set_book(mk_book(t_exp, "99.95", "99.97"));
    h.set_book(mk_book(t_exp, "99.98", "100.00"));
    let out = coord
        .step_live(
            &VirtualClock::new(t_exp),
            |_, _, _| {
                // Inject adverse SHM book AND missing FX right before dispatch -> timed_out MUST still execute!
                h.set_book(mk_book(t_exp + 1, "100.10", "100.12"));
                None
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "mandatory timed_out exit must remain 100% exempt from ExitGuard: {out:?}"
    );
    assert!(p.position().is_zero() && h.position().is_zero());

    // 2. Priority 0 single-leg EmergencyReducePrimary bypasses ExitGuard cleanly.
    let (mut coord_p0, p0, h0) = make_pair(true, |_| {});
    p0.set_position(d("0.40"));
    h0.set_position(Decimal::ZERO);
    coord_p0.reconcile_from_venues(t0).await.unwrap();
    p0.set_fast_book_max_age_ms(Some(5_000));
    p0.set_book(mk_book(t0 + 100, "100.00", "100.02"));
    h0.set_book(mk_book(t0 + 100, "100.00", "100.02"));
    let out_p0 = coord_p0
        .step_live(&VirtualClock::new(t0 + 100), |_, _, _| None, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(
            out_p0,
            PairStepOutcome::SingleLegReduced {
                leg: LegRole::Primary,
                ..
            }
        ),
        "Priority 0 single-leg reduction must remain 100% exempt from ExitGuard: {out_p0:?}"
    );
    assert!(p0.position().is_zero());

    // 3. Forced two-leg residual exit (imbalanced ADL breach -> timed_out=true) also bypasses ExitGuard.
    let (mut coord_fr, p_fr, h_fr) = make_pair(true, |c| {
        c.max_hold_ms = 600_000;
        c.max_order_usd = 100.0;
    });
    p_fr.set_position(d("0.50"));
    h_fr.set_position(d("-0.20"));
    coord_fr.reconcile_from_venues(t0).await.unwrap();
    p_fr.set_book(mk_book(t0 + 100, "99.95", "99.97"));
    h_fr.set_book(mk_book(t0 + 100, "99.98", "100.00"));
    let out_fr = coord_fr
        .step_live(
            &VirtualClock::new(t0 + 100),
            |_, _, _| Some(FxQuote::new(1.0, 1.0, t0 + 100)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            out_fr,
            PairStepOutcome::SingleLegReduced { .. }
                | PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ),
        "forced residual risk exit must remain 100% exempt from ExitGuard: {out_fr:?}"
    );
    assert!(p_fr.position().abs() < d("0.50"));
    let _ = Duration::from_millis(0);
}

#[tokio::test]
async fn m10_steady_state_tick2_dust_stub_ioc_and_l2_voluntary_clipping_end_to_end() {
    let t0 = 1_797_400_000_000_u64;

    // 1. Tick-1 (SHM update) AND Tick-2 (steady-state unchanged decision book) dust L1 stub +
    //    gapped L2 voluntary IOC exit MUST hold with ZERO orders dispatched, while mandatory
    //    timed_out on the exact same book flattens cleanly!
    let (mut coord, p, h) = make_pair(false, |c| {
        c.passive_exit_wait_ms = 0;
        c.max_hold_ms = 60_000;
    });
    p.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_book(mk_book(t0, "100.20", "100.22"));
    assert!(matches!(
        coord.step(t0, None, SessionRegime::UsRth).await.unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let dust_hedge = mk_l2_book(
        t0 + 500,
        &[("99.96", "10.0")],
        &[("99.98", "0.01"), ("100.40", "20.0")],
    );
    p.set_book(mk_book(t0 + 500, "100.10", "100.12"));
    h.set_book(dust_hedge.clone());
    let pre_orders = p.submitted_orders().len() + h.submitted_orders().len();
    for dt in [500_u64, 600_u64] {
        let mut p_tick = mk_book(t0 + dt, "100.10", "100.12");
        p_tick.source_ms = t0 + dt;
        let mut h_tick = dust_hedge.clone();
        h_tick.source_ms = t0 + dt;
        h_tick.receipt_ms = t0 + dt;
        p.set_book(p_tick);
        h.set_book(h_tick);
        let held = coord
            .step(t0 + dt, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(
            matches!(held, PairStepOutcome::Hold { .. }),
            "dt={dt}: steady-state dust L1 + gapped L2 voluntary IOC must hold: {held:?}"
        );
    }
    assert_eq!(
        p.submitted_orders().len() + h.submitted_orders().len(),
        pre_orders
    );

    // Same dust-L1 + gapped-L2 book at timeout (`t0 + 61_000`) -> mandatory risk exit flattens!
    let t_exp = t0 + 61_000;
    p.set_book(mk_book(t_exp, "100.10", "100.12"));
    h.set_book(mk_l2_book(
        t_exp,
        &[("99.96", "10.0")],
        &[("99.98", "0.01"), ("100.40", "20.0")],
    ));
    let timed = coord.step(t_exp, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(timed, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "mandatory timed_out on dust-L1 + gapped-L2 book must still flatten: {timed:?}"
    );
    assert!(p.position().is_zero() && h.position().is_zero());

    // 2. Decision-time voluntary L2 prefix clipping executes exact legal prefix (0.39 out of 0.50,
    //    leaving legal 0.11 >= $10.00 under conservative limit valuation) and leaves coordinator ready.
    let (mut c2, p2, h2) = make_pair(false, |c| {
        c.passive_exit_wait_ms = 0;
        c.exit_bp = 5.0;
    });
    p2.set_position(d("0.50"));
    h2.set_position(d("-0.50"));
    c2.reconcile_from_venues(t0).await.unwrap();
    p2.set_book(mk_l2_book(
        t0 + 200,
        &[("100.15", "10.0")],
        &[("100.17", "10.0")],
    ));
    h2.set_book(mk_l2_book(
        t0 + 200,
        &[("99.98", "10.0")],
        &[("100.00", "0.20"), ("100.10", "0.20"), ("100.50", "20.0")],
    ));
    let clipped = c2.step(t0 + 200, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(
            clipped,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_filled,
                second_filled,
                ..
            } if first_filled == d("0.39") && second_filled == d("0.39")
        ),
        "expected clipped 0.39 voluntary exit leaving 0.11 legal remainder: {clipped:?}"
    );
    assert_eq!(p2.position(), d("0.11"));
    assert_eq!(h2.position(), d("-0.11"));

    // 3. Direct ExitGuard unconditional steady-state check catches a dust-L1 + gapped-L2 IOC
    //    book even when `primary_newer == false && hedge_newer == false && !fx_changed`!
    let (mut c3, p3, h3) = make_pair(false, |c| c.passive_exit_wait_ms = 0);
    p3.set_position(d("0.50"));
    h3.set_position(d("-0.50"));
    c3.reconcile_from_venues(t0).await.unwrap();
    let p_steady = mk_book(t0 + 300, "100.10", "100.12");
    let h_steady = mk_l2_book(
        t0 + 300,
        &[("99.96", "10.0")],
        &[("99.98", "0.01"), ("100.40", "20.0")],
    );
    p3.set_book(p_steady.clone());
    h3.set_book(h_steady.clone());
    let (mut out_scale, mut out_fx) = (Decimal::ONE, None);
    let mut gate = ExitGuard {
        decision_now_ms: t0 + 300,
        sample_decision_now_ms: t0 + 300,
        sample: None,
        raw_primary: &p_steady,
        primary: &p_steady,
        hedge: &h_steady,
        decision_fx_scales: FxScaleTriple::PARITY,
        plan: ExitDispatchPlan {
            first_leg: LegRole::Primary,
            first_buy: false,
            first_wire_px: d("99.30"),
            second_buy: true,
            second_wire_px: d("100.78"),
            qty: d("0.50"),
            direction_primary_buy: false,
            use_passive_first_leg: false,
            core_exit_bp: 5.0,
            passive_threshold_bp: 3.0,
        },
        out_primary_price_scale: &mut out_scale,
        out_decision_fx: &mut out_fx,
    };
    let err = gate
        .check(c3.config(), c3.core(), c3.audit(), &p3, &h3)
        .expect_err("unconditional ExitGuard must reject steady-state dust-L1 + gapped-L2 IOC");
    assert_eq!(err.reason, "pre_dispatch_exit_edge_evaporated");
}
