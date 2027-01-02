//! Carbon Round 3 adversarial regression suite covering single-reduce non-inflation, visible
//! depth clip step-down, `BookFetchOutcome::Both` ADL SLA / corrupt-FX fallback, and multi-slice
//! dead-zone reservation & unwind fail-closed guards.

use super::super::slices::adjust_clipped_single_reduce_qty;
use super::*;

#[tokio::test]
async fn carbon_r3_p1_1_and_p2_1_single_reduce_never_inflates_and_steps_down_visible_clips() {
    // P1-1 CE-1A: visible ask_sz=0.13 on -0.50 with max_order_usd=$15 MUST send ONLY 1 slice of
    // 0.13 (never inflating to 0.49 across 4 slices into a depleted book).
    {
        let p_spec = mk_spec(VenueKind::Arcus, "C3A-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:C3A", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 15.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        h_sim.set_position(d("-0.50"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(
            NormalizedLegBook::from_l1(
                T0 + 240,
                T0 + 240,
                d("99.98"),
                d("50"),
                d("100.00"),
                d("0.13"),
            )
            .unwrap(),
        );
        let out = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == d("0.13"))
        );
        assert_eq!(h_sim.submitted_orders().len(), 1);
        assert_eq!(h_sim.submitted_orders()[0].qty, d("0.13"));
    }

    // P1-1 CE-1B: deep book on -2.24 with max_order_usd=$15 MUST send ONLY 1 clip of 0.14 (never
    // bursting 16 serial RTTs for 2.23 across the 200 ms ADL SLA).
    {
        let p_spec = mk_spec(VenueKind::Arcus, "C3B-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:C3B", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 15.0);
        cfg.max_notional_usd = 500.0;
        cfg.max_total_notional_usd = 500.0;
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        h_sim.set_position(d("-2.24"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 380, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 380, "99.98", "100.00"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 380), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == d("0.14"))
        );
        assert_eq!(h_sim.submitted_orders().len(), 1);
        assert_eq!(h_sim.submitted_orders()[0].qty, d("0.14"));
    }

    // P1-1 wire-tick bump edge: dual-open reducible_abs=0.44 with max_steps=14 (wire-tick bumped
    // qty=0.16 down to 0.14) and min_partial=min_final=11: 0.44-0.14=0.30 is in dead zone (28, 33),
    // so adjust_clipped_single_reduce_qty MUST step down to 0.11 leaving 0.33 (3x 0.11 completable).
    {
        let base_req = SlicePlanRequest {
            total_qty: d("0.16"),
            leg_pos: d("-0.54"),
            is_buy: true,
            reduce_only: true,
            full_close_min_size_exempt: false,
            cap_px_usd: d("100.00"),
            min_notional_px_usd: d("100.00"),
            step_size: d("0.01"),
            min_order_size: d("0.11"),
            min_order_notional_usd: 11.0,
            max_order_usd: 14.0,
        };
        let adjusted = adjust_clipped_single_reduce_qty(d("0.16"), d("0.44"), d("0.001"), base_req);
        assert_eq!(adjusted, d("0.11"));
    }

    // P2-1: visible depth clip (ask_sz=0.30 on -0.45, min_order_size=0.20, cap=$50) MUST step down
    // inside BasisCoreEngine::build_single_leg_residual to 0.25 so Tick 2 closes -0.20 cleanly.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "C3V-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:C3V", "0.01", "0.20", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        h_sim.set_position(d("-0.45"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(
            NormalizedLegBook::from_l1(
                T0 + 240,
                T0 + 240,
                d("99.98"),
                d("50"),
                d("100.00"),
                d("0.30"),
            )
            .unwrap(),
        );
        let r1 = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r1, PairStepOutcome::SingleLegReduced { filled, .. } if filled == d("0.25"))
        );
        h_sim.set_book(mk_book(T0 + 260, "99.98", "100.00"));
        let r2 = c
            .step_live(&VirtualClock::new(T0 + 260), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(r2, PairStepOutcome::SingleLegReduced { filled, .. } if filled == d("0.20"))
        );
        assert!(h_sim.position().is_zero() && !c.is_halted());
    }
}

