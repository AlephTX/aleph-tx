//! Unit tests locking single-venue `Lighter RH` shielded `E1–E3` mechanics.

use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use rust_decimal::Decimal;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn base_rh_cfg() -> SingleVenueRhConfig {
    SingleVenueRhConfig {
        shield_theta_bps: 1.0,
        shield_lookback_ms: 500,
        cancel_gate_bps: 0.35,
        skew_bps_per_clip: 0.50,
        clip_notional_usd: 200.0,
        q_max_usd: 400.0,
        max_hold_ms: 60_000,
        hazard_ioc_pnl_bps: -10.0,
        tick_size: 0.001,
        max_book_age_ms: 2_500,
        leg: SimLegSpec {
            order_delay_ms: 230,
            cancel_delay_ms: 230,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.001,
        },
        taker_delay_ms: 330,
        initial_capital_usd: 5_000.0,
        enforce_lighter_budget: true,
        lighter_soft_cap_per_min: 30,
        drain_start_ms: 500_000,
    }
}

#[test]
fn binance_upward_jump_cancels_ask_and_blocks_toxic_open() {
    let mut ctrl = SingleVenueRhController::new(base_rh_cfg()).unwrap();
    // Seed 500ms history at fast_mid = 100.00
    assert!(matches!(
        ctrl.evaluate(SingleVenueTickInput {
            now_ms: 1_000,
            book_source_ms: 1_000,
            bid: 99.98,
            ask: 100.02,
            fast_mid: 100.00,
            inv_qty: 0.0,
            avg_cost: 0.0,
            projected_abs_qty: 0.0,
            defense_state: DefenseState::Normal,
            resting_bid: None,
            resting_ask: None,
        }),
        SingleVenueDecision::Zone1 {
            bid: QuoteDirective::ReplaceOrPlace {
                reduce_only: false,
                ..
            },
            ask: QuoteDirective::ReplaceOrPlace {
                reduce_only: false,
                ..
            },
        }
    ));

    // At 1_600ms, Binance jumps +5 bps -> 100.05 (>= 1.0 bp shield): Ask must cancel, Bid stays open.
    match ctrl.evaluate(SingleVenueTickInput {
        now_ms: 1_600,
        book_source_ms: 1_600,
        bid: 99.98,
        ask: 100.02,
        fast_mid: 100.05,
        inv_qty: 0.0,
        avg_cost: 0.0,
        projected_abs_qty: 0.0,
        defense_state: DefenseState::Normal,
        resting_bid: Some(99.98),
        resting_ask: Some(100.02),
    }) {
        SingleVenueDecision::Zone1 { bid, ask } => {
            assert_eq!(bid, QuoteDirective::Keep { price: 99.98 });
            assert_eq!(ask, QuoteDirective::Cancel);
        }
        other => panic!("expected shielded Zone1 ask Cancel, got {other:?}"),
    }
}

#[test]
fn inventory_long_posts_touch_reduce_only_ask_and_zone2_escapes_on_timeout_or_hazard() {
    let mut cfg = base_rh_cfg();
    cfg.max_hold_ms = 5_000;
    cfg.hazard_ioc_pnl_bps = -8.0;
    let mut ctrl = SingleVenueRhController::new(cfg).unwrap();

    // Enter +2.0 long at avg_cost=100.00 at t=1_000 -> Ask must quote touch 100.02 with reduce_only=true.
    match ctrl.evaluate(SingleVenueTickInput {
        now_ms: 1_000,
        book_source_ms: 1_000,
        bid: 99.98,
        ask: 100.02,
        fast_mid: 100.00,
        inv_qty: 2.0,
        avg_cost: 100.00,
        projected_abs_qty: 2.0,
        defense_state: DefenseState::Normal,
        resting_bid: None,
        resting_ask: None,
    }) {
        SingleVenueDecision::Zone1 { ask, .. } => {
            assert_eq!(
                ask,
                QuoteDirective::ReplaceOrPlace {
                    price: 100.02,
                    reduce_only: true
                }
            );
        }
        other => panic!("expected touch reduce_only ask, got {other:?}"),
    }

    // Price plunges -10 bps -> HazardPnl triggers Zone2Ioc sell.
    assert!(matches!(
        ctrl.evaluate(SingleVenueTickInput {
            now_ms: 2_000,
            book_source_ms: 2_000,
            bid: 99.88,
            ask: 99.92,
            fast_mid: 99.90,
            inv_qty: 2.0,
            avg_cost: 100.00,
            projected_abs_qty: 2.0,
            defense_state: DefenseState::Normal,
            resting_bid: None,
            resting_ask: None,
        }),
        SingleVenueDecision::Zone2Ioc {
            is_buy: false,
            reason: Zone2EscapeReason::HazardPnl,
            ..
        }
    ));

    // Or hold timeout >= 5_000ms triggers MaxHoldTimeout.
    assert!(matches!(
        ctrl.evaluate(SingleVenueTickInput {
            now_ms: 6_000,
            book_source_ms: 6_000,
            bid: 99.98,
            ask: 100.02,
            fast_mid: 100.00,
            inv_qty: 2.0,
            avg_cost: 100.00,
            projected_abs_qty: 2.0,
            defense_state: DefenseState::Normal,
            resting_bid: None,
            resting_ask: None,
        }),
        SingleVenueDecision::Zone2Ioc {
            is_buy: false,
            reason: Zone2EscapeReason::MaxHoldTimeout,
            ..
        }
    ));
}

