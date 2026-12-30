//! Unit and engine regressions for Milestone 10 decision-time multi-level L2 voluntary-exit
//! prefix clipping, sub-min remainder protection, and mandatory risk-exit exemptions.

use super::*;
use crate::daily_loss::DailyLossGuard;
use crate::strategy::basis_core::wp1_shared_fixtures::shared_basis_core_config;
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints,
};
use crate::strategy::kalman_basis::SessionRegime;
use std::str::FromStr;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let bv: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, s)| (d(p), d(s))).collect();
    let av: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, s)| (d(p), d(s))).collect();
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: bv[0].0,
        bid_sz: bv[0].1,
        ask_px: av[0].0,
        ask_sz: av[0].1,
        bids: bv,
        asks: av,
    }
}

fn mk_cfg() -> BasisCoreConfig {
    let mut cfg = shared_basis_core_config();
    cfg.entry_bp = 12.0;
    cfg.exit_bp = 5.0;
    cfg.slippage_bps = 80.0;
    cfg.clip_usd = 50.0;
    cfg.max_order_usd = 100.0;
    cfg.max_notional_usd = 150.0;
    cfg.max_total_notional_usd = 150.0;
    cfg.persist_ms = 0;
    cfg.max_hold_ms = 60_000;
    cfg.max_primary_book_age_ms = 5_000;
    cfg.max_hedge_book_age_ms = 5_000;
    cfg.post_trade_refresh_lock = false;
    cfg
}

fn mk_constraints() -> BasisLegConstraints {
    BasisLegConstraints {
        primary_step_size: d("0.01"),
        primary_min_order_size: d("0.01"),
        primary_min_order_notional_usd: 10.0,
        primary_full_close_min_size_exempt: false,
        hedge_step_size: d("0.01"),
        hedge_min_order_size: d("0.01"),
        hedge_min_order_notional_usd: 10.0,
        hedge_full_close_min_size_exempt: false,
    }
}

fn step(
    engine: &mut BasisCoreEngine,
    now_ms: u64,
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    guard: &DailyLossGuard,
) -> BasisCoreAction {
    engine.on_books(BasisCoreBooksInput {
        now_ms,
        primary,
        hedge,
        daily_loss: guard,
        primary_lease_ok: true,
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
    })
}

#[test]
fn voluntary_exit_blocks_steady_state_dust_l1_stub_backed_by_gapped_l2() {
    let mut engine = BasisCoreEngine::new(mk_cfg(), mk_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 20_800).unwrap();
    engine.reconcile_positions(d("0.50"), d("-0.50"), 1_000, 1_000, 1_000);

    // Steady-state dust L1 stub on Hedge (`0.01 @ 99.98`, +12bp L1 vs Primary bid 100.10) backed
    // by gapped L2 (`20.0 @ 100.40`, -30bp): full 0.50 VWAP is deeply negative, and even the
    // tiny 0.01 profitable prefix fails partial min notional ($1 < $10) -> MUST HOLD!
    let p = l2_book(2_000, &[("100.10", "10.0")], &[("100.12", "10.0")]);
    let h = l2_book(
        2_000,
        &[("99.96", "10.0")],
        &[("99.98", "0.01"), ("100.40", "20.0")],
    );
    let act = step(&mut engine, 2_000, &p, &h, &guard);
    assert!(
        matches!(
            act,
            BasisCoreAction::Hold {
                reason: "thin_exit_book" | "exit_below_venue_min"
            }
        ),
        "steady-state dust L1 + gapped L2 voluntary exit must hold, got {act:?}"
    );
}

