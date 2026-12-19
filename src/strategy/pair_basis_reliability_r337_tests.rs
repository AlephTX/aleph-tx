use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::{
    SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::VirtualClock;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const T0: u64 = 1_797_200_000_000;

fn fx_one(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

fn tag(out: &PairStepOutcome) -> String {
    match out {
        PairStepOutcome::PairedExecuted { kind, .. } => (*kind).to_owned(),
        PairStepOutcome::Hold { reason } => reason.clone(),
        PairStepOutcome::SingleLegReduced { .. } => "single".to_owned(),
        PairStepOutcome::HaltedRisk { .. } => "risk_halt".to_owned(),
        PairStepOutcome::HaltedUncertain { .. } => "uncertain_halt".to_owned(),
        _ => "other".to_owned(),
    }
}

fn mk_spec(venue: VenueKind, market: &str, min_size_milli: i64) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: if venue == VenueKind::Arcus { 0.0 } else { 0.30 },
        taker_fee_bps: if venue == VenueKind::Arcus {
            2.25
        } else {
            0.90
        },
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(min_size_milli, 3),
        min_order_notional_usd: 5.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    max_order_usd: f64,
    passive: bool,
) -> PairBasisConfig {
    let mut cfg = PairBasisConfig {
        pair_id: format!("{}_{}", primary.venue, hedge.venue),
        primary,
        hedge,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: 20.0,
        max_notional_usd: 80.0,
        max_order_usd,
        max_total_notional_usd: 80.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: Some(LegRole::Primary),
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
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
    };
    if passive {
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
        cfg.slippage_bps = 90.0;
        cfg.orphan_unwind_slippage_bps = 100.0;
    }
    cfg
}

fn setup(
    p_venue: VenueKind,
    h_venue: VenueKind,
    p_min_milli: i64,
    h_min_milli: i64,
    cap: f64,
    passive: bool,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let a = mk_spec(p_venue, "TEST-USD", p_min_milli);
    let b = mk_spec(h_venue, "xyz:TEST", h_min_milli);
    let cfg = mk_cfg(a.clone(), b.clone(), cap, passive);
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
        .unwrap();
    (c, p, h)
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        bid.parse().unwrap(),
        Decimal::new(100, 0),
        ask.parse().unwrap(),
        Decimal::new(100, 0),
    )
    .unwrap()
}

