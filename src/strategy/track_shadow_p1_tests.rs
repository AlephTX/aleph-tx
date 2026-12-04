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
