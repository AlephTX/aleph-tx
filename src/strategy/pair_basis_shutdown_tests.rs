use super::super::metrics::{
    PassiveExitEval, compute_realized_pair_edge_bps, should_use_passive_leg1_exit,
};
use super::PairBasisCoordinator;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{LegRole, OrderTimeInForce, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome};
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournal;
use rust_decimal::Decimal;
use std::path::PathBuf;

fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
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

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        bid.parse().unwrap(),
        Decimal::new(50, 0),
        ask.parse().unwrap(),
        Decimal::new(50, 0),
    )
    .unwrap()
}

fn mk_test_cfg(
    pair_id: &str,
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    dry_run: bool,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: pair_id.to_owned(),
        primary,
        hedge,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

fn temp_journal(tag: &str, ts_ms: u64) -> (PathBuf, ExecutionJournal) {
    let dir = std::env::temp_dir().join(format!("pb-sd-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("journal.jsonl");
    let mut j = ExecutionJournal::open_and_check_restart(&path).expect("open journal");
    j.write_session_start("pair_basis", "track02", tag, JournalNs(ts_ms * 1_000_000))
        .expect("session start");
    (dir, j)
}

#[tokio::test]
async fn orphan_unwind_reprices_from_live_book_and_arms_entry_cooldown_while_exempting_exits() {
    let primary = spec(VenueKind::TradeXyz, "xyz:WDC");
    let hedge = spec(VenueKind::Entropy, "io:WDC");
    let mut cfg = mk_test_cfg("wdc_cooldown", primary.clone(), hedge.clone(), false);
    cfg.orphan_unwind_cooldown_ms = 30_000;
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    let t0 = 1_700_000_000_000_u64;
    p.set_book(book(t0, "99.98", "100.00"));
    h.set_book(book(t0, "100.20", "100.22"));

    // Leg-1 fills on primary, Leg-2 rejects -> triggers orphan unwind + 30s entry cooldown.
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::Reject("hedge_ioc_miss".to_owned()));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    let out = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted {
            orphan_unwound,
            ..
        } if orphan_unwound > Decimal::ZERO
    ));
    assert_eq!(coord.metrics().orphan_unwinds, 1);

    // 5 seconds later: repeat entry on the same toxic symbol MUST be blocked by cooldown!
    let t1 = t0 + 5_000;
    p.set_book(book(t1, "99.98", "100.00"));
    h.set_book(book(t1, "100.20", "100.22"));
    let blocked = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
    assert_eq!(
        blocked,
        PairStepOutcome::Hold {
            reason: "orphan_unwind_cooldown".to_owned(),
        }
    );
    assert_eq!(coord.metrics().cooldown_blocks, 1);

    // During cooldown, exits MUST remain 100% exempt: seed an open position & verify exit fires!
    coord
        .core
        .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t1, t1, t1);
    let t2 = t0 + 6_000;
    p.set_book(book(t2, "100.05", "100.06"));
    h.set_book(book(t2, "100.00", "100.01"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord.step(t2, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(
        exited,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));

    // After 30s cooldown expires, entries resume cleanly.
    let t3 = t0 + 35_000;
    p.set_book(book(t3, "99.98", "100.00"));
    h.set_book(book(t3, "100.20", "100.22"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let resumed = coord.step(t3, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(
        resumed,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
}

#[test]
fn coordinator_syncs_live_port_step_size_tighter_than_toml() {
    let mut toml_p = spec(VenueKind::Arcus, "RKLB-USD");
    let mut toml_h = spec(VenueKind::TradeXyz, "xyz:RKLB");
    toml_p.step_size = Decimal::new(1, 3);
    toml_h.step_size = Decimal::new(1, 3);
    let mut live_h = toml_h.clone();
    live_h.step_size = Decimal::new(1, 2); // HL sz_decimals=2 -> 0.01 step
    live_h.min_order_size = Decimal::new(1, 2);
    let cfg = mk_test_cfg("rklb_sync", toml_p.clone(), toml_h, true);
    let p = SimVenuePort::new(toml_p, 100.0).unwrap();
    let h = SimVenuePort::new(live_h, 100.0).unwrap();
    let coord = PairBasisCoordinator::new(cfg, p, h, 200.0, 20_000, None).unwrap();
    assert_eq!(coord.config().hedge.step_size, Decimal::new(1, 2));
    assert_eq!(coord.config().hedge.min_order_size, Decimal::new(1, 2));
}

#[test]
fn realized_pair_edge_applies_fx_scale_and_returns_none_when_price_missing() {
    let bp = compute_realized_pair_edge_bps(
        LegRole::Primary,
        true,
        Some(Decimal::from(100)),
        Some(Decimal::new(10010, 2)),
        Decimal::ONE,
    )
    .unwrap();
    assert!((bp - 10.0).abs() < 1e-9);

    let fx_bp = compute_realized_pair_edge_bps(
        LegRole::Hedge,
        false,
        Some(Decimal::new(10020, 2)),
        Some(Decimal::from(100)),
        Decimal::new(1001, 3),
    )
    .unwrap();
    assert!((fx_bp - ((100.20 - 100.10) / 100.10 * 10_000.0)).abs() < 1e-9);

    assert!(
        compute_realized_pair_edge_bps(
            LegRole::Primary,
            true,
            Some(Decimal::from(100)),
            None,
            Decimal::ONE,
        )
        .is_none()
    );
}

#[tokio::test]
async fn passive_exit_bypasses_alo_into_ioc_on_deep_convergence_and_rests_on_marginal() {
    let primary = spec(VenueKind::TradeXyz, "xyz:MU");
    let hedge = spec(VenueKind::Entropy, "io:MU");
    let mut cfg = mk_test_cfg("mu_bypass", primary.clone(), hedge.clone(), false);
    cfg.entry_bp = 6.0;
    cfg.leg1_edge_bounded_min_net_bps = Some(1.0);
    cfg.passive_exit_wait_ms = 500;
    cfg.passive_exit_improve_inside_spread = true;
    cfg.passive_exit_ioc_bypass_edge_bp = Some(2.5);
    cfg.orphan_unwind_cooldown_ms = 30_000;
    let t0 = 1_700_000_000_000_u64;
    let deep_p = book(t0, "100.035", "100.045");
    let deep_h = book(t0, "99.99", "100.00");
    assert!(!should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Hedge,
            first_buy: true,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &deep_p,
            hedge_book: &deep_h,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10004, 2),
            primary_price_scale: Decimal::ONE,
        },
        SessionRegime::OffHours,
    ));
    let marginal_p = book(t0, "100.005", "100.015");
    assert!(should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Hedge,
            first_buy: true,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &marginal_p,
            hedge_book: &deep_h,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10004, 2),
            primary_price_scale: Decimal::ONE,
        },
        SessionRegime::OffHours,
    ));
    cfg.passive_exit_ioc_bypass_edge_bp = Some(f64::NAN);
    assert!(cfg.validate().is_err());
    cfg.passive_exit_ioc_bypass_edge_bp = Some(2.5);

    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    coord
        .core
        .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);
    p.set_book(book(t0 + 100, "100.04", "100.05"));
    h.set_book(book(t0 + 100, "99.99", "100.00"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord
        .step(t0 + 100, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        exited,
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            first_leg_passive: false,
            est_cycle_fee_bps,
            est_fee_usd,
            ..
        } if (est_cycle_fee_bps - 1.80).abs() < 1e-9 && est_fee_usd > 0.0
    ));
    assert_eq!(coord.metrics().passive_exit_ioc_bypasses, 1);
    assert_eq!(coord.metrics().passive_exit_fills, 0);
    let p_orders = p.submitted_orders();
    assert_eq!(p_orders.len(), 1);
    assert_eq!(p_orders[0].tif, OrderTimeInForce::Ioc);

    coord.core.reconcile_positions(
        Decimal::new(2, 1),
        Decimal::new(-2, 1),
        t0 + 200,
        t0 + 200,
        t0 + 200,
    );
    p.set_book(book(t0 + 300, "100.005", "100.025"));
    h.set_book(book(t0 + 300, "99.99", "100.00"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let passive_exited = coord
        .step(t0 + 300, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        passive_exited,
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            first_leg_passive: true,
            est_cycle_fee_bps,
            ..
        } if (est_cycle_fee_bps - 1.20).abs() < 1e-9
    ));
    assert_eq!(coord.metrics().passive_exit_ioc_bypasses, 1);
    assert_eq!(coord.metrics().passive_exit_fills, 1);
    assert!(coord.metrics().total_est_fees_usd > 0.0);
    let p_orders = p.submitted_orders();
    assert_eq!(p_orders.len(), 2);
    assert_eq!(p_orders[1].tif, OrderTimeInForce::PostOnly);
}