#[test]
fn voluntary_exit_clips_to_maximal_profitable_l2_prefix_and_prevents_sub_min_remainder() {
    let mut engine = BasisCoreEngine::new(mk_cfg(), mk_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 20_800).unwrap();

    // 1. Open +0.50 / -0.50 ($50). Primary bid = 100.15 (deep). Hedge asks:
    //    L1: 0.20 @ 100.00 (+15bp), L2: 0.20 @ 100.10 (+5bp), L3: 20.0 @ 100.50 (-35bp).
    //    Full 0.50 VWAP = (0.2*100 + 0.2*100.10 + 0.1*100.50)/0.5 = 100.14 (+1bp < 5bp).
    //    Exact maximal prefix clearing 5bp:
    //    After L1 (0.20): surplus = 0.20 * (100.15 - 1.0005*100.00) = 0.20 * 0.10 = 0.02
    //    L2 (0.20 @ 100.10): delta = 100.15 - 1.0005*100.10 = -0.00005 -> s1 = 0.01999 >= 0 -> takes all 0.20!
    //    L3 (100.50): delta = 100.15 - 1.0005*100.50 = -0.40025 -> x* = 0.01999 / 0.40025 = 0.04994 -> raw = 0.44994 -> 0.44!
    //    Wait: 0.44 leaves remainder 0.06 ($6 < $10 min_order_notional_usd)! Even 0.10 at
    //    conservative p_cons_px = 100.15 * (1 - 80bp) = 99.3488 is $9.93 < $10.00!
    //    Sub-min remainder guard MUST step down to 0.39 ($39), leaving exact legal 0.11 ($10.93)!
    engine.reconcile_positions(d("0.50"), d("-0.50"), 1_000, 1_000, 1_000);
    let p = l2_book(2_000, &[("100.15", "10.0")], &[("100.17", "10.0")]);
    let h = l2_book(
        2_000,
        &[("99.98", "10.0")],
        &[("100.00", "0.20"), ("100.10", "0.20"), ("100.50", "20.0")],
    );
    match step(&mut engine, 2_000, &p, &h, &guard) {
        BasisCoreAction::ExitPairIoc {
            direction_primary_buy: false,
            qty,
            timed_out: false,
            primary_limit_px,
            hedge_limit_px,
        } => {
            assert_eq!(
                qty,
                d("0.39"),
                "must step 0.44 down to 0.39 so leftover 0.11 clears $10 conservative min notional"
            );
            let vwap_edge =
                pair_crossing_vwap_edge_bps(&p, &h, false, primary_limit_px, hedge_limit_px, qty)
                    .unwrap();
            assert!(
                vwap_edge >= 5.0,
                "clipped qty must strictly clear exit_bp=5.0, got {vwap_edge}"
            );
        }
        other => panic!("expected clipped voluntary exit 0.39, got {other:?}"),
    }

    // 2. Same book with larger inventory (+0.60 / -0.60): profitable prefix 0.44 leaves 0.16 ($16 >= $10),
    //    so exact maximal 0.44 executes with zero unnecessary step-down!
    let mut engine2 = BasisCoreEngine::new(mk_cfg(), mk_constraints()).unwrap();
    engine2.reconcile_positions(d("0.60"), d("-0.60"), 1_000, 1_000, 1_000);
    match step(&mut engine2, 2_000, &p, &h, &guard) {
        BasisCoreAction::ExitPairIoc {
            qty,
            timed_out: false,
            primary_limit_px,
            hedge_limit_px,
            ..
        } => {
            assert_eq!(qty, d("0.44"));
            let vwap_edge =
                pair_crossing_vwap_edge_bps(&p, &h, false, primary_limit_px, hedge_limit_px, qty)
                    .unwrap();
            assert!(vwap_edge >= 5.0, "0.44 edge={vwap_edge}");
            let next_step_edge = pair_crossing_vwap_edge_bps(
                &p,
                &h,
                false,
                primary_limit_px,
                hedge_limit_px,
                d("0.45"),
            )
            .unwrap();
            assert!(
                next_step_edge < 5.0,
                "0.44 must be the exact maximal shared-step prefix (0.45 edge={next_step_edge})"
            );
        }
        other => panic!("expected exact maximal voluntary clip 0.44, got {other:?}"),
    }

    // 3. Small inventory (+0.15 / -0.15): L2 (100.50) lies inside hedge_limit_px (100.85), so
    //    full 0.15 VWAP fails (+1bp < 5bp), L2 prefix clips to 0.13 leaving 0.02 ($2 < $10), and
    //    stepping down to leave 0.11 shrinks clip to 0.04 ($4 < $10) -> MUST HOLD!
    let mut engine3 = BasisCoreEngine::new(mk_cfg(), mk_constraints()).unwrap();
    engine3.reconcile_positions(d("0.15"), d("-0.15"), 1_000, 1_000, 1_000);
    let h_small = l2_book(
        2_000,
        &[("99.98", "10.0")],
        &[("100.05", "0.12"), ("100.50", "20.0")],
    );
    let held = step(&mut engine3, 2_000, &p, &h_small, &guard);
    assert!(
        matches!(
            held,
            BasisCoreAction::Hold {
                reason: "thin_exit_book" | "exit_below_venue_min"
            }
        ),
        "must hold instead of stranding $3 dust stub: {held:?}"
    );
}

#[test]
fn voluntary_exit_l2_clip_rejects_corrupt_unsorted_l2_while_mandatory_timeout_bypasses() {
    let mut engine = BasisCoreEngine::new(mk_cfg(), mk_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 20_800).unwrap();
    engine.reconcile_positions(d("0.50"), d("-0.50"), 1_000, 1_000, 1_000);

    // Unsorted / BBO-violating L2 ask level fails closed on voluntary exit.
    let p = l2_book(2_000, &[("100.10", "10.0")], &[("100.12", "10.0")]);
    let mut corrupt_h = l2_book(
        2_000,
        &[("99.96", "10.0")],
        &[("99.98", "0.05"), ("99.50", "20.0")],
    );
    corrupt_h.ask_px = d("99.98");
    assert_eq!(
        step(&mut engine, 2_000, &p, &corrupt_h, &guard),
        BasisCoreAction::Hold {
            reason: "thin_exit_book"
        }
    );

    // Mandatory `timed_out` exit (t >= 1_000 + 60_000) on dust-L1 + gapped-L2 MUST bypass L2
    // voluntary clipping and emit full 0.50 protective close!
    let p_exp = l2_book(62_000, &[("100.10", "10.0")], &[("100.12", "10.0")]);
    let h_exp = l2_book(
        62_000,
        &[("99.96", "10.0")],
        &[("99.98", "0.01"), ("100.40", "20.0")],
    );
    match step(&mut engine, 62_000, &p_exp, &h_exp, &guard) {
        BasisCoreAction::ExitPairIoc {
            qty,
            timed_out: true,
            ..
        } => assert_eq!(qty, d("0.50")),
        other => panic!("mandatory timed_out exit must bypass voluntary L2 clip: {other:?}"),
    }
}