#[tokio::test]
async fn carbon_r3_p1_2_both_outcome_enforces_post_fetch_adl_halt_and_corrupt_fx_fallback() {
    // CE-2A: Active local/Sim flat Hedge + corrupt/overflowing FX on cross-stablecoin Primary
    // residual (`BookFetchOutcome::Both`) MUST degrade to 1:1 and reduce Primary inside 200ms.
    for corrupt_fx in [
        FxQuote::new(0.0, 1.0, T0 + 250),
        FxQuote::new(f64::NAN, 1.0, T0 + 250),
        FxQuote::new(1e308, 1e-308, T0 + 250),
    ] {
        let p_spec = mk_spec(VenueKind::Arcus, "C3FX-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:C3FX", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.10"));
        p_sim.set_book(mk_book(T0 + 250, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 250, "100.00", "100.02")); // triggers BookFetchOutcome::Both
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 250),
                |_, _, _| Some(corrupt_fx),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.10"))
        );
        assert!(p_sim.position().is_zero());
    }

    // CE-2B: `BookFetchOutcome::Both` crossing 200ms during fetch with scale_book_prices overflow
    // MUST latch `HaltedRisk` (`is_halted() == true`) instead of returning `Err` with unhalted state.
    {
        #[derive(Clone)]
        struct SlowOkPort {
            sim: SimVenuePort,
            clk: VirtualClock,
            bump_to: u64,
        }
        #[async_trait]
        impl VenuePort for SlowOkPort {
            fn spec(&self) -> &VenueMarketSpec {
                self.sim.spec()
            }
            async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
                self.clk.set_ms(self.bump_to);
                self.sim.fetch_book(t).await
            }
            async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
                self.sim.fetch_account(t).await
            }
            async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
                self.sim.submit_order(req).await
            }
            async fn cancel_all(&self) -> Result<usize> {
                self.sim.cancel_all().await
            }
        }
        let p_spec = mk_spec(VenueKind::Arcus, "C3OV-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:C3OV", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.30"));
        h_sim.set_position(d("-0.15"));
        let mut big_book = mk_book(T0 + 360, "100.00", "100.02");
        big_book.ask_px = Decimal::MAX; // forces scale_book_prices checked_mul overflow when scale=1.002
        p_sim.set_book(big_book);
        h_sim.set_book(mk_book(T0 + 360, "100.00", "100.02"));
        let clk = VirtualClock::new(T0 + 360);
        let p_port = SlowOkPort {
            sim: p_sim,
            clk: clk.clone(),
            bump_to: T0 + 401,
        };
        let mut c =
            PairBasisCoordinator::new(cfg, p_port, h_sim, 1_000.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        let out = c
            .step_live(
                &clk,
                |_, _, ts| Some(FxQuote::new(1.002, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached"))
                && c.is_halted(),
            "post-fetch >200ms BookFetchOutcome::Both must latch HaltedRisk before FX scaling: {out:?}"
        );
    }
}

#[tokio::test]
async fn carbon_r3_p2_2_dead_zone_prefix_reservation_and_unwind_fail_closed() {
    // 1. >16-slice prefix dead-zone reservation: total_qty=6.90 (69 steps), max_steps=4,
    // min_partial=min_final=3 -> MUST reserve 0.60 (not 0.50 dead zone), covering 6.30 in 16 slices.
    let req_dz = SlicePlanRequest {
        total_qty: d("6.90"),
        leg_pos: d("6.90"),
        is_buy: false,
        reduce_only: true,
        full_close_min_size_exempt: false,
        cap_px_usd: d("100.00"),
        min_notional_px_usd: d("100.00"),
        step_size: d("0.10"),
        min_order_size: d("0.30"),
        min_order_notional_usd: 10.0,
        max_order_usd: 40.0,
    };
    let plan = plan_cap_compliant_slices(req_dz).unwrap();
    assert!(!plan.complete);
    assert_eq!(plan.slices.len(), MAX_CAP_COMPLIANT_SLICES);
    let sum: Decimal = plan.slices.iter().copied().sum();
    assert_eq!(sum, d("6.30"));
    assert_eq!(req_dz.total_qty - sum, d("0.60"));

    // 2. Partial-fill 2-slice Unwind dead-zone remainder: entry fills 0.60 at $50 (notional $30
    // <= $40 cap), Leg-2 rejects, then unwind refetches at $102.60 (max_steps=38, min=30 -> plan
    // [0.30, 0.30]). Slice 0 partially fills 0.21 -> remainder 0.39 lies in dead zone (38, 60) ->
    // MUST fail-closed to HaltedRisk via `!is_request_completable(rem_req)`!
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:DZ", "0.01", "0.30", 10.0);
    let h_spec = mk_spec(VenueKind::Entropy, "io:DZ", "0.01", "0.01", 10.0);
    let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 40.0);
    cfg.clip_usd = 30.0;
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    #[derive(Clone)]
    struct SurgeOnSecondReadPort {
        sim: SimVenuePort,
        reads: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl VenuePort for SurgeOnSecondReadPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
            let n = self.reads.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(mk_book(t, "50.00", "50.01"))
            } else {
                Ok(mk_book(t, "102.58", "102.60"))
            }
        }
        async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(t).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }
    p_sim.push_outcome(SimOrderOutcome::FillFull); // Entry SELL 0.60 at $50
    h_sim.push_outcome(SimOrderOutcome::Reject("leg2_miss".to_owned()));
    p_sim.push_outcome(SimOrderOutcome::FillRatio(d("0.7"))); // Unwind slice 0 (0.30) fills 0.21 -> rem=0.39 dead zone
    let p_port = SurgeOnSecondReadPort {
        sim: p_sim.clone(),
        reads: Arc::new(AtomicUsize::new(0)),
    };
    h_sim.set_book(mk_book(T0 + 400, "49.85", "49.86"));
    let mut c =
        PairBasisCoordinator::new(cfg, p_port, h_sim, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    let out = c
        .step_live(&VirtualClock::new(T0 + 400), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("no_feasible_cap_compliant_slice"))
            && c.is_halted(),
        "uncompletable 2-slice Unwind dead-zone remainder must fail-closed to HaltedRisk: {out:?}"
    );
    assert_eq!(p_sim.position(), d("-0.39"));
}