#[tokio::test]
async fn dispatch_leg_wraps_submit_error_with_leg_role_and_venue_id() {
    let primary = spec(VenueKind::Arcus, "RKLB-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:RKLB");
    let mut cfg = mk_test_cfg("rklb_err_ctx", primary.clone(), hedge.clone(), false);
    cfg.first_leg_override = Some(LegRole::Primary);
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    let t0 = 1_700_000_000_000_u64;
    p.set_book(book(t0, "99.98", "100.00"));
    h.set_book(book(t0, "100.20", "100.22"));
    p.push_outcome(SimOrderOutcome::SubmitError(
        "HTTP 429 Too Many Requests".to_owned(),
    ));
    let mut coord = PairBasisCoordinator::new(cfg, p, h, 200.0, 20_000, None).unwrap();
    let fx = FxQuote::new(1.0, 1.0, t0);
    let err = coord
        .step(t0, Some(fx), SessionRegime::UsRth)
        .await
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("primary venue (arcus) submit_order failed"),
        "{msg}"
    );
    assert!(msg.contains("HTTP 429"), "{msg}");
    // Stateless simulator clears in_flight so next tick is never deadlocked.
    assert!(!coord.core().in_flight());
}

#[tokio::test]
async fn hold_time_exit_taper_relaxes_trigger_and_passive_exit_then_resets_when_flat() {
    let primary = spec(VenueKind::TradeXyz, "xyz:RKLB");
    let hedge = spec(VenueKind::Entropy, "io:RKLB");
    let mut cfg = mk_test_cfg("rklb_taper", primary.clone(), hedge.clone(), false);
    cfg.max_hold_ms = 4_000_000;
    cfg.max_order_usd = 40.0;
    cfg.exit_bp = 0.0;
    cfg.exit_taper_start_ms = Some(1_000_000);
    cfg.exit_taper_floor_bp = Some(-3.0);
    cfg.passive_exit_wait_ms = 200;
    cfg.passive_exit_improve_inside_spread = true;
    cfg.passive_exit_ioc_bypass_edge_bp = Some(1.0);
    cfg.leg1_edge_bounded_min_net_bps = Some(1.0);

    assert!(cfg.validate().is_ok());
    assert!((cfg.effective_exit_bp(500_000) - 0.0).abs() < 1e-9);
    assert!((cfg.effective_exit_bp(2_500_000) - (-1.5)).abs() < 1e-9);
    assert!((cfg.effective_exit_bp(4_000_000) - (-3.0)).abs() < 1e-9);
    let mut bad = cfg.clone();
    bad.exit_taper_floor_bp = None;
    assert!(bad.validate().is_err());
    bad.exit_taper_floor_bp = Some(0.5);
    assert!(bad.validate().is_err());
    bad.exit_taper_floor_bp = Some(-3.0);
    bad.exit_taper_start_ms = Some(4_000_000);
    assert!(bad.validate().is_err());

    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;
    coord
        .core
        .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);

    let t_early = t0 + 500_000;
    p.set_book(book(t_early, "99.99", "100.01"));
    h.set_book(book(t_early, "99.99", "100.00"));
    let early = coord
        .step(t_early, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(early, PairStepOutcome::Hold { .. }), "{early:?}");

    let t_taper = t0 + 2_500_000;
    p.set_book(book(t_taper, "99.99", "100.01"));
    h.set_book(book(t_taper, "99.99", "100.00"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord
        .step(t_taper, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(
            exited,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: true,
                ..
            }
        ),
        "{exited:?}"
    );
    assert_eq!(p.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);
    assert!((coord.effective_exit_bp(t_taper + 1_000) - 0.0).abs() < 1e-9);
}

