//! Milestone 21 R2 regression tests closing Carbon High Round 1 `[P1-1]` & `[P1-2]`
//! across `BasisCoreEngine` and live `PairBasisCoordinator` (non-blocking & blocking passive
//! supervision, exact L2 VWAP floor qualification, and zero cancel-resubmit churn).

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueLegFundingSample, VenueMarketSpec};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints,
    BasisMarketContext, NormalizedLegBook,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    PairBasisConfig, PairBasisCoordinator, PairStepOutcome, test_support,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some("USDC".to_owned());
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "50", ask, "50")
}

fn core_cfg(fs: FundingSettlementConfig) -> BasisCoreConfig {
    BasisCoreConfig {
        primary_venue_id: "trade_xyz".into(),
        hedge_venue_id: "entropy".into(),
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 100.0,
        max_notional_usd: 100.0,
        max_order_usd: 100.0,
        max_total_notional_usd: 100.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 86_400_000,
        max_primary_book_age_ms: 5_000,
        max_hedge_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        max_oracle_divergence_bps: 100.0,
        require_reference_oracle_for_entry: false,
        residual_policy: Default::default(),
        adl_delta_breaker: Default::default(),
        kalman_basis: None,
        funding_settlement: fs,
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 1.0,
        session_bands: None,
        toxicity_guard: Default::default(),
    }
}