#[tokio::test]
async fn prod_p0_sub_1pct_residual_reduces_exits_and_refreshes_adl_timer() {
    // Part A: Sub-1% reducible Primary excess (+20.15 / -20.00 -> 0.74% <= 1%):
    // must NOT arm exclusive ADL preemption, and MUST reduce Primary excess +0.15 cleanly.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "SUBA-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:SUBA", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        cfg.max_notional_usd = 3_000.0;
        cfg.max_total_notional_usd = 3_000.0;
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("20.15"));
        h_sim.set_position(d("-20.00"));
        p_sim.set_book(mk_book(T0 + 500, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 500, "100.00", "100.02"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        assert!(c.confirmed_unplanned_residual_since_ms().is_none());
        let out = c
            .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.15"))
        );
        assert_eq!(p_sim.position(), d("20.00"));
        assert_eq!(h_sim.position(), d("-20.00"));
    }

    // Part B: Sub-1% irreducible stub (+20.01 / -20.00 -> 0.05% <= 1%, $1 < $5/$10):
    // blocks scale-in, allows paired exit of 20.00, and stamps a FRESH ADL timer at t_exit.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "SUBB-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:SUBB", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 2_500.0);
        cfg.max_notional_usd = 3_000.0;
        cfg.max_total_notional_usd = 3_000.0;
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("20.01"));
        h_sim.set_position(d("-20.00"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        assert!(c.confirmed_unplanned_residual_since_ms().is_none());

        p_sim.set_book(mk_book(T0 + 500, "99.70", "99.72"));
        h_sim.set_book(mk_book(T0 + 500, "100.00", "100.02"));
        let hold = c
            .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(hold, PairStepOutcome::Hold { ref reason } if reason == "residual_blocks_entry")
        );

        let t_exit = T0 + 600_500;
        p_sim.set_book(mk_book(t_exit, "100.20", "100.22"));
        h_sim.set_book(mk_book(t_exit, "99.98", "100.00"));
        let exit_out = c
            .step_live(&VirtualClock::new(t_exit), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(exit_out, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("20.00"))
        );
        assert_eq!(p_sim.position(), d("0.01"));
        assert_eq!(h_sim.position(), d("0.00"));
        let stamped = c
            .confirmed_unplanned_residual_since_ms()
            .expect("crossing >1% must stamp fresh ADL timer");
        assert!(
            stamped >= t_exit && stamped <= t_exit + 100,
            "ADL timer must be freshly stamped at exit (not T0 + 200): stamped={stamped}, t_exit={t_exit}"
        );
        p_sim.set_book(mk_book(stamped + 10, "100.20", "100.22"));
        h_sim.set_book(mk_book(stamped + 10, "99.98", "100.00"));
        let close_out = c
            .step_live(&VirtualClock::new(stamped + 10), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(close_out, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.01"))
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());
    }

    // Part C: Non-exempt min_order_size=0.05 on +20.01/-20.00 steps down paired exit 20.00 -> 19.95.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:SUBC", "0.01", "0.05", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:SUBC", "0.01", "0.05", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 2_500.0);
        cfg.max_notional_usd = 3_000.0;
        cfg.max_total_notional_usd = 3_000.0;
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("20.01"));
        h_sim.set_position(d("-20.00"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 500, "100.20", "100.22"));
        h_sim.set_book(mk_book(T0 + 500, "99.98", "100.00"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 500), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("19.95"))
        );
        assert_eq!(p_sim.position(), d("0.06"));
        assert_eq!(h_sim.position(), d("-0.05"));
        let tail_ts = c
            .confirmed_unplanned_residual_since_ms()
            .expect("unpairable (+0.06, -0.05) tail must arm ADL full-leg close");
        // Carbon R5 P0-1 Trigger B: step all the way to (0, 0) via sequential full-leg closes!
        p_sim.set_book(mk_book(tail_ts + 10, "100.20", "100.22"));
        h_sim.set_book(mk_book(tail_ts + 10, "99.98", "100.00"));
        let close1 = c
            .step_live(&VirtualClock::new(tail_ts + 10), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(close1, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.06")),
            "expected Primary full-leg close 0.06, got {close1:?}"
        );
        assert!(p_sim.position().is_zero() && h_sim.position() == d("-0.05"));
        p_sim.set_book(mk_book(tail_ts + 20, "100.20", "100.22"));
        h_sim.set_book(mk_book(tail_ts + 20, "99.98", "100.00"));
        let close2 = c
            .step_live(&VirtualClock::new(tail_ts + 20), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(close2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.05")),
            "expected Hedge full-leg close 0.05, got {close2:?}"
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());
    }
}

