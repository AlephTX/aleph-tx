//! Regression tests locking causal fair-price, VWAP, and admission-clock invariants.

use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::passive_internalize_sim::{
    PassiveSimConfig, PassiveSimFrame, SimLegSpec, run_passive_internalize_sim,
};
use rust_decimal::Decimal;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn rwa_spec() -> MarketPairSpec {
    MarketPairSpec {
        regime: AssetRegime::Rwa,
        primary_domain: SettlementDomain::Usdc,
        hedge_domain: SettlementDomain::Usdc,
        allow_cross_domain: false,
        primary_tick_size: 0.01,
        hedge_tick_size: 0.01,
        clip_notional_usd: 200.0,
        max_book_age_ms: 2_500,
    }
}

fn crypto_spec() -> MarketPairSpec {
    MarketPairSpec {
        regime: AssetRegime::Crypto,
        ..rwa_spec()
    }
}

fn ok_growth() -> Hip3GrowthModeGuard {
    Hip3GrowthModeGuard {
        venue_is_hip3: true,
        growth_mode_enabled: true,
        deployer_fee_scale: 1.0,
        is_delisted: false,
    }
}

fn mk_input(now_ms: u64) -> InternalizeTickInput {
    InternalizeTickInput {
        now_ms,
        primary_source_ms: now_ms,
        hedge_source_ms: now_ms,
        primary_bid: 99.90,
        primary_ask: 100.10,
        hedge_bid: 99.98,
        hedge_ask: 100.02,
        fast_mid: 100.00,
        mlofi_signed: 0.0,
        pair_equity_usd: 5_000.0,
        defense_state: DefenseState::Normal,
        growth_guard: ok_growth(),
        exposure: ProjectedExposureTracker::default(),
        resting_primary_bid: None,
        resting_primary_ask: None,
        resting_hedge_bid: None,
        resting_hedge_ask: None,
    }
}

/// `fair_maker_px` must anchor purely to `fast_mid` and NEVER blend lagging `maker_mid` back in.
#[test]
fn p1_2_fair_price_stays_anchored_to_fast_mid_and_crypto_hedge_follows_fast_mid() {
    let mut cfg = HftTenDofConfig::crypto_usdc_default();
    cfg.tau_basis_ms = 60_000;
    cfg.lead_beta = 0.85;

    let mut shield = FairBasisShield::new(AssetRegime::Crypto, cfg).unwrap();
    // Seed basis EMA at zero (fast_mid == maker_mid == hedge_mid == 100.0).
    let s0 = shield
        .observe_pair(1_000, 99.95, 100.05, 100.00, 100.00, 0.0)
        .unwrap();
    assert!((s0.fair_maker_px - 100.0).abs() < 1e-6);

    // At t=1_010, lagging maker & hedge books briefly diverge upward while Binance fast_mid jumps to 101.00.
    // Zero-MLOFI fair must track fast_mid * exp(ema), NOT revert toward lagging maker_mid (100.0)!
    let s1 = shield
        .observe_pair(1_010, 99.95, 100.05, 100.00, 101.00, 0.0)
        .unwrap();
    assert!(
        s1.fair_maker_px > 100.95 && s1.fair_hedge_px > 100.95,
        "fair prices pulled backward by lagging books: maker={}, hedge={}",
        s1.fair_maker_px,
        s1.fair_hedge_px
    );

    // Also verify Crypto Zone1Passive controller skews BOTH primary and hedge onto fast_mid, not stale hedge_mid.
    let mut ctrl = PassiveInternalizeController::new(cfg, crypto_spec()).unwrap();
    assert!(matches!(
        ctrl.evaluate(mk_input(1_000)),
        InternalizeDecision::Zone1Passive { .. }
    ));
    let mut jump = mk_input(1_020);
    jump.fast_mid = 101.00;
    if let InternalizeDecision::Zone1Passive { fair_maker_px, .. } = ctrl.evaluate(jump) {
        assert!(
            fair_maker_px > 100.95,
            "controller fair_maker_px={fair_maker_px}"
        );
    } else {
        panic!("expected Zone1Passive");
    }
}

