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
            now_ms: 1_100,
            primary: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("99.950"),
                d("0.2"),
                d("99.970"),
                d("3.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_100,
                1_100,
                d("99.950"),
                d("0.2"),
                d("99.970"),
                d("3.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_130,
            primary: NormalizedLegBook::from_l1(
                1_130,
                1_130,
                d("99.950"),
                d("0.2"),
                d("99.970"),
                d("2.5"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_130,
                1_130,
                d("99.950"),
                d("0.2"),
                d("99.970"),
                d("2.5"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_160,
            primary: NormalizedLegBook::from_l1(
                2_160,
                2_160,
                d("99.940"),
                d("1.0"),
                d("99.960"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_160,
                2_160,
                d("99.940"),
                d("1.0"),
                d("99.960"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_170,
            primary: NormalizedLegBook::from_l1(
                2_170,
                2_170,
                d("99.980"),
                d("3.5"),
                d("100.000"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_170,
                2_170,
                d("99.980"),
                d("3.5"),
                d("100.000"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_500,
            primary: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("100.050"),
                d("5.0"),
                d("100.100"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("100.050"),
                d("5.0"),
                d("100.100"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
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