#[test]
fn carbon_r9_p1_1_tiny_price_min_notional_overflow_and_underflow_fail_closed_without_panic() {
    // Direct boundary proofs on `min_notional_qty_ceil`:
    // - non-positive `min_notional_usd` or `step` returns ZERO
    // - NaN / Inf / non-positive `cons_px` / scale-28 underflow / division overflow returns MAX
    assert_eq!(
        min_notional_qty_ceil(0.0, d("100"), d("0.01")),
        Decimal::ZERO
    );
    assert_eq!(
        min_notional_qty_ceil(-1.0, d("100"), d("0.01")),
        Decimal::ZERO
    );
    assert_eq!(
        min_notional_qty_ceil(10.0, d("100"), Decimal::ZERO),
        Decimal::ZERO
    );
    assert_eq!(
        min_notional_qty_ceil(f64::NAN, d("100"), d("0.01")),
        Decimal::MAX
    );
    assert_eq!(
        min_notional_qty_ceil(f64::INFINITY, d("100"), d("0.01")),
        Decimal::MAX
    );
    assert_eq!(
        min_notional_qty_ceil(10.0, Decimal::ZERO, d("0.01")),
        Decimal::MAX
    );
    // 1e-25 * 1e-3 = 1e-28 -> 10 / 1e-28 = 1e29 > Decimal::MAX (previously panicked).
    assert_eq!(
        min_notional_qty_ceil(10.0, Decimal::new(1, 25), d("0.001")),
        Decimal::MAX
    );
    // 1e-25 * 1e-4 = 1e-29 -> underflows to 0 at scale 28 (previously failed open to ZERO).
    assert_eq!(
        min_notional_qty_ceil(10.0, Decimal::new(1, 25), d("0.0001")),
        Decimal::MAX
    );

    // End-to-end BasisCoreEngine reproduction of both Carbon R9 P1-1 counterexamples:
    // tiny positive uncrossed glitched L2 book whose L2 level sits inside `primary_limit_px`
    // triggers slow-path L2 clipping -> `min_notional_qty_ceil` overflow (`step=0.001`) and
    // scale-28 underflow (`step=0.0001`), both failing closed to Hold without panic or bypass.
    for step_str in ["0.001", "0.0001"] {
        let mut cfg = mk_cfg();
        cfg.slippage_bps = 80.0;
        let mut constraints = mk_constraints();
        constraints.primary_step_size = d(step_str);
        constraints.primary_min_order_size = d(step_str);
        constraints.hedge_step_size = d(step_str);
        constraints.hedge_min_order_size = d(step_str);
        let mut engine = BasisCoreEngine::new(cfg, constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 20_800).unwrap();
        engine.reconcile_positions(d("10.0"), d("-10.0"), 1_000, 1_000, 1_000);

        let p = NormalizedLegBook {
            source_ms: 2_000,
            receipt_ms: 2_000,
            bid_px: Decimal::new(1000, 28),
            bid_sz: d("5.0"),
            ask_px: Decimal::new(1005, 28),
            ask_sz: d("10.0"),
            bids: vec![
                (Decimal::new(1000, 28), d("5.0")),
                (Decimal::new(995, 28), d("10.0")),
            ],
            asks: vec![(Decimal::new(1005, 28), d("10.0"))],
        };
        let h = NormalizedLegBook {
            source_ms: 2_000,
            receipt_ms: 2_000,
            bid_px: Decimal::new(994, 28),
            bid_sz: d("10.0"),
            ask_px: Decimal::new(998, 28),
            ask_sz: d("10.0"),
            bids: vec![(Decimal::new(994, 28), d("10.0"))],
            asks: vec![(Decimal::new(998, 28), d("10.0"))],
        };
        let act = step(&mut engine, 2_000, &p, &h, &guard);
        assert!(
            matches!(
                act,
                BasisCoreAction::Hold {
                    reason: "thin_exit_book" | "exit_below_venue_min"
                }
            ),
            "step={step_str}: tiny-price overflow/underflow must fail closed to Hold, got {act:?}"
        );
    }
}
