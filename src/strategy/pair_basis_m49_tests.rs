use super::leg2_guard::{PairArrivalLatencyTracker, is_ioc_arrival_result};
use super::test_support::{HookedPort, SimPortDelegate, dec, test_cfg, test_spec};
use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{
    BasisCoreBooksInput, BasisCoreEngine, BasisMarketContext, BasisSessionBandParams,
    BasisSessionBandsConfig,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, SessionRegime};
use aleph_domain::VirtualClock;
use async_trait::async_trait;
use rust_decimal::Decimal;

fn l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: dec(bids[0].0),
        bid_sz: dec(bids[0].1),
        ask_px: dec(asks[0].0),
        ask_sz: dec(asks[0].1),
        bids: bids.iter().map(|(p, q)| (dec(p), dec(q))).collect(),
        asks: asks.iter().map(|(p, q)| (dec(p), dec(q))).collect(),
    }
}

fn base_pair_cfg() -> PairBasisConfig {
    let p = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    let h = test_spec(VenueKind::Entropy, "io:NVDA");
    test_cfg("m49_test", p, h)
}

#[test]
fn decoupled_leg2_reserve_eliminates_starvation_keeps_emergency_limit_and_falls_back_to_l1() {
    let mut cfg = base_pair_cfg();
    cfg.primary = VenueMarketSpec {
        venue: VenueKind::Arcus,
        market: "NVDA-USD".into(),
        asset_class: "equity".into(),
        tier: "default".into(),
        settlement_currency: Some("USDG".into()),
        maker_fee_bps: 0.0,
        taker_fee_bps: 2.25,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: dec("0.01"),
        min_order_size: dec("0.01"),
        min_order_notional_usd: 5.0,
        shm_symbol_id: None,
        shm_exchange_id: None,
    };
    cfg.hedge = VenueMarketSpec {
        venue: VenueKind::TradeXyz,
        market: "xyz:NVDA".into(),
        asset_class: "equity".into(),
        tier: "growth_mode".into(),
        settlement_currency: Some("USDC".into()),
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: dec("0.01"),
        min_order_size: dec("0.01"),
        min_order_notional_usd: 10.0,
        shm_symbol_id: None,
        shm_exchange_id: None,
    };
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.slippage_bps = 8.0;
    cfg.leg1_edge_bounded_min_net_bps = Some(1.0);
    // +12 bp gross edge (Arcus ask=100.00, XYZ bid=100.12), RT fee = 6.30 bp.
    let p_book = l2_book(10_000, &[("99.99", "5.00")], &[("100.00", "5.00")]);
    let h_book = l2_book(10_000, &[("100.12", "5.00")], &[("100.13", "5.00")]);
    let ctx = PairLimitContext {
        first_leg: LegRole::Hedge,
        direction_primary_buy: true,
        reduce_only: false,
        timed_out: false,
        effective_exit_bp: 0.0,
        eval_primary: &p_book,
        hedge_book: &h_book,
        primary_price_scale: Decimal::ONE,
        primary_native_limit: dec("100.08"),
        hedge_native_limit: dec("100.04"),
    };
    let q = |_leg: LegRole, px: Decimal, buy: bool| {
        let scaled = (px * dec("100"))
            .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::ToZero)
            / dec("100");
        Some(if buy {
            scaled
        } else if scaled < px {
            scaled + dec("0.01")
        } else {
            scaled
        })
    };

    // Legacy (`leg2_entry_slip_reserve_bps = None`): +12 bp rejected (< 8 + 6.3 + 1 = 15.3 bp).
    assert!(
        cfg.bounded_entry_limits_for_qty(ctx, &p_book, Some(dec("0.25")), q)
            .is_none()
    );

    // Decoupled (`reserve = 2.0 bp`): +12 bp accepted (>= 2 + 6.3 + 1 = 9.3 bp), AND Leg-2 wire
    // limit stays at emergency `100.08` (never tightened to 100.02)!
    cfg.leg2_entry_slip_reserve_bps = Some(2.0);
    let (p_lim, h_lim) = cfg
        .bounded_entry_limits_for_qty(ctx, &p_book, Some(dec("0.25")), q)
        .expect("decoupled reserve must admit +12 bp");
    assert_eq!(p_lim, dec("100.08"));
    assert!(h_lim <= dec("100.12") && h_lim >= dec("100.09"));

    // Pre-dispatch guard (`entry_wire_covers_second_book_ref`) catches fresh Leg-2 drift & FX shift!
    assert_eq!(
        cfg.entry_wire_covers_second_book_ref(
            LegRole::Hedge,
            false,
            Decimal::ONE,
            h_lim,
            p_lim,
            &p_book,
            dec("0.25")
        ),
        Some(true)
    );
    let drifted_p = l2_book(10_010, &[("100.03", "5.00")], &[("100.05", "5.00")]);
    assert_eq!(
        cfg.entry_wire_covers_second_book_ref(
            LegRole::Hedge,
            false,
            Decimal::ONE,
            h_lim,
            p_lim,
            &drifted_p,
            dec("0.25")
        ),
        Some(false)
    );
    // Fresh FX depeg (+15 bp higher primary quote cost) also fails closed!
    assert_eq!(
        cfg.entry_wire_covers_second_book_ref(
            LegRole::Hedge,
            false,
            dec("1.0015"),
            h_lim,
            p_lim,
            &p_book,
            dec("0.25")
        ),
        Some(false)
    );

    // Carbon P1-1: Multi-level L2 walk fails floor for qty=2.50, 1-step L1 fallback rescues qty=1.20!
    let thin_l1_p = l2_book(
        10_000,
        &[("99.99", "5.00")],
        &[("100.00", "1.20"), ("100.07", "3.00")],
    );
    let ctx_l1 = PairLimitContext {
        eval_primary: &thin_l1_p,
        ..ctx
    };
    assert!(
        cfg.bounded_entry_limits_for_qty(ctx_l1, &thin_l1_p, Some(dec("2.50")), q)
            .is_none()
    );
    let (p_fb, _h_fb, q_fb) = cfg
        .bounded_entry_limits_with_l1_fallback(ctx_l1, &thin_l1_p, dec("2.50"), q)
        .expect("1-step L1 fallback must rescue profitable 1.20 qty");
    assert_eq!(q_fb, dec("1.20"));
    assert_eq!(p_fb, dec("100.08"));
}

