use super::metrics::{combine_fill_vwap, compute_realized_pair_edge_bps};
use super::{CycleFills, estimate_cycle};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{LegRole, VenueKind};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::test_support::{
    TimedFillPort, dec, fx_one, test_book, test_cfg, test_spec,
};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

fn config() -> PairBasisConfig {
    let mut p = test_spec(VenueKind::Arcus, "NVDA-USD");
    p.taker_fee_bps = 2.25;
    let h = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    let mut cfg = test_cfg("cash_nvda", p, h);
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.clip_usd = 24.1;
    cfg.max_order_usd = 50.0;
    cfg
}

#[tokio::test]
async fn entry_partial_prices_the_unwind_at_its_own_fill() {
    let t = 1_780_000_000_000;
    let clock = VirtualClock::new(t);
    let cfg = config();
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p.set_book(test_book(t, "99.98", "100"));
    h.set_book(test_book(t, "100.20", "100.22"));
    let mut primary = TimedFillPort::new(p.clone(), &clock, 0, t + 1, true);
    primary.0.swap_unwind_book = Some(test_book(t + 1, "99", "99.02"));
    h.push_outcome(SimOrderOutcome::FillRatio(dec("0.5")));
    let mut c = PairBasisCoordinator::new(
        cfg,
        primary,
        h.clone(),
        1000.0,
        crate::daily_loss::utc_day_from_ms(t),
        None,
    )
    .unwrap();
    let out = c.step_live(&clock, fx_one, |_| None).await.unwrap();
    let PairStepOutcome::PairedExecuted {
        first_filled,
        second_filled,
        orphan_unwound,
        est_fee_usd,
        cash,
        realized_edge_bps,
        ..
    } = out
    else {
        panic!("expected partial hedge and recovery, got {out:?}")
    };
    assert!(second_filled > Decimal::ZERO && orphan_unwound > Decimal::ZERO);
    assert_eq!(p.position(), first_filled - orphan_unwound);
    assert_eq!(h.position(), -second_filled);
    let fees = first_filled * dec("100") * dec("0.000225")
        + second_filled * dec("100.20") * dec("0.00009")
        + orphan_unwound * dec("99") * dec("0.000225");
    assert!((est_fee_usd - fees.to_f64().unwrap()).abs() < 1e-12);
    assert_eq!(cash.est_fee_usd, Some(fees));
    assert_eq!(cash.unwind_avg_px, Some(dec("99")));
    assert_eq!(cash.entry_unwind_round_trip_usd, Some(-orphan_unwound));
    assert_eq!(
        cash.trade_cash_usd,
        Some(
            second_filled * dec("100.20") + orphan_unwound * dec("99") - first_filled * dec("100")
        )
    );
    assert!(cash.est_net_cash_usd.unwrap() < Decimal::ZERO);
    assert!((realized_edge_bps.unwrap() - 20.0).abs() < 1e-9);
    assert_eq!(c.metrics().incomplete_cash_cycles, 0);
    assert_eq!(c.metrics().total_est_fees_usd, est_fee_usd);
}

fn half_hedge() -> CycleFills {
    CycleFills {
        first_leg: LegRole::Primary,
        first_buy: true,
        passive: false,
        first: (Decimal::ONE, Some(dec("100"))),
        second: (dec("0.5"), Some(dec("100.20"))),
        entry_unwound: dec("0.5"),
        unwind_avg_px: Some(dec("99")),
    }
}