// =========================================================================
// P1-3: Flat-leg book outage / staleness / future-skew must NOT block
// strict single-leg emergency reduction of the surviving open leg, while
// genuine dual-open / open-leg-down / pending-confirm fail closed cleanly.
// =========================================================================
#[tokio::test]
async fn r337_p1_3_flat_leg_book_fault_matrix_and_negative_counterexamples() {
    for held in ["p", "h"] {
        for missing in ["none", "absent", "stale_rx", "stale_src", "future_skew"] {
            let (mut c, p, h) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
            let (full, empty) = if held == "p" { (&p, &h) } else { (&h, &p) };
            full.set_position(Decimal::new(1, 1));
            c.reconcile_from_venues(T0 + 200).await.unwrap();

            let dt = 201_u64;
            full.set_book(book(T0 + dt, "100.00", "100.02"));
            match missing {
                "none" => empty.set_book(book(T0 + dt, "100.00", "100.02")),
                "absent" => {} // fetch_book returns Err
                "stale_rx" => empty.set_book(book(T0 - 6_000, "100.00", "100.02")),
                "stale_src" => {
                    let mut b = book(T0 + dt, "100.00", "100.02");
                    b.source_ms = T0 - 6_000;
                    empty.set_book(b);
                }
                "future_skew" => {
                    let mut b = book(T0 + dt, "100.00", "100.02");
                    b.source_ms = T0 + dt + 6_000;
                    empty.set_book(b);
                }
                _ => unreachable!(),
            }
            let out = c
                .step_live(&VirtualClock::new(T0 + dt), fx_one, |_| None)
                .await
                .unwrap();
            assert_eq!(
                tag(&out),
                "single",
                "held={held} missing={missing} must reduce on tick 1: {out:?}"
            );
            assert_eq!(full.submitted_orders().len(), 1);
            assert!(full.submitted_orders()[0].reduce_only);
            assert!(full.position().is_zero());
            assert!(!c.is_halted());
        }
    }

    // Cross-stablecoin Primary rescue with non-1.0 FX AND missing FX fallback.
    for provide_fx in [true, false] {
        let (mut c, p, _h) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
        p.set_position(Decimal::new(1, 1));
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p.set_book(book(T0 + 205, "100.00", "100.02")); // hedge absent
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 205),
                |_, _, ts| provide_fx.then(|| FxQuote::new(1.002, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert_eq!(tag(&out), "single", "provide_fx={provide_fx}: {out:?}");
        assert!(p.position().is_zero());
        let px = p.submitted_orders()[0].limit_price;
        assert!(
            px > Decimal::from(99) && px <= Decimal::from(100),
            "native primary sell limit must stay in USDG terms: {px}"
        );
    }

    // Negative 1: open leg book ALSO missing/stale -> 0 orders inside SLA, HaltedRisk at 201ms.
    for both_missing in [true, false] {
        let (mut c, p, h) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
        p.set_position(Decimal::new(1, 1));
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        if !both_missing {
            p.set_book(book(T0 - 6_000, "100.00", "100.02"));
            h.set_book(book(T0 + 250, "100.00", "100.02"));
        }
        let inside = c
            .step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None)
            .await
            .unwrap();
        assert_eq!(p.submitted_orders().len(), 0);
        assert!(!c.is_halted(), "inside SLA: {inside:?}");
        let past = c
            .step_live(&VirtualClock::new(T0 + 401), fx_one, |_| None)
            .await
            .unwrap();
        assert_eq!(tag(&past), "risk_halt", "past SLA must halt: {past:?}");
        assert!(c.is_halted());
        assert_eq!(p.submitted_orders().len(), 0);
    }

    // Negative 2: BOTH legs open (+0.20/-0.10 or +0.10/+0.10) with one book absent -> no single-leg
    // bypass, halts cleanly at 201ms.
    for (pq, hq) in [
        (Decimal::new(2, 1), Decimal::new(-1, 1)),
        (Decimal::new(1, 1), Decimal::new(1, 1)),
    ] {
        let (mut c, p, h) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
        p.set_position(pq);
        h.set_position(hq);
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p.set_book(book(T0 + 250, "100.00", "100.02")); // hedge absent
        let inside = c
            .step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None)
            .await
            .unwrap();
        assert_eq!(p.submitted_orders().len(), 0);
        assert!(!c.is_halted(), "dual-open inside SLA: {inside:?}");
        let past = c
            .step_live(&VirtualClock::new(T0 + 401), fx_one, |_| None)
            .await
            .unwrap();
        assert_eq!(tag(&past), "risk_halt");
        assert_eq!(p.submitted_orders().len(), 0);
    }

    // Negative 3: pending_position_confirmation with missing book must NOT fire reduce or false halt.
    #[derive(Clone)]
    struct PendingConfirmPort {
        sim: SimVenuePort,
        fail_confirm: Arc<AtomicBool>,
    }
    #[async_trait]
    impl VenuePort for PendingConfirmPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(t).await
        }
        async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(t).await
        }
        async fn fetch_account_since(
            &self,
            t: u64,
            _f: std::time::Instant,
        ) -> Result<VenueAccountState> {
            if self.fail_confirm.load(Ordering::SeqCst) {
                anyhow::bail!("confirm read offline");
            }
            self.sim.fetch_account(t).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }
    let a = mk_spec(VenueKind::Arcus, "TEST-USD", 1);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:TEST", 1);
    let cfg = mk_cfg(a.clone(), b.clone(), 50.0, false);
    let p_sim = SimVenuePort::new(a, 500.0).unwrap();
    let h_sim = SimVenuePort::new(b, 500.0).unwrap();
    let p_wrap = PendingConfirmPort {
        sim: p_sim.clone(),
        fail_confirm: Arc::new(AtomicBool::new(true)),
    };
    let mut c_pend = PairBasisCoordinator::new(
        cfg,
        p_wrap,
        h_sim.clone(),
        1000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    p_sim.set_position(Decimal::new(1, 1));
    assert!(c_pend.reconcile_from_venues(T0 + 200).await.is_err());
    assert!(c_pend.has_pending_position_confirmation());
    p_sim.set_book(book(T0 + 500, "100.00", "100.02")); // hedge absent
    let out = c_pend
        .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        !c_pend.is_halted(),
        "pending confirm must not halt: {out:?}"
    );
    assert_eq!(p_sim.submitted_orders().len(), 0);
}

