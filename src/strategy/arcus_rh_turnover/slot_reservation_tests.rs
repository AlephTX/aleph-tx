use super::*;

fn slot_cfg(clip_usd: f64, max_inventory_usd: f64) -> ArcusRhTurnoverConfig {
    ArcusRhTurnoverConfig {
        symbol: "MU".to_owned(),
        arcus_symbol: "MU-USD".to_owned(),
        lighter_rh_market_id: 164,
        symbol_id: 1006,
        tick_size: 0.01,
        lot_size: 0.01,
        min_order_size: 0.01,
        min_notional_usd: 10.0,
        clip_usd,
        max_inventory_usd,
        allocated_capital_usd: 140.0,
        daily_loss_limit_pct: 0.015,
        max_daily_loss_usd: 2.0,
        arcus_maker_fee_bps: 0.0,
        arcus_taker_fee_bps: 2.14,
        rh_taker_fee_bps: 0.0,
        fx_drag_bps: 0.0,
        entry_edge_bps: 2.0,
        requote_threshold_ticks: 5,
        hedge_delay_ms: 330,
        submit_rtt_ms: 50,
        cancel_rtt_ms: 50,
        max_book_age_ms: 2_000,
        ..Default::default()
    }
}

fn slot_book(bid: f64, ask: f64, ts: u64) -> VenueBook {
    VenueBook {
        bid_px: bid,
        ask_px: ask,
        bid_sz: 5.0,
        ask_sz: 5.0,
        source_ms: ts,
        receipt_ms: ts,
    }
}

#[test]
fn single_slot_active_order_not_self_canceled_by_own_reservation() {
    let mut eng = ArcusRhTurnoverEngine::new(slot_cfg(20.0, 20.0)).unwrap();
    let s1 = eng
        .on_book(
            10_000,
            slot_book(693.55, 693.56, 10_000),
            slot_book(694.00, 694.10, 10_000),
        )
        .unwrap();
    assert_eq!(s1.quote_action_len, 2);

    // Same and 1-4 tick drifted books must NOT cancel/replace active slots.
    for i in 1..=9 {
        let shift = (i % 4) as f64 * 0.01;
        let ts = 10_000 + i * 100;
        let step = eng
            .on_book(
                ts,
                slot_book(693.55 + shift, 693.56 + shift, ts),
                slot_book(694.00 + shift, 694.10 + shift, ts),
            )
            .unwrap();
        assert_eq!(
            step.quote_action_len,
            0,
            "unexpected self-cancel/requote at tick {i}: {:?}",
            step.quote_slice()
        );
    }

    let max_base = 20.0 / 693.555;
    let (wl, ws) = eng.arc_worst_case_bounds();
    assert!(wl <= max_base + 1e-9);
    assert!(ws >= -max_base - 1e-9);

    // A >5-tick jump cleanly cancels both resting quotes for requoting.
    let s11 = eng
        .on_book(
            11_000,
            slot_book(694.20, 694.21, 11_000),
            slot_book(694.65, 694.75, 11_000),
        )
        .unwrap();
    assert_eq!(s11.quote_action_len, 2);
    for act in s11.quote_slice().iter().flatten() {
        assert!(matches!(act, QuoteActionKind::Cancel { .. }));
    }
}

