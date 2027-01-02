use super::{FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, test_support};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{LegRole, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some(ccy.to_owned());
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "50", ask, "50")
}

fn make_cross_pair(
    tweak: impl FnOnce(&mut PairBasisConfig),
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut cfg = test_support::test_cfg(
        "arcus_xyz_fx_exit_guard",
        mk_spec(VenueKind::Arcus, "NVDA-USD", "USDG"),
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.max_book_age_ms = 5_000;
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    cfg.cross_stablecoin_max_fx_age_ms = 60_000;
    tweak(&mut cfg);
    cfg.validate().unwrap();
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, 20_000, None).unwrap();
    (coord, p, h)
}

#[tokio::test]
async fn cross_stablecoin_blocks_voluntary_parity_exit_while_keeping_mandatory_exits_unblocked() {
    let t0 = 1_797_436_800_000_u64;
    let (mut coord, p, h) = make_cross_pair(|c| {
        c.max_hold_ms = 60_000;
        c.exit_bp = 0.0;
    });
    assert!(coord.audit().requires_cross_stablecoin_peg);

    // Enter Long Primary @ 100.25 USDG (= 100.00 USDC at USDG=0.9975), Short Hedge @ 100.20 USDC.
    p.set_book(mk_book(t0, "100.23", "100.25"));
    h.set_book(mk_book(t0, "100.20", "100.22"));
    let entered = coord
        .step(
            t0,
            Some(FxQuote::new(0.9975, 1.0, t0)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let orders_after_entry = p.submitted_orders().len() + h.submitted_orders().len();

    // True exit edge is -22bp (100.23 * 0.9975 = 99.98 vs 100.20), while 1:1 parity hallucinates
    // +3bp (> exit_bp=0). Missing, stale, future, and invalid/partial FX MUST all block voluntary
    // exit with `voluntary_exit_fx_untrusted` and submit zero orders!
    let mut bad_partial = FxQuote::new(0.9975, 1.0, t0 + 400);
    bad_partial.primary_bid_usd = Some(0.9970);
    let bad_crossed = FxQuote::new(0.9975, 1.0, t0 + 500).with_sided_bbo(0.9980, 0.9970, 1.0, 1.0);
    for (idx, (ts, bad_fx)) in [
        (t0 + 100, None),
        (t0 + 200, Some(FxQuote::new(0.9975, 1.0, t0 - 70_000))),
        (t0 + 300, Some(FxQuote::new(0.9975, 1.0, t0 + 20_000))),
        (t0 + 400, Some(bad_partial)),
        (t0 + 500, Some(bad_crossed)),
    ]
    .into_iter()
    .enumerate()
    {
        p.set_book(mk_book(ts, "100.23", "100.25"));
        h.set_book(mk_book(ts, "100.18", "100.20"));
        let out = coord.step(ts, bad_fx, SessionRegime::UsRth).await.unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "voluntary_exit_fx_untrusted"),
            "case {idx}: untrusted FX must block voluntary exit, got {out:?}"
        );
    }
    assert_eq!(
        p.submitted_orders().len() + h.submitted_orders().len(),
        orders_after_entry
    );

    // Past max_hold_ms (`timed_out == true`, +5s slack for monotonic entry exec_ms), mandatory
    // timeout exit MUST execute on 1:1 parity fallback even with `fx = None`, leaving
    // `realized_edge_bps == None` and `fx_basis == "missing"`.
    let t_timeout = t0 + 60_000 + 5_000;
    p.set_book(mk_book(t_timeout, "100.23", "100.25"));
    h.set_book(mk_book(t_timeout, "100.18", "100.20"));
    let timed = coord
        .step(t_timeout, None, SessionRegime::UsRth)
        .await
        .unwrap();
    match timed {
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            realized_edge_bps,
            cash,
            ..
        } => {
            assert_eq!(realized_edge_bps, None);
            assert_eq!(cash.fx_basis, "missing");
        }
        other => panic!("mandatory timeout exit must execute under missing FX, got {other:?}"),
    }
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);

    // Priority 0 unplanned single-leg residual MUST also remain 100% unblocked under missing FX.
    let t_res = t_timeout + 500;
    p.set_position(dec("0.10"));
    p.set_book(mk_book(t_res, "100.00", "100.02"));
    h.set_book(mk_book(t_res, "100.00", "100.02"));
    coord.reconcile_from_venues(t_res).await.unwrap();
    let reduced = coord.step(t_res, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(
            reduced,
            PairStepOutcome::SingleLegReduced {
                leg: LegRole::Primary,
                filled
            } if filled == dec("0.10")
        ),
        "P0 single-leg residual reduction must execute under missing FX, got {reduced:?}"
    );
    assert_eq!(p.position(), Decimal::ZERO);
}