// =========================================================================
// P1-4: 20-case receipt-time future-skew matrix (passive + unwind, fast on/off)
// ensuring rejected future-skewed books NEVER lower valuation or release sibling budget.
// =========================================================================
#[tokio::test]
async fn r337_p1_4_receipt_future_skew_20_case_matrix_and_core_boundaries() {
    // Direct core book_problem boundary: receipt+skew allowed, receipt+skew+1 rejected.
    let (c_chk, _, _) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
    let mut b_ok = book(T0 + 450, "99.75", "99.77");
    b_ok.source_ms = T0 + 5_450; // receipt=450, skew=5000 -> exact boundary OK
    assert!(
        c_chk
            .core()
            .config()
            .hedge_book_problem(T0 + 600, &b_ok)
            .is_none()
    );
    let mut b_bad = b_ok.clone();
    b_bad.source_ms = T0 + 5_451; // receipt+skew+1 -> rejected even though <= now+skew
    assert_eq!(
        c_chk.core().config().hedge_book_problem(T0 + 600, &b_bad),
        Some("invalid_hedge_source_time")
    );
    assert_eq!(
        c_chk.core().config().primary_book_problem(T0 + 600, &b_bad),
        Some("invalid_primary_source_time")
    );

    for path in ["passive", "unwind"] {
        for fast in [false, true] {
            for source in [450_u64, 5_450, 5_451, 5_500, 5_800] {
                let (mut c, p, h) = setup(
                    VenueKind::Arcus,
                    VenueKind::TradeXyz,
                    1,
                    1,
                    50.0,
                    path == "passive",
                );
                p.set_position(Decimal::new(-4, 1));
                h.set_position(Decimal::new(4, 1));
                c.reconcile_from_venues(T0 + 200).await.unwrap();
                if fast {
                    h.set_fast_book_max_age_ms(Some(5_000));
                }
                let mut a = book(T0 + 400, "99.98", "100.00");
                a.ask_sz = Decimal::new(2, 1);
                a.asks[0].1 = a.ask_sz;
                p.set_book(a);
                if path == "passive" {
                    h.set_book(book(T0 + 400, "100.03", "100.05"));
                    p.set_fast_terminal_push(true);
                    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
                        fill_on_cancel_ratio: Decimal::ONE,
                    });
                } else {
                    h.set_book(book(T0 + 400, "100.06", "100.08"));
                    h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                    h.push_outcome(SimOrderOutcome::FillFull);
                }
                let mut b = book(T0 + 450, "99.75", "99.77");
                b.source_ms = T0 + source;
                let o = c
                    .step_live(
                        &VirtualClock::new(T0 + 600),
                        |u, v, t| {
                            h.set_book(b.clone());
                            fx_one(u, v, t)
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert_eq!(tag(&o), "exit");
                assert_eq!(p.position(), Decimal::new(-2, 1));
                assert_eq!(p.position(), -h.position());

                let skewed = source > 5_450;
                let mark = c.open_notional_usd();
                let (sib, p1, h1) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 50.0, false);
                let mut cs = [c, sib];
                let sibsnap = SiblingBudgetSnapshot::capture(
                    &cs,
                    1,
                    cs[1].config().primary.venue.as_str(),
                    cs[1].config().hedge.venue.as_str(),
                );
                p1.set_book(book(T0 + 650, "99.76", "99.78"));
                h1.set_book(book(T0 + 650, "99.98", "100.00"));
                let sib_out = cs[1]
                    .step_live_with_valuation(&VirtualClock::new(T0 + 650), fx_one, |t, v| {
                        let (win, agg, _, _) = sibsnap.with_slot(v);
                        portfolio_notional_entry_block_reason(win, t, agg, 20.0, 39.97, true, true)
                    })
                    .await
                    .unwrap();
                let sib_orders = p1.submitted_orders().len() + h1.submitted_orders().len();
                if skewed {
                    assert!(
                        mark >= 20.0,
                        "path={path} fast={fast} src={source} skewed quote lowered mark to {mark}"
                    );
                    assert_eq!(
                        sib_orders, 0,
                        "path={path} fast={fast} src={source} skewed quote must NOT release sibling cap: {sib_out:?}"
                    );
                } else {
                    assert!(
                        mark < 20.0,
                        "path={path} fast={fast} src={source} admissible quote should update mark: {mark}"
                    );
                }
                // Rejected future-skewed frames must NOT advance last_source_ms, so the next
                // T0+700 healthy frame observes cleanly (obs == 1). Only the exact-boundary
                // admitted source=5450 advances last_source_ms beyond 700 (obs == 0).
                p.set_book(book(T0 + 700, "100.00", "100.02"));
                h.set_book(book(T0 + 700, "100.00", "100.02"));
                let before = cs[0].metrics().valid_observations;
                let _ = cs[0]
                    .step_live(&VirtualClock::new(T0 + 700), fx_one, |_| None)
                    .await
                    .unwrap();
                let exp_obs = u64::from(source != 5_450);
                assert_eq!(
                    cs[0].metrics().valid_observations - before,
                    exp_obs,
                    "path={path} fast={fast} src={source} expected obs={exp_obs}"
                );
            }
        }
    }
}