#[tokio::test]
async fn stale_fx_exit_preserves_inventory_actions_and_leaves_usd_unknown() {
    let t = 1_780_000_000_000;
    let cfg = config();
    let max_hold_ms = cfg.max_hold_ms;
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p.set_book(test_book(t, "99.98", "100"));
    h.set_book(test_book(t, "100.20", "100.22"));
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1000.0,
        crate::daily_loss::utc_day_from_ms(t),
        None,
    )
    .unwrap();
    let entry = c
        .step(t, Some(FxQuote::new(1.0, 1.0, t)), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        entry,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let priced = c.metrics().total_est_fees_usd;
    assert!(priced > 0.0);
    p.set_book(test_book(t + 250, "100.15", "100.17"));
    h.set_book(test_book(t + 250, "100.00", "100.02"));
    let held = c
        .step(
            t + 250,
            Some(FxQuote::new(1.0, 1.0, t - 60_000)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert!(
        matches!(held, PairStepOutcome::Hold { ref reason } if reason == "voluntary_exit_fx_untrusted"),
        "voluntary exit before max_hold_ms must hold under stale FX, got {held:?}"
    );
    // Add +5s slack above max_hold_ms (< 2 * max_hold_ms) so real monotonic exec_ms during entry
    // under concurrent nextest load cannot leave hold_ms 1ms short of max_hold_ms.
    let t_protect = t + max_hold_ms + 5_000;
    p.set_book(test_book(t_protect, "100.15", "100.17"));
    h.set_book(test_book(t_protect, "100.00", "100.02"));
    let out = c
        .step(
            t_protect,
            Some(FxQuote::new(1.0, 1.0, t - 60_000)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    let PairStepOutcome::PairedExecuted {
        kind: "exit",
        cash,
        realized_edge_bps,
        ..
    } = out
    else {
        panic!("expected protective exit, got {out:?}");
    };
    assert_eq!(realized_edge_bps, None);
    assert_eq!(cash.fx_basis, "missing");
    assert_eq!(cash.est_fee_usd, None);
    assert_eq!(cash.est_net_cash_usd, None);
    assert_eq!(c.metrics().incomplete_cash_cycles, 1);
    assert_eq!(c.metrics().total_est_fees_usd, priced);
    assert!(p.position().is_zero() && h.position().is_zero());
}

#[test]
fn matched_spread_does_not_describe_the_whole_step() {
    let fills = half_hedge();
    let gross = compute_realized_pair_edge_bps(
        fills.first_leg,
        fills.first_buy,
        fills.first.1,
        fills.second.1,
        Decimal::ONE,
    )
    .unwrap();
    let e = estimate_cycle(&config(), fills, false, None);
    assert!((gross - 20.0).abs() < 1e-9);
    assert!((e.pair_fee_bps - 3.15).abs() < 1e-12);
    assert_eq!(e.cash.fx_basis, "same_settlement_at_par");
    assert_eq!(e.cash.trade_cash_usd, Some(dec("-0.40")));
    assert_eq!(e.cash.entry_unwind_round_trip_usd, Some(dec("-0.50")));
    assert_eq!(e.cash.est_fee_usd, Some(dec("0.0381465")));
    assert_eq!(e.cash.est_net_cash_usd, Some(dec("-0.4381465")));
}

#[test]
fn passive_exit_combines_actual_hedge_and_recovery_only_once() {
    let fills = CycleFills {
        first_leg: LegRole::Hedge,
        first_buy: false,
        passive: true,
        first: (Decimal::ONE, Some(dec("101"))),
        second: (
            Decimal::ONE,
            combine_fill_vwap(dec("0.5"), Some(dec("99")), dec("0.5"), Some(dec("101"))),
        ),
        entry_unwound: Decimal::ZERO,
        unwind_avg_px: Some(dec("101")),
    };
    let e = estimate_cycle(
        &config(),
        fills,
        true,
        Some(FxQuote::new(0.999, 0.998, 123)),
    );
    assert_eq!(e.cash.fx_basis, "decision_quote");
    assert_eq!(e.cash.entry_unwind_round_trip_usd, None);
    assert_eq!(e.cash.trade_cash_usd, Some(dec("0.898")));
    assert_eq!(
        e.cash.est_fee_usd,
        Some(dec("100.798") * dec("0.00003") + dec("99.9") * dec("0.000225"))
    );
}

#[test]
fn unpriced_fills_and_missing_cross_fx_are_unknown() {
    for invalid in [None, Some(Decimal::ZERO), Some(-Decimal::ONE)] {
        assert_eq!(
            combine_fill_vwap(dec("0.5"), invalid, dec("0.5"), Some(dec("101"))),
            None
        );
    }
    assert_eq!(
        combine_fill_vwap(dec("2"), Some(Decimal::MAX), Decimal::ONE, Some(dec("1"))),
        None
    );
    for missing in 0..4 {
        let mut fills = half_hedge();
        match missing {
            0 => fills.first.1 = None,
            1 => fills.second.1 = None,
            2 => fills.unwind_avg_px = None,
            _ => fills.unwind_avg_px = Some(Decimal::ZERO),
        }
        let e = estimate_cycle(&config(), fills, false, None);
        assert!(e.priced_fees_usd > 0.0);
        assert_eq!(e.cash.trade_cash_usd, None);
        assert_eq!(e.cash.est_fee_usd, None);
        assert_eq!(e.cash.est_net_cash_usd, None);
    }
    let e = estimate_cycle(&config(), half_hedge(), true, None);
    assert_eq!(e.cash.fx_basis, "missing");
    assert_eq!(e.cash.est_fee_usd, None);
    assert_eq!(e.cash.est_net_cash_usd, None);
}

#[test]
fn full_entry_reversal_charges_both_first_leg_trades_without_a_hedge() {
    let fills = CycleFills {
        first_buy: false,
        first_leg: LegRole::Hedge,
        second: (Decimal::ZERO, None),
        entry_unwound: Decimal::ONE,
        unwind_avg_px: Some(dec("101")),
        ..half_hedge()
    };
    let e = estimate_cycle(&config(), fills, true, Some(FxQuote::new(1.0, 0.999, 123)));
    assert_eq!(e.cash.trade_cash_usd, Some(dec("-0.999")));
    assert_eq!(
        e.cash.est_fee_usd,
        Some(dec("201") * dec("0.999") * dec("0.00009"))
    );
}
