use super::*;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = super::super::test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some("USDC".to_owned());
    s.step_size = Decimal::new(1, 2);
    s.min_order_size = Decimal::new(1, 2);
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    super::super::test_support::test_book_sz(ts, bid, "50", ask, "50")
}

#[tokio::test]
async fn timeout_exit_min_edge_defers_wide_spread_then_exits_on_tightening_or_2x_cap() {
    let primary = mk_spec(VenueKind::TradeXyz, "xyz:CBRS");
    let hedge = mk_spec(VenueKind::Entropy, "io:CBRS");
    let mut cfg =
        super::super::test_support::test_cfg("cbrs_timeout_guard", primary.clone(), hedge.clone());
    cfg.max_order_usd = 50.0;
    cfg.max_hold_ms = 1_000_000;
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.leg1_edge_bounded_min_net_bps = Some(1.0);
    cfg.timeout_exit_min_edge_bp = Some(0.5);
    assert!(cfg.validate().is_err(), "> exit_bp must be rejected");
    cfg.timeout_exit_min_edge_bp = Some(f64::NAN);
    assert!(cfg.validate().is_err(), "NaN must be rejected");
    cfg.timeout_exit_min_edge_bp = Some(-3.0);
    assert!(cfg.validate().is_ok());

    let p = SimVenuePort::new(primary, 200.0).unwrap();
    let h = SimVenuePort::new(hedge, 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;
    // Short Primary (-0.20), Long Hedge (+0.20) -> exit buys Primary ask, sells Hedge bid.
    coord
        .core
        .reconcile_positions(Decimal::new(-2, 1), Decimal::new(2, 1), t0, t0, t0);

    // 1. At max_hold_ms with -20 bp blown-out spread: defer, clear in_flight, keep entry_open_ms.
    let t_timeout = t0 + 1_000_000;
    p.set_book(mk_book(t_timeout, "100.10", "100.20"));
    h.set_book(mk_book(t_timeout, "100.00", "100.10"));
    let deferred = coord
        .step(t_timeout, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert_eq!(
        deferred,
        PairStepOutcome::Hold {
            reason: "timeout_exit_spread_too_wide".to_owned()
        }
    );
    assert!(!coord.core().in_flight() && coord.core().entry_open_ms() == Some(t0));
    assert_eq!(coord.metrics().timeout_exit_deferrals, 1);
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());

    assert_eq!(coord.route.deferred_checks(), Some(1));
    // Repeated evaluations of this holding remain one deferral episode.
    coord
        .step_virtual(t_timeout + 1, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert_eq!(coord.route.deferred_checks(), Some(2));
    // 2. When spread tightens to -2.0 bp (>= -3.0 bp): executes exit cleanly.
    let t_tight = t_timeout + 1_000;
    p.set_book(mk_book(t_tight, "100.00", "100.02"));
    h.set_book(mk_book(t_tight, "100.00", "100.02"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord
        .step(t_tight, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        exited,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(coord.metrics().executed_exits, 1);
    assert_eq!(coord.route.deferred_checks(), None);

    // 3. Re-open and reach 2x hard cap (2 * max_hold_ms): MUST exit even across -20 bp spread.
    let t1 = t_tight + 5_000;
    coord
        .core
        .reconcile_positions(Decimal::new(-2, 1), Decimal::new(2, 1), t1, t1, t1);
    let t_hard = t1 + 2_000_000;
    p.set_book(mk_book(t_hard, "100.10", "100.20"));
    h.set_book(mk_book(t_hard, "100.00", "100.10"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let forced = coord
        .step(t_hard, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        forced,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(coord.metrics().executed_exits, 2);
}