#[test]
fn pair_arrival_latency_tracker_is_fail_closed_per_leg_one_way_and_status_filtered() {
    let mut tracker = PairArrivalLatencyTracker::default();
    assert_eq!(tracker.effective_pair_arrival_ms(), None);

    // Single leg measured -> STILL None (fail closed until BOTH legs measured!).
    tracker.record_rtt_ms(LegRole::Hedge, 80.0);
    assert_eq!(tracker.ewma_ms_for_leg(LegRole::Hedge), Some(40.0));
    assert_eq!(tracker.effective_pair_arrival_ms(), None);

    // Second leg measured (slower Arcus 300ms RTT -> 150ms one-way) -> bottleneck max(40, 150) = 150ms!
    tracker.record_rtt_ms(LegRole::Primary, 300.0);
    assert_eq!(tracker.ewma_ms_for_leg(LegRole::Primary), Some(150.0));
    assert_eq!(tracker.samples_for_leg(LegRole::Primary), 1);
    assert_eq!(tracker.effective_pair_arrival_ms(), Some(150.0));
    assert_eq!(tracker.total_samples(), 2);

    // Fast HL fills on Hedge can NEVER dilute slow Primary bottleneck!
    for _ in 0..10 {
        tracker.record_rtt_ms(LegRole::Hedge, 40.0);
    }
    assert_eq!(tracker.effective_pair_arrival_ms(), Some(150.0));

    let mk_res = |status: VenueOrderStatus, oid: Option<&str>| VenueOrderResult {
        client_order_id: "c1".into(),
        exchange_order_id: oid.map(str::to_owned),
        status,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: None,
    };
    assert!(is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::Filled,
        Some("o1")
    )));
    assert!(is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::PartialFill,
        Some("o1")
    )));
    assert!(is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::Rejected,
        Some("o1")
    )));
    assert!(!is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::Rejected,
        None
    )));
    assert!(!is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::UncertainTimeout,
        Some("o1")
    )));
    assert!(!is_ioc_arrival_result(&mk_res(
        VenueOrderStatus::Resting,
        Some("o1")
    )));
}

