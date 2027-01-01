use super::*;

#[test]
fn fifo_lot_overflow_merges_tail_lot_and_conserves_inventory_and_pnl() {
    let cfg = ArcusRhTurnoverConfig {
        allocated_capital_usd: 100_000.0,
        max_inventory_usd: 50_000.0,
        max_net_unhedged_usd: Some(50_000.0),
        max_daily_loss_usd: 5_000.0,
        ..Default::default()
    };
    let mut eng = ArcusRhTurnoverEngine::new(cfg).unwrap();

    let mut expected_qty = 0.0_f64;
    let mut expected_cost = 0.0_f64;
    for i in 0..70_u64 {
        let px = 100.0 + (i as f64) * 0.1;
        let q = 0.1;
        eng.apply_fifo_lot(OrderSide::Buy, q, px);
        expected_qty += q;
        expected_cost += q * px;
    }
    let lot_qty: f64 = eng
        .open_lots
        .iter()
        .filter(|l| l.occupied)
        .map(|l| l.qty)
        .sum();
    assert!(
        (lot_qty - expected_qty).abs() < 1e-9,
        "FIFO overflow must not drop lots: lot_qty={lot_qty} vs expected={expected_qty}"
    );
    let mark = 105.0;
    eng.last_rh_mid = mark;
    let expected_unrl = expected_qty * mark - expected_cost;
    assert!(
        (eng.unrealized_pnl_usd() - expected_unrl).abs() < 1e-7,
        "unrealized PnL must conserve across tail-lot merge"
    );

    // Close all 70 fills via opposite-side fill and verify exact realized PnL conservation.
    let close_px = 108.0;
    eng.apply_fifo_lot(OrderSide::Sell, expected_qty, close_px);
    assert!(eng.open_lots.iter().all(|l| !l.occupied));
    let expected_rl = expected_qty * close_px - expected_cost;
    assert!(
        (eng.realized_spread_pnl_usd - expected_rl).abs() < 1e-7,
        "realized PnL must conserve exactly: got {} vs {}",
        eng.realized_spread_pnl_usd,
        expected_rl
    );
}

#[test]
fn live_0ms_and_replay_330ms_hedge_dispatch_delays_are_separated() {
    let mut cfg = super::tests::test_cfg();
    assert_eq!(cfg.live_hedge_dispatch_delay_ms, 0);
    assert_eq!(cfg.effective_replay_hedge_delay_ms(), 330);

    cfg.rh_speedbump_ms = 0;
    cfg.submit_rtt_ms = 0;
    cfg.replay_hedge_delay_ms = Some(330);
    assert!(cfg.validate().is_ok());

    let mut live_eng = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    assert_eq!(live_eng.effective_pre_send_hedge_delay_ms(), 0);
    live_eng
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    let d_live = live_eng
        .on_book(
            1_000,
            super::tests::book(99.98, 100.02, 5.0, 1_000),
            super::tests::book(99.99, 100.01, 5.0, 1_000),
        )
        .unwrap()
        .hedge_dispatch
        .expect("live mode must dispatch at 0 ms");
    live_eng
        .on_hedge_complete(1_010, d_live.hedge_id, 0.0, 0.0, true)
        .unwrap();
    assert!(
        live_eng
            .on_book(
                1_010,
                super::tests::book(99.98, 100.02, 5.0, 1_010),
                super::tests::book(99.99, 100.01, 5.0, 1_010),
            )
            .unwrap()
            .hedge_dispatch
            .is_some(),
        "live orphan retry must not sleep 330 ms"
    );

    let mut replay_eng = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
    assert_eq!(replay_eng.effective_pre_send_hedge_delay_ms(), 330);
    replay_eng
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    assert!(
        replay_eng
            .on_book(
                1_329,
                super::tests::book(99.98, 100.02, 5.0, 1_329),
                super::tests::book(99.99, 100.01, 5.0, 1_329),
            )
            .unwrap()
            .hedge_dispatch
            .is_none(),
        "replay must hold hedge before +330 ms"
    );
    assert!(
        replay_eng
            .on_book(
                1_330,
                super::tests::book(99.98, 100.02, 5.0, 1_330),
                super::tests::book(99.99, 100.01, 5.0, 1_330),
            )
            .unwrap()
            .hedge_dispatch
            .is_some(),
        "replay must dispatch hedge at +330 ms"
    );

    cfg.replay_hedge_delay_ms = Some(0);
    assert!(cfg.validate().is_err());
}