/// Same-direction scale-in updates true VWAP cost without resetting hold timer.
#[test]
fn p1_1_scale_in_updates_vwap_cost_and_triggers_exact_hazard_pnl_without_timer_reset() {
    let mut cfg = HftTenDofConfig::rwa_usdc_default();
    cfg.q_internalize_max_usd = 1_500.0;
    cfg.hazard_ioc_pnl_bps = -8.0;
    cfg.max_zone1_hold_ms = 60_000;

    let mut ctrl = PassiveInternalizeController::new(cfg, rwa_spec()).unwrap();
    // Buy 1.0 @ 100.00 ($100).
    let mut t1 = mk_input(1_000);
    t1.exposure.net_primary_qty = 1.0;
    assert!(matches!(
        ctrl.evaluate(t1),
        InternalizeDecision::Zone1Passive { .. }
    ));

    // Scale in +9.0 @ 100.10 (+10 bps higher -> VWAP = 100.09). Hold timer stays pinned at t=1_000!
    let mut t2 = mk_input(2_000);
    t2.hedge_bid = 100.08;
    t2.hedge_ask = 100.12;
    t2.exposure.net_primary_qty = 10.0;
    assert!(matches!(
        ctrl.evaluate(t2),
        InternalizeDecision::Zone1Passive { .. }
    ));
    assert_eq!(ctrl.zone1_elapsed_ms(2_000), 1_000);

    // Price drops to 100.00: vs first entry 100.00 it looks 0 bps, but vs VWAP 100.09 it is -9.0 bps <= -8.0 -> Zone2 HazardPnl!
    let mut t3 = mk_input(3_000);
    t3.exposure.net_primary_qty = 10.0;
    assert!(matches!(
        ctrl.evaluate(t3),
        InternalizeDecision::Zone2ProtectedIoc {
            reason: Zone2EscapeReason::HazardPnl,
            reduce_only: true,
            ..
        }
    ));
}

/// Order jumping past `arrived_ms` on stale/missing pre-arrival snapshot rejects cleanly (`StaleBook`).
#[test]
fn p0_2_skipped_arrival_frames_resolve_or_reject_stale_never_zombie() {
    let cfg = PassiveSimConfig {
        strategy: HftTenDofConfig::rwa_usdc_default(),
        spec: MarketPairSpec {
            max_book_age_ms: 100,
            ..rwa_spec()
        },
        growth_guard: ok_growth(),
        primary_leg: SimLegSpec {
            order_delay_ms: 50,
            cancel_delay_ms: 10,
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            lot_step_qty: 0.1,
        },
        hedge_leg: SimLegSpec {
            order_delay_ms: 50,
            cancel_delay_ms: 300,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.1,
        },
        initial_capital_usd: 5_000.0,
        lighter_soft_cap_per_min: 40,
        hip3_growth_req_cap_per_min: 60,
        drain_start_ms: 1_900,
    };

    // Frame 0 places at now=1_000 (arrived_ms=1_050) using book source=920 (age=80ms <= 100ms, OK).
    // Note: arrived_ms - 920 = 130ms > max_book_age_ms=100ms, and next frame jumps straight to source_ms=1_300!
    // Pre-arrival sample at 920 is stale (>100ms old relative to 1_050) -> MUST reject as StaleBook, not zombie!
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                920,
                1_000,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                920,
                1_000,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_300,
            primary: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert!(
        rep.alo_rejected_stale_book >= 1,
        "expected stale rejection when pre-arrival evidence expired"
    );
    assert!(rep.unhedged_end_qty < 1e-9);
}