// =========================================================================
// P1-5: 12-case Arcus full-close sub-min-size exemption matrix + Hedge symmetry
// + strict counter-examples (non-exempt venues, partial, off-step, entries).
// =========================================================================
#[tokio::test]
async fn r337_p1_5_arcus_full_close_sub_min_size_exemption_and_counterexamples() {
    for min in [1_i64, 10] {
        for qty in [6_i64, 10] {
            for path in ["single", "pair", "partial"] {
                let (mut c, p, h) =
                    setup(VenueKind::Arcus, VenueKind::TradeXyz, min, 1, 50.0, false);
                let q = Decimal::new(qty, 3);
                let initial = if path == "partial" {
                    Decimal::new(100, 3)
                } else {
                    q
                };
                p.set_position(initial);
                if path != "single" {
                    h.set_position(-initial);
                }
                c.reconcile_from_venues(T0 + 250).await.unwrap();
                if path == "partial" {
                    p.push_outcome(SimOrderOutcome::FillRatio(
                        Decimal::new(100 - qty, 0) / Decimal::from(100),
                    ));
                    p.set_book(book(T0 + 270, "100.10", "100.12"));
                    h.set_book(book(T0 + 270, "100.00", "100.02"));
                    let a = c
                        .step_live(&VirtualClock::new(T0 + 270), fx_one, |_| None)
                        .await
                        .unwrap();
                    assert_eq!(tag(&a), "exit");
                    assert_eq!(p.position(), q);
                    assert_eq!(h.position(), -q);
                }
                p.set_book(book(T0 + 300, "100.10", "100.12"));
                h.set_book(book(T0 + 300, "100.00", "100.02"));
                let out = c
                    .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
                    .await
                    .unwrap();
                assert!(
                    !c.is_halted() && p.position().is_zero() && h.position().is_zero(),
                    "min={min} qty={qty} path={path} must close cleanly without halt: {out:?}"
                );
            }
        }
    }

    // Symmetry: Arcus on Hedge leg closes sub-min residual cleanly.
    let (mut c_h, p_h, h_h) = setup(VenueKind::TradeXyz, VenueKind::Arcus, 1, 10, 50.0, false);
    h_h.set_position(Decimal::new(-6, 3));
    c_h.reconcile_from_venues(T0 + 250).await.unwrap();
    p_h.set_book(book(T0 + 300, "100.00", "100.02"));
    h_h.set_book(book(T0 + 300, "100.10", "100.12"));
    let out_h = c_h
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_h), "single");
    assert!(h_h.position().is_zero() && !c_h.is_halted());

    // Counter-example 1: non-exempt venue (TradeXyz) MUST NOT bypass min_order_size.
    let (mut c_ne, p_ne, h_ne) = setup(VenueKind::TradeXyz, VenueKind::Entropy, 10, 1, 50.0, false);
    p_ne.set_position(Decimal::new(6, 3));
    h_ne.set_position(Decimal::new(-6, 3));
    c_ne.reconcile_from_venues(T0 + 250).await.unwrap();
    p_ne.set_book(book(T0 + 300, "100.10", "100.12"));
    h_ne.set_book(book(T0 + 300, "100.00", "100.02"));
    let out_ne = c_ne
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_ne), "thin_exit_book");
    assert_eq!(p_ne.position(), Decimal::new(6, 3));
    assert_eq!(p_ne.submitted_orders().len(), 0);

    // Counter-example 2: paired exit where OTHER (non-exempt) leg is also < min_order_size MUST reject.
    let (mut c_both, p_both, h_both) =
        setup(VenueKind::Arcus, VenueKind::TradeXyz, 10, 10, 50.0, false);
    p_both.set_position(Decimal::new(6, 3));
    h_both.set_position(Decimal::new(-6, 3));
    c_both.reconcile_from_venues(T0 + 250).await.unwrap();
    p_both.set_book(book(T0 + 300, "100.10", "100.12"));
    h_both.set_book(book(T0 + 300, "100.00", "100.02"));
    let out_both = c_both
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_both), "thin_exit_book");
    assert_eq!(p_both.submitted_orders().len(), 0);

    // Counter-example 3: non-full partial exit on Arcus (inv=0.015, depth=0.006 < min=0.010) MUST reject.
    let (mut c_part, p_part, h_part) =
        setup(VenueKind::Arcus, VenueKind::TradeXyz, 10, 1, 50.0, false);
    p_part.set_position(Decimal::new(15, 3));
    h_part.set_position(Decimal::new(-15, 3));
    c_part.reconcile_from_venues(T0 + 250).await.unwrap();
    let mut thin_p = book(T0 + 300, "100.10", "100.12");
    thin_p.bid_sz = Decimal::new(6, 3);
    thin_p.bids[0].1 = thin_p.bid_sz;
    p_part.set_book(thin_p);
    h_part.set_book(book(T0 + 300, "100.00", "100.02"));
    let out_part = c_part
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_part), "thin_exit_book");
    assert_eq!(p_part.submitted_orders().len(), 0);

    // Counter-example 4: off-step residual (0.0065 with step=0.001) and flat entry < min_order_size reject.
    let (mut c_off, p_off, h_off) =
        setup(VenueKind::Arcus, VenueKind::TradeXyz, 10, 1, 50.0, false);
    p_off.set_position(Decimal::new(65, 4));
    c_off.reconcile_from_venues(T0 + 250).await.unwrap();
    p_off.set_book(book(T0 + 300, "100.10", "100.12"));
    h_off.set_book(book(T0 + 300, "100.00", "100.02"));
    let out_off = c_off
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_off), "residual_recovery_blocked");
    assert_eq!(p_off.submitted_orders().len(), 0);

    let (mut c_ent, p_ent, h_ent) =
        setup(VenueKind::Arcus, VenueKind::TradeXyz, 300, 1, 20.0, false);
    p_ent.set_book(book(T0 + 300, "99.78", "99.80"));
    h_ent.set_book(book(T0 + 300, "100.00", "100.02"));
    let out_ent = c_ent
        .step_live(&VirtualClock::new(T0 + 300), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_ent), "thin_entry_book");
    assert_eq!(p_ent.submitted_orders().len(), 0);
}

