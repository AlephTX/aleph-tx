use super::tests::{ll_touch, step_t1, t1_cfg, t3_cfg, t3_touch};
use super::*;

#[test]
fn track01_same_snapshot_polling_does_not_replenish_depth_or_inflate_trade_count() {
    let mut cfg = t1_cfg();
    cfg.arms[0].strategy.taker_delay_ms = 0;
    cfg.arms[0].clip_usd = 125.0;
    cfg.arms[0].max_l1_depth_fraction = 0.5;
    cfg.arms[0].taker_fee_bps = 0.0;

    let mut s = Track01ShadowSession::new(cfg, utc_day_from_ms(1_000)).unwrap();
    let mut t = 1_000_u64;
    for _ in 0..15 {
        let _ = step_t1(
            &mut s,
            1002,
            t,
            (ll_touch(99.99, 100.01, t), ll_touch(99.99, 100.01, t)),
            (10.0, 10.0),
            utc_day_from_ms(t),
        )
        .unwrap();
        t += 100;
    }

    // Enter ~$125 long against deep L1 ask.
    let act = step_t1(
        &mut s,
        1002,
        t,
        (ll_touch(100.09, 100.11, t), ll_touch(99.99, 100.01, t)),
        (10.0, 10.0),
        utc_day_from_ms(t),
    )
    .unwrap();
    assert!(matches!(
        act,
        Some(LeadLagAction::Enter {
            side: LeadLagSide::Long,
            ..
        })
    ));
    let r_open = s.report();
    assert!((r_open.arms[0].open_notional_usd - 125.0).abs() < 1e-6);
    assert_eq!(r_open.trades, 0);

    // Hold expires on a thin 0.4-unit bid (50% cap = $20.018): 1st exit fills ~$20.02,
    // leaving ~$105 open. Polling the exact same target snapshot (same price/size/recv_ms)
    // six more times MUST NOT mint phantom fills or close the position.
    let exit_t = t + 1_200;
    let frozen_tgt = ll_touch(100.09, 100.11, exit_t);
    for poll in 0..7_u64 {
        let now = exit_t + poll * 10;
        let _ = step_t1(
            &mut s,
            1002,
            now,
            (ll_touch(100.09, 100.11, now), frozen_tgt),
            (0.4, 10.0),
            utc_day_from_ms(now),
        )
        .unwrap();
    }
    let rep_frozen = s.report();
    assert!(
        rep_frozen.arms[0].open_notional_usd > 104.0,
        "repeated same-snapshot polls must not consume >50% of 0.4 units: {rep_frozen:?}"
    );
    assert_eq!(rep_frozen.trades, 0);
    assert!(!rep_frozen.terminal_drain_verified);

    // Only a genuinely new target snapshot (`recv_ms` advanced + fresh depth) completes the exit,
    // recording 1 completed round-trip trade.
    let fresh_t = exit_t + 100;
    let _ = step_t1(
        &mut s,
        1002,
        fresh_t,
        (
            ll_touch(100.09, 100.11, fresh_t),
            ll_touch(100.09, 100.11, fresh_t),
        ),
        (10.0, 10.0),
        utc_day_from_ms(fresh_t),
    )
    .unwrap();
    let rep_done = s.report();
    assert!(rep_done.arms[0].open_side.is_none());
    assert_eq!(rep_done.trades, 1);
    assert!(rep_done.terminal_drain_verified);
}

fn p1_t3_cfg() -> Track03ShadowConfig {
    let mut cfg = t3_cfg();
    cfg.arms[0].strategy.submit_rtt_ms = 200.0;
    cfg.arms[0].cancel_delay_ms = 200;
    cfg.arms[0].queue_ahead_fraction = 0.0;
    cfg.arms[0].strategy.ladder_levels = 1;
    cfg.arms[0].strategy.quote_notional_usd = 200.0;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg
}

#[test]
fn track03_crossed_book_clear_preserves_prior_live_quote_for_delayed_print() {
    let cfg = p1_t3_cfg();
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Post quote at t0 (`active_at_ms = t0 + 200`), activate at `t0 + 200`.
    let _ = s
        .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
        .unwrap();
    let _ = s
        .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
        .unwrap();

    // Print received at `t0 + 250` while bid is active, then crossed book clears resting quotes at `t0 + 300`,
    // book recovers at `t0 + 305`, and delayed print dispatches at `t0 + 315`.
    let _ = s
        .on_target_bbo(1006, t0 + 300, t3_touch(100.25, 100.20, 5.0, t0 + 300), day)
        .unwrap();
    let _ = s
        .on_target_bbo(1006, t0 + 305, t3_touch(100.00, 100.20, 5.0, t0 + 305), day)
        .unwrap();

    let filled = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 315,
            price: 99.95,
            size: 1.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 250,
            utc_day: day,
        })
        .unwrap();
    assert!(
        filled,
        "crossed-book clear must retire live quote to [active_at_ms, t0+300) so delayed print still fills"
    );
    assert_eq!(s.report().fills, 1);
}