#[test]
fn active_order_canceled_when_room_shrinks_below_remaining_qty() {
    let mut cfg = slot_cfg(100.0, 150.0);
    cfg.requote_threshold_ticks = 5;
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();
    let s1 = eng
        .on_book(
            10_000,
            slot_book(99.98, 100.02, 10_000),
            slot_book(99.99, 100.01, 10_000),
        )
        .unwrap();
    assert_eq!(s1.quote_action_len, 2);
    let buy_seq = match s1.quote_slice()[0].unwrap() {
        QuoteActionKind::PlacePostOnly {
            side: OrderSide::Buy,
            qty,
            order_seq,
            ..
        } => {
            assert!((qty - 1.00).abs() < 1e-9);
            order_seq
        }
        other => panic!("expected Buy PlacePostOnly, got {other:?}"),
    };

    // External/reconciled position leaves only 0.70 base room (< 1.00 active Buy).
    eng.reconcile_positions(10_050, 0.80, -0.80).unwrap();
    let s2 = eng
        .on_book(
            10_100,
            slot_book(99.98, 100.02, 10_100),
            slot_book(99.99, 100.01, 10_100),
        )
        .unwrap();
    assert!(s2.quote_slice().iter().flatten().any(|a| matches!(
        a,
        QuoteActionKind::Cancel {
            side: OrderSide::Buy,
            order_seq,
        } if *order_seq == buy_seq
    )));

    eng.on_cancel_ack(10_150, OrderSide::Buy, Some(buy_seq))
        .unwrap();
    let s3 = eng
        .on_book(
            10_200,
            slot_book(99.98, 100.02, 10_200),
            slot_book(99.99, 100.01, 10_200),
        )
        .unwrap();
    assert!(s3.quote_slice().iter().flatten().any(|a| matches!(
        a,
        QuoteActionKind::PlacePostOnly {
            side: OrderSide::Buy,
            qty,
            ..
        } if (*qty - 0.70).abs() < 1e-9
    )));
}

#[test]
fn price_rally_shrinking_max_base_pos_cancels_once_without_oscillation() {
    let mut eng = ArcusRhTurnoverEngine::new(slot_cfg(20.0, 20.0)).unwrap();
    let s1 = eng
        .on_book(
            10_000,
            slot_book(99.99, 100.01, 10_000),
            slot_book(99.99, 100.01, 10_000),
        )
        .unwrap();
    assert_eq!(s1.quote_action_len, 2);

    // Mid moves from 100.00 -> 100.01, so max_base_pos = 0.19998 < Buy 0.20 (Sell was 0.19).
    let s2 = eng
        .on_book(
            10_100,
            slot_book(100.00, 100.02, 10_100),
            slot_book(100.00, 100.02, 10_100),
        )
        .unwrap();
    assert_eq!(s2.quote_action_len, 1);
    match s2.quote_slice()[0].unwrap() {
        QuoteActionKind::Cancel {
            side: OrderSide::Buy,
            order_seq,
        } => eng
            .on_cancel_ack(10_150, OrderSide::Buy, Some(order_seq))
            .unwrap(),
        other => panic!("expected Buy Cancel, got {other:?}"),
    }

    // Re-places 0.19 on Buy while Sell 0.19 remains active, then stays stable on 100.00 <-> 100.01 bounces.
    let s3 = eng
        .on_book(
            10_200,
            slot_book(100.00, 100.02, 10_200),
            slot_book(100.00, 100.02, 10_200),
        )
        .unwrap();
    assert_eq!(s3.quote_action_len, 1);
    assert!(matches!(
        s3.quote_slice()[0].unwrap(),
        QuoteActionKind::PlacePostOnly {
            side: OrderSide::Buy,
            qty,
            ..
        } if (qty - 0.19).abs() < 1e-9
    ));

    for (ts, bid, ask) in [
        (10_300, 99.99, 100.01),
        (10_400, 100.00, 100.02),
        (10_500, 99.99, 100.01),
    ] {
        let s = eng
            .on_book(ts, slot_book(bid, ask, ts), slot_book(bid, ask, ts))
            .unwrap();
        assert_eq!(s.quote_action_len, 0);
    }
}