#[tokio::test]
async fn carbon_r5_p0_1_multi_clip_50usd_cap_and_asymmetric_tail_close_to_zero() {
    // Trigger A (Tokyo production $50 max_order_usd): (+1.51, -1.50) -> (+1.02, -1.01) ->
    // (+0.53, -0.52) [1.89% > 1%, wait 300ms > 200ms SLA without halting!] -> (+0.04, -0.03) ->
    // (0.00, -0.03) -> (0.00, 0.00).
    {
        let p_spec = mk_spec(VenueKind::Arcus, "R5A-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R5A", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        cfg.max_notional_usd = 500.0;
        cfg.max_total_notional_usd = 500.0;
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("1.51"));
        h_sim.set_position(d("-1.50"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        assert!(c.confirmed_unplanned_residual_since_ms().is_none());

        // Clip 1: (+1.51, -1.50) -> (+1.02, -1.01)
        let t1 = T0 + 500;
        p_sim.set_book(mk_book(t1, "100.20", "100.22"));
        h_sim.set_book(mk_book(t1, "99.98", "100.00"));
        let out1 = c
            .step_live(&VirtualClock::new(t1), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out1, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("0.49"))
        );
        assert_eq!(
            (p_sim.position(), h_sim.position()),
            (d("1.02"), d("-1.01"))
        );
        assert!(c.confirmed_unplanned_residual_since_ms().is_none());

        // Clip 2: (+1.02, -1.01) -> (+0.53, -0.52) (ratio 1.89% > 1%, still paired-exitable -> no 200ms death clock!)
        let t2 = t1 + 100;
        p_sim.set_book(mk_book(t2, "100.20", "100.22"));
        h_sim.set_book(mk_book(t2, "99.98", "100.00"));
        let out2 = c
            .step_live(&VirtualClock::new(t2), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out2, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("0.49"))
        );
        assert_eq!(
            (p_sim.position(), h_sim.position()),
            (d("0.53"), d("-0.52"))
        );
        assert!(
            c.confirmed_unplanned_residual_since_ms().is_none(),
            "paired-exitable (+0.53, -0.52) stub must NOT arm 200ms ADL preemption"
        );

        // Wait 300ms (> 200ms ADL SLA) before Clip 3: must NOT halt and must close 0.49 -> (+0.04, -0.03)!
        let t3 = t2 + 300;
        p_sim.set_book(mk_book(t3, "100.20", "100.22"));
        h_sim.set_book(mk_book(t3, "99.98", "100.00"));
        let out3 = c
            .step_live(&VirtualClock::new(t3), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out3, PairStepOutcome::PairedExecuted { kind: "exit", first_filled, .. } if first_filled == d("0.49")),
            "expected Clip 3 paired exit 0.49 after 300ms pause, got {out3:?}"
        );
        assert_eq!(
            (p_sim.position(), h_sim.position()),
            (d("0.04"), d("-0.03"))
        );
        let t_tail = c
            .confirmed_unplanned_residual_since_ms()
            .expect("unpairable (+0.04, -0.03) tail must freshly arm ADL timer");
        assert!(t_tail >= t3 && t_tail <= t3 + 100);

        // Clip 4: sequential full-leg close Primary SELL 0.04 -> (0.00, -0.03)
        p_sim.set_book(mk_book(t_tail + 10, "100.20", "100.22"));
        h_sim.set_book(mk_book(t_tail + 10, "99.98", "100.00"));
        let out4 = c
            .step_live(&VirtualClock::new(t_tail + 10), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out4, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.04"))
        );
        assert_eq!(
            (p_sim.position(), h_sim.position()),
            (d("0.00"), d("-0.03"))
        );

        // Clip 5: surviving full-leg close Hedge BUY 0.03 -> (0.00, 0.00)
        p_sim.set_book(mk_book(t_tail + 20, "100.20", "100.22"));
        h_sim.set_book(mk_book(t_tail + 20, "99.98", "100.00"));
        let out5 = c
            .step_live(&VirtualClock::new(t_tail + 20), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out5, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.03"))
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());
    }

    // Asymmetric cross-venue min notional tail: (+0.09, -0.10) on Arcus ($5) <-> TradeXyz ($10)
    // cannot paired-exit 0.09 ($9 < $10 partial on Hedge), so closes Hedge 0.10 then Primary 0.09.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "R5B-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R5B", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("0.09"));
        h_sim.set_position(d("-0.10"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        p_sim.set_book(mk_book(T0 + 220, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 220, "100.00", "100.02"));
        let out1 = c
            .step_live(&VirtualClock::new(T0 + 220), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out1, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.10"))
        );
        assert_eq!((p_sim.position(), h_sim.position()), (d("0.09"), d("0.00")));
        p_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        h_sim.set_book(mk_book(T0 + 240, "100.00", "100.02"));
        let out2 = c
            .step_live(&VirtualClock::new(T0 + 240), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.09"))
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero() && !c.is_halted());
    }
}