// =========================================================================
// P2-1: 12-case Leg-2 repricing cap-compliance matrix + post-Leg-1 surge slicing
// + slice-2 UncertainTimeout persistence + single-step-exceeds-cap fail-closed
// + capacity-clipped sub-min-lot stub prevention.
// =========================================================================
#[tokio::test]
async fn r337_p2_1_leg2_repricing_cap_compliance_slicing_and_stub_prevention() {
    for cap in [20.0_f64, 21.0] {
        let cap_dec = Decimal::from_f64_retain(cap).unwrap();
        for fast in [false, true] {
            for scenario in ["same", "rise", "below"] {
                let (mut c, p, h) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, cap, false);
                if fast {
                    h.set_fast_book_max_age_ms(Some(5_000));
                }
                p.set_position(Decimal::new(2, 1));
                h.set_position(Decimal::new(-2, 1));
                c.reconcile_from_venues(T0 + 200).await.unwrap();
                p.set_book(book(T0 + 400, "100.00", "100.02"));
                h.set_book(book(T0 + 400, "99.88", "99.90"));
                let b = match scenario {
                    "rise" => book(T0 + 450, "100.08", "100.10"),
                    "below" => book(T0 + 450, "99.58", "99.60"),
                    _ => book(T0 + 400, "99.88", "99.90"),
                };
                let out = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |u, v, t| {
                            h.set_book(b.clone());
                            fx_one(u, v, t)
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                let (second_filled, second_px) = match out {
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        second_filled,
                        second_avg_px: Some(px),
                        residual,
                        ..
                    } => {
                        assert!(residual.is_zero(), "cap={cap} fast={fast} case={scenario}");
                        (second_filled, px)
                    }
                    other => panic!("cap={cap} fast={fast} case={scenario}: {other:?}"),
                };
                assert!(second_filled > Decimal::ZERO);
                for req in h.submitted_orders() {
                    assert!(req.is_buy && req.reduce_only);
                    assert!(
                        req.qty * req.limit_price <= cap_dec,
                        "cap={cap} fast={fast} case={scenario} breached max_order_usd: {} * {} = {}",
                        req.qty,
                        req.limit_price,
                        req.qty * req.limit_price
                    );
                    assert!(req.limit_price >= second_px);
                }
                assert_eq!(p.position() + h.position(), Decimal::ZERO);
            }
        }
    }

    // Post-Leg-1 sharp surge (99.90 -> 105.00): balanced compliant slices [0.100, 0.099], both <= $20.
    let (mut c_s, p_s, h_s) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 20.0, false);
    p_s.set_position(Decimal::new(2, 1));
    h_s.set_position(Decimal::new(-2, 1));
    c_s.reconcile_from_venues(T0 + 200).await.unwrap();
    p_s.set_book(book(T0 + 400, "100.00", "100.02"));
    h_s.set_book(book(T0 + 400, "99.88", "99.90"));
    let surge_book = book(T0 + 450, "104.98", "105.00");
    let out_s = c_s
        .step_live(
            &VirtualClock::new(T0 + 500),
            |u, v, t| {
                h_s.set_book(surge_book.clone());
                fx_one(u, v, t)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(tag(&out_s), "exit");
    let reqs_s = h_s.submitted_orders();
    assert_eq!(reqs_s.len(), 2, "surge must split into 2 balanced slices");
    assert_eq!(reqs_s[0].qty, Decimal::new(100, 3));
    assert_eq!(reqs_s[1].qty, Decimal::new(99, 3));
    for r in &reqs_s {
        assert!(r.qty * r.limit_price <= Decimal::from(20));
    }
    assert_eq!(p_s.position() + h_s.position(), Decimal::ZERO);

    // Slice 2 UncertainTimeout must persist slice 1's confirmed fill before halting.
    let (mut c_u, p_u, h_u) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 20.0, false);
    p_u.set_position(Decimal::new(2, 1));
    h_u.set_position(Decimal::new(-2, 1));
    c_u.reconcile_from_venues(T0 + 200).await.unwrap();
    p_u.set_book(book(T0 + 400, "100.00", "100.02"));
    h_u.set_book(book(T0 + 400, "99.88", "99.90"));
    h_u.push_outcome(SimOrderOutcome::FillFull);
    h_u.push_outcome(SimOrderOutcome::UncertainTimeout);
    let out_u = c_u
        .step_live(
            &VirtualClock::new(T0 + 500),
            |u, v, t| {
                h_u.set_book(surge_book.clone());
                fx_one(u, v, t)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(tag(&out_u), "uncertain_halt");
    assert!(c_u.is_halted());
    assert_eq!(c_u.core().inv_hedge(), Decimal::new(-100, 3));
    assert_eq!(c_u.core().inv_primary(), Decimal::new(1, 3));

    // Single step exceeds max_order_usd after extreme surge -> fail closed HaltedRisk, 0 cap-violating orders.
    let (mut c_x, p_x, h_x) = setup(VenueKind::Arcus, VenueKind::TradeXyz, 1, 1, 20.0, false);
    p_x.set_position(Decimal::new(2, 1));
    h_x.set_position(Decimal::new(-2, 1));
    c_x.reconcile_from_venues(T0 + 200).await.unwrap();
    p_x.set_book(book(T0 + 400, "100.00", "100.02"));
    h_x.set_book(book(T0 + 400, "99.88", "99.90"));
    let extreme = book(T0 + 450, "25000.00", "25000.02");
    let out_x = c_x
        .step_live(
            &VirtualClock::new(T0 + 500),
            |u, v, t| {
                h_x.set_book(extreme.clone());
                fx_one(u, v, t)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(tag(&out_x), "risk_halt");
    assert!(c_x.is_halted());
    assert_eq!(c_x.metrics().uncertain_halts, 0);
    assert!(h_x.submitted_orders().is_empty());

    // Capacity-clipped partial exit (inv=0.200, min=0.010 on non-exempt TradeXyz, cap=20)
    // steps down cleanly to 0.190 leaving a valid 0.010 second clip instead of stranding a 0.001 stub.
    let (mut c_st, p_st, h_st) =
        setup(VenueKind::TradeXyz, VenueKind::Entropy, 10, 10, 20.0, false);
    p_st.set_position(Decimal::new(200, 3));
    h_st.set_position(Decimal::new(-200, 3));
    c_st.reconcile_from_venues(T0 + 200).await.unwrap();
    p_st.set_book(book(T0 + 400, "100.00", "100.02"));
    h_st.set_book(book(T0 + 400, "99.88", "99.90"));
    let out_st1 = c_st
        .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_st1), "exit");
    assert_eq!(p_st.position(), Decimal::new(10, 3));
    assert_eq!(h_st.position(), Decimal::new(-10, 3));
    p_st.set_book(book(T0 + 600, "100.00", "100.02"));
    h_st.set_book(book(T0 + 600, "99.88", "99.90"));
    let out_st2 = c_st
        .step_live(&VirtualClock::new(T0 + 600), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(tag(&out_st2), "exit");
    assert!(p_st.position().is_zero() && h_st.position().is_zero());
}