#[tokio::test]
async fn fresh_depeg_preserves_true_fx_scale_and_blocks_entries_without_hallucinating_parity() {
    let t0 = 1_797_436_800_000_u64;
    let (mut coord, p, h) = make_cross_pair(|c| {
        c.exit_bp = 0.0;
    });

    // Enter Long Primary @ 100.00 USDG (USDG=1.0), Short Hedge @ 100.20 USDC.
    p.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_book(mk_book(t0, "100.20", "100.22"));
    let entered = coord
        .step(t0, Some(FxQuote::new(1.0, 1.0, t0)), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // Genuine fresh USDG depeg to 0.9850 (-150bp > 30bp limit):
    // 1. Arcus bid = 101.20 USDG (= 99.682 USDC at true 0.9850 -> -31.8bp vs Hedge ask 100.00).
    //    Old 1:1 fallback would have hallucinated +120bp exit edge and locked in a -32bp loss!
    //    Preserving true 0.9850 scale MUST hold cleanly AND block any new entry.
    let t1 = t0 + 500;
    p.set_book(mk_book(t1, "101.20", "101.22"));
    h.set_book(mk_book(t1, "99.98", "100.00"));
    let depeg_fx1 = FxQuote::new(0.9850, 1.0, t1);
    let hold = coord
        .step(t1, Some(depeg_fx1), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(hold, PairStepOutcome::Hold { .. }),
        "true 0.9850 depeg scale must not hallucinate 1:1 phantom exit: {hold:?}"
    );
    assert!(p.position() > Decimal::ZERO);

    // 2. Once Arcus bid reaches 101.65 USDG (= 100.12525 USDC at true 0.9850 -> +12.5bp genuine
    //    exit edge vs Hedge ask 100.00), reduce-only exit MUST execute cleanly at real live FX
    //    with valid realized_edge_bps and decision_quote cash accounting!
    let t2 = t0 + 1_000;
    p.set_book(mk_book(t2, "101.65", "101.67"));
    h.set_book(mk_book(t2, "99.98", "100.00"));
    let depeg_fx2 = FxQuote::new(0.9850, 1.0, t2);
    let exited = coord
        .step(t2, Some(depeg_fx2), SessionRegime::UsRth)
        .await
        .unwrap();
    match exited {
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            realized_edge_bps,
            cash,
            ..
        } => {
            let edge = realized_edge_bps.expect("fresh depeg exit retains true realized edge");
            assert!(
                edge > 10.0 && edge < 15.0,
                "expected ~+12.5bp true FX-adjusted realized edge, got {edge}"
            );
            assert_eq!(cash.fx_basis, "decision_quote");
        }
        other => panic!("genuine FX-adjusted exit during fresh depeg must execute: {other:?}"),
    }
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);
}