#[tokio::test]
async fn carbon_r5_p1_1_corrupt_fx_overflow_never_leaks_into_paired_exit_and_p1_2_cross_leg_fallback()
 {
    // P1-1: Sub-1% stub (+20.01, -20.00) with overflowing FX scaling MUST return Err (never
    // degrade to 1:1 fallback for Priority 1 paired exit).
    {
        let p_spec = mk_spec(VenueKind::Arcus, "R5FX-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R5FX", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 2_500.0);
        cfg.max_notional_usd = 3_000.0;
        cfg.max_total_notional_usd = 3_000.0;
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d("20.01"));
        h_sim.set_position(d("-20.00"));
        let mut big_book = mk_book(T0 + 500, "100.20", "100.22");
        big_book.ask_px = Decimal::MAX; // forces scale_book_prices checked_mul overflow when scale=1.002
        p_sim.set_book(big_book.clone());
        h_sim.set_book(mk_book(T0 + 500, "99.98", "100.00"));
        let mut c = PairBasisCoordinator::new(
            cfg.clone(),
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        let res = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| Some(FxQuote::new(1.002, 1.0, ts)),
                |_| None,
            )
            .await;
        assert!(
            res.is_err(),
            "overflowing FX scaling on sub-1% stub must return Err, not degrade into Priority 1 exit: {res:?}"
        );
        assert!(p_sim.submitted_orders().is_empty() && h_sim.submitted_orders().is_empty());

        // Even on (>1%) (+0.53, -0.52) reconciled before any book (where allow_corrupt_fx_fallback
        // is initially true), corrupt_fx_fallback MUST NEVER leak into Priority 1 paired exit.
        p_sim.set_position(d("0.53"));
        h_sim.set_position(d("-0.52"));
        let mut c2 = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c2.reconcile_from_venues(T0 + 450).await.unwrap();
        let out = c2
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| Some(FxQuote::new(1.002, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { .. }),
            "corrupt_fx_fallback must never execute Priority 1 paired exit: {out:?}"
        );
        assert!(p_sim.submitted_orders().is_empty() && h_sim.submitted_orders().is_empty());
    }

    // P1-2: Same-sign dual-open active breach MUST fall back to opposite leg when preferred leg
    // book is thin (both Primary->Hedge and Hedge->Primary).
    for (p_inv, h_inv, thin_primary, expected_leg) in [
        ("0.30", "0.20", true, LegRole::Hedge),
        ("0.20", "0.30", false, LegRole::Primary),
    ] {
        let p_spec = mk_spec(VenueKind::Arcus, "R5FB-USD", "0.01", "0.01", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:R5FB", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 50.0);
        let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
        p_sim.set_position(d(p_inv));
        h_sim.set_position(d(h_inv));
        let thin_book = NormalizedLegBook::from_l1(
            T0 + 250,
            T0 + 250,
            d("100.00"),
            d("0.001"),
            d("100.02"),
            d("10.0"),
        )
        .unwrap();
        let deep_book = mk_book(T0 + 250, "100.00", "100.02");
        if thin_primary {
            p_sim.set_book(thin_book);
            h_sim.set_book(deep_book);
        } else {
            p_sim.set_book(deep_book);
            h_sim.set_book(thin_book);
        }
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            10_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        let out = c
            .step_live(&VirtualClock::new(T0 + 250), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { leg, filled } if leg == expected_leg && filled == d("0.20")),
            "expected cross-leg fallback to {expected_leg:?} for ({p_inv}, {h_inv}), got {out:?}"
        );
    }
}