#[test]
fn reducing_active_order_stays_when_exact_and_cancels_if_pos_shrinks() {
    let mut cfg = slot_cfg(20.0, 20.0);
    cfg.declared_end_ms = Some(10_500);
    cfg.terminal_drain_ms = Some(500);
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();
    eng.reconcile_positions(10_000, 0.02, -0.02).unwrap();
    let s1 = eng
        .on_book(
            10_100,
            slot_book(693.55, 693.56, 10_100),
            slot_book(694.00, 694.10, 10_100),
        )
        .unwrap();
    let sell_seq = s1
        .quote_slice()
        .iter()
        .flatten()
        .find_map(|a| match *a {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Sell,
                qty,
                order_seq,
                ..
            } => {
                assert!((qty - 0.02).abs() < 1e-9);
                Some(order_seq)
            }
            _ => None,
        })
        .expect("expected reducing Sell PlacePostOnly via full_q fallback");

    // Repeated ticks must NOT self-cancel the active reducing Sell 0.02.
    let s2 = eng
        .on_book(
            10_200,
            slot_book(693.55, 693.56, 10_200),
            slot_book(694.00, 694.10, 10_200),
        )
        .unwrap();
    assert_eq!(s2.quote_action_len, 0);

    // In terminal drain, shrinking position to 0.01 (< active reducing Sell 0.02) cancels resting Sell.
    eng.reconcile_positions(10_250, 0.01, -0.01).unwrap();
    let s3 = eng
        .on_book(
            10_300,
            slot_book(693.55, 693.56, 10_300),
            slot_book(694.00, 694.10, 10_300),
        )
        .unwrap();
    assert!(s3.quote_slice().iter().flatten().any(|a| matches!(
        a,
        QuoteActionKind::Cancel {
            side: OrderSide::Sell,
            order_seq,
        } if *order_seq == sell_seq
    )));
}

#[test]
fn adverse_requote_cancels_on_unfavorable_move_while_holding_favorable_drift() {
    let mut cfg = slot_cfg(20.0, 20.0);
    cfg.entry_edge_bps = -1.0;
    cfg.requote_threshold_ticks = 15;
    cfg.adverse_requote_threshold_ticks = Some(2);
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

    // Place Buy and Sell around 693.555 / 694.05.
    let s1 = eng
        .on_book(
            1_000,
            slot_book(693.55, 693.56, 1_000),
            slot_book(694.00, 694.10, 1_000),
        )
        .unwrap();
    let buy_seq = s1
        .quote_slice()
        .iter()
        .flatten()
        .find_map(|a| match *a {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                order_seq,
                ..
            } => Some(order_seq),
            _ => None,
        })
        .expect("initial Buy order");
    let sell_seq = s1
        .quote_slice()
        .iter()
        .flatten()
        .find_map(|a| match *a {
            QuoteActionKind::PlacePostOnly {
                side: OrderSide::Sell,
                order_seq,
                ..
            } => Some(order_seq),
            _ => None,
        })
        .expect("initial Sell order");

    // RH moves DOWN by 5 ticks ($0.05): Buy faces adverse selection -> MUST cancel Buy,
    // while Sell moves further from fill (favorable drift 5 <= 15) -> holds Sell.
    let s2 = eng
        .on_book(
            1_100,
            slot_book(693.55, 693.56, 1_100),
            slot_book(693.95, 694.05, 1_100),
        )
        .unwrap();
    let buy_canceled = s2.quote_slice().iter().flatten().any(|a| {
        matches!(
            a,
            QuoteActionKind::Cancel {
                side: OrderSide::Buy,
                order_seq,
            } if *order_seq == buy_seq
        )
    });
    let sell_canceled = s2.quote_slice().iter().flatten().any(|a| {
        matches!(
            a,
            QuoteActionKind::Cancel {
                side: OrderSide::Sell,
                order_seq,
            } if *order_seq == sell_seq
        )
    });
    assert!(buy_canceled, "adverse downward shift must cancel Buy");
    assert!(
        !sell_canceled,
        "favorable downward shift within 15 ticks must hold Sell"
    );
}

