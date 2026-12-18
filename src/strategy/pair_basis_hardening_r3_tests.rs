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
