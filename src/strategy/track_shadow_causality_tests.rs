use super::tests::{ll_touch, step_t1, t1_cfg, t3_cfg, t3_touch};
use super::*;

#[test]
fn track01_l1_depth_cap_fee_and_drawdown_lifecycle() {
    let mut s = Track01ShadowSession::new(t1_cfg(), utc_day_from_ms(1_000)).unwrap();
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
    // Signal tick (`taker_delay_ms = 200`): position MUST still be flat before arrival.
    let act = step_t1(
        &mut s,
        1002,
        t,
        (ll_touch(100.09, 100.11, t), ll_touch(99.99, 100.01, t)),
        (10.0, 4.0),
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
    assert_eq!(s.report().arms[0].open_notional_usd, 0.0);

    // Arrival tick at t + 200: fills on arrival book capped by arrival L1 depth ($200.02).
    let arr_t = t + 200;
    let _ = step_t1(
        &mut s,
        1002,
        arr_t,
        (
            ll_touch(100.09, 100.11, arr_t),
            ll_touch(99.99, 100.01, arr_t),
        ),
        (10.0, 4.0),
        utc_day_from_ms(arr_t),
    )
    .unwrap();
    let r1 = s.report();
    assert!((r1.arms[0].open_notional_usd - 200.02).abs() < 1e-6);
    assert!((r1.total_fees_usd - 200.02 * 2e-4).abs() < 1e-9);

    // Target catches up (+10 bp) -> Exit signal after delay + hold (1200 ms), settled at +200 ms arrival.
    let exit_t = t + 1_200;
    let act = step_t1(
        &mut s,
        1002,
        exit_t,
        (
            ll_touch(100.09, 100.11, exit_t),
            ll_touch(100.09, 100.11, exit_t),
        ),
        (10.0, 10.0),
        utc_day_from_ms(exit_t),
    )
    .unwrap();
    assert_eq!(
        act,
        Some(LeadLagAction::Exit {
            side: LeadLagSide::Long
        })
    );
    assert_eq!(s.report().trades, 0);

    let exit_arr = exit_t + 200;
    let _ = step_t1(
        &mut s,
        1002,
        exit_arr,
        (
            ll_touch(100.09, 100.11, exit_arr),
            ll_touch(100.09, 100.11, exit_arr),
        ),
        (10.0, 10.0),
        utc_day_from_ms(exit_arr),
    )
    .unwrap();
    let r2 = s.report();
    assert_eq!(r2.trades, 1);
    assert_eq!(r2.wins, 1);
    assert!(r2.realized_pnl_usd > 0.0);
    assert!(r2.arms[0].open_side.is_none());
}

#[test]
fn track01_daily_loss_scales_and_halts_new_entries_while_allowing_exits() {
    let mut cfg = t1_cfg();
    cfg.capital_usd = 1_000.0;
    cfg.daily_loss_limit_pct = 0.02; // $20 budget
    cfg.arms[0].clip_usd = 500.0;
    cfg.arms[0].taker_fee_bps = 0.0;
    let mut s = Track01ShadowSession::new(cfg, utc_day_from_ms(1_000)).unwrap();

    let mut t = 1_000_u64;
    for _ in 0..15 {
        let _ = step_t1(
            &mut s,
            1002,
            t,
            (ll_touch(99.99, 100.01, t), ll_touch(99.99, 100.01, t)),
            (100.0, 100.0),
            utc_day_from_ms(t),
        )
        .unwrap();
        t += 100;
    }
    let act = step_t1(
        &mut s,
        1002,
        t,
        (ll_touch(100.09, 100.11, t), ll_touch(99.99, 100.01, t)),
        (100.0, 100.0),
        utc_day_from_ms(t),
    )
    .unwrap();
    assert!(matches!(act, Some(LeadLagAction::Enter { .. })));
    let arr_t = t + 200;
    let _ = step_t1(
        &mut s,
        1002,
        arr_t,
        (
            ll_touch(100.09, 100.11, arr_t),
            ll_touch(99.99, 100.01, arr_t),
        ),
        (100.0, 100.0),
        utc_day_from_ms(arr_t),
    )
    .unwrap();

    // Target drops 5% while position is open -> MTM loss ~$25 > $20 daily limit -> halts!
    let mid_t = t + 500;
    let _ = step_t1(
        &mut s,
        1002,
        mid_t,
        (ll_touch(95.0, 95.02, mid_t), ll_touch(94.99, 95.01, mid_t)),
        (100.0, 100.0),
        utc_day_from_ms(mid_t),
    )
    .unwrap();
    assert!(s.is_halted());

    // At exit_due_ms, exit signal schedules exit and settles at +200 ms even while halted!
    let exit_t = t + 1_200;
    let act = step_t1(
        &mut s,
        1002,
        exit_t,
        (
            ll_touch(95.0, 95.02, exit_t),
            ll_touch(94.99, 95.01, exit_t),
        ),
        (100.0, 100.0),
        utc_day_from_ms(exit_t),
    )
    .unwrap();
    assert_eq!(
        act,
        Some(LeadLagAction::Exit {
            side: LeadLagSide::Long
        })
    );
    let exit_arr = exit_t + 200;
    let _ = step_t1(
        &mut s,
        1002,
        exit_arr,
        (
            ll_touch(95.0, 95.02, exit_arr),
            ll_touch(94.99, 95.01, exit_arr),
        ),
        (100.0, 100.0),
        utc_day_from_ms(exit_arr),
    )
    .unwrap();
    assert_eq!(s.report().trades, 1);

    // Subsequent signal while halted must NOT open a new position.
    let mut t2 = exit_arr + 50_000;
    for _ in 0..15 {
        let _ = step_t1(
            &mut s,
            1002,
            t2,
            (ll_touch(99.99, 100.01, t2), ll_touch(99.99, 100.01, t2)),
            (100.0, 100.0),
            utc_day_from_ms(t2),
        )
        .unwrap();
        t2 += 100;
    }
    let act = step_t1(
        &mut s,
        1002,
        t2,
        (ll_touch(100.09, 100.11, t2), ll_touch(99.99, 100.01, t2)),
        (100.0, 100.0),
        utc_day_from_ms(t2),
    )
    .unwrap();
    assert_eq!(act, Some(LeadLagAction::Idle));
    assert_eq!(s.report().trades, 1);
    assert!(s.report().skips >= 1);
}

#[test]
fn track01_taker_delay_zero_position_before_arrival_and_arrival_book_for_entry_and_exit() {
    let mut cfg = t1_cfg();
    cfg.arms[0].taker_fee_bps = 0.0;
    cfg.arms[0].strategy.taker_delay_ms = 330;
    cfg.arms[0].strategy.hold_ms = 1_000;
    let mut s = Track01ShadowSession::new(cfg, utc_day_from_ms(1_000)).unwrap();

    // Two-event synthetic tape ending at signal time -> zero position & zero fees.
    let mut t = 1_000_u64;
    for _ in 0..10 {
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
    let act = step_t1(
        &mut s,
        1002,
        t,
        (ll_touch(100.19, 100.21, t), ll_touch(99.99, 100.01, t)),
        (10.0, 10.0),
        utc_day_from_ms(t),
    )
    .unwrap();
    assert!(matches!(act, Some(LeadLagAction::Enter { .. })));
    let r_sig = s.report();
    assert!(r_sig.arms[0].open_side.is_none());
    assert_eq!(r_sig.arms[0].open_notional_usd, 0.0);
    assert_eq!(r_sig.trades, 0);
    assert_eq!(r_sig.total_fees_usd, 0.0);

    // Arrival at t + 330: target ask moved to 100.05 with smaller depth (2.0 * 100.05 -> 50% = $100.05).
    let arr = t + 330;
    let _ = step_t1(
        &mut s,
        1002,
        arr,
        (ll_touch(100.19, 100.21, arr), ll_touch(100.03, 100.05, arr)),
        (2.0, 2.0),
        utc_day_from_ms(arr),
    )
    .unwrap();
    let r_arr = s.report();
    assert!((r_arr.arms[0].open_notional_usd - 100.05).abs() < 1e-6);

    // Exit signal fires at arr + 1000: position still open before exit arrival.
    let exit_sig = arr + 1_000;
    let act_ex = step_t1(
        &mut s,
        1002,
        exit_sig,
        (
            ll_touch(100.19, 100.21, exit_sig),
            ll_touch(100.15, 100.17, exit_sig),
        ),
        (5.0, 5.0),
        utc_day_from_ms(exit_sig),
    )
    .unwrap();
    assert_eq!(
        act_ex,
        Some(LeadLagAction::Exit {
            side: LeadLagSide::Long
        })
    );
    assert_eq!(s.report().trades, 0);

    // Exit arrives at exit_sig + 330 on worse bid 100.08 -> PnL = (100.08 - 100.05) * qty.
    let exit_arr = exit_sig + 330;
    let _ = step_t1(
        &mut s,
        1002,
        exit_arr,
        (
            ll_touch(100.19, 100.21, exit_arr),
            ll_touch(100.08, 100.10, exit_arr),
        ),
        (5.0, 5.0),
        utc_day_from_ms(exit_arr),
    )
    .unwrap();
    let r_done = s.report();
    assert_eq!(r_done.trades, 1);
    assert!(r_done.arms[0].open_side.is_none());
    let expected_pnl = (100.08 - 100.05) * (100.05 / 100.05);
    assert!((r_done.realized_pnl_usd - expected_pnl).abs() < 1e-9);
}

#[test]
fn track01_peer_residual_matches_by_symbol_id_when_stale_peer_removed_or_reordered() {
    use crate::strategy::quant_alpha_v2::{
        QuantAlphaV2Block, QuantAlphaV2Config, QuantAlphaV2Gate, SectorPeerSample,
        SectorResidualConfig,
    };

    let qa_cfg = QuantAlphaV2Config {
        sector_residual: Some(SectorResidualConfig::default()),
        min_sector_residual_bps: Some(15.0),
        ..QuantAlphaV2Config::default()
    };
    let mut gate = QuantAlphaV2Gate::new(qa_cfg);
    // Stale peer (sid=1) dropped; remaining slice [sid=3 (+40bp), sid=2 (0bp), sid=4 (0bp)] -> mean=13.33bp.
    // sid=2 residual=-13.33bp (<15 -> blocked), sid=3 residual=+26.67bp (>=15 -> allowed).
    let reordered = vec![
        (
            3_u16,
            SectorPeerSample {
                asset_value: 40.0,
                sector_value: 0.0,
                beta: 1.0,
            },
        ),
        (
            2_u16,
            SectorPeerSample {
                asset_value: 0.0,
                sector_value: 0.0,
                beta: 1.0,
            },
        ),
        (
            4_u16,
            SectorPeerSample {
                asset_value: 0.0,
                sector_value: 0.0,
                beta: 1.0,
            },
        ),
    ];
    assert_eq!(
        gate.evaluate_entry_by_symbol(Some(&reordered), 2),
        Some(QuantAlphaV2Block::SectorResidual)
    );
    assert_eq!(gate.evaluate_entry_by_symbol(Some(&reordered), 3), None);

    // End-to-end 4-arm Track01ShadowSession where arm A (1001) goes stale while B (1002) enters:
    // B has 0 residual (must block), C (1003) has huge residual (would wrongly allow B if B indexed C).
    let base_arm = t1_cfg().arms.into_iter().next().unwrap();
    let mut cfg = t1_cfg();
    cfg.allowlisted_symbols = vec!["A".into(), "B".into(), "C".into(), "D".into()];
    cfg.quant_alpha = Some(QuantAlphaV2Config {
        sector_residual: Some(SectorResidualConfig::default()),
        min_sector_residual_bps: Some(15.0),
        ..QuantAlphaV2Config::default()
    });
    cfg.arms = [(1001, "A"), (1002, "B"), (1003, "C"), (1004, "D")]
        .into_iter()
        .map(|(sid, sym)| {
            let mut a = base_arm.clone();
            a.symbol_id = sid;
            a.symbol = sym.to_string();
            a.strategy.taker_delay_ms = 0;
            a
        })
        .collect();
    let mut s = Track01ShadowSession::new(cfg, utc_day_from_ms(1_000)).unwrap();
    let mut t = 1_000_u64;
    for _ in 0..10 {
        for sid in [1001, 1002, 1003, 1004] {
            let _ = step_t1(
                &mut s,
                sid,
                t,
                (ll_touch(99.99, 100.01, t), ll_touch(99.99, 100.01, t)),
                (10.0, 10.0),
                utc_day_from_ms(t),
            )
            .unwrap();
        }
        t += 100;
    }
    // Let A (1001) go stale beyond max_ref_age_ms (5000ms), update B/C/D at t_obs:
    // B unchanged (~0bp residual), C +40bp (triggering SectorResidual vs B), D unchanged.
    let t_obs = t + 6_000;
    let _ = step_t1(
        &mut s,
        1003,
        t_obs,
        (
            ll_touch(100.40, 100.42, t_obs),
            ll_touch(100.40, 100.42, t_obs),
        ),
        (10.0, 10.0),
        utc_day_from_ms(t_obs),
    )
    .unwrap();
    let _ = step_t1(
        &mut s,
        1004,
        t_obs,
        (
            ll_touch(99.99, 100.01, t_obs),
            ll_touch(99.99, 100.01, t_obs),
        ),
        (10.0, 10.0),
        utc_day_from_ms(t_obs),
    )
    .unwrap();
    // B (1002): ref jumps +10bp to trigger Long signal while B's tgt_mid stayed at 100.00 (0 residual vs sector mean!).
    let act_b = step_t1(
        &mut s,
        1002,
        t_obs,
        (
            ll_touch(100.09, 100.11, t_obs),
            ll_touch(99.99, 100.01, t_obs),
        ),
        (10.0, 10.0),
        utc_day_from_ms(t_obs),
    )
    .unwrap();
    assert_eq!(act_b, Some(LeadLagAction::Idle));
    assert_eq!(s.report().arms[1].open_notional_usd, 0.0);
    assert!(s.report().arms[1].blocks >= 1);
}

#[test]
fn track03_stale_print_before_activation_never_fills_or_consumes_queue_and_late_cancel_print_matches()
 {
    let mut cfg = t3_cfg();
    cfg.arms[0].strategy.submit_rtt_ms = 200.0;
    cfg.arms[0].cancel_delay_ms = 200;
    cfg.arms[0].queue_ahead_fraction = 1.0;
    cfg.arms[0].strategy.ladder_levels = 1;
    cfg.arms[0].strategy.quote_notional_usd = 200.0;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mk_print = |now_ms: u64, recv_ms: u64, px: f64, sz: f64| Track03TradePrintInput {
        symbol_id: 1006,
        now_ms,
        price: px,
        size: sz,
        is_buy_aggressor: false,
        recv_ms,
        utc_day: day,
    };

    // 1. Place resting bid at t0 (active_at_ms = t0 + 200), activate it at t0 + 200,
    // then deliver a delayed stale print (recv_ms = t0 - 10) at now_ms = t0 + 230.
    // Must NEVER consume queue_ahead or fill!
    let mut s_stale = Track03ShadowSession::new(cfg.clone(), day).unwrap();
    let _ = s_stale
        .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
        .unwrap();
    let _ = s_stale
        .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
        .unwrap();
    let bid_pos = s_stale.arms[0]
        .scratch_resting
        .iter()
        .position(|r| r.side == QuoteSide::Bid)
        .unwrap();
    assert!(s_stale.arms[0].resting_meta[bid_pos].activated);
    let q_before = s_stale.arms[0].resting_meta[bid_pos].queue_ahead;
    assert!(
        !s_stale
            .on_trade_print(mk_print(t0 + 230, t0 - 10, 99.95, 20.0))
            .unwrap()
    );
    assert_eq!(s_stale.report().fills, 0);
    assert!(
        (s_stale.arms[0].resting_meta[bid_pos].queue_ahead - q_before).abs() < 1e-12,
        "pre-activation print must not consume queue_ahead"
    );

    // Exact millisecond boundary: recv_ms = active_at_ms - 1 must NOT fill; recv_ms = active_at_ms MAY fill!
    let active_at = s_stale.arms[0].resting_meta[bid_pos].active_at_ms;
    assert!(
        !s_stale
            .on_trade_print(mk_print(t0 + 231, active_at - 1, 99.95, 20.0))
            .unwrap()
    );
    assert_eq!(s_stale.report().fills, 0);
    assert!(
        s_stale
            .on_trade_print(mk_print(t0 + 232, active_at, 99.95, 20.0))
            .unwrap()
    );
    assert_eq!(s_stale.report().fills, 1);

    // 2. Genuine cancel-in-flight toxic fill: quote active at t0 + 200, cancel sent at t0 + 300 (ack at t0 + 500);
    // delayed print observed at recv_ms = t0 + 400 (< ack) arriving at now_ms = t0 + 510 MUST match as toxic fill,
    // whereas a print at recv_ms = t0 + 500 (>= ack) must find cancel already acked and NOT fill!
    let mut s_late = Track03ShadowSession::new(cfg.clone(), day).unwrap();
    let _ = s_late
        .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
        .unwrap();
    let _ = s_late
        .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
        .unwrap();
    let pos_bid = s_late.arms[0]
        .scratch_resting
        .iter()
        .position(|r| r.side == QuoteSide::Bid)
        .unwrap();
    let cid = s_late.arms[0].scratch_resting[pos_bid].client_id.clone();
    s_late.arms[0]
        .pending_cancels
        .schedule(cid.clone(), t0 + 300, 200);
    assert!(
        s_late
            .on_trade_print(mk_print(t0 + 510, t0 + 400, 99.95, 20.0))
            .unwrap()
    );
    assert!(s_late.report().cancel_in_flight_toxic_fills >= 1);
    assert!(!s_late.arms[0].pending_cancels.is_pending(&cid));

    let mut s_after = Track03ShadowSession::new(cfg, day).unwrap();
    let _ = s_after
        .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
        .unwrap();
    let _ = s_after
        .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
        .unwrap();
    let pos_after = s_after.arms[0]
        .scratch_resting
        .iter()
        .position(|r| r.side == QuoteSide::Bid)
        .unwrap();
    let cid_after = s_after.arms[0].scratch_resting[pos_after].client_id.clone();
    s_after.arms[0]
        .pending_cancels
        .schedule(cid_after, t0 + 300, 200);
    assert!(
        !s_after
            .on_trade_print(mk_print(t0 + 510, t0 + 500, 99.95, 20.0))
            .unwrap()
    );
    assert_eq!(s_after.report().fills, 0);
}

#[test]
fn track01_exit_l1_depth_cap_cross_arm_halt_and_pending_reporting() {
    let warm = |sess: &mut Track01ShadowSession, sids: &[u16], start: u64| -> u64 {
        let mut t = start;
        for _ in 0..15 {
            for &sid in sids {
                let p = (ll_touch(99.99, 100.01, t), ll_touch(99.99, 100.01, t));
                let _ = step_t1(sess, sid, t, p, (100.0, 100.0), utc_day_from_ms(t)).unwrap();
            }
            t += 100;
        }
        t
    };
    let step_pair = |sess: &mut Track01ShadowSession,
                     sid: u16,
                     ts: u64,
                     r: (f64, f64),
                     g: (f64, f64),
                     sz: (f64, f64)| {
        let pair = (ll_touch(r.0, r.1, ts), ll_touch(g.0, g.1, ts));
        step_t1(sess, sid, ts, pair, sz, utc_day_from_ms(ts)).unwrap()
    };

    // 1. Thin exit L1 depth caps fill to `max_l1_depth_fraction * exit_l1_usd` and retains remainder.
    let mut cfg = t1_cfg();
    cfg.arms[0].clip_usd = 125.0;
    cfg.arms[0].taker_fee_bps = 0.0;
    let mut s_thin = Track01ShadowSession::new(cfg, utc_day_from_ms(1_000)).unwrap();
    let t = warm(&mut s_thin, &[1002], 1_000);
    let _ = step_pair(
        &mut s_thin,
        1002,
        t,
        (100.09, 100.11),
        (99.99, 100.01),
        (10.0, 10.0),
    );
    let _ = step_pair(
        &mut s_thin,
        1002,
        t + 200,
        (100.09, 100.11),
        (99.99, 100.01),
        (10.0, 10.0),
    );
    assert!((s_thin.report().arms[0].open_notional_usd - 125.0).abs() < 1e-6);

    let exit_t = t + 1_200;
    let act_exit = step_pair(
        &mut s_thin,
        1002,
        exit_t,
        (100.09, 100.11),
        (100.09, 100.11),
        (1e-7, 10.0),
    );
    assert_eq!(
        act_exit,
        Some(LeadLagAction::Exit {
            side: LeadLagSide::Long
        })
    );
    assert!((s_thin.report().pending_exit_notional_usd - 125.0).abs() < 1e-6);
    let _ = step_pair(
        &mut s_thin,
        1002,
        exit_t + 200,
        (100.09, 100.11),
        (100.09, 100.11),
        (1e-7, 10.0),
    );
    let rep_thin = s_thin.report();
    assert!(
        rep_thin.arms[0].open_notional_usd > 124.99,
        "thin L1 cap: {rep_thin:?}"
    );
    assert!(!rep_thin.terminal_drain_verified);
    assert!(rep_thin.traded_notional_usd < 125.01);

    let _ = step_pair(
        &mut s_thin,
        1002,
        exit_t + 300,
        (100.09, 100.11),
        (100.09, 100.11),
        (10.0, 10.0),
    );
    let _ = step_pair(
        &mut s_thin,
        1002,
        exit_t + 500,
        (100.09, 100.11),
        (100.09, 100.11),
        (10.0, 10.0),
    );
    let rep_drained = s_thin.report();
    assert!(rep_drained.arms[0].open_side.is_none());
    assert!(rep_drained.terminal_drain_verified);

    // 2. Cross-arm daily loss halt must NOT erase an already-admitted in-flight entry on another arm.
    let mut cfg2 = t1_cfg();
    cfg2.capital_usd = 1_000.0;
    cfg2.daily_loss_limit_pct = 0.02;
    cfg2.allowlisted_symbols = vec!["SOL".to_string(), "ETH".to_string()];
    cfg2.arms = vec![
        Track01ArmShadowConfig {
            symbol: "SOL".into(),
            symbol_id: 1003,
            clip_usd: 250.0,
            taker_fee_bps: 0.0,
            ..cfg2.arms[0].clone()
        },
        Track01ArmShadowConfig {
            symbol: "ETH".into(),
            symbol_id: 1002,
            clip_usd: 500.0,
            taker_fee_bps: 0.0,
            ..cfg2.arms[0].clone()
        },
    ];
    let mut s_halt = Track01ShadowSession::new(cfg2, utc_day_from_ms(1_000)).unwrap();
    let t2 = warm(&mut s_halt, &[1003, 1002], 1_000);
    let _ = step_pair(
        &mut s_halt,
        1002,
        t2,
        (100.09, 100.11),
        (99.99, 100.01),
        (100.0, 100.0),
    );
    let _ = step_pair(
        &mut s_halt,
        1002,
        t2 + 200,
        (100.09, 100.11),
        (99.99, 100.01),
        (100.0, 100.0),
    );
    let sol_sig = t2 + 300;
    let sol_act = step_pair(
        &mut s_halt,
        1003,
        sol_sig,
        (100.09, 100.11),
        (99.99, 100.01),
        (100.0, 100.0),
    );
    assert!(matches!(sol_act, Some(LeadLagAction::Enter { .. })));
    let pending_rep = s_halt.report();
    assert!((pending_rep.pending_entry_notional_usd - 250.0).abs() < 1e-6);
    assert!((pending_rep.arms[0].pending_entry_notional_usd - 250.0).abs() < 1e-6);

    let _ = step_pair(
        &mut s_halt,
        1002,
        sol_sig + 100,
        (95.0, 95.02),
        (94.99, 95.01),
        (100.0, 100.0),
    );
    assert!(s_halt.is_halted());
    let _ = step_pair(
        &mut s_halt,
        1003,
        sol_sig + 200,
        (100.09, 100.11),
        (99.99, 100.01),
        (100.0, 100.0),
    );
    let after_sol = s_halt.report();
    assert!(
        (after_sol.arms[0].open_notional_usd - 250.0).abs() < 1e-6,
        "in-flight entry lost: {after_sol:?}"
    );
    assert_eq!(after_sol.arms[0].pending_entry_notional_usd, 0.0);
}

#[test]
fn track03_late_print_matches_retired_order_across_intervening_bbo_callbacks() {
    let mut cfg = t3_cfg();
    cfg.arms[0].strategy.submit_rtt_ms = 200.0;
    cfg.arms[0].cancel_delay_ms = 200;
    cfg.arms[0].queue_ahead_fraction = 1.0;
    cfg.arms[0].strategy.ladder_levels = 1;
    cfg.arms[0].strategy.quote_notional_usd = 200.0;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mk_print = |now_ms: u64, recv_ms: u64, price: f64, size: f64| Track03TradePrintInput {
        symbol_id: 1006,
        now_ms,
        price,
        size,
        is_buy_aggressor: false,
        recv_ms,
        utc_day: day,
    };

    let mut reports = Vec::new();
    for with_intervening_bbo in [false, true] {
        let mut s = Track03ShadowSession::new(cfg.clone(), day).unwrap();
        let _ = s
            .on_target_bbo(1006, t0, t3_touch(100.00, 100.20, 5.0, t0), day)
            .unwrap();
        let _ = s
            .on_target_bbo(1006, t0 + 200, t3_touch(100.00, 100.20, 5.0, t0 + 200), day)
            .unwrap();
        let pos_bid = s.arms[0]
            .scratch_resting
            .iter()
            .position(|r| r.side == QuoteSide::Bid)
            .unwrap();
        let cid = s.arms[0].scratch_resting[pos_bid].client_id.clone();
        assert!(s.arms[0].pending_cancels.schedule(cid, t0 + 300, 200));
        if with_intervening_bbo {
            let _ = s
                .on_target_bbo(1006, t0 + 505, t3_touch(100.00, 100.20, 5.0, t0 + 505), day)
                .unwrap();
        }
        assert!(
            s.on_trade_print(mk_print(t0 + 510, t0 + 400, 99.95, 20.0))
                .unwrap()
        );
        assert!(
            !s.on_trade_print(mk_print(t0 + 515, t0 + 500, 99.95, 20.0))
                .unwrap()
        );
        reports.push(s.report());
    }
    assert_eq!(reports[0].fills, 1);
    assert_eq!(reports[1].fills, reports[0].fills);
    assert_eq!(reports[0].cancel_in_flight_toxic_fills, 1);
    assert_eq!(
        reports[1].cancel_in_flight_toxic_fills,
        reports[0].cancel_in_flight_toxic_fills
    );
    assert!((reports[1].realized_pnl_usd - reports[0].realized_pnl_usd).abs() < 1e-12);
}