#[test]
fn session_bands_compose_with_exit_taper_kalman_max_hold_and_fresh_tick_preview() {
    let mut cfg = base_pair_cfg();
    cfg.exit_bp = 0.0;
    cfg.max_hold_ms = 43_200_000;
    cfg.exit_taper_start_ms = Some(21_600_000);
    cfg.exit_taper_floor_bp = Some(-2.0);
    cfg.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 2.0,
            exit_bp: 0.5,
            max_entry_bp: 60.0,
            slippage_bps: 6.0,
            persist_ms: Some(100),
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 4.0,
            exit_bp: -0.5,
            max_entry_bp: 80.0,
            slippage_bps: 10.0,
            persist_ms: Some(400),
        },
    });
    cfg.validate().unwrap();
    assert_eq!(cfg.max_effective_slippage_bps(), 10.0);
    assert_eq!(
        cfg.effective_slippage_bps_for_regime(SessionRegime::UsRth),
        6.0
    );
    assert_eq!(
        cfg.effective_slippage_bps_for_regime(SessionRegime::OffHours),
        10.0
    );
    assert!((cfg.effective_exit_bp_for_regime(10_000, SessionRegime::UsRth) - 0.5).abs() < 1e-12);
    assert!(
        (cfg.effective_exit_bp_for_regime(10_000, SessionRegime::OffHours) - (-0.5)).abs() < 1e-12
    );
    assert!(
        (cfg.effective_exit_bp_for_regime(32_400_000, SessionRegime::UsRth) - (-0.75)).abs()
            < 1e-12
    );

    // Kalman `max_hold_ms_cap` shorter than `exit_taper_start_ms` clamps taper cleanly to floor!
    let kcfg = KalmanBasisConfig {
        max_hold_ms_cap: 10_000_000,
        ou_min_samples: 4,
        min_dislocation_bps: 3.0,
        max_dislocation_bps: 50.0,
        ..Default::default()
    };
    cfg.kalman_basis = Some(kcfg);
    assert_eq!(cfg.effective_max_hold_ms(), 10_000_000);
    assert!(
        (cfg.effective_exit_bp_for_regime(25_000_000, SessionRegime::UsRth) - (-2.0)).abs() < 1e-12
    );

    // Carbon P1-4: fresh Tick `T` preview catches dislocation without 1-tick lag!
    let mut eng = BasisCoreEngine::new(
        cfg.to_basis_core_config(),
        cfg.to_leg_constraints().unwrap(),
    )
    .unwrap();
    let dl = crate::daily_loss::DailyLossGuard::open(None, 0.05, 1_000.0, 20_000).unwrap();
    // Feed mean-reverting AR(1) series (0 < phi < 0.98) so Kalman warms up to Stationary!
    let mut x_bp = 0.0_f64;
    let shocks = [
        2.0, 1.5, -1.0, -2.0, -1.5, 1.0, 2.0, 0.5, -1.5, -1.0, 1.5, 0.5,
    ];
    for (i, &sh) in shocks.iter().enumerate() {
        x_bp = 0.65 * x_bp + sh;
        let ts = 100_000 + (i as u64) * 1_000;
        let p_mid = 100.0 * (1.0 + x_bp / 10_000.0);
        let pb = l2_book(
            ts,
            &[(&format!("{:.4}", p_mid - 0.002), "5.0")],
            &[(&format!("{:.4}", p_mid + 0.002), "5.0")],
        );
        let hb = l2_book(ts, &[("99.998", "5.0")], &[("100.002", "5.0")]);
        let _ = eng.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: ts,
                primary: &pb,
                hedge: &hb,
                daily_loss: &dl,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext::default(),
        );
    }
    assert_eq!(
        eng.last_kalman_snapshot().map(|s| s.stationarity),
        Some(crate::strategy::kalman_basis::StationarityStatus::Stationary),
        "mean-reverting AR(1) warmup must reach Stationary"
    );
    // Prior tick was quiet, fresh Tick T jumps to -15 bp (primary cheap -> dir_primary_buy=true).
    assert!(
        preview_kalman_entry_allowed(&eng, 112_000, -15.0, 1.0, SessionRegime::UsRth, true),
        "fresh Tick T -15 bp dislocation must be previewed immediately as buy-allowed"
    );
    assert!(
        !preview_kalman_entry_allowed(&eng, 112_000, -15.0, 1.0, SessionRegime::UsRth, false),
        "wrong direction must be rejected by Kalman preview"
    );
}