#[test]
fn lighter_40_per_min_budget_throttles_entries_without_false_overflow() {
    let mut cfg = base_rh_cfg();
    cfg.lighter_soft_cap_per_min = 1;
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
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
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    assert!(rep.rate_limit_blocked_entries >= 2);
    assert_eq!(rep.lighter_quota_overflows, 0);
    assert!(rep.quota_feasible);
}

#[test]
fn shallow_terminal_depth_preserves_residual_and_marks_unverified_drain() {
    let mut cfg = base_rh_cfg();
    cfg.leg.order_delay_ms = 25;
    cfg.leg.cancel_delay_ms = 25;
    cfg.leg.lot_step_qty = 0.1;
    cfg.drain_start_ms = 1_600;
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("1.0"),
                d("100.020"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("1.0"),
                d("100.020"),
                d("1.0"),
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
                d("99.980"),
                d("1.0"),
                d("100.020"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.980"),
                d("1.0"),
                d("100.020"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.940"),
                d("1.0"),
                d("99.960"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.940"),
                d("1.0"),
                d("99.960"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_000,
            primary: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.930"),
                d("0.25"),
                d("99.990"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.930"),
                d("0.25"),
                d("99.990"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    assert_eq!(rep.passive_primary_fills, 1);
    assert_eq!(rep.terminal_ioc_fills, 1);
    assert!(!rep.terminal_drain_verified);
    assert!((rep.primary_end_qty - 1.8).abs() < 1e-9);
    assert_eq!(rep.excursion.cycles_closed, 0);
}

#[test]
fn cancel_in_flight_does_not_repeat_cancel_tx_on_subsequent_ticks() {
    let cfg = base_rh_cfg();
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_600,
            primary: NormalizedLegBook::from_l1(
                1_600,
                1_600,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_600,
                1_600,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_650,
            primary: NormalizedLegBook::from_l1(
                1_650,
                1_650,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_650,
                1_650,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_700,
            primary: NormalizedLegBook::from_l1(
                1_700,
                1_700,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_700,
                1_700,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_750,
            primary: NormalizedLegBook::from_l1(
                1_750,
                1_750,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_750,
                1_750,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_810,
            primary: NormalizedLegBook::from_l1(
                1_810,
                1_810,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_810,
                1_810,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Halt,
        },
        PassiveSimFrame {
            now_ms: 1_820,
            primary: NormalizedLegBook::from_l1(
                1_820,
                1_820,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_820,
                1_820,
                d("99.980"),
                d("10.0"),
                d("100.020"),
                d("10.0"),
            )
            .unwrap(),
            fast_mid: 100.05,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Halt,
        },
    ];
    let rep = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    // 2 initial creates (bid + ask at 1_000) + 1 ask Cancel (1_600) + 1 bid Cancel on Halt (1_810)
    assert_eq!(rep.lighter_tx_count, 4);
    assert_eq!(rep.lighter_quota_overflows, 0);
}

#[test]
fn zone2_ioc_respects_taker_delay_and_never_flips_after_passive_fill() {
    let mut cfg = base_rh_cfg();
    cfg.leg.order_delay_ms = 25;
    cfg.leg.cancel_delay_ms = 25;
    cfg.leg.lot_step_qty = 0.1;
    cfg.taker_delay_ms = 330;
    cfg.max_hold_ms = 1_000;
    cfg.drain_start_ms = 10_000;
    let mut frames = vec![
        mk_frame(1_000, "99.980", "1.0", "100.020", "1.0"),
        mk_frame(1_100, "99.950", "0.2", "99.970", "3.0"),
        mk_frame(1_130, "99.950", "0.2", "99.970", "2.5"),
        mk_frame(2_160, "99.940", "1.0", "99.960", "1.0"),
        mk_frame(2_170, "99.980", "3.5", "100.000", "5.0"),
        mk_frame(2_500, "100.050", "5.0", "100.100", "5.0"),
    ];
    let rep = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    assert_eq!(rep.passive_primary_fills, 2);
    assert_eq!(rep.zone2_ioc_fills, 1);
    assert_eq!(rep.zone2_timeout_escapes, 1);
    assert_eq!(rep.terminal_ioc_fills, 0);
    assert!(rep.primary_end_qty.abs() < 1e-9);
    assert!(rep.terminal_drain_verified);
    // Executed residual 1.0 @ 2_500 arrival bid 100.05 (+0.07) vs passive 1.0 @ 99.97 (-0.01) => +0.06 USD
    assert!((rep.realized_pnl_usd - 0.06).abs() < 1e-9);

    // Same submissions, but the arrival bid falls below the sell limit of 99.940.
    frames[5] = mk_frame(2_500, "99.930", "5.0", "100.000", "5.0");
    let adverse = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    assert_eq!(adverse.zone2_ioc_fills, 0);
    assert_eq!(adverse.zone2_timeout_escapes, 0);
    assert_eq!(adverse.terminal_ioc_fills, 1);
}

fn mk_frame(now_ms: u64, bid: &str, bsz: &str, ask: &str, asz: &str) -> PassiveSimFrame {
    let book = NormalizedLegBook::from_l1(now_ms, now_ms, d(bid), d(bsz), d(ask), d(asz)).unwrap();
    PassiveSimFrame {
        now_ms,
        primary: book.clone(),
        hedge: book,
        fast_mid: 100.0,
        mlofi_signed: 0.0,
        defense_state: DefenseState::Normal,
    }
}

#[test]
fn exhausted_quota_blocks_entry_but_counts_exempt_cancel_and_its_overflow() {
    for (standard, cap) in [(true, 40), (false, 4_000)] {
        let mut cfg = base_rh_cfg();
        cfg.enforce_lighter_budget = standard;
        cfg.lighter_soft_cap_per_min = 1;
        let mut state = RhExecState::new(&cfg).unwrap();
        let mut slot = None;
        let book = mk_frame(1000, "99", "1", "101", "1").primary;
        state
            .apply_directive(
                true,
                QuoteDirective::ReplaceOrPlace {
                    price: 99.0,
                    reduce_only: false,
                },
                1.0,
                1000,
                &mut slot,
                &book,
            )
            .unwrap();
        // Standard quota is per TX type, premium counts the preceding create as well.
        for _ in 0..if standard { cap } else { cap - 1 } {
            assert!(state.record_tx(OrderIntentClass::Cancel, 1001).unwrap());
        }
        assert!(
            !state
                .record_tx(OrderIntentClass::RiskIncreasingEntry, 1002)
                .unwrap()
        );
        let before = state.sim.lighter_tx_count;
        assert_eq!(state.sim.lighter_quota_overflows, 0);
        state.cancel_unrequested(1002, &mut slot).unwrap();
        assert_eq!(
            slot.unwrap().cancel_effective_ms,
            Some(1002 + cfg.leg.cancel_delay_ms)
        );
        state.cancel_unrequested(1003, &mut slot).unwrap();
        assert_eq!(state.sim.lighter_tx_count, before + 1);
        assert_eq!(state.sim.lighter_quota_overflows, 1);
    }
}

#[test]
fn zone2_ioc_only_prices_fillable_lots_within_the_submitted_buy_or_sell_limit() {
    let mut cfg = base_rh_cfg();
    cfg.leg.lot_step_qty = 0.1;
    let mut book = mk_frame(1000, "99", "1", "101", "1").primary;
    book.asks
        .extend([(d("102"), d("0.45")), (d("103"), d("3"))]);
    book.bids.extend([(d("98"), d("0.45")), (d("97"), d("3"))]);
    for (is_buy, limit, notional) in [(true, 102.0, 141.8), (false, 98.0, 138.2)] {
        let mut state = RhExecState::new(&cfg).unwrap();
        state.sim.apply_leg_fill(
            PairLeg::Primary,
            !is_buy,
            3.4,
            100.0,
            0.0,
            FillKind::PassiveMaker,
        );
        let before = state.sim.traded_notional_usd;
        let mut ioc = PendingZone2Ioc {
            is_buy,
            qty: 3.4,
            limit_px: 100.0,
            arrived_ms: 1000,
            reason: Zone2EscapeReason::MaxHoldTimeout,
        };
        state.execute_zone2_ioc(ioc, &book);
        assert_eq!(state.sim.zone2_ioc_fills, 0);
        ioc.limit_px = limit;
        state.execute_zone2_ioc(ioc, &book);
        assert_eq!(state.sim.zone2_ioc_fills, 1);
        assert!((state.sim.inv_primary.abs() - 2.0).abs() < 1e-9);
        assert!((state.sim.traded_notional_usd - before - notional).abs() < 1e-9);
    }
}

#[test]
fn tx_type_41st_same_type_triggers_lighter_quota_overflow() {
    let mut cfg = base_rh_cfg();
    cfg.leg.order_delay_ms = 10;
    cfg.leg.cancel_delay_ms = 10;
    cfg.leg.lot_step_qty = 0.1;
    cfg.taker_delay_ms = 0;
    cfg.max_hold_ms = 10;
    cfg.drain_start_ms = 100_000;
    let mut frames = vec![
        mk_frame(1_000, "99.980", "1.0", "100.020", "1.0"),
        mk_frame(1_050, "99.950", "0.05", "99.970", "3.0"),
    ];
    for i in 0_u64..42 {
        frames.push(mk_frame(1_070 + i * 100, "99.960", "0.05", "99.980", "1.0"));
    }
    let rep = run_single_venue_rh_sim(&cfg, &frames).unwrap();
    assert!(rep.lighter_tx_count >= 42);
    assert!(rep.lighter_quota_overflows >= 1);
    assert!(!rep.quota_feasible);
}

#[test]
fn long_inventory_skew_backs_off_opening_bid_even_when_half_spread_exceeds_skew() {
    let mut cfg = base_rh_cfg();
    cfg.q_max_usd = 600.0;
    let mut ctrl = SingleVenueRhController::new(cfg).unwrap();
    match ctrl.evaluate(SingleVenueTickInput {
        now_ms: 1_000,
        book_source_ms: 1_000,
        bid: 99.980,
        ask: 100.020,
        fast_mid: 100.0,
        inv_qty: 2.0,
        avg_cost: 100.0,
        projected_abs_qty: 2.0,
        defense_state: DefenseState::Normal,
        resting_bid: None,
        resting_ask: None,
    }) {
        SingleVenueDecision::Zone1 {
            bid:
                QuoteDirective::ReplaceOrPlace {
                    price: bid_px,
                    reduce_only: false,
                },
            ask:
                QuoteDirective::ReplaceOrPlace {
                    price: ask_px,
                    reduce_only: true,
                },
        } => {
            assert!(
                bid_px < 99.980,
                "expected skewed bid < 99.980, got {bid_px}"
            );
            assert!((ask_px - 100.020).abs() < 1e-9);
        }
        other => panic!("expected Zone1 with backed-off bid and touch ask, got {other:?}"),
    }
}

#[test]
fn floor_qty_recovers_ieee754_one_lot_drift_without_dust_loop() {
    use crate::strategy::passive_internalize_sim::sim_book::floor_qty;
    assert!((floor_qty(0.0009999999999985576, 0.001) - 0.001).abs() < 1e-12);
    assert!((floor_qty(9.999999999987e-5, 0.0001) - 0.0001).abs() < 1e-12);
    assert_eq!(floor_qty(0.00099, 0.001), 0.0);
}

#[test]
fn zone2_ioc_does_not_overshoot_depth_just_below_lot_boundary() {
    let mut cfg = base_rh_cfg();
    cfg.leg.lot_step_qty = 0.1;
    cfg.leg.taker_fee_bps = 0.0;
    let mut sim = RhExecState::new(&cfg).unwrap();
    sim.sim.apply_leg_fill(
        PairLeg::Primary,
        true,
        0.5,
        100.0,
        0.0,
        FillKind::PassiveMaker,
    );
    let book = mk_frame(1_000, "99.90", "0.29999999999", "100.05", "1").primary;
    sim.execute_zone2_ioc(
        PendingZone2Ioc {
            reason: Zone2EscapeReason::MaxHoldTimeout,
            is_buy: false,
            qty: 0.5,
            arrived_ms: 1_000,
            limit_px: 99.8,
        },
        &book,
    );
    assert_eq!(sim.sim.zone2_ioc_escapes, 1);
    assert!((sim.sim.inv_primary - 0.3).abs() < 1e-9);
}

#[test]
fn shield_lookback_must_fit_the_oldest_sample_after_ring_wrap() {
    let mut cfg = base_rh_cfg();
    cfg.shield_lookback_ms = (FAST_HIST_CAP as u64 - 1) * FAST_HIST_STEP_MS;
    let mut ctrl = SingleVenueRhController::new(cfg).unwrap();
    let last = 10_000;
    for i in (1..=FAST_HIST_CAP).rev() {
        ctrl.push_fast_mid(last - i as u64 * FAST_HIST_STEP_MS, 100.0);
    }
    ctrl.push_fast_mid(last, 101.0);
    assert!(ctrl.leader_return_bps(last, 101.0) > cfg.shield_theta_bps);
    cfg.shield_lookback_ms += 1;
    assert!(SingleVenueRhController::new(cfg).is_err());
}