#[tokio::test]
async fn m51_wdc_incident_slow_step1_rtt_completes_step2_and_closes_7dec_arcus_exact_zero() {
    use aleph_domain::{Clock, MonotonicNs};
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone)]
    struct SharedClock(Arc<AtomicU64>);
    impl Clock for SharedClock {
        fn now_unix_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
        fn now_unix_ns(&self) -> u64 {
            self.0.load(Ordering::SeqCst).saturating_mul(1_000_000)
        }
        fn now_monotonic_ns(&self) -> MonotonicNs {
            MonotonicNs(self.0.load(Ordering::SeqCst).saturating_mul(1_000_000))
        }
    }

    #[derive(Clone)]
    struct AuthStepRttPort {
        inner: SimVenuePort,
        auth_step: Option<Decimal>,
        clock: Arc<AtomicU64>,
        submit_rtt_ms: u64,
    }

    #[async_trait]
    impl crate::runtime::venue_port::VenuePort for AuthStepRttPort {
        fn spec(&self) -> &crate::runtime::venue_port::VenueMarketSpec {
            self.inner.spec()
        }
        fn authoritative_step_size(&self) -> Option<Decimal> {
            self.auth_step
        }
        async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(
            &self,
            now_ms: u64,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(
            &self,
            req: &crate::runtime::venue_port::VenueOrderReq,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueOrderResult> {
            if self.submit_rtt_ms > 0 {
                self.clock.fetch_add(self.submit_rtt_ms, Ordering::SeqCst);
            }
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> anyhow::Result<usize> {
            self.inner.cancel_all().await
        }
    }

    // Exact 2027-01-02 06:30:38Z WDC reproduction:
    // - Coarse TOML default step_size = 0.001 on Arcus WDC-USD, authoritative market step = 1e-7
    // - Arcus partially filled +0.0232745 ($7.91), TradeXYZ unwound to -0.024 ($8.16 < $10)
    // - Step 1 (TradeXYZ +0.024) takes 742 ms HL on-chain confirmation RTT (> 200 ms halt_sla_ms)
    // - Step 2 MUST dispatch immediately after Step 1 and close exact 0.0232745 to zero!
    let clk = Arc::new(AtomicU64::new(T0));
    let p_spec = mk_spec(VenueKind::Arcus, "WDC-USD", "0.001", "0.001", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:WDC", "0.001", "0.001", 10.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Hedge, 40.0);
    let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
    p_sim.set_position(d("0.0232745"));
    h_sim.set_position(d("-0.024"));
    let p_port = AuthStepRttPort {
        inner: p_sim.clone(),
        auth_step: Some(d("0.0000001")),
        clock: clk.clone(),
        submit_rtt_ms: 99,
    };
    let h_port = AuthStepRttPort {
        inner: h_sim.clone(),
        auth_step: Some(d("0.001")),
        clock: clk.clone(),
        submit_rtt_ms: 742,
    };
    let mut c =
        PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    assert_eq!(c.config().primary.step_size, d("0.0000001"));
    assert_eq!(c.config().hedge.step_size, d("0.001"));
    c.reconcile_from_venues(T0).await.unwrap();
    assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(T0));

    // Tick 1 at T0 + 1ms: dispatches slow Hedge full close (0.024, 742 ms RTT).
    clk.store(T0 + 1, Ordering::SeqCst);
    p_sim.set_book(mk_book(T0 + 1, "339.69", "339.71"));
    h_sim.set_book(mk_book(T0 + 1, "339.99", "340.01"));
    let out1 = c
        .step_live(&SharedClock(clk.clone()), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out1, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.024")),
        "expected Step 1 Hedge full close, got {out1:?}"
    );
    assert_eq!(clk.load(Ordering::SeqCst), T0 + 743);
    assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(T0 + 743));
    assert!(!c.is_halted());

    // Tick 2 at T0 + 744ms (1 ms after Step 1 confirmed): MUST NOT trip 200ms SLA; MUST close exact 0.0232745!
    clk.store(T0 + 744, Ordering::SeqCst);
    p_sim.set_book(mk_book(T0 + 744, "339.69", "339.71"));
    h_sim.set_book(mk_book(T0 + 744, "339.99", "340.01"));
    let out2 = c
        .step_live(&SharedClock(clk.clone()), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Primary, filled } if filled == d("0.0232745")),
        "expected Step 2 exact 7-decimal Arcus close, got {out2:?}"
    );
    assert_eq!(
        (p_sim.position(), h_sim.position()),
        (Decimal::ZERO, Decimal::ZERO)
    );
    assert!(!c.is_halted());
    assert_eq!(c.confirmed_unplanned_residual_since_ms(), None);
}