#[tokio::test]
async fn sided_bid_ask_fx_blocks_phantom_mid_exit_and_supervises_resting_passive_exits() {
    let t0 = 1_797_436_800_000_u64;

    // 1. Sided bid/ask FX: USDG=1.0000 (bid=0.9985, ask=1.0015), USDC=1.0000 (bid=0.9995, ask=1.0005)
    //    -> sell_primary = 0.9985 / 1.0005 ≈ 0.9980 (-20bp FX crossing cost).
    {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.exit_bp = 0.0;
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

        // Mid-FX shows +10bp (100.10 vs 100.00), but sided sell_primary (0.9980) gives -10bp -> HOLD!
        let t1 = t0 + 200;
        p.set_book(mk_book(t1, "100.10", "100.12"));
        h.set_book(mk_book(t1, "99.98", "100.00"));
        let sided_fx = FxQuote::new(1.0, 1.0, t1).with_sided_bbo(0.9985, 1.0015, 0.9995, 1.0005);
        let held = coord
            .step(t1, Some(sided_fx), SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(
            matches!(held, PairStepOutcome::Hold { .. }),
            "sided FX spread must prevent phantom mid-FX voluntary exit: {held:?}"
        );

        // At 100.30 USDG, sided value 100.30 * 0.9980 = 100.0994 > 100.00 (+9.9bp) -> EXITS!
        let t2 = t0 + 400;
        p.set_book(mk_book(t2, "100.30", "100.32"));
        h.set_book(mk_book(t2, "99.98", "100.00"));
        let sided_fx2 = FxQuote::new(1.0, 1.0, t2).with_sided_bbo(0.9985, 1.0015, 0.9995, 1.0005);
        let exited = coord
            .step(t2, Some(sided_fx2), SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(
            exited,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
    }

    // 2. Non-blocking resting passive exit cancels immediately when live FX drops out (`None`)
    //    or drifts adversely (`0.9960` pushing limit below `cancel_edge_floor_bps`)!
    for (label, next_fx) in [
        ("fx_outage", None),
        (
            "adverse_fx_drift",
            Some(FxQuote::new(0.9960, 1.0, t0 + 550)),
        ),
    ] {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.passive_exit_wait_ms = 5_000;
            c.passive_exit_cancel_edge_floor_bps = 2.0;
            c.non_blocking_passive_supervision = true;
            c.exit_bp = 0.0;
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

        // Open resting passive PostOnly sell on Arcus USDG at t0 + 500 with healthy FX = 1.0.
        let t1 = t0 + 500;
        p.set_book(mk_book(t1, "100.05", "100.08"));
        h.set_book(mk_book(t1, "99.98", "100.00"));
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let resting = coord
            .step_live(
                &VirtualClock::new(t1),
                |_, _, _| Some(FxQuote::new(1.0, 1.0, t1)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(resting, PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"),
            "{label}: expected passive_exit_resting, got {resting:?}"
        );
        assert!(coord.has_active_passive_exit());

        // Next supervision tick delivers missing FX or adverse -40bp USDG drift (books unchanged!):
        // MUST immediately cancel resting passive order and finish cleanly with zero fill.
        let t2 = t0 + 550;
        p.set_book(mk_book(t2, "100.05", "100.08"));
        h.set_book(mk_book(t2, "99.98", "100.00"));
        let canceled = coord
            .step_live(&VirtualClock::new(t2), |_, _, _| next_fx, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(canceled, PairStepOutcome::Hold { ref reason } if reason.contains("zero_fill")),
            "{label}: resting passive exit must cancel immediately on live FX loss/drift: {canceled:?}"
        );
        assert!(!coord.has_active_passive_exit(), "{label}");
        assert!(p.position() > Decimal::ZERO && h.position() < Decimal::ZERO);
    }

    // 3. Blocking passive exit (`non_blocking_passive_supervision = false`) also cancels on live
    //    FX outage or adverse FX drift during supervision without waiting out `passive_exit_wait_ms`.
    for (label, next_fx) in [
        ("blocking_fx_outage", None),
        (
            "blocking_adverse_fx_drift",
            Some(FxQuote::new(0.9960, 1.0, t0 + 510)),
        ),
    ] {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.passive_exit_wait_ms = 5_000;
            c.passive_exit_cancel_edge_floor_bps = 2.0;
            c.non_blocking_passive_supervision = false;
            c.exit_bp = 0.0;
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

        let t1 = t0 + 500;
        p.set_book(mk_book(t1, "100.05", "100.08"));
        h.set_book(mk_book(t1, "99.98", "100.00"));
        h.set_fast_book_max_age_ms(Some(5_000));
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let pre_orders = p.submitted_orders().len();
        let out = coord
            .step_live(
                &VirtualClock::new(t1),
                |_, _, _| {
                    if p.submitted_orders().len() == pre_orders {
                        Some(FxQuote::new(1.0, 1.0, t1))
                    } else {
                        next_fx
                    }
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason.contains("zero_fill")),
            "{label}: blocking passive exit must cancel immediately on live FX loss/drift: {out:?}"
        );
        assert!(p.position() > Decimal::ZERO && h.position() < Decimal::ZERO);
    }
}

#[tokio::test]
async fn implausible_depeg_fx_blocks_voluntary_exits_and_never_aborts_mandatory_timeout() {
    let t0 = 1_797_436_800_000_u64;

    // 1. Carbon R5 P1-1: Extreme/implausible FX prints (1e28, 1e-28, 10.0, 0.01) on a balanced
    //    open position MUST degrade to parity_fallback (blocking voluntary exits without
    //    Decimal overflow or DailyLossGuard poisoning) while keeping mandatory timeout exit alive!
    for (label, short_primary, bad_fx) in [
        (
            "huge_primary_1e28",
            false,
            FxQuote::new(1e28, 1.0, t0 + 200),
        ),
        (
            "tiny_hedge_1e_28",
            false,
            FxQuote::new(1.0, 1e-28, t0 + 200),
        ),
        (
            "decimal_shift_10x_long_p",
            false,
            FxQuote::new(10.0, 1.0, t0 + 200),
        ),
        (
            "decimal_shift_0_01x_short_p",
            true,
            FxQuote::new(0.01, 1.0, t0 + 200),
        ),
    ] {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.max_hold_ms = 60_000;
            c.exit_bp = 0.0;
        });
        if short_primary {
            p.set_book(mk_book(t0, "100.20", "100.22"));
            h.set_book(mk_book(t0, "99.98", "100.00"));
        } else {
            p.set_book(mk_book(t0, "99.98", "100.00"));
            h.set_book(mk_book(t0, "100.20", "100.22"));
        }
        assert!(
            matches!(
                coord
                    .step(t0, Some(FxQuote::new(1.0, 1.0, t0)), SessionRegime::UsRth)
                    .await
                    .unwrap(),
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ),
            "{label}: entry must succeed"
        );
        let orders_after_entry = p.submitted_orders().len() + h.submitted_orders().len();

        // Voluntary tick with implausible FX (books at -22bp true edge, +3bp on 1:1): MUST HOLD!
        let t1 = t0 + 200;
        if short_primary {
            p.set_book(mk_book(t1, "100.18", "100.20"));
            h.set_book(mk_book(t1, "100.23", "100.25"));
        } else {
            p.set_book(mk_book(t1, "100.23", "100.25"));
            h.set_book(mk_book(t1, "100.18", "100.20"));
        }
        let held = coord
            .step(t1, Some(bad_fx), SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(
            matches!(held, PairStepOutcome::Hold { ref reason } if reason == "voluntary_exit_fx_untrusted"),
            "{label}: implausible FX must block voluntary exit, got {held:?}"
        );
        assert_eq!(
            p.submitted_orders().len() + h.submitted_orders().len(),
            orders_after_entry,
            "{label}: zero voluntary orders allowed"
        );

        // Mandatory timeout past t0 + max_hold_ms (+5s slack for entry exec_ms) with the SAME
        // implausible FX: MUST NOT Err/overflow, MUST execute flat on 1:1 fallback with
        // `realized_edge_bps == None` & `fx_basis == "missing"`!
        let t_out = t0 + 60_000 + 5_000;
        let mut bad_fx_out = bad_fx;
        bad_fx_out.observed_at_ms = t_out;
        if short_primary {
            p.set_book(mk_book(t_out, "100.18", "100.20"));
            h.set_book(mk_book(t_out, "100.23", "100.25"));
        } else {
            p.set_book(mk_book(t_out, "100.23", "100.25"));
            h.set_book(mk_book(t_out, "100.18", "100.20"));
        }
        let timed = coord
            .step(t_out, Some(bad_fx_out), SessionRegime::UsRth)
            .await
            .unwrap();
        match timed {
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                realized_edge_bps,
                cash,
                ..
            } => {
                assert_eq!(realized_edge_bps, None, "{label}");
                assert_eq!(cash.fx_basis, "missing", "{label}");
            }
            other => panic!("{label}: mandatory timeout exit must execute cleanly: {other:?}"),
        }
        assert!(p.position().is_zero() && h.position().is_zero(), "{label}");
    }
}

#[tokio::test]
async fn passive_exit_refreshes_live_fx_on_canceling_and_blocking_fill_settlement() {
    let t0 = 1_797_436_800_000_u64;

    // 1. Carbon R5 P1-2 (Non-blocking `Canceling` phase): passive exit rests on healthy FX=1.0,
    //    transitions into `Canceling` via `alo_edge_below_floor`, and confirms a cancel-race fill
    //    on a later tick when live FX has dropped to `None` (Case A -> missing) OR depegged to
    //    `0.9850` (Case B -> live depeg edge).
    for (label, settle_fx, expect_missing) in [
        ("nb_canceling_fx_drop", None, true),
        (
            "nb_canceling_fx_depeg",
            Some(FxQuote::new(0.9850, 1.0, t0 + 600)),
            false,
        ),
    ] {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.passive_exit_wait_ms = 5_000;
            c.passive_exit_cancel_edge_floor_bps = 2.0;
            c.non_blocking_passive_supervision = true;
            c.exit_bp = 0.0;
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

        // Submit resting PostOnly exit at t1 with RestThenFill { after_polls: 1 }:
        // Tick 2 triggers Canceling (poll #1 returns Resting -> StillActive in Canceling),
        // Tick 3 settles the cancel-race fill (poll #2 returns Filled) under `settle_fx`!
        let t1 = t0 + 500;
        p.set_book(mk_book(t1, "100.05", "100.08"));
        h.set_book(mk_book(t1, "99.98", "100.00"));
        h.set_fast_book_max_age_ms(Some(5_000));
        p.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 1 });
        h.push_outcome(SimOrderOutcome::FillFull);
        let resting = coord
            .step_live(
                &VirtualClock::new(t1),
                |_, _, _| Some(FxQuote::new(1.0, 1.0, t1)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(resting, PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"),
            "{label}: {resting:?}"
        );

        // Tick 2: Hedge ask jumps to 100.50 -> enters Canceling while FX is still 1.0; first urgent
        // terminal poll still reports Resting -> remains active in `PassiveExitPhase::Canceling`.
        let t2 = t0 + 550;
        h.set_book(mk_book(t2, "100.48", "100.50"));
        let canceling = coord
            .step_live(
                &VirtualClock::new(t2),
                |_, _, _| Some(FxQuote::new(1.0, 1.0, t2)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(canceling, PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"),
            "{label}: expected StillActive in Canceling phase, got {canceling:?}"
        );
        assert!(coord.has_active_passive_exit(), "{label}");

        // Tick 3: Advance past 20ms fast wake so Canceling polls urgent terminal (poll #2 -> Filled)
        // under `settle_fx` (None or depegged 0.9850)!
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let t3 = t0 + 600;
        let settled = coord
            .step_live(&VirtualClock::new(t3), |_, _, _| settle_fx, |_| None)
            .await
            .unwrap();
        match settled {
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                realized_edge_bps,
                cash,
                ..
            } => {
                if expect_missing {
                    assert_eq!(realized_edge_bps, None, "{label}");
                    assert_eq!(cash.fx_basis, "missing", "{label}");
                } else {
                    let edge = realized_edge_bps.expect("depeg live FX settles realized edge");
                    assert!(
                        edge < -100.0,
                        "{label}: expected ~-150bp live depeg edge (not stale 1.0), got {edge}"
                    );
                    assert_eq!(cash.fx_basis, "decision_quote", "{label}");
                }
            }
            other => panic!("{label}: expected cancel-race PairedExecuted exit, got {other:?}"),
        }
    }

    // 2. Carbon R5 P1-2 (Blocking supervision poll-fill): passive exit rests on FX=1.0, fills on
    //    terminal poll while live FX drops to `None` -> post-settlement `check_live_fx(end_ms)`
    //    clears stale `decision_fx` so settlement reports `realized_edge_bps == None` & `"missing"`.
    {
        let (mut coord, p, h) = make_cross_pair(|c| {
            c.passive_exit_wait_ms = 5_000;
            c.passive_exit_cancel_edge_floor_bps = 2.0;
            c.non_blocking_passive_supervision = false;
            c.exit_bp = 0.0;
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

        let t1 = t0 + 500;
        p.set_book(mk_book(t1, "100.05", "100.08"));
        h.set_book(mk_book(t1, "99.98", "100.00"));
        h.set_fast_book_max_age_ms(Some(5_000));
        p.set_fast_terminal_push(true);
        p.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 0 });
        h.push_outcome(SimOrderOutcome::FillFull);
        let pre_orders = p.submitted_orders().len();
        let settled = coord
            .step_live(
                &VirtualClock::new(t1),
                |_, _, _| {
                    // Healthy FX through decision & pre-dispatch ExitGuard; drops to None after
                    // Leg-1 PostOnly rests and before post-fill settlement check!
                    if p.submitted_orders().len() == pre_orders {
                        Some(FxQuote::new(1.0, 1.0, t1))
                    } else {
                        None
                    }
                },
                |_| None,
            )
            .await
            .unwrap();
        match settled {
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                realized_edge_bps,
                cash,
                ..
            } => {
                assert_eq!(
                    realized_edge_bps, None,
                    "blocking poll-fill after FX drop must not settle with stale decision_fx"
                );
                assert_eq!(cash.fx_basis, "missing");
            }
            other => panic!("expected blocking passive PairedExecuted exit, got {other:?}"),
        }
    }
}
