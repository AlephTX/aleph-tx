use super::*;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some("USDC".to_owned()),
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let (b, a, s) = (
        bid.parse().unwrap(),
        ask.parse().unwrap(),
        Decimal::new(50, 0),
    );
    NormalizedLegBook::from_l1(ts, ts, b, s, a, s).unwrap()
}

#[tokio::test]
async fn timeout_exit_min_edge_defers_wide_spread_then_exits_on_tightening_or_2x_cap() {
    let primary = mk_spec(VenueKind::TradeXyz, "xyz:CBRS");
    let hedge = mk_spec(VenueKind::Entropy, "io:CBRS");
    let mut cfg = PairBasisConfig {
        pair_id: "cbrs_timeout_guard".to_owned(),
        primary: primary.clone(),
        hedge: hedge.clone(),
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 50.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 1_000_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: Some(LegRole::Hedge),
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: Some(1.0),
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: Some(0.5),
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    };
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