/// Same-frame dual-leg fills + Zone 2 IOC + cancel-in-flight never flip inventory past flat.
#[test]
fn p0_1_zone2_ioc_and_cancel_in_flight_never_double_hedge_or_flip() {
    let mut cfg = PassiveSimConfig {
        strategy: HftTenDofConfig::rwa_usdc_default(),
        spec: MarketPairSpec {
            clip_notional_usd: 200.0,
            ..rwa_spec()
        },
        growth_guard: ok_growth(),
        primary_leg: SimLegSpec {
            order_delay_ms: 20,
            cancel_delay_ms: 20,
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            lot_step_qty: 0.1,
        },
        hedge_leg: SimLegSpec {
            order_delay_ms: 20,
            cancel_delay_ms: 300,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.1,
        },
        initial_capital_usd: 5_000.0,
        lighter_soft_cap_per_min: 40,
        hip3_growth_req_cap_per_min: 60,
        drain_start_ms: 2_500,
    };
    cfg.strategy.hazard_ioc_pnl_bps = -8.0;

    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("0.1"),
                d("100.10"),
                d("0.1"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.98"),
                d("0.1"),
                d("100.02"),
                d("0.1"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_100,
            primary: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("99.80"),
                d("0.1"),
                d("99.82"),
                d("2.1"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("99.98"),
                d("0.1"),
                d("100.02"),
                d("0.1"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        // Crash triggers Zone 2 ProtectedIoc while Hedge ask order is still resting/cancelling in 300ms window,
        // followed immediately by a violent sweep through Hedge bids in the cancel window!
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.75"),
                d("5.0"),
                d("99.85"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("100.25"),
                d("10.0"),
                d("100.30"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 99.80,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_300,
            primary: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("99.75"),
                d("5.0"),
                d("99.85"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("99.85"),
                d("5.0"),
                d("99.90"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 99.82,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert!(rep.unhedged_end_qty < 1e-9);
    assert!(rep.quota_feasible);
}

#[test]
fn r11_rwa_hedge_never_opens_when_flat_and_only_posts_reduce_only_in_zone1() {
    let mut cfg = HftTenDofConfig::rwa_usdc_default();
    cfg.e0_bps = 0.55;
    let mut ctrl = PassiveInternalizeController::new(cfg, rwa_spec()).unwrap();

    // 1) Flat RWA: Primary quotes bilaterally, Hedge must emit Cancel on both sides.
    match ctrl.evaluate(mk_input(1_000)) {
        InternalizeDecision::Zone1Passive {
            primary_bid:
                QuoteDirective::ReplaceOrPlace {
                    reduce_only: false, ..
                },
            primary_ask:
                QuoteDirective::ReplaceOrPlace {
                    reduce_only: false, ..
                },
            hedge_bid,
            hedge_ask,
            blocked_entries_reason: None,
            ..
        } => {
            assert_eq!(hedge_bid, QuoteDirective::Cancel);
            assert_eq!(hedge_ask, QuoteDirective::Cancel);
        }
        other => panic!("expected Rwa flat Zone1Passive without hedge opens, got {other:?}"),
    }

    // 2) Long inventory: Hedge bid remains Cancel, Hedge ask posts reduce_only at exact Lighter touch (no +e0 backoff).
    let mut long_inp = mk_input(1_200);
    long_inp.exposure.net_primary_qty = 1.0;
    match ctrl.evaluate(long_inp) {
        InternalizeDecision::Zone1Passive {
            hedge_bid,
            hedge_ask:
                QuoteDirective::ReplaceOrPlace {
                    price,
                    reduce_only: true,
                },
            ..
        } => {
            assert_eq!(hedge_bid, QuoteDirective::Cancel);
            assert!(
                (price - long_inp.hedge_ask).abs() < 1e-9,
                "expected touch price {}, got {price}",
                long_inp.hedge_ask
            );
        }
        other => panic!("expected Rwa long reduce_only ask at touch, got {other:?}"),
    }

    // 3) Short inventory: Hedge ask remains Cancel, Hedge bid posts reduce_only at exact Lighter touch.
    let mut short_inp = mk_input(1_400);
    short_inp.exposure.net_primary_qty = -1.0;
    match ctrl.evaluate(short_inp) {
        InternalizeDecision::Zone1Passive {
            hedge_bid:
                QuoteDirective::ReplaceOrPlace {
                    price,
                    reduce_only: true,
                },
            hedge_ask,
            ..
        } => {
            assert_eq!(hedge_ask, QuoteDirective::Cancel);
            assert!(
                (price - short_inp.hedge_bid).abs() < 1e-9,
                "expected touch price {}, got {price}",
                short_inp.hedge_bid
            );
        }
        other => panic!("expected Rwa short reduce_only bid at touch, got {other:?}"),
    }

    // 4) E1/E2 Simulator: violent Lighter sweeps while Primary stays flat must produce 0 fills and 0 Lighter requests.
    let sim_cfg = PassiveSimConfig {
        strategy: HftTenDofConfig::rwa_usdc_default(),
        spec: rwa_spec(),
        growth_guard: ok_growth(),
        primary_leg: SimLegSpec {
            order_delay_ms: 25,
            cancel_delay_ms: 10,
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            lot_step_qty: 0.1,
        },
        hedge_leg: SimLegSpec {
            order_delay_ms: 25,
            cancel_delay_ms: 300,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.1,
        },
        initial_capital_usd: 5_000.0,
        lighter_soft_cap_per_min: 40,
        hip3_growth_req_cap_per_min: 60,
        drain_start_ms: 10_000,
    };
    let flat_sweep_frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.50"),
                d("1.0"),
                d("100.50"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_100,
            primary: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("99.50"),
                d("1.0"),
                d("100.50"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("100.40"),
                d("5.0"),
                d("100.45"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.50"),
                d("1.0"),
                d("100.50"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.55"),
                d("5.0"),
                d("99.60"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let flat_rep = run_passive_internalize_sim(&sim_cfg, &flat_sweep_frames).unwrap();
    assert_eq!(flat_rep.passive_primary_fills, 0);
    assert_eq!(flat_rep.passive_hedge_fills, 0);
    assert_eq!(flat_rep.lighter_tx_count, 0);
    assert_eq!(flat_rep.lighter_quota_overflows, 0);
    assert!(flat_rep.quota_feasible);

    // 5) Primary fills +2.0 long even with h_mid > p_mid; Lighter reduce_only unwind posts at touch and clears full 2.0 in Zone 1.
    let mut unwind_cfg = sim_cfg;
    unwind_cfg.strategy.e0_bps = 0.0;
    unwind_cfg.strategy.q_internalize_max_usd = 400.0;
    unwind_cfg.strategy.max_zone1_hold_ms = 60_000;
    let unwind_frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("0.1"),
                d("100.10"),
                d("0.1"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("100.18"),
                d("0.1"),
                d("100.22"),
                d("0.1"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.75"),
                d("0.1"),
                d("99.80"),
                d("2.1"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("100.18"),
                d("0.1"),
                d("100.22"),
                d("0.1"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_300,
            primary: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("99.90"),
                d("5.0"),
                d("100.10"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_300,
                1_300,
                d("100.25"),
                d("5.0"),
                d("100.30"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let unwind_rep = run_passive_internalize_sim(&unwind_cfg, &unwind_frames).unwrap();
    assert_eq!(unwind_rep.passive_primary_fills, 1);
    assert_eq!(unwind_rep.passive_hedge_fills, 1);
    assert_eq!(unwind_rep.zone2_ioc_escapes, 0);
    assert!(unwind_rep.lighter_tx_count >= 1);
    assert!(unwind_rep.terminal_drain_verified);
    assert!(unwind_rep.unhedged_end_qty < 1e-9);
}