fn run_toxicity_timing_case(
    dispatch_after_cancel_lands: bool,
    print_after_cancel_sent: bool,
) -> (u64, u64) {
    let cfg = p1_t3_cfg();
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    let _ = s
        .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
        .unwrap();
    let _ = s
        .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
        .unwrap();
    let bid_cid = s.arms[0]
        .scratch_resting
        .iter()
        .find(|r| r.side == QuoteSide::Bid)
        .unwrap()
        .client_id
        .clone();

    // Cancel scheduled at `t0 + 300`, lands at `t0 + 500`.
    let cancel_sent = t0 + 300;
    assert!(
        s.arms[0]
            .pending_cancels
            .schedule(bid_cid, cancel_sent, 200)
    );

    let print_recv = if print_after_cancel_sent {
        cancel_sent + 50
    } else {
        cancel_sent - 50
    };
    let dispatch_t = if dispatch_after_cancel_lands {
        cancel_sent + 250
    } else {
        cancel_sent + 100
    };
    if dispatch_after_cancel_lands {
        let _ = s
            .on_target_bbo(
                1006,
                dispatch_t - 5,
                t3_touch(100.00, 100.20, 5.0, dispatch_t - 5),
                day,
            )
            .unwrap();
    }

    let filled = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: dispatch_t,
            price: 99.95,
            size: 1.0,
            is_buy_aggressor: false,
            recv_ms: print_recv,
            utc_day: day,
        })
        .unwrap();
    assert!(filled, "print at recv_ms={print_recv} should fill");
    let rep = s.report();
    (rep.fills, rep.cancel_in_flight_toxic_fills)
}

#[test]
fn track03_cancel_in_flight_toxicity_is_invariant_to_dispatch_order() {
    assert_eq!(run_toxicity_timing_case(false, false), (1, 0));
    assert_eq!(run_toxicity_timing_case(true, false), (1, 0));
    assert_eq!(run_toxicity_timing_case(false, true), (1, 1));
    assert_eq!(run_toxicity_timing_case(true, true), (1, 1));
}

fn setup_retired_and_active_bids(
    t0: u64,
    day: i32,
    retired_qty: f64,
    retired_queue_ahead: f64,
    active_qty: f64,
) -> Track03ShadowSession {
    let mut cfg = p1_t3_cfg();
    cfg.arms[0].maker_fee_bps = 0.0;
    cfg.arms[0].strategy.maker_fee_bps = 0.0;
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();
    let _ = s
        .on_target_bbo(
            1006,
            t0 + 160,
            t3_touch(100.00, 100.20, 20.0, t0 + 160),
            day,
        )
        .unwrap();

    s.arms[0].scratch_resting.clear();
    s.arms[0].retired_resting.clear();
    s.arms[0].scratch_resting.push(RestingQuote {
        client_id: "active_bid_0".to_string(),
        side: QuoteSide::Bid,
        price: 100.00,
        qty: active_qty,
        level_idx: 0,
        placed_at_ms: t0,
    });
    s.arms[0].resting_meta[0] = Track03OrderMeta {
        queue_ahead: 0.0,
        active_at_ms: t0 + 100,
        activated: true,
        reduce_only: false,
        base_qty: active_qty,
    };
    crate::strategy::track03_shield::push_retired_order(
        &mut s.arms[0].retired_resting,
        TRACK03_MAX_RETIRED,
        RestingQuote {
            client_id: "retired_bid_0".to_string(),
            side: QuoteSide::Bid,
            price: 100.00,
            qty: retired_qty,
            level_idx: 0,
            placed_at_ms: t0,
        },
        Track03OrderMeta {
            queue_ahead: retired_queue_ahead,
            active_at_ms: t0,
            activated: true,
            reduce_only: false,
            base_qty: retired_qty,
        },
        t0,
        None,
        t0 + 200,
    );
    s
}

#[test]
fn track03_queue_ahead_absorption_prevents_double_fill_with_retired_resting() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = setup_retired_and_active_bids(t0, day, 5.0, 7.0, 5.0);

    // Earlier retired order absorbs queue_ahead=7.0 + fill=3.0 = 10.0, exhausting rem_print -> active order untouched!
    let filled = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 165,
            price: 100.00,
            size: 10.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 150,
            utc_day: day,
        })
        .unwrap();
    assert!(filled);
    let rep = s.report();
    assert_eq!(rep.fills, 1);
    assert!(
        (rep.arms[0].position_qty - 3.0).abs() < 1e-9,
        "queue_ahead=7 + ord=5 against print=10 must fill strictly 3.0 (not 8.0): {}",
        rep.arms[0].position_qty
    );
    assert!((s.arms[0].retired_resting[0].order.qty - 2.0).abs() < 1e-9);
    assert!((s.arms[0].scratch_resting[0].qty - 5.0).abs() < 1e-9);
}

#[test]
fn track03_retired_resting_matches_before_active_scratch_resting_on_same_level() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = setup_retired_and_active_bids(t0, day, 3.0, 0.0, 5.0);

    let filled = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 165,
            price: 100.00,
            size: 4.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 150,
            utc_day: day,
        })
        .unwrap();
    assert!(filled);
    assert!(
        s.arms[0].retired_resting.is_empty(),
        "earlier retired 3.0 should fill first and pop"
    );
    assert!(
        (s.arms[0].scratch_resting[0].qty - 4.0).abs() < 1e-9,
        "newer active 5.0 should take remaining 1.0"
    );
}
