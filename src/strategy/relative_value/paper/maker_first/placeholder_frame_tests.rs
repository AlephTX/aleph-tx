use super::*;

#[test]
fn quant_alpha_v2_skips_empty_placeholder_frames_without_panic_flat_and_with_open_position() {
    let registry = VenueRegistry::default();
    let mut cfg = config();
    cfg.pair.planner.max_leg_notional_usd = 150.0;
    cfg.pair.planner.max_unhedged_notional_usd = 150.0;
    cfg.pair.planner.max_base_quantity = 0.1;
    cfg.pair.planner.max_quote_skew_ms = 750;
    cfg.maker_fee_bps = Decimal::ZERO;
    cfg.pair.legs[1].taker_fee_bps = Decimal::ZERO;
    cfg.pair.legs[0].tick = d("0.1");
    cfg.pair.legs[1].tick = d("0.1");
    cfg.pair.limit_buffer_bps = 0.0;
    cfg.pair.planner.depth_fraction = 1.0;
    for leg in &mut cfg.pair.legs {
        leg.lot = d("0.01");
        leg.min_notional = Decimal::ZERO;
        leg.min_contracts = d("0.01");
    }
    cfg.quant_alpha_v2 = Some(QuantAlphaV2Config::default());

    let t0 = cfg.start_ms;
    let level = |price: &str, contracts: &str| Level {
        price: d(price),
        contracts: d(contracts),
    };
    let placeholder_book = |idx: usize, at: u64| Book {
        market: cfg.pair.legs[idx].market.clone(),
        timestamp_ms: at,
        receipt_ms: None,
        tradable: false,
        bids: Vec::new(),
        asks: Vec::new(),
        bounds: None,
        available_notional: Decimal::ZERO,
    };
    let pair_ev = |at: u64, m: Book, h: Book| MakerFirstEvent::Book {
        at_ms: at,
        books: if cfg.maker_leg == 0 { [m, h] } else { [h, m] },
        reference: None,
        equity_session: None,
        leg_oracles: None,
    };
    let valid_leg = |idx: usize, at: u64, bid: &str, ask: &str| Book {
        market: cfg.pair.legs[idx].market.clone(),
        timestamp_ms: at,
        receipt_ms: None,
        tradable: true,
        bids: vec![level(bid, "0.10")],
        asks: vec![level(ask, "1")],
        bounds: None,
        available_notional: Decimal::from(150),
    };

    // Case A: empty/placeholder capture frames while flat must not panic and must skip observe().
    let flat_events = vec![
        MakerFirstEvent::TradeFeed {
            at_ms: t0,
            leg: 0,
            online: true,
        },
        pair_ev(
            t0 + 10,
            placeholder_book(0, t0 + 10),
            valid_leg(1, t0 + 10, "1000.2", "1000.4"),
        ),
        pair_ev(
            t0 + 20,
            valid_leg(0, t0 + 20, "1000", "1000.2"),
            placeholder_book(1, t0 + 20),
        ),
        MakerFirstEvent::End { at_ms: cfg.end_ms },
    ];
    let rep_flat = run_maker_first(&cfg, flat_events.into_iter().map(Ok), &registry).unwrap();
    assert_eq!(rep_flat.quant_alpha_v2.as_ref().unwrap().observations, 0);
    assert!(rep_flat.incomplete.is_none());

    // Case B: valid frame opens maker position, then empty placeholder frames arrive on both legs
    // while online and offline, plus recovery; only valid online pair frames (t0, t0+350) count.
    let active_events = vec![
        MakerFirstEvent::TradeFeed {
            at_ms: t0,
            leg: 0,
            online: true,
        },
        books(&cfg, t0, "1000"),
        books(&cfg, t0 + 100, "1000"),
        partial(t0 + 130, t0 + 125, "0.20"),
        pair_ev(
            t0 + 200,
            placeholder_book(0, t0 + 200),
            valid_leg(1, t0 + 200, "1000.2", "1000.4"),
        ),
        pair_ev(
            t0 + 220,
            valid_leg(0, t0 + 220, "1000", "1000.2"),
            placeholder_book(1, t0 + 220),
        ),
        MakerFirstEvent::TradeFeed {
            at_ms: t0 + 250,
            leg: 0,
            online: false,
        },
        books(&cfg, t0 + 280, "1000"),
        MakerFirstEvent::TradeFeed {
            at_ms: t0 + 300,
            leg: 0,
            online: true,
        },
        books(&cfg, t0 + 350, "1000"),
        MakerFirstEvent::End { at_ms: cfg.end_ms },
    ];
    let rep_active = run_maker_first(&cfg, active_events.into_iter().map(Ok), &registry).unwrap();
    assert!(rep_active.maker_fills >= 1, "{rep_active:?}");
    assert!(
        rep_active.open_positions_base[0] > Decimal::ZERO,
        "{rep_active:?}"
    );
    assert_eq!(rep_active.quant_alpha_v2.as_ref().unwrap().observations, 3);

    // Case C: feed stays offline after opening fill + placeholder frames -> fault marker & open
    // position are both preserved cleanly without panic.
    let fault_events = vec![
        MakerFirstEvent::TradeFeed {
            at_ms: t0,
            leg: 0,
            online: true,
        },
        books(&cfg, t0, "1000"),
        books(&cfg, t0 + 100, "1000"),
        partial(t0 + 130, t0 + 125, "0.20"),
        MakerFirstEvent::TradeFeed {
            at_ms: t0 + 180,
            leg: 0,
            online: false,
        },
        pair_ev(
            t0 + 200,
            placeholder_book(0, t0 + 200),
            placeholder_book(1, t0 + 200),
        ),
        MakerFirstEvent::End { at_ms: cfg.end_ms },
    ];
    let rep_fault = run_maker_first(&cfg, fault_events.into_iter().map(Ok), &registry).unwrap();
    assert!(
        rep_fault.open_positions_base[0] > Decimal::ZERO,
        "{rep_fault:?}"
    );
    assert!(rep_fault.incomplete.is_some(), "{rep_fault:?}");
    assert_eq!(rep_fault.quant_alpha_v2.as_ref().unwrap().observations, 2);
}