#[tokio::test]
async fn m21_r2_p1_2_basis_core_and_live_respect_target_bp_floor_and_l2_vwap() {
    // Reproduces Carbon High R1 [P1-2] Counterexample 1 verbatim:
    // funding_exit_weight = 0.5, exit_bp = 0.0, Primary funding = +8.0 bp ->
    // base_eff_exit_bp = -4.0 bp, while imminent target_bp = (0.0 - 8.0 + 2.0).max(-2.0) = -2.0 bp.
    let t0 = 1_700_000_000_000_u64;
    let settle_ms = t0 + 60_000;
    let dl = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(t0)).unwrap();
    let constraints = BasisLegConstraints {
        primary_step_size: dec("0.01"),
        primary_min_order_size: dec("0.01"),
        primary_min_order_notional_usd: 5.0,
        hedge_step_size: dec("0.01"),
        hedge_min_order_size: dec("0.01"),
        hedge_min_order_notional_usd: 5.0,
        ..Default::default()
    };
    let fs = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 120_000,
        adverse_funding_block_bps: 0.5,
        funding_exit_weight: 0.5,
        max_exit_bp_adjust: 5.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 300_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -2.0,
            force_ioc: true,
        },
    };
    let fc = FundingClockSample {
        next_settlement_ms: settle_ms,
        primary_funding_bps_per_period: 8.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(192.0),
        hedge_daily_carry_bps: Some(0.0),
        carry_rates_synchronous: true,
    };

    // 1. Executable close edge = -3.0 bp (in [-4.0, -2.0)): emits normal exit via base_eff_exit_bp
    //    WITHOUT qualifying as imminent_funding, WITHOUT force_ioc, WITHOUT inflating counter!
    let mut eng = BasisCoreEngine::new(core_cfg(fs), constraints).unwrap();
    eng.reconcile_positions(
        dec("0.50"),
        dec("-0.50"),
        t0 - 1_000,
        t0 - 1_000,
        t0 - 1_000,
    );
    let p_m3 = mk_book(t0, "99.97", "99.99");
    let h_m3 = mk_book(t0, "99.98", "100.00");
    let act_m3 = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: t0,
            primary: &p_m3,
            hedge: &h_m3,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::OffHours,
        },
        BasisMarketContext {
            funding_clock: Some(fc),
            ..Default::default()
        },
    );
    assert!(matches!(
        act_m3,
        BasisCoreAction::ExitPairIoc {
            timed_out: false,
            ..
        }
    ));
    assert!(!eng.last_exit_imminent_funding());
    assert!(!eng.last_exit_forces_ioc());
    assert_eq!(eng.counters.imminent_funding_exits_emitted, 0);
    assert!((eng.last_eff_exit_bp() - (-4.0)).abs() < 1e-9);

    // 2. Dust-L1 (-1.5 bp on 0.10) + deeper L2 (-3.875 bp on 0.40) => full-clip VWAP = -3.4 bp < -2.0:
    //    MUST NOT qualify as imminent_funding or force_ioc!
    let mut eng_l2 = BasisCoreEngine::new(core_cfg(fs), constraints).unwrap();
    eng_l2.reconcile_positions(
        dec("0.50"),
        dec("-0.50"),
        t0 - 1_000,
        t0 - 1_000,
        t0 - 1_000,
    );
    let p_l2 = NormalizedLegBook {
        source_ms: t0,
        receipt_ms: t0,
        bid_px: dec("99.985"),
        bid_sz: dec("0.10"),
        ask_px: dec("100.00"),
        ask_sz: dec("50"),
        bids: vec![(dec("99.985"), dec("0.10")), (dec("99.96125"), dec("5.0"))],
        asks: vec![(dec("100.00"), dec("50"))],
    };
    let act_l2 = eng_l2.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: t0,
            primary: &p_l2,
            hedge: &h_m3,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::OffHours,
        },
        BasisMarketContext {
            funding_clock: Some(fc),
            ..Default::default()
        },
    );
    assert!(matches!(
        act_l2,
        BasisCoreAction::ExitPairIoc {
            timed_out: false,
            ..
        }
    ));
    assert!(!eng_l2.last_exit_imminent_funding());
    assert!(!eng_l2.last_exit_forces_ioc());
    assert_eq!(eng_l2.counters.imminent_funding_exits_emitted, 0);

    // 3. Executable full-clip close edge = -1.0 bp (>= -2.0 bp target_bp): qualifies as imminent,
    //    sets force_ioc = true, AND clamps last_eff_exit_bp up to -2.0 so pre-dispatch ExitGuard
    //    enforces exit_edge_floor_bps = -2.0 instead of base_eff_exit_bp = -4.0!
    let mut eng_ok = BasisCoreEngine::new(core_cfg(fs), constraints).unwrap();
    eng_ok.reconcile_positions(
        dec("0.50"),
        dec("-0.50"),
        t0 - 1_000,
        t0 - 1_000,
        t0 - 1_000,
    );
    let p_m1 = mk_book(t0, "99.99", "100.01");
    let act_ok = eng_ok.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: t0,
            primary: &p_m1,
            hedge: &h_m3,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::OffHours,
        },
        BasisMarketContext {
            funding_clock: Some(fc),
            ..Default::default()
        },
    );
    assert!(matches!(
        act_ok,
        BasisCoreAction::ExitPairIoc {
            timed_out: false,
            ..
        }
    ));
    assert!(eng_ok.last_exit_imminent_funding());
    assert!(eng_ok.last_exit_forces_ioc());
    assert_eq!(eng_ok.counters.imminent_funding_exits_emitted, 1);
    assert!((eng_ok.last_eff_exit_bp() - (-2.0)).abs() < 1e-9);

    // 4. Live PairBasisCoordinator at -3.0 bp (< target_bp = -2.0) MUST rest passively (NOT force IOC)
    //    AND MUST NOT preempt-churn on subsequent step!
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "hl_xyz_p1_2_live",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        mk_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg.max_order_usd = 50.0;
    cfg.passive_exit_wait_ms = 5_000;
    cfg.non_blocking_passive_supervision = true;
    cfg.market_meta.funding_settlement = fs;
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let t_open = t0 - 400_000;
    p.set_book(mk_book(t_open, "99.98", "100.00"));
    h.set_book(mk_book(t_open, "100.20", "100.22"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let entered = coord
        .step(t_open, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    let p_f = VenueLegFundingSample {
        rate_bps_per_period: 8.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t0 - 500,
    };
    let h_f = VenueLegFundingSample {
        rate_bps_per_period: 0.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t0 - 500,
    };
    p.set_book(p_m3);
    h.set_book(h_m3);
    p.set_funding_sample(Some(p_f));
    h.set_funding_sample(Some(h_f));
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    let step1 = coord.step(t0, None, SessionRegime::OffHours).await.unwrap();
    assert!(
        matches!(step1, PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"),
        "at -3.0 bp (< exit_edge_floor -2.0 bp) coordinator must rest passively, got {step1:?}"
    );
    assert!(coord.has_active_passive_exit());
    // Follow-up step at same -3.0 bp must NOT preempt-cancel (zero cancel-resubmit churn!).
    let step2 = coord
        .step(t0 + 100, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(
        matches!(step2, PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting")
    );
    assert_eq!(p.cancel_calls(), 0);
}

#[tokio::test]
async fn m21_r2_p1_1_live_nonblocking_and_blocking_passive_exit_preempted_into_ioc_mid_wait() {
    // Reproduces Carbon High R1 [P1-1] Counterexample 1 verbatim in BOTH non-blocking and blocking modes:
    // At t0 (3.5s before settle_ms), Primary funding is +4.8 bp (< 5.0 bp) and touch is +0.1 bp ->
    // coordinator places a resting Post-Only sell with passive_exit_wait_ms = 5_000 (past settle_ms).
    // At t0+500 (3.0s before settle_ms), Primary funding ticks to +20.0 bp and spread shifts to -6.0 bp.
    // Coordinator MUST immediately cancel the resting Post-Only order and cross via IOC BEFORE settle_ms!
    let t0 = 1_700_000_000_000_u64;
    let settle_ms = t0 + 3_500;
    let fs = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 60_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 300_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };

    // --- Part A: Non-blocking passive supervision ---
    let mut cfg_nb: PairBasisConfig = test_support::test_cfg(
        "hl_xyz_p1_1_nb",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        mk_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg_nb.max_order_usd = 50.0;
    cfg_nb.passive_exit_wait_ms = 5_000;
    cfg_nb.non_blocking_passive_supervision = true;
    cfg_nb.market_meta.funding_settlement = fs;
    cfg_nb.validate().unwrap();

    let p = SimVenuePort::new(cfg_nb.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg_nb.hedge.clone(), 200.0).unwrap();
    let t_open = t0 - 400_000;
    p.set_book(mk_book(t_open, "99.98", "100.00"));
    h.set_book(mk_book(t_open, "100.20", "100.22"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let mut coord =
        PairBasisCoordinator::new(cfg_nb, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    coord
        .step(t_open, None, SessionRegime::OffHours)
        .await
        .unwrap();

    // At t0: funding +4.8 bp (< 5.0 bp) and close edge +0.1 bp -> rests Post-Only sell.
    p.set_book(mk_book(t0, "100.001", "100.021"));
    h.set_book(mk_book(t0, "99.980", "100.000"));
    p.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 4.8,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t0 - 200,
    }));
    h.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 0.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms + 1_800_000,
        sampled_at_ms: t0 - 200,
    }));
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    let resting = coord.step(t0, None, SessionRegime::OffHours).await.unwrap();
    assert!(matches!(
        resting,
        PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"
    ));
    assert!(coord.has_active_passive_exit());

    // At t0 + 500 (3.0s before settle_ms): funding spikes to +20.0 bp and spread shifts to -6.0 bp.
    let t1 = t0 + 500;
    p.set_book(mk_book(t1, "99.94", "99.96"));
    h.set_book(mk_book(t1, "99.98", "100.00"));
    p.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 20.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t1 - 100,
    }));
    h.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 0.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms + 1_800_000,
        sampled_at_ms: t1 - 100,
    }));
    // Queue IOC outcomes for the same-step immediate IOC fallback!
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let escaped = coord.step(t1, None, SessionRegime::OffHours).await.unwrap();
    assert_eq!(p.cancel_calls(), 1, "must cancel resting Post-Only order");
    assert!(!coord.has_active_passive_exit());
    match escaped {
        PairStepOutcome::PairedExecuted {
            kind,
            first_leg_passive,
            first_filled,
            second_filled,
            ..
        } => {
            assert_eq!(kind, "exit");
            assert!(!first_leg_passive, "escaped exit must cross via IOC");
            assert!(first_filled > Decimal::ZERO);
            assert_eq!(first_filled, second_filled);
        }
        other => panic!("expected same-step IOC escape after passive preemption, got {other:?}"),
    }
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);
    assert_eq!(coord.core().counters.imminent_funding_exits_emitted, 1);

    // --- Part B: Blocking passive supervision (non_blocking_passive_supervision = false) ---
    let mut cfg_blk: PairBasisConfig = test_support::test_cfg(
        "hl_xyz_p1_1_blk",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        mk_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg_blk.max_order_usd = 50.0;
    cfg_blk.passive_exit_wait_ms = 5_000;
    cfg_blk.non_blocking_passive_supervision = false;
    cfg_blk.market_meta.funding_settlement = fs;
    cfg_blk.validate().unwrap();

    let pb = SimVenuePort::new(cfg_blk.primary.clone(), 200.0).unwrap();
    let hb = SimVenuePort::new(cfg_blk.hedge.clone(), 200.0).unwrap();
    pb.set_book(mk_book(t_open, "99.98", "100.00"));
    hb.set_book(mk_book(t_open, "100.20", "100.22"));
    pb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    hb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let mut coord_blk =
        PairBasisCoordinator::new(cfg_blk, pb.clone(), hb.clone(), 400.0, 20_000, None).unwrap();
    coord_blk
        .step(t_open, None, SessionRegime::OffHours)
        .await
        .unwrap();

    pb.set_book(mk_book(t0, "100.001", "100.021"));
    hb.set_book(mk_book(t0, "99.980", "100.000"));
    pb.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 4.8,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t0 - 200,
    }));
    hb.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 0.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms + 1_800_000,
        sampled_at_ms: t0 - 200,
    }));
    pb.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ZERO,
    });
    pb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    hb.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    // Mutate funding to +20.0 bp right after the resting Post-Only order is submitted!
    let pb_hook = pb.clone();
    let hb_hook = hb.clone();
    pb.on_next_submit(move || {
        pb_hook.set_book(mk_book(t0, "99.94", "99.96"));
        hb_hook.set_book(mk_book(t0, "99.98", "100.00"));
        pb_hook.set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 20.0,
            period_ms: 3_600_000,
            next_settlement_ms: settle_ms,
            sampled_at_ms: t0,
        }));
    });
    let started = std::time::Instant::now();
    let blk_out = coord_blk
        .step(t0, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_millis(1_500),
        "blocking passive wait must preempt immediately instead of sleeping 5_000ms past settle_ms"
    );
    assert_eq!(pb.cancel_calls(), 1);
    assert!(
        matches!(
            blk_out,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: false,
                ..
            }
        ),
        "blocking passive preemption must fall through into IOC escape, got {blk_out:?}"
    );
    assert_eq!(pb.position(), Decimal::ZERO);
    assert_eq!(hb.position(), Decimal::ZERO);
}
