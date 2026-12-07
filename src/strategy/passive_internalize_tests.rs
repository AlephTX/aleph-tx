use super::*;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::passive_internalize_sim::{
    CycleExcursionSummary, PassiveSimConfig, PassiveSimFrame, SimLegSpec,
    run_passive_internalize_sim,
};
use rust_decimal::Decimal;
use std::fs;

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

fn ok_growth() -> Hip3GrowthModeGuard {
    Hip3GrowthModeGuard {
        venue_is_hip3: true,
        growth_mode_enabled: true,
        deployer_fee_scale: 1.0,
        is_delisted: false,
    }
}

fn base_input(now_ms: u64) -> InternalizeTickInput {
    InternalizeTickInput {
        now_ms,
        primary_source_ms: now_ms.saturating_sub(250),
        hedge_source_ms: now_ms.saturating_sub(25),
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

#[test]
fn mlofi_dimension_scaling_matches_log_basis_order_of_magnitude() {
    let cfg = HftTenDofConfig::rwa_usdc_default();
    let mut shield_zero = FairBasisShield::new(AssetRegime::Rwa, cfg).unwrap();
    let mut shield_plus = FairBasisShield::new(AssetRegime::Rwa, cfg).unwrap();

    let s0 = shield_zero
        .observe(1_000, 99.95, 100.05, 100.00, 0.0)
        .unwrap();
    let s1 = shield_plus
        .observe(1_000, 99.95, 100.05, 100.00, 1.0)
        .unwrap();

    // half_spread_log ~= 0.0005 (~5 bps), lead_beta = 0.70 -> ~3.5 bps shift, never ~10,000 bps!
    let shift_bps = ((s1.fair_maker_px / s0.fair_maker_px) - 1.0) * 1e4;
    assert!(
        shift_bps > 1.0 && shift_bps < 10.0,
        "unexpected MLOFI shift_bps={shift_bps}"
    );
    assert!((s1.mlofi_norm_log * 1e4 - 5.0).abs() < 0.05);
}

#[test]
fn growth_mode_disabled_blocks_xyz_mstr_and_gold_fail_closed() {
    let disabled = Hip3GrowthModeGuard {
        venue_is_hip3: true,
        growth_mode_enabled: false,
        deployer_fee_scale: 1.0,
        is_delisted: false,
    };
    assert!(!disabled.is_eligible());

    let mut ctrl =
        PassiveInternalizeController::new(HftTenDofConfig::rwa_usdc_default(), rwa_spec()).unwrap();
    let mut inp = base_input(1_000);
    inp.growth_guard = disabled;
    let dec = ctrl.evaluate(inp);
    match dec {
        InternalizeDecision::Zone1Passive {
            primary_bid,
            primary_ask,
            hedge_bid,
            hedge_ask,
            blocked_entries_reason,
            ..
        } => {
            assert_eq!(
                blocked_entries_reason,
                Some(InternalizeBlockReason::GrowthModeDisabled)
            );
            assert_eq!(primary_bid, QuoteDirective::Cancel);
            assert_eq!(primary_ask, QuoteDirective::Cancel);
            assert_eq!(hedge_bid, QuoteDirective::Cancel);
            assert_eq!(hedge_ask, QuoteDirective::Cancel);
        }
        other => panic!("expected blocked Zone1Passive, got {other:?}"),
    }
}

#[test]
fn zone1_internalizes_passively_and_preserves_queue_inside_cancel_gate() {
    let mut cfg = HftTenDofConfig::crypto_usdc_default();
    cfg.cancel_gate_bps = 1.0;
    let crypto_spec = MarketPairSpec {
        regime: AssetRegime::Crypto,
        ..rwa_spec()
    };
    let mut ctrl = PassiveInternalizeController::new(cfg, crypto_spec).unwrap();

    let first = ctrl.evaluate(base_input(1_000));
    let (p_bid, p_ask, h_bid, h_ask) = match first {
        InternalizeDecision::Zone1Passive {
            primary_bid: QuoteDirective::ReplaceOrPlace { price: pb, .. },
            primary_ask: QuoteDirective::ReplaceOrPlace { price: pa, .. },
            hedge_bid: QuoteDirective::ReplaceOrPlace { price: hb, .. },
            hedge_ask: QuoteDirective::ReplaceOrPlace { price: ha, .. },
            blocked_entries_reason: None,
            ..
        } => (pb, pa, hb, ha),
        other => panic!("expected initial ReplaceOrPlace quotes, got {other:?}"),
    };

    // Tiny 0.1 bp fast move must KEEP resting orders to protect queue position.
    let mut inp2 = base_input(1_200);
    inp2.fast_mid = 100.001;
    inp2.resting_primary_bid = Some(p_bid);
    inp2.resting_primary_ask = Some(p_ask);
    inp2.resting_hedge_bid = Some(h_bid);
    inp2.resting_hedge_ask = Some(h_ask);

    match ctrl.evaluate(inp2) {
        InternalizeDecision::Zone1Passive {
            primary_bid,
            primary_ask,
            hedge_bid,
            hedge_ask,
            ..
        } => {
            assert_eq!(primary_bid, QuoteDirective::Keep { price: p_bid });
            assert_eq!(primary_ask, QuoteDirective::Keep { price: p_ask });
            assert_eq!(hedge_bid, QuoteDirective::Keep { price: h_bid });
            assert_eq!(hedge_ask, QuoteDirective::Keep { price: h_ask });
        }
        other => panic!("expected Keep under cancel_gate_bps, got {other:?}"),
    }
}

#[test]
fn zone2_triggers_on_inventory_cap_hazard_pnl_and_max_hold_timeout_without_timer_reset() {
    let mut cfg = HftTenDofConfig::rwa_usdc_default();
    cfg.q_internalize_max_usd = 300.0;
    cfg.hazard_ioc_pnl_bps = -10.0;
    cfg.max_zone1_hold_ms = 5_000;

    let mut ctrl = PassiveInternalizeController::new(cfg, rwa_spec()).unwrap();
    let mut inp = base_input(10_000);
    // Enter +2.0 unhedged at $100 ($200 <= $300 cap).
    inp.exposure.net_primary_qty = 2.0;
    assert!(matches!(
        ctrl.evaluate(inp),
        InternalizeDecision::Zone1Passive { .. }
    ));
    assert_eq!(ctrl.zone1_elapsed_ms(10_000), 0);

    // Additional fill at t=13_000 ($250 <= $300) MUST NOT reset zone1_entered_ms!
    let mut inp2 = base_input(13_000);
    inp2.exposure.net_primary_qty = 2.5;
    assert!(matches!(
        ctrl.evaluate(inp2),
        InternalizeDecision::Zone1Passive { .. }
    ));
    assert_eq!(ctrl.zone1_elapsed_ms(13_000), 3_000);

    // At t=15_000, elapsed=5_000ms reaches max_zone1_hold_ms -> forced Zone2 IOC escape!
    let mut inp3 = base_input(15_000);
    inp3.exposure.net_primary_qty = 2.5;
    assert!(matches!(
        ctrl.evaluate(inp3),
        InternalizeDecision::Zone2ProtectedIoc {
            reduce_only: true,
            reason: Zone2EscapeReason::MaxHoldTimeout,
            is_buy: false,
            ..
        }
    ));

    // Fresh cycle verifying HazardPnl & InventoryCap triggers.
    let mut ctrl2 = PassiveInternalizeController::new(cfg, rwa_spec()).unwrap();
    let mut c_start = base_input(1_000);
    c_start.exposure.net_primary_qty = 2.0;
    assert!(matches!(
        ctrl2.evaluate(c_start),
        InternalizeDecision::Zone1Passive { .. }
    ));

    let mut c_hazard = base_input(1_500);
    c_hazard.exposure.net_primary_qty = 2.0;
    c_hazard.hedge_bid = 99.85;
    c_hazard.hedge_ask = 99.89; // -13 bps adverse move <= -10 bps hazard threshold
    assert!(matches!(
        ctrl2.evaluate(c_hazard),
        InternalizeDecision::Zone2ProtectedIoc {
            reason: Zone2EscapeReason::HazardPnl,
            reduce_only: true,
            ..
        }
    ));

    let mut c_cap = base_input(1_600);
    c_cap.exposure.net_primary_qty = 3.5; // $350 > $300 cap
    assert!(matches!(
        ctrl2.evaluate(c_cap),
        InternalizeDecision::Zone2ProtectedIoc {
            reason: Zone2EscapeReason::InventoryCap,
            reduce_only: true,
            ..
        }
    ));
}

#[test]
fn l4_projected_quantity_prevents_double_hedge_and_prioritizes_reducing_orders() {
    let tracker = ProjectedExposureTracker {
        net_primary_qty: 2.0,
        net_hedge_qty: 0.0,
        in_flight_primary_buy: 0.0,
        in_flight_primary_sell: 0.0,
        in_flight_hedge_buy: 0.0,
        in_flight_hedge_sell: 2.0,
    };
    assert!((tracker.net_unhedged_qty() - 2.0).abs() < 1e-12);
    assert!(tracker.projected_net_qty().abs() < 1e-12);

    let mut orders = [
        LegOrderIntent {
            leg: PairLeg::Primary,
            is_buy: true,
            qty: 1.0,
            limit_px: 100.0,
            is_reducing_position: false,
        },
        LegOrderIntent {
            leg: PairLeg::Hedge,
            is_buy: false,
            qty: 2.0,
            limit_px: 100.0,
            is_reducing_position: true,
        },
        LegOrderIntent {
            leg: PairLeg::Primary,
            is_buy: false,
            qty: 1.0,
            limit_px: 100.2,
            is_reducing_position: true,
        },
    ];
    ProjectedExposureTracker::prioritize_margin_reducing(&mut orders, 3);
    assert!(orders[0].is_reducing_position);
    assert!(orders[1].is_reducing_position);
    assert!(!orders[2].is_reducing_position);
    assert_eq!(orders[0].leg, PairLeg::Hedge);
    assert_eq!(orders[1].leg, PairLeg::Primary);
}

#[test]
fn l3_insight_ttl_expires_at_fixed_constant_and_clears_on_defense_escalation() {
    let mut shield =
        FairBasisShield::new(AssetRegime::Crypto, HftTenDofConfig::crypto_usdc_default()).unwrap();
    let s1 = shield.observe(1_000, 99.95, 100.05, 100.00, 1.0).unwrap();
    assert!(s1.mlofi_norm_log > 0.0);

    // After CRYPTO_INSIGHT_TTL_MS (250ms) with mlofi=0, stale insight expires strictly to 0.
    let s2 = shield
        .observe(1_000 + CRYPTO_INSIGHT_TTL_MS, 99.95, 100.05, 100.00, 0.0)
        .unwrap();
    assert_eq!(s2.mlofi_norm_log, 0.0);

    shield.record_fill(true, 100.0, 1_300);
    shield.clear_on_defense(DefenseState::ReduceOnly);
    let s3 = shield.observe(1_310, 99.95, 100.05, 100.00, 0.0).unwrap();
    assert!(!s3.bid_shield_blocked);
}

#[test]
fn l5_excursion_metrics_rejects_nan_inf_and_negative_inputs() {
    let mut summary = CycleExcursionSummary::default();
    assert!(summary.record_cycle(f64::NAN, -1.0, 0.5).is_err());
    assert!(summary.record_cycle(1.0, f64::NEG_INFINITY, 0.5).is_err());
    assert!(summary.record_cycle(1.0, -1.0, f64::INFINITY).is_err());

    summary.record_cycle(4.0, -2.5, 1.5).unwrap();
    assert_eq!(summary.cycles_closed, 1);
    assert!((summary.worst_mae_usd - 2.5).abs() < 1e-9);
    assert!((summary.best_mfe_usd - 4.0).abs() < 1e-9);
    assert!((summary.max_end_trade_drawdown_usd - 2.5).abs() < 1e-9);
}

#[test]
fn e1_pessimistic_sim_rejects_crossing_alo_enforces_queue_watermark_and_drains_flat() {
    let mut cfg = PassiveSimConfig {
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
        drain_start_ms: 8_000,
    };
    cfg.strategy.max_zone1_hold_ms = 2_000;

    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("1.0"),
                d("100.10"),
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
        // Frame at 1_200 arrives after order T_arr=1_025 -> admits resting ALO with queue_ahead=1.0.
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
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
        // Strict trade-through ask=99.80 qty=2.5 depletes queue_ahead (1.0) first and fills remainder (1.5).
        PassiveSimFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.75"),
                d("1.0"),
                d("99.80"),
                d("2.5"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.97"),
                d("5.0"),
                d("100.02"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        // Past 2_000ms hold limit -> Zone 2 IOC fires cleanly and drains flat.
        PassiveSimFrame {
            now_ms: 4_000,
            primary: NormalizedLegBook::from_l1(
                4_000,
                4_000,
                d("99.90"),
                d("5.0"),
                d("100.10"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                4_000,
                4_000,
                d("99.97"),
                d("5.0"),
                d("100.02"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];

    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert!(rep.passive_primary_fills >= 1);
    assert!(rep.zone2_timeout_escapes >= 1);
    assert!(rep.quota_feasible);
    assert!(rep.unhedged_end_qty < 1e-9);
    assert!(rep.excursion.cycles_closed >= 1);
}

#[test]
fn reduce_only_alo_clamps_to_reducible_net_exposure_without_flipping() {
    let mut cfg = PassiveSimConfig {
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
        drain_start_ms: 2_000,
    };
    cfg.strategy.e0_bps = 0.0;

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
        // Frame at 1_200 fills primary buy by 1.0 unit (crosses ask=99.80 qty=1.1 after 0.1 queue).
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.75"),
                d("0.1"),
                d("99.80"),
                d("1.1"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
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
        // Enter ReduceOnly drain at 2_000; massive bid sweep on hedge must only close the +1.0 long, never flip short!
        PassiveSimFrame {
            now_ms: 2_200,
            primary: NormalizedLegBook::from_l1(
                2_200,
                2_200,
                d("99.90"),
                d("5.0"),
                d("100.10"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_200,
                2_200,
                d("100.20"),
                d("20.0"),
                d("100.30"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::ReduceOnly,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert!(
        rep.unhedged_end_qty < 1e-9,
        "residual={}",
        rep.unhedged_end_qty
    );
}

#[test]
fn sync_slot_gross_ledger_invariant_regression() {
    let dir = std::env::temp_dir().join(format!("aleph-tx-budget-{}", uuid::Uuid::new_v4()));
    let ledger = SharedPortfolioGrossLedger::open(dir.join("shared_portfolio_gross.json")).unwrap();
    let total = ledger
        .sync_slot_gross("xyz:NVDA:15", 200.0, 50.0, 1_000)
        .unwrap();
    assert!((total - 250.0).abs() < 1e-9);
    let snap = ledger.read_slot_gross("xyz:NVDA:15").unwrap().unwrap();
    assert!((snap.reserved_gross_usd - 250.0).abs() < 1e-9);
    let _ = fs::remove_dir_all(&dir);
}