#[test]
fn small_capital_boundary_matrix_covers_lot_quantization_and_single_slot_limits() {
    for (clip_usd, max_inv_usd, expected_qty) in [
        (15.0, 15.0, 0.02),
        (20.0, 20.0, 0.02),
        (50.0, 50.0, 0.07),
        (250.0, 250.0, 0.36),
    ] {
        let mut cfg = slot_cfg(clip_usd, max_inv_usd);
        cfg.entry_edge_bps = -1.0;
        cfg.validate().expect("valid matrix config");
        let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

        let s1 = eng
            .on_book(
                10_000,
                slot_book(693.55, 693.56, 10_000),
                slot_book(694.00, 694.10, 10_000),
            )
            .unwrap();
        assert_eq!(
            s1.quote_action_len, 2,
            "clip={clip_usd} expected both open quotes"
        );
        for act in s1.quote_slice().iter().flatten() {
            match *act {
                QuoteActionKind::PlacePostOnly { price, qty, .. } => {
                    assert!(
                        (qty - expected_qty).abs() <= 1e-9,
                        "clip={clip_usd} got qty={qty} expected={expected_qty}"
                    );
                    assert!(qty * price >= 10.0 - 1e-9);
                }
                other => panic!("unexpected action for clip={clip_usd}: {other:?}"),
            }
        }
        // Single-slot cap must tolerate 1-tick drift without self-cancel loops.
        let s2 = eng
            .on_book(
                10_100,
                slot_book(693.56, 693.57, 10_100),
                slot_book(694.01, 694.11, 10_100),
            )
            .unwrap();
        assert_eq!(s2.quote_action_len, 0);
    }

    // At $800/unit, $15 clip quantizes to 0.01 ($8 < $10 min_notional_usd) -> suppresses open safely.
    let mut small_cfg = slot_cfg(15.0, 15.0);
    small_cfg.entry_edge_bps = -1.0;
    let mut small_eng = ArcusRhTurnoverEngine::new(small_cfg).unwrap();
    let suppressed = small_eng
        .on_book(
            10_000,
            slot_book(799.99, 800.01, 10_000),
            slot_book(800.50, 800.60, 10_000),
        )
        .unwrap();
    assert_eq!(suppressed.quote_action_len, 0);
}

#[test]
fn net_unhedged_limit_halts_when_orphan_cap_raised_to_two_x_clip_on_20usd_tier() {
    let mut cfg = slot_cfg(20.0, 20.0);
    cfg.max_orphan_notional_usd = 40.0;
    cfg.max_net_unhedged_usd = Some(20.0);
    cfg.validate().unwrap();
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

    // Seed book mid ~$693.555.
    eng.on_book(
        10_000,
        slot_book(693.55, 693.56, 10_000),
        slot_book(694.00, 694.10, 10_000),
    )
    .unwrap();

    // +0.02 MU unhedged (~$13.87 < $20.0): remains within NetUnhedgedLimit and Orphan cap.
    eng.reconcile_positions(10_050, 0.02, 0.0).unwrap();
    eng.on_book(
        10_100,
        slot_book(693.55, 693.56, 10_100),
        slot_book(694.00, 694.10, 10_100),
    )
    .unwrap();
    assert_eq!(eng.halt_reason(), None);

    // +0.03 MU unhedged (~$20.81 > $20.0, < $40.0): NetUnhedgedLimit halts cleanly.
    eng.reconcile_positions(10_150, 0.03, 0.0).unwrap();
    eng.on_book(
        10_200,
        slot_book(693.55, 693.56, 10_200),
        slot_book(694.00, 694.10, 10_200),
    )
    .unwrap();
    assert_eq!(eng.halt_reason(), Some(HaltReason::NetUnhedgedLimit));
}

#[test]
fn immediate_hedge_pricing_l1_depth_gate_at_20usd_tier() {
    let mut cfg = slot_cfg(20.0, 20.0);
    cfg.entry_edge_bps = 1.0;
    cfg.immediate_hedge_pricing = ImmediateHedgePricingConfig {
        enabled: true,
        spread_floor_bps: 1.0,
        decouple_basis_ewma: true,
        min_rh_l1_depth_fraction: 1.0,
        ..ImmediateHedgePricingConfig::default()
    };
    cfg.validate().unwrap();
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

    let thin_bid_rh = VenueBook {
        bid_px: 693.00,
        ask_px: 694.00,
        bid_sz: 0.02, // ~$13.86 < $20 clip -> blocks Buy open
        ask_sz: 0.04, // ~$27.76 >= $20 clip -> allows Sell open
        source_ms: 10_000,
        receipt_ms: 10_000,
    };
    let step = eng
        .on_book(10_000, slot_book(693.55, 693.56, 10_000), thin_bid_rh)
        .unwrap();
    let sides: Vec<OrderSide> = step
        .quote_slice()
        .iter()
        .flatten()
        .filter_map(|a| match *a {
            QuoteActionKind::PlacePostOnly { side, .. } => Some(side),
            _ => None,
        })
        .collect();
    assert_eq!(sides, vec![OrderSide::Sell]);
}