#[tokio::test]
async fn p0_3_reduce_only_exit_leg2_reject_closes_surviving_second_leg_not_flat_first_leg() {
    for first_override in [LegRole::Primary, LegRole::Hedge] {
        let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
        let hedge = spec(VenueKind::Entropy, "io:NVDA");
        let mut cfg = mk_test_cfg("nvda_p03", primary.clone(), hedge.clone(), false);
        cfg.max_order_usd = 40.0;
        cfg.first_leg_override = Some(first_override);
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        let t0 = 1_700_000_000_000_u64;
        // Start with live open Long Primary (+0.20) / Short Hedge (-0.20) on both venues and core.
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
        coord
            .core
            .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);
        // Exit books: Sell Primary @ 100.05, Buy Hedge @ 100.00 -> +5 bp convergence exit.
        p.set_book(book(t0 + 100, "100.05", "100.06"));
        h.set_book(book(t0 + 100, "99.99", "100.00"));
        match first_override {
            LegRole::Primary => {
                // Primary Leg-1 fills (closes Primary to 0); Hedge Leg-2 misses, then recovery closes Hedge!
                p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
                h.push_outcome(SimOrderOutcome::Reject("leg2_ioc_miss".to_owned()));
                h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            }
            LegRole::Hedge => {
                // Hedge Leg-1 fills (closes Hedge to 0); Primary Leg-2 misses, then recovery closes Primary!
                h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
                p.push_outcome(SimOrderOutcome::Reject("leg2_ioc_miss".to_owned()));
                p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            }
        }
        let out = coord
            .step(t0 + 100, None, SessionRegime::UsRth)
            .await
            .unwrap();
        match out {
            PairStepOutcome::PairedExecuted {
                kind,
                first_filled,
                second_filled,
                orphan_unwound,
                residual,
                est_fee_usd,
                ..
            } => {
                assert_eq!(kind, "exit");
                assert_eq!(first_filled, Decimal::new(2, 1));
                assert_eq!(second_filled, Decimal::new(2, 1));
                assert_eq!(orphan_unwound, Decimal::new(2, 1));
                assert_eq!(residual, Decimal::ZERO);
                // Fees MUST reflect exactly 1x first-leg + 1x second-leg (no double-counted unwind fee):
                // ~0.2 * 100 * 1.80 bps = $0.0036 (not $0.0054).
                assert!(est_fee_usd < 0.0045, "fee double-counted: {est_fee_usd}");
            }
            other => panic!("expected PairedExecuted, got {other:?}"),
        }
        // Both exchange positions and core inventory must be strictly flat!
        assert_eq!(p.position(), Decimal::ZERO);
        assert_eq!(h.position(), Decimal::ZERO);
        assert_eq!(coord.core().inv_primary(), Decimal::ZERO);
        assert_eq!(coord.core().inv_hedge(), Decimal::ZERO);
        // First leg must have received ONLY 1 order (never a bogus reduce_only reversal);
        // Second leg must have received 2 orders (initial Leg-2 + surviving-leg reduce_only close).
        match first_override {
            LegRole::Primary => {
                assert_eq!(p.submitted_orders().len(), 1);
                assert_eq!(h.submitted_orders().len(), 2);
                assert!(h.submitted_orders()[1].reduce_only);
                assert!(h.submitted_orders()[1].is_buy);
            }
            LegRole::Hedge => {
                assert_eq!(h.submitted_orders().len(), 1);
                assert_eq!(p.submitted_orders().len(), 2);
                assert!(p.submitted_orders()[1].reduce_only);
                assert!(!p.submitted_orders()[1].is_buy);
            }
        }
    }
}