#[tokio::test]
async fn m51_bounded_progress_resets_still_halt_on_dripping_fills_and_stalled_zero_fills() {
    use crate::runtime::venue_port::adapters::SimOrderOutcome;
    use aleph_domain::{Clock, MonotonicNs};
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone)]
    struct SharedClock(Arc<AtomicU64>);
    impl Clock for SharedClock {
        fn now_unix_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
        fn now_unix_ns(&self) -> u64 {
            self.0.load(Ordering::SeqCst).saturating_mul(1_000_000)
        }
        fn now_monotonic_ns(&self) -> MonotonicNs {
            MonotonicNs(self.0.load(Ordering::SeqCst).saturating_mul(1_000_000))
        }
    }

    #[derive(Clone)]
    struct SlowSim {
        inner: SimVenuePort,
        clock: Arc<AtomicU64>,
        rtt_ms: u64,
    }

    #[async_trait]
    impl crate::runtime::venue_port::VenuePort for SlowSim {
        fn spec(&self) -> &crate::runtime::venue_port::VenueMarketSpec {
            self.inner.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(
            &self,
            now_ms: u64,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(
            &self,
            req: &crate::runtime::venue_port::VenueOrderReq,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueOrderResult> {
            self.clock.fetch_add(self.rtt_ms, Ordering::SeqCst);
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> anyhow::Result<usize> {
            self.inner.cancel_all().await
        }
    }

    // 1. Dripping 250 ms partial fills exhaust MAX_RESIDUAL_PROGRESS_RESETS (2) and halt on step 4.
    let clk = Arc::new(AtomicU64::new(T0));
    let p_spec = mk_spec(VenueKind::Arcus, "DRIP-USD", "0.01", "0.01", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:DRIP", "0.01", "0.01", 10.0);
    let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Primary, 500.0);
    let p_sim = SimVenuePort::new(p_spec, 5_000.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec, 5_000.0).unwrap();
    p_sim.set_position(d("1.00"));
    for _ in 0..4 {
        p_sim.push_outcome(SimOrderOutcome::FillRatio(d("0.10")));
    }
    let mut c = PairBasisCoordinator::new(
        cfg,
        SlowSim {
            inner: p_sim.clone(),
            clock: clk.clone(),
            rtt_ms: 250,
        },
        h_sim.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c.reconcile_from_venues(T0).await.unwrap();
    for step_idx in 0..3 {
        let now = clk.load(Ordering::SeqCst) + 1;
        clk.store(now, Ordering::SeqCst);
        p_sim.set_book(mk_book(now, "100.00", "100.02"));
        h_sim.set_book(mk_book(now, "100.00", "100.02"));
        let out = c
            .step_live(&SharedClock(clk.clone()), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled > Decimal::ZERO),
            "step {step_idx} should reduce, got {out:?}"
        );
        assert!(!c.is_halted());
    }
    // After 3 fills (resets exhausted on fill #2, fill #3 took 250ms without resetting), next tick MUST halt!
    let now = clk.load(Ordering::SeqCst) + 1;
    clk.store(now, Ordering::SeqCst);
    p_sim.set_book(mk_book(now, "100.00", "100.02"));
    h_sim.set_book(mk_book(now, "100.00", "100.02"));
    let halt = c
        .step_live(&SharedClock(clk.clone()), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(halt, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached")),
        "dripping partial fills past reset cap must halt, got {halt:?}"
    );
    assert!(c.is_halted());

    // 2. Rejected/zero-fill order taking 250 ms MUST NOT advance the SLA clock and MUST halt.
    let clk2 = Arc::new(AtomicU64::new(T0));
    let p_spec2 = mk_spec(VenueKind::Arcus, "ZERO-USD", "0.01", "0.01", 5.0);
    let h_spec2 = mk_spec(VenueKind::TradeXyz, "xyz:ZERO", "0.01", "0.01", 10.0);
    let cfg2 = mk_cfg(p_spec2.clone(), h_spec2.clone(), LegRole::Primary, 500.0);
    let p_sim2 = SimVenuePort::new(p_spec2, 5_000.0).unwrap();
    let h_sim2 = SimVenuePort::new(h_spec2, 5_000.0).unwrap();
    p_sim2.set_position(d("0.50"));
    p_sim2.push_outcome(SimOrderOutcome::Reject("ioc_unfilled".into()));
    let mut c2 = PairBasisCoordinator::new(
        cfg2,
        SlowSim {
            inner: p_sim2.clone(),
            clock: clk2.clone(),
            rtt_ms: 250,
        },
        h_sim2.clone(),
        10_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    c2.reconcile_from_venues(T0).await.unwrap();
    clk2.store(T0 + 1, Ordering::SeqCst);
    p_sim2.set_book(mk_book(T0 + 1, "100.00", "100.02"));
    h_sim2.set_book(mk_book(T0 + 1, "100.00", "100.02"));
    let _ = c2
        .step_live(&SharedClock(clk2.clone()), fx_one, |_| None)
        .await
        .unwrap();
    assert_eq!(c2.confirmed_unplanned_residual_since_ms(), Some(T0));
    clk2.store(T0 + 252, Ordering::SeqCst);
    p_sim2.set_book(mk_book(T0 + 252, "100.00", "100.02"));
    h_sim2.set_book(mk_book(T0 + 252, "100.00", "100.02"));
    let halt2 = c2
        .step_live(&SharedClock(clk2.clone()), fx_one, |_| None)
        .await
        .unwrap();
    assert!(
        matches!(halt2, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached")),
        "zero-fill must never reset ADL SLA clock, got {halt2:?}"
    );
}

#[tokio::test]
async fn m51_authoritative_step_and_min_size_close_sub_toml_dust_live_and_shutdown() {
    use async_trait::async_trait;

    #[derive(Clone)]
    struct AuthSizingPort {
        inner: SimVenuePort,
        step: Decimal,
        min_sz: Decimal,
    }

    #[async_trait]
    impl crate::runtime::venue_port::VenuePort for AuthSizingPort {
        fn spec(&self) -> &crate::runtime::venue_port::VenueMarketSpec {
            self.inner.spec()
        }
        fn authoritative_step_size(&self) -> Option<Decimal> {
            Some(self.step)
        }
        fn authoritative_min_order_size(&self) -> Option<Decimal> {
            Some(self.min_sz)
        }
        async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(
            &self,
            now_ms: u64,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(
            &self,
            req: &crate::runtime::venue_port::VenueOrderReq,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueOrderResult> {
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> anyhow::Result<usize> {
            self.inner.cancel_all().await
        }
    }

    // 1. Live single-leg close of +0.0004 on Entropy io:SNDK (non-exempt venue, auth step/min=1e-4)
    //    starting from coarse TOML 0.001/0.001 defaults.
    {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:SNDK", "0.001", "0.001", 10.0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:SNDK", "0.001", "0.001", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Hedge, 40.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        h_sim.set_position(d("0.0004"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            AuthSizingPort {
                inner: p_sim.clone(),
                step: d("0.001"),
                min_sz: d("0.001"),
            },
            AuthSizingPort {
                inner: h_sim.clone(),
                step: d("0.0001"),
                min_sz: d("0.0001"),
            },
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        assert_eq!(c.config().hedge.step_size, d("0.0001"));
        assert_eq!(c.config().hedge.min_order_size, d("0.0001"));
        c.reconcile_from_venues(T0).await.unwrap();
        p_sim.set_book(mk_book(T0 + 10, "80.00", "80.02"));
        h_sim.set_book(mk_book(T0 + 10, "80.00", "80.02"));
        let out = c
            .step_live(&VirtualClock::new(T0 + 10), fx_one, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.0004")),
            "expected exact 0.0004 io:SNDK live close, got {out:?}"
        );
        assert_eq!(h_sim.position(), Decimal::ZERO);
    }

    // 2. Shutdown flatten of +0.0002745 on Arcus WDC-USD (auth step/min=1e-7) starting from
    //    coarse TOML 0.001/0.001 defaults.
    {
        let p_spec = mk_spec(VenueKind::Arcus, "WDC-USD", "0.001", "0.001", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:WDC", "0.001", "0.001", 10.0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), LegRole::Hedge, 40.0);
        let p_sim = SimVenuePort::new(p_spec, 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec, 500.0).unwrap();
        p_sim.set_position(d("0.0002745"));
        p_sim.set_book(mk_book(T0, "338.00", "338.10"));
        h_sim.set_book(mk_book(T0, "338.00", "338.10"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            AuthSizingPort {
                inner: p_sim.clone(),
                step: d("0.0000001"),
                min_sz: d("0.0000001"),
            },
            AuthSizingPort {
                inner: h_sim.clone(),
                step: d("0.001"),
                min_sz: d("0.001"),
            },
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        assert_eq!(c.config().primary.step_size, d("0.0000001"));
        assert_eq!(c.config().primary.min_order_size, d("0.0000001"));
        c.flatten_for_shutdown(T0).await.unwrap();
        assert_eq!(p_sim.position(), Decimal::ZERO);
        assert_eq!(p_sim.submitted_orders().len(), 1);
        assert_eq!(p_sim.submitted_orders()[0].qty, d("0.0002745"));
    }
}