#[derive(Clone)]
struct AckRttPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    poll_delay_ms: u64,
    ack_ms: u64,
}

#[async_trait]
impl SimPortDelegate for AckRttPort {
    fn sim(&self) -> &SimVenuePort {
        &self.sim
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        // Simulate slow post-placement `/v1/fills` receipt poll (+600 ms) while HTTP 202 ACK was 80 ms.
        self.clock.advance_ms(self.poll_delay_ms);
        self.sim.submit_order(req).await
    }
    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        Some(self.ack_ms)
    }
}

#[tokio::test]
async fn coordinator_uses_port_submit_ack_rtt_over_slow_poll_delay_and_checks_clip_quantization() {
    let mut cfg = base_pair_cfg();
    cfg.entry_bp = 1.0;
    cfg.persist_ms = 0;
    cfg.first_leg_override = Some(LegRole::Primary);
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let p_book = l2_book(10_000, &[("99.99", "10.0")], &[("100.00", "10.0")]);
    let h_book = l2_book(10_000, &[("100.30", "10.0")], &[("100.31", "10.0")]);
    p.set_book(p_book);
    h.set_book(h_book);
    let clk = VirtualClock::new(10_000);
    let p_hooked = HookedPort(AckRttPort {
        sim: p,
        clock: clk.clone(),
        poll_delay_ms: 600,
        ack_ms: 80,
    });
    let h_hooked = HookedPort(AckRttPort {
        sim: h,
        clock: clk.clone(),
        poll_delay_ms: 500,
        ack_ms: 120,
    });
    let mut coord =
        PairBasisCoordinator::new(cfg, p_hooked, h_hooked, 1_000.0, 20_000, None).unwrap();
    let out = coord
        .step_live(&clk, |_, _, _| None, |_| None)
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coord.observed_arrival_samples(), 2);
    // Bottleneck of 0.5*80=40ms and 0.5*120=60ms MUST be 60ms — NOT polluted by 600ms receipt poll!
    assert!((coord.observed_arrival_ms().unwrap() - 60.0).abs() < 1e-9);

    // Carbon P0-3 + P1-2 preflight clip quantization checks:
    let mut spec_01 = test_spec(VenueKind::TradeXyz, "xyz:TEST");
    spec_01.step_size = dec("0.1");
    spec_01.min_order_size = dec("0.1");
    spec_01.min_order_notional_usd = 10.0;
    let mut spec_arcus = spec_01.clone();
    spec_arcus.venue = VenueKind::Arcus;
    spec_arcus.min_order_notional_usd = 5.0;
    // 1. $12.50 clip fails on $130 @ step=0.1; $25.0 passes.
    assert!(
        crate::runtime::pair_basis_portfolio::check_slot_clip_quantization(
            12.5, 130.0, 130.0, &spec_01, &spec_01
        )
        .is_some()
    );
    assert!(
        crate::runtime::pair_basis_portfolio::check_slot_clip_quantization(
            25.0, 130.0, 130.0, &spec_01, &spec_01
        )
        .is_none()
    );
    // 2. Carbon P1-2: Decimal overflow (`1e-30`) MUST fail closed (Some(err)), NOT Ok(None)!
    assert!(
        crate::runtime::pair_basis_portfolio::check_slot_clip_quantization(
            25.0, 1e-30, 1e-30, &spec_01, &spec_01
        )
        .is_some()
    );
    // 3. Carbon P1-2: Cheaper hedge leg (`0.1 * 99.50 = $9.95 < $10.00`) MUST NOT pass on p_mid=$101!
    assert!(
        crate::runtime::pair_basis_portfolio::check_slot_clip_quantization(
            10.50,
            101.0,
            99.50,
            &spec_arcus,
            &spec_01
        )
        .is_some()
    );
}