#[tokio::test]
async fn p0_4_leg2_submit_error_and_uncertain_reconcile_leg1_and_halt_fail_closed() {
    let t0 = 1_700_000_000_000_u64;
    for leg2_outcome in [
        SimOrderOutcome::SubmitError("wire reset".to_owned()),
        SimOrderOutcome::UncertainTimeout,
    ] {
        let primary = spec(VenueKind::TradeXyz, "xyz:MU");
        let hedge = spec(VenueKind::Entropy, "io:MU");
        let mut cfg = mk_test_cfg("mu_p04", primary.clone(), hedge.clone(), false);
        cfg.first_leg_override = Some(LegRole::Primary);
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        p.set_book(book(t0, "99.98", "100.00"));
        h.set_book(book(t0, "100.20", "100.22"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(leg2_outcome.clone());

        let (dir, journal) = temp_journal("p04_l2", t0);
        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, Some(journal))
                .unwrap();
        let step_res = coord.step(t0, None, SessionRegime::UsRth).await;
        match leg2_outcome {
            SimOrderOutcome::SubmitError(_) => assert!(step_res.is_err()),
            SimOrderOutcome::UncertainTimeout => {
                assert!(matches!(
                    step_res.unwrap(),
                    PairStepOutcome::HaltedUncertain {
                        leg: LegRole::Hedge,
                        ..
                    }
                ));
            }
            _ => unreachable!(),
        }
        // Leg-1 fill MUST be reconciled into core (never forgotten), in_flight cleared, and halted!
        assert!(coord.is_halted());
        assert!(!coord.core().in_flight());
        assert_eq!(coord.core().inv_primary(), p.position());
        assert!(coord.core().inv_primary() > Decimal::ZERO);
        assert_eq!(coord.core().inv_hedge(), Decimal::ZERO);
        assert_eq!(coord.metrics().uncertain_halts, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn p0_4_journaled_leg1_submit_error_halts_and_clears_in_flight() {
    let t0 = 1_700_000_000_000_u64;
    let primary = spec(VenueKind::TradeXyz, "xyz:MU");
    let hedge = spec(VenueKind::Entropy, "io:MU");
    let cfg = mk_test_cfg("mu_p04_l1", primary.clone(), hedge.clone(), false);
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_book(book(t0, "99.98", "100.00"));
    h.set_book(book(t0, "100.20", "100.22"));
    p.push_outcome(SimOrderOutcome::SubmitError("broken pipe".to_owned()));

    let (dir, journal) = temp_journal("p04_l1", t0);
    let mut coord = PairBasisCoordinator::new(cfg, p, h, 200.0, 20_000, Some(journal)).unwrap();
    assert!(coord.step(t0, None, SessionRegime::UsRth).await.is_err());
    assert!(coord.is_halted());
    assert!(!coord.core().in_flight());
    assert_eq!(coord.metrics().uncertain_halts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn substep_residual_blocks_shutdown_without_sending_a_zero_quantity_order() {
    let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let hedge = spec(VenueKind::Entropy, "io:NVDA");
    let cfg = mk_test_cfg("substep_sd", primary.clone(), hedge.clone(), false);
    let residual = primary.step_size.min(hedge.step_size) / Decimal::TEN;
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_position(residual);
    let mut coord = PairBasisCoordinator::new(cfg, p.clone(), h, 200.0, 20_000, None).unwrap();
    let err = coord
        .flatten_for_shutdown(1_700_000_000_000)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("below reduction step"));
    assert!(
        coord
            .verify_clean_shutdown(1_700_000_000_001)
            .await
            .is_err()
    );
    assert!(p.submitted_orders().is_empty());
}

#[tokio::test]
async fn shutdown_unknown_primary_preserves_hedge_even_when_local_inventory_is_flat() {
    let t0 = 1_700_000_000_000_u64;
    let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let hedge = spec(VenueKind::Entropy, "io:NVDA");
    let cfg = mk_test_cfg("nvda_sd", primary.clone(), hedge.clone(), false);
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_book(book(t0, "90.00", "90.02"));
    h.set_book(book(t0, "90.00", "90.02"));
    // Simulate local core reading 0 while BOTH venues hold live positions (desynced local state),
    // and Primary flatten returns UncertainTimeout. Never infer a fill from a lost response.
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    p.push_outcome(SimOrderOutcome::UncertainTimeout);
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    let flatten = coord.flatten_for_shutdown(t0).await;
    assert_eq!(p.submitted_orders().len(), 1);
    assert!(coord.is_halted());
    assert!(h.submitted_orders().is_empty());
    assert_eq!(h.position(), Decimal::new(-2, 1));
    assert_eq!(coord.core().inv_hedge(), Decimal::new(-2, 1));
    assert_eq!(coord.core().inv_primary(), Decimal::new(2, 1));
    assert!(flatten.is_err());
    // Later flat balances alone cannot resolve a lost acknowledgement, even without a journal.
    p.set_position(Decimal::ZERO);
    h.set_position(Decimal::ZERO);
    assert!(coord.verify_clean_shutdown(t0 + 1).await.is_err());
}

#[tokio::test]
async fn flatten_for_shutdown_preserves_balanced_hedge_when_primary_account_query_fails() {
    let t0 = 1_700_000_000_000_u64;
    let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let hedge = spec(VenueKind::Entropy, "io:NVDA");
    let cfg = mk_test_cfg("nvda_sd_prep_iso", primary.clone(), hedge.clone(), false);
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_book(book(t0, "100.00", "100.02"));
    h.set_book(book(t0, "100.00", "100.02"));
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    p.fail_next_account_queries(1);
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    coord
        .core
        .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);
    // Primary fetch_account fails while both legs hold a balanced opposite-sign hedge ->
    // flatten_for_shutdown returns Err AND halts, and MUST preserve the healthy Hedge leg
    // instead of creating naked directional exposure on the unreachable Primary venue.
    assert!(coord.flatten_for_shutdown(t0).await.is_err());
    assert!(coord.is_halted());
    assert_eq!(h.position(), Decimal::new(-2, 1));
    assert!(h.submitted_orders().is_empty());
    assert_eq!(coord.core().inv_hedge(), Decimal::new(-2, 1));
    assert_eq!(coord.core().inv_primary(), Decimal::new(2, 1));
}

#[test]
fn p0_5_validate_rejects_bulk_first_leg_passive_exit_wait() {
    let mut bulk = spec(VenueKind::Bulk, "BTC-USD");
    bulk.asset_class = "crypto".to_owned();
    let mut hl = spec(VenueKind::Hyperliquid, "BTC");
    hl.asset_class = "crypto".to_owned();
    let mut cfg = mk_test_cfg("bulk_hl_pasv", bulk, hl, false);
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.passive_exit_wait_ms = 500;
    let err = cfg.validate().unwrap_err();
    assert!(format!("{err:#}").contains("BULK"), "{err:#}");

    // Switching first leg to Hyperliquid (which implements cancel_order + query_order_terminal) or
    // disabling passive_exit_wait_ms is accepted cleanly.
    cfg.first_leg_override = Some(LegRole::Hedge);
    assert!(cfg.validate().is_ok());
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.passive_exit_wait_ms = 0;
    assert!(cfg.validate().is_ok());
}

#[test]
fn passive_exit_ioc_bypass_uses_l2_vwap_and_rejects_thin_l1_mirages() {
    let primary = spec(VenueKind::TradeXyz, "xyz:SNDK");
    let hedge = spec(VenueKind::Entropy, "io:SNDK");
    let mut cfg = mk_test_cfg("sndk_l2_vwap", primary, hedge, false);
    cfg.passive_exit_wait_ms = 3_500;
    cfg.passive_exit_ioc_bypass_edge_bp = Some(2.0);
    let t0 = 1_700_000_000_000_u64;

    // Primary L1 is deep at 100.04 bid; Hedge L1 shows a tiny 0.01-share mirage at 100.00 ask
    // (+4.0 bp L1) while the remaining size sits at 100.09 ask (-4.55 bp true L2 VWAP for 0.20).
    let deep_primary = book(t0, "100.04", "100.05");
    let thin_hedge = NormalizedLegBook {
        source_ms: t0,
        receipt_ms: t0,
        bid_px: "99.98".parse().unwrap(),
        bid_sz: Decimal::new(1, 0),
        ask_px: "100.00".parse().unwrap(),
        ask_sz: Decimal::new(1, 2),
        bids: vec![("99.98".parse().unwrap(), Decimal::new(1, 0))],
        asks: vec![
            ("100.00".parse().unwrap(), Decimal::new(1, 2)),
            ("100.09".parse().unwrap(), Decimal::new(1, 0)),
        ],
    };
    // Must stay passive (true) rather than bypassing ALO into a -4.55 bp L2 sweep.
    assert!(should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Primary,
            first_buy: false,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &deep_primary,
            hedge_book: &thin_hedge,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10010, 2),
            primary_price_scale: Decimal::ONE,
        },
        SessionRegime::OffHours,
    ));
    // Insufficient L2 depth within limit must also keep passive ALO.
    assert!(should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Primary,
            first_buy: false,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &deep_primary,
            hedge_book: &thin_hedge,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10002, 2),
            primary_price_scale: Decimal::ONE,
        },
        SessionRegime::OffHours,
    ));
    // When full 0.20 size clears L2 VWAP >= 2.0 bp (with FX scale applied), IOC bypass fires.
    let deep_hedge = book(t0, "99.98", "100.00");
    assert!(!should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Hedge,
            first_buy: true,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &deep_primary,
            hedge_book: &deep_hedge,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10004, 2),
            primary_price_scale: Decimal::ONE,
        },
        SessionRegime::OffHours,
    ));
    // Adverse FX scale compressing VWAP edge below 2.0 bp must keep passive ALO.
    assert!(should_use_passive_leg1_exit(
        &cfg,
        PassiveExitEval {
            first_leg: LegRole::Hedge,
            first_buy: true,
            reduce_only: true,
            timed_out: false,
            qty: Decimal::new(2, 1),
            primary_book: &deep_primary,
            hedge_book: &deep_hedge,
            primary_limit_px: Decimal::new(9995, 2),
            hedge_limit_px: Decimal::new(10004, 2),
            primary_price_scale: Decimal::new(9997, 4),
        },
        SessionRegime::OffHours,
    ));
}

#[path = "pair_basis_shutdown_proof_tests.rs"]
mod proof;

#[path = "pair_basis_route_tests.rs"]
mod route_contract;
