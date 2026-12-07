use super::tests::{
    ll_touch, mk_touch, step_t1, t1_cfg, t2_cfg, t3_cfg, t3_touch, warm_track02_session,
};
use super::*;

fn t3_print(
    now_ms: u64,
    price: f64,
    size: f64,
    is_buy_aggressor: bool,
    recv_ms: u64,
    utc_day: i32,
) -> Track03TradePrintInput {
    Track03TradePrintInput {
        symbol_id: 1006,
        now_ms,
        price,
        size,
        is_buy_aggressor,
        recv_ms,
        utc_day,
    }
}

fn t3_p0_cfg() -> Track03ShadowConfig {
    let mut cfg = t3_cfg();
    cfg.arms[0].ioc_exit_delay_ms = 330;
    cfg.arms[0].max_l1_depth_fraction = 1.0;
    cfg.arms[0].strategy.quote_notional_usd = 200.0;
    cfg.arms[0].strategy.max_position_notional_usd = 400.0;
    cfg.arms[0].strategy.as_inventory_skew_gamma = 0.0;
    cfg.arms[0].strategy.vol_spread_mult = 0.0;
    cfg.arms[0].strategy.directional_markout_skew_mult = 0.0;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg.arms[0].strategy.max_inventory_hold_ms = 5_000;
    cfg.arms[0].strategy.max_book_age_ms = 5_000;
    cfg
}

#[test]
fn track03_p0_stale_gap_recovery_requeues_330ms_without_zero_ms_fill() {
    let cfg = t3_p0_cfg();
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Enter long 2.0 shares @ 99.98.
    let _ = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert!(
        s.on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );

    // Fresh touch at t0 + 4_900 stays fresh at t0 + 5_100 (age 200ms <= 5_000ms),
    // scheduling ReduceOnlyIoc for (t0 + 5_100) + 330 = t0 + 5_430.
    let t_book = t0 + 4_900;
    let _ = s
        .on_target_bbo(1006, t_book, t3_touch(100.00, 100.04, 10.0, t_book), day)
        .unwrap()
        .unwrap();
    let t_sched = t0 + 5_100;
    let out_sched = s
        .on_target_bbo(1006, t_sched, t3_touch(100.00, 100.04, 10.0, t_sched), day)
        .unwrap()
        .unwrap();
    assert!(!out_sched.taker_exited);

    // Silent gap of 5_500ms (> max_book_age_ms=5_000): at t_recover = t_sched + 5_500,
    // a brand-new fresh touch arrives, AFTER exec_at_ms = t_sched + 330 has passed.
    // Pre-install freshness sees prev_touch was stale -> increments stale_exit_blocks = 1,
    // re-queues for t_recover + 330, and MUST NOT fill at 0ms on t_recover!
    let t_recover = t_sched + 5_500;
    let out_recover = s
        .on_target_bbo(
            1006,
            t_recover,
            t3_touch(100.00, 100.04, 10.0, t_recover),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(!out_recover.taker_exited);
    let rep_rec = s.report();
    assert_eq!(rep_rec.stale_exit_blocks, 1);
    assert_eq!(rep_rec.arms[0].stale_exit_blocks, 1);
    assert_eq!(rep_rec.taker_exits, 0);
    assert!((rep_rec.arms[0].position_qty - 2.0).abs() < 1e-9);

    // At t_recover + 200 (< 330ms): still waiting.
    let out_mid = s
        .on_target_bbo(
            1006,
            t_recover + 200,
            t3_touch(100.00, 100.04, 10.0, t_recover + 200),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(!out_mid.taker_exited);

    // At t_recover + 330: fills cleanly on the prior fresh touch!
    let out_fill = s
        .on_target_bbo(
            1006,
            t_recover + 330,
            t3_touch(100.00, 100.04, 10.0, t_recover + 330),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(out_fill.taker_exited);
    let rep_done = s.report();
    assert_eq!(rep_done.stale_exit_blocks, 1);
    assert_eq!(rep_done.taker_exits, 1);
    assert!(rep_done.arms[0].position_qty.abs() < 1e-9);
}

#[test]
fn track03_p0_two_iocs_on_same_touch_conserve_single_use_l1_depth() {
    let mut cfg = t3_p0_cfg();
    cfg.arms[0].max_l1_depth_fraction = 0.50;
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Enter long 2.0 shares @ 99.98.
    let _ = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert!(
        s.on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );
    assert!((s.report().arms[0].position_qty - 2.0).abs() < 1e-9);

    // Install a touch with bid_sz = 3.0 -> 0.50 * 3.0 = 1.50 total L1 IOC budget for this touch.
    let touch_shared = t3_touch(100.00, 100.04, 3.0, t0 + 200);
    let _ = s.on_target_bbo(1006, t0 + 200, touch_shared, day).unwrap();
    assert!((s.arms[0].rem_bid_sz - 1.5).abs() < 1e-12);

    // IOC #1 asks for 1.0 share -> fills 1.0 share, leaving 0.50 share on this same touch!
    assert!(s.arms[0].execute_ioc_exit(t0 + 250, QuoteSide::Ask, 99.90, 1.0, touch_shared));
    assert!((s.arms[0].rem_bid_sz - 0.5).abs() < 1e-12);
    assert!((s.arms[0].pos_qty - 1.0).abs() < 1e-9);

    // IOC #2 on the SAME touch asks for 1.0 share -> MUST only fill 0.50 share (NOT 1.0!),
    // exhausting rem_bid_sz to 0.0 and incrementing depth_clipped_exits!
    assert!(s.arms[0].execute_ioc_exit(t0 + 260, QuoteSide::Ask, 99.90, 1.0, touch_shared));
    assert!(s.arms[0].rem_bid_sz.abs() < 1e-12);
    assert!((s.arms[0].pos_qty - 0.5).abs() < 1e-9);
    assert_eq!(s.report().depth_clipped_exits, 1);

    // IOC #3 on the SAME touch fills 0.0 shares and clips again.
    assert!(!s.arms[0].execute_ioc_exit(t0 + 270, QuoteSide::Ask, 99.90, 0.5, touch_shared));
    assert_eq!(s.report().depth_clipped_exits, 2);

    // Only a subsequent fresh on_target_bbo replenishes the depth budget.
    let _ = s
        .on_target_bbo(1006, t0 + 300, t3_touch(100.00, 100.04, 4.0, t0 + 300), day)
        .unwrap();
    assert!((s.arms[0].rem_bid_sz - 2.0).abs() < 1e-12);
}

#[test]
fn track03_p0_partial_exit_preserves_true_residual_and_mtm() {
    let mut cfg = t3_p0_cfg();
    cfg.arms[0].max_l1_depth_fraction = 0.50;
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    let _ = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert!(
        s.on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );

    // Timeout at t1 = t0 + 5_200 on thin touch (bid_sz=1.0 -> 0.50 max).
    let t1 = t0 + 5_200;
    let _ = s
        .on_target_bbo(1006, t1, t3_touch(100.08, 100.12, 1.0, t1), day)
        .unwrap()
        .unwrap();
    let t_exec = t1 + 350;
    let out = s
        .on_target_bbo(1006, t_exec, t3_touch(100.08, 100.12, 1.0, t_exec), day)
        .unwrap()
        .unwrap();
    assert!(out.taker_exited);

    let rep = s.report();
    // Closed 0.5 share (99.98 -> 100.08 = +$0.05 realized), remaining 1.5 shares marked at mid 100.10.
    assert!((rep.arms[0].position_qty - 1.5).abs() < 1e-9);
    assert!((rep.realized_pnl_usd - 0.05).abs() < 1e-6);
    assert!((rep.unrealized_pnl_usd - 1.5 * (100.10 - 99.98)).abs() < 1e-6);
    assert!((rep.terminal_residual_notional_usd - 1.5 * 100.10).abs() < 1e-6);
    assert_eq!(rep.depth_clipped_exits, 1);
}

#[test]
fn track03_p0_declared_end_ms_ignores_late_ref_bbo_and_print_ticks() {
    let t0 = 1_795_564_800_000_u64;
    let end_ms = t0 + 3_000;
    let day = utc_day_from_ms(t0);

    let mut cfg_base = t3_p0_cfg();
    cfg_base.declared_end_ms = Some(end_ms);
    let mut s_base = Track03ShadowSession::new(cfg_base.clone(), day).unwrap();
    let mut s_late = Track03ShadowSession::new(cfg_base, day).unwrap();

    for sess in [&mut s_base, &mut s_late] {
        assert!(sess.on_reference_touch(1006, 7, t0, t3_touch(99.99, 100.01, 10.0, t0)));
        let _ = sess
            .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 10.0, t0), day)
            .unwrap()
            .unwrap();
        assert!(
            sess.on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
                .unwrap()
        );
        let _ = sess
            .on_target_bbo(1006, end_ms, t3_touch(100.04, 100.08, 10.0, end_ms), day)
            .unwrap()
            .unwrap();
    }

    // Feed late ref, late BBO, and late trade print strictly after declared_end_ms.
    assert!(!s_late.on_reference_touch(
        1006,
        7,
        end_ms + 500,
        t3_touch(105.00, 105.04, 10.0, end_ms + 500)
    ));
    assert!(
        s_late
            .on_target_bbo(
                1006,
                end_ms + 1_000,
                t3_touch(105.00, 105.04, 10.0, end_ms + 1_000),
                day
            )
            .unwrap()
            .is_none()
    );
    assert!(
        !s_late
            .on_trade_print(t3_print(
                end_ms + 1_500,
                105.10,
                20.0,
                true,
                end_ms + 1_500,
                day
            ))
            .unwrap()
    );

    let r_base = s_base.report();
    let r_late = s_late.report();
    assert_eq!(r_base.fills, r_late.fills);
    assert_eq!(
        r_base.arms[0].total_book_ticks,
        r_late.arms[0].total_book_ticks
    );
    assert!((r_base.realized_pnl_usd - r_late.realized_pnl_usd).abs() < 1e-12);
    assert!((r_base.unrealized_pnl_usd - r_late.unrealized_pnl_usd).abs() < 1e-12);
    assert!(
        (r_base.terminal_residual_notional_usd - r_late.terminal_residual_notional_usd).abs()
            < 1e-12
    );
}

#[test]
fn track03_p0_terminal_drain_ms_cancels_openings_and_flattens_after_delay() {
    let t0 = 1_795_564_800_000_u64;
    let end_ms = t0 + 4_000;
    let day = utc_day_from_ms(t0);

    let mut cfg = t3_p0_cfg();
    cfg.arms[0].strategy.max_inventory_hold_ms = 60_000; // long hold so ONLY terminal drain triggers
    cfg.declared_end_ms = Some(end_ms);
    cfg.terminal_drain_ms = Some(1_000); // drain starts at t0 + 3_000
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    let _ = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert!(
        s.on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );

    // Before terminal drain (t0 + 2_000): both opening bid & reducing ask stay resting.
    let out_pre = s
        .on_target_bbo(
            1006,
            t0 + 2_000,
            t3_touch(99.98, 100.02, 20.0, t0 + 2_000),
            day,
        )
        .unwrap()
        .unwrap();
    assert_eq!(out_pre.resting_orders, 2);
    assert!(!out_pre.taker_exited);

    // At terminal drain start (t0 + 3_000): opening bid cancelled (only reducing ask stays),
    // and IOC flatten is scheduled for t0 + 3_330 (NOT filled at 0ms).
    let out_drain = s
        .on_target_bbo(
            1006,
            t0 + 3_000,
            t3_touch(99.98, 100.02, 20.0, t0 + 3_000),
            day,
        )
        .unwrap()
        .unwrap();
    assert_eq!(out_drain.resting_orders, 1);
    assert_eq!(s.arms[0].scratch_resting[0].side, QuoteSide::Ask);
    assert!(!out_drain.taker_exited);

    // Before +330ms delay: still open.
    let out_wait = s
        .on_target_bbo(
            1006,
            t0 + 3_200,
            t3_touch(99.98, 100.02, 20.0, t0 + 3_200),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(!out_wait.taker_exited);

    // At t0 + 3_350 (<= declared_end_ms): terminal drain IOC executes and flattens cleanly!
    let out_flat = s
        .on_target_bbo(
            1006,
            t0 + 3_350,
            t3_touch(99.98, 100.02, 20.0, t0 + 3_350),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(out_flat.taker_exited);
    let rep = s.report();
    assert_eq!(rep.taker_exits, 1);
    assert!(rep.arms[0].position_qty.abs() < 1e-9);
    assert!(rep.terminal_residual_notional_usd.abs() < 1e-9);
}

#[test]
fn track03_p0_same_ms_dual_ordering_and_invalid_clock_regression_guards() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);

    // Order A: book first, then trade print at identical t0 + 100 -> resting quote exists, fills 1.
    let mut s_book_first = Track03ShadowSession::new(t3_p0_cfg(), day).unwrap();
    let _ = s_book_first
        .on_target_bbo(1006, t0 + 100, t3_touch(99.98, 100.02, 20.0, t0 + 100), day)
        .unwrap()
        .unwrap();
    assert!(
        s_book_first
            .on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );
    assert_eq!(s_book_first.report().maker_fills, 1);

    // Order B: trade print before any book at t0 + 100 -> zero fills, zero state corruption;
    // then invalid/crossed & clock-regressed ticks are rejected fail-closed.
    let mut s_print_first = Track03ShadowSession::new(t3_p0_cfg(), day).unwrap();
    assert!(
        !s_print_first
            .on_trade_print(t3_print(t0 + 100, 99.97, 5.0, false, t0 + 100, day))
            .unwrap()
    );
    assert_eq!(s_print_first.report().maker_fills, 0);

    // Invalid (crossed) BBO and invalid (NaN / negative) trade print and clock-regressed BBO.
    assert!(
        s_print_first
            .on_target_bbo(
                1006,
                t0 + 200,
                t3_touch(100.05, 100.01, 10.0, t0 + 200),
                day
            )
            .unwrap()
            .is_none()
    );
    assert!(
        s_print_first
            .on_target_bbo(1006, t0 + 300, t3_touch(99.98, 100.02, 10.0, t0 + 300), day)
            .unwrap()
            .is_some()
    );
    // Clock-regressed BBO (now_ms = t0 + 250 < prev t0 + 300) drops cleanly.
    assert!(
        s_print_first
            .on_target_bbo(1006, t0 + 250, t3_touch(99.98, 100.02, 10.0, t0 + 250), day)
            .unwrap()
            .is_none()
    );
    assert!(
        !s_print_first
            .on_trade_print(t3_print(t0 + 350, f64::NAN, 1.0, false, t0 + 350, day))
            .unwrap()
    );
    let rep = s_print_first.report();
    assert_eq!(rep.crossed_book_drops, 1);
    assert_eq!(rep.clock_regression_drops, 1);
    assert_eq!(rep.stale_exit_blocks, 0);
}

#[test]
fn track03_lagrangian_pacing_excludes_taker_exit_turnover() {
    let mut cfg = t3_cfg();
    let arm = &mut cfg.arms[0];
    arm.ioc_exit_delay_ms = 330;
    arm.strategy.quote_notional_usd = 200.5;
    arm.strategy.as_inventory_skew_gamma = 0.0;
    arm.strategy.vol_spread_mult = 0.0;
    arm.strategy.directional_markout_skew_mult = 0.0;
    arm.strategy.quiet_regime_min_spread_to_vol = 0.0;
    arm.strategy.quiet_regime_max_entry_vol_bps = None;
    arm.strategy.max_inventory_hold_ms = 5_000;
    arm.lagrangian_controller = Some(LagrangianControllerConfig {
        target_turnover_usd_per_min: 5_000.0,
        ..LagrangianControllerConfig::default()
    });
    let t0 = 1_795_564_800_000;
    let day = utc_day_from_ms(t0);
    let mut session = Track03ShadowSession::new(cfg, day).unwrap();
    session
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    let fill_at = t0 + 100;
    assert!(
        session
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: fill_at,
                price: 99.97,
                size: 5.0,
                is_buy_aggressor: false,
                recv_ms: fill_at,
                utc_day: day,
            })
            .unwrap()
    );

    let exit_at = t0 + 5_200;
    session
        .on_target_bbo(1006, exit_at, t3_touch(100.00, 100.04, 20.0, exit_at), day)
        .unwrap()
        .unwrap();
    let before = session.report();
    assert!(before.maker_volume_usd > 0.0);
    assert_eq!(before.taker_volume_usd, 0.0);
    assert_eq!(before.lagrangian_max_lambda, 0.0);

    let next_at = exit_at + 1_000;
    session
        .on_target_bbo(1006, next_at, t3_touch(100.00, 100.04, 20.0, next_at), day)
        .unwrap()
        .unwrap();
    let after = session.report();
    assert_eq!(after.maker_volume_usd, before.maker_volume_usd);
    assert!(after.taker_volume_usd * 60.0 > 5_000.0);
    assert_eq!(after.lagrangian_max_lambda, 0.0);
}

#[test]
fn track03_delayed_and_depth_clamped_ioc_exit_and_stale_terminal_residual() {
    let mut cfg = t3_cfg();
    cfg.arms[0].ioc_exit_delay_ms = 330;
    cfg.arms[0].max_l1_depth_fraction = 0.50;
    cfg.arms[0].strategy.quote_notional_usd = 200.5;
    cfg.arms[0].strategy.as_inventory_skew_gamma = 0.0;
    cfg.arms[0].strategy.vol_spread_mult = 0.0;
    cfg.arms[0].strategy.directional_markout_skew_mult = 0.0;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg.arms[0].strategy.max_inventory_hold_ms = 5_000;
    cfg.arms[0].strategy.max_book_age_ms = 5_000;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Enter long 2.0 shares @ 99.98 via strict trade-through.
    let _ = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert!(
        s.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 100,
            price: 99.97,
            size: 5.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 100,
            utc_day: day,
        })
        .unwrap()
    );
    assert!((s.report().arms[0].position_qty - 2.0).abs() < 1e-9);

    // At timeout (t1 = t0 + 5_200), ReduceOnlyIoc is scheduled for +330ms, NOT filled immediately.
    let t1 = t0 + 5_200;
    let out_sched = s
        .on_target_bbo(1006, t1, t3_touch(100.00, 100.04, 10.0, t1), day)
        .unwrap()
        .unwrap();
    assert!(!out_sched.taker_exited);
    assert_eq!(s.report().taker_exits, 0);
    assert!((s.report().terminal_residual_notional_usd - 200.04).abs() < 1e-6);

    // Intermediate tick before 330ms delay elapses sets thin opposite touch (bid_sz=2.0 -> 0.50 * 2.0 = 1.0 max),
    // without executing the IOC early.
    let out_wait = s
        .on_target_bbo(1006, t1 + 200, t3_touch(100.00, 100.04, 2.0, t1 + 200), day)
        .unwrap()
        .unwrap();
    assert!(!out_wait.taker_exited);
    assert_eq!(s.report().taker_exits, 0);

    // After 330ms delay, pre-install evaluation executes against the prior fresh touch (bid_sz=2.0 -> 1.0 max),
    // filling only 1.0 share, incrementing depth_clipped_exits, and leaving 1.0 share open!
    let t_exec = t1 + 350;
    let out_clip = s
        .on_target_bbo(1006, t_exec, t3_touch(100.00, 100.04, 2.0, t_exec), day)
        .unwrap()
        .unwrap();
    assert!(out_clip.taker_exited);
    let rep_clip = s.report();
    assert_eq!(rep_clip.taker_exits, 1);
    assert_eq!(rep_clip.depth_clipped_exits, 1);
    assert_eq!(rep_clip.arms[0].depth_clipped_exits, 1);
    assert!((rep_clip.arms[0].position_qty - 1.0).abs() < 1e-9);
    assert!((rep_clip.terminal_residual_notional_usd - 100.02).abs() < 1e-6);

    // Stale book (> max_book_age_ms = 5_000) must NEVER fill the remaining 1.0 share;
    // instead it increments stale_exit_blocks and re-queues for t_stale + 330ms.
    let t_stale = t_exec + 5_100;
    assert!(
        s.on_target_bbo(1006, t_stale, t3_touch(100.00, 100.04, 20.0, t_exec), day)
            .unwrap()
            .is_none()
    );
    let rep_stale = s.report();
    assert_eq!(rep_stale.taker_exits, 1);
    assert_eq!(rep_stale.stale_book_drops, 1);
    assert_eq!(rep_stale.stale_exit_blocks, 1);
    assert!((rep_stale.arms[0].position_qty - 1.0).abs() < 1e-9);
    assert!((rep_stale.terminal_residual_notional_usd - 100.02).abs() < 1e-6);

    // Fresh book at +100ms (< 330ms re-queued delay) must NOT fill at 0ms.
    let t_early = t_stale + 100;
    let out_early = s
        .on_target_bbo(1006, t_early, t3_touch(100.00, 100.04, 4.0, t_early), day)
        .unwrap()
        .unwrap();
    assert!(!out_early.taker_exited);
    assert_eq!(s.report().taker_exits, 1);

    // Fresh book after full 330ms retry delay closes the remaining 1.0 share cleanly -> residual becomes 0.0.
    let t_close = t_stale + 350;
    let out_close = s
        .on_target_bbo(1006, t_close, t3_touch(100.00, 100.04, 4.0, t_close), day)
        .unwrap()
        .unwrap();
    assert!(out_close.taker_exited);
    let rep_flat = s.report();
    assert_eq!(rep_flat.taker_exits, 2);
    assert_eq!(rep_flat.depth_clipped_exits, 1);
    assert_eq!(rep_flat.stale_exit_blocks, 1);
    assert!(rep_flat.arms[0].position_qty.abs() < 1e-9);
    assert!(rep_flat.terminal_residual_notional_usd.abs() < 1e-9);
}

#[test]
fn track02_resting_quote_fill_not_dropped_after_risk_scale_drops_and_zero_slip_flagged() {
    let mut zero_slip_cfg = t2_cfg();
    zero_slip_cfg.pairs[0].economics.expected_hedge_slip_bps = 0.0;
    let (s_zero, _, _) = warm_track02_session(zero_slip_cfg);
    assert_eq!(
        s_zero.report().hedge_slip_mode,
        "partial_or_zero_slippage_configured"
    );

    let mut cfg = t2_cfg();
    cfg.capital_usd = 1_000.0;
    cfg.daily_loss_limit_pct = 0.02;
    cfg.pairs[0].clip_usd = 200.0;
    let (mut s, mut t, q) = warm_track02_session(cfg);
    let bid = q.bid.expect("bid resting");

    assert!(s.daily_loss.check(975.0, utc_day_from_ms(t)).is_err());
    assert_eq!(s.daily_loss.risk_scale(), 0.0);

    t += 10;
    assert!(
        s.on_maker_trade_print(Track02MakerTradePrintInput {
            symbol_id: 1002,
            now_ms: t,
            trade_px: bid - 0.01,
            trade_sz: 5.0,
            is_buy_aggressor: false,
            hedge: mk_touch(99.99, 100.01, t),
            utc_day: utc_day_from_ms(t),
        })
        .unwrap()
    );
    let rep = s.report();
    assert_eq!(rep.fills, 1, "resting maker fill must not be dropped");
    assert!(rep.pairs[0].net_unhedged_base_qty.abs() < 1e-12);
    assert!(rep.maker_volume_usd > 0.0);
    assert!(rep.taker_volume_usd > 0.0);
    assert!(rep.terminal_residual_notional_usd > 0.0);
    assert!((rep.maker_volume_usd - rep.pairs[0].maker_volume_usd).abs() < 1e-9);
    assert!((rep.taker_volume_usd - rep.pairs[0].taker_volume_usd).abs() < 1e-9);
    assert!(
        (rep.terminal_residual_notional_usd - rep.pairs[0].terminal_residual_notional_usd).abs()
            < 1e-9
    );
}

#[test]
fn track01_sector_residual_rejects_stale_confirm_and_stale_peers() {
    let mut cfg = t1_cfg();
    cfg.allowlisted_symbols = vec!["ETH".into(), "BTC".into()];
    cfg.arms[0].confirm_ref_exchange_id = Some(7);
    cfg.arms[0].strategy.max_ref_age_ms = 5_000;
    let mut btc_arm = cfg.arms[0].clone();
    btc_arm.symbol = "BTC".into();
    btc_arm.symbol_id = 1001;
    btc_arm.confirm_ref_exchange_id = None;
    cfg.arms.push(btc_arm);
    cfg.quant_alpha = Some(crate::strategy::quant_alpha_v2::QuantAlphaV2Config::default());

    let mut s = Track01ShadowSession::new(cfg, 20_500).unwrap();
    let mut t = 10_000_u64;
    for _ in 0..15 {
        t += 200;
        let _ = step_t1(
            &mut s,
            1002,
            t,
            (ll_touch(100.0, 100.02, t), ll_touch(100.0, 100.02, t)),
            (10.0, 10.0),
            20_500,
        );
        let _ = step_t1(
            &mut s,
            1001,
            t,
            (ll_touch(100.0, 100.02, t), ll_touch(100.0, 100.02, t)),
            (10.0, 10.0),
            20_500,
        );
    }

    // ETH confirms with stale >10s confirm feed (confirm_obs != Fresh), which must NOT poison sector_mid,
    // and BTC last observed >13.5s ago must NOT be included as a fresh sector peer.
    let t_eval = t + 13_500;
    let act = s
        .on_bbo_pair_with_confirm(Track01BboConfirmInput {
            symbol_id: 1002,
            now_ms: t_eval,
            ref_touch: ll_touch(100.12, 100.14, t_eval),
            confirm_touch: Some(ll_touch(99.50, 99.52, t_eval - 12_000)),
            tgt_touch: ll_touch(100.00, 100.02, t_eval),
            tgt_bid_sz: 10.0,
            tgt_ask_sz: 10.0,
            utc_day: 20_500,
        })
        .unwrap();
    assert!(
        act.is_some(),
        "stale confirm / stale BTC peer must be filtered cleanly"
    );
}

#[test]
fn track01_report_tracks_traded_and_open_notional() {
    let mut cfg = t1_cfg();
    cfg.arms[0].strategy.taker_delay_ms = 0;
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
    assert!(matches!(
        step_t1(
            &mut s,
            1002,
            t,
            (ll_touch(100.09, 100.11, t), ll_touch(99.99, 100.01, t)),
            (10.0, 10.0),
            utc_day_from_ms(t)
        )
        .unwrap(),
        Some(LeadLagAction::Enter { .. })
    ));
    let entered = s.report();
    assert!(entered.traded_notional_usd > 0.0);
    assert!(entered.open_notional_usd > 0.0);
    assert!((entered.traded_notional_usd - entered.arms[0].traded_notional_usd).abs() < 1e-9);

    let t_exit = t + 1_200;
    assert!(matches!(
        step_t1(
            &mut s,
            1002,
            t_exit,
            (
                ll_touch(100.09, 100.11, t_exit),
                ll_touch(100.05, 100.07, t_exit)
            ),
            (10.0, 10.0),
            utc_day_from_ms(t_exit)
        )
        .unwrap(),
        Some(LeadLagAction::Exit { .. })
    ));
    let exited = s.report();
    assert_eq!(exited.trades, 1);
    assert!(exited.traded_notional_usd > entered.traded_notional_usd);
    assert!(exited.open_notional_usd.abs() < 1e-9);
    assert!(exited.arms[0].open_notional_usd.abs() < 1e-9);
}

#[test]
fn track03_invalid_book_cancels_once_and_keeps_fills_until_effective() {
    let t = 1_795_564_800_000;
    let day = utc_day_from_ms(t);
    for path in 0..4 {
        let mut cfg = t3_p0_cfg();
        cfg.arms[0].cancel_delay_ms = 200;
        let mut s = Track03ShadowSession::new(cfg, day).unwrap();
        let touch = t3_touch(99.98, 100.02, 20.0, t);
        s.on_target_bbo(1006, t, touch, day).unwrap();
        let exposure = s.portfolio_exposure();
        assert!(exposure.worst_case_usd > 0.0);
        for dt in [100, 150, 300] {
            let now = t + dt;
            match path {
                0 => {
                    s.on_target_bbo(1006, now, t3_touch(100.02, 99.98, 20.0, t), day)
                        .unwrap();
                }
                1 => {
                    s.on_target_l2_bbo(1006, now, &[], &[], t, day).unwrap();
                }
                2 => {
                    s.on_target_bbo(1006, now, t3_touch(99.98, 100.02, 20.0, t - 1), day)
                        .unwrap();
                }
                _ => s.clear_arm_quotes(1006, now),
            }
            assert_eq!(s.report().cancels, 2);
            assert_eq!(s.report().capacity.peak_1m_cancel_events, 2);
            if dt < 300 {
                assert_eq!(s.portfolio_exposure(), exposure);
                assert!(!s.report().terminal_state_flat);
            }
        }
        assert!(s.report().terminal_state_flat);
        assert!(
            s.on_trade_print(t3_print(t + 350, 99.0, 0.5, false, t + 299, day))
                .unwrap()
        );
        assert!(
            !s.on_trade_print(t3_print(t + 351, 99.0, 0.5, false, t + 300, day))
                .unwrap()
        );
        assert_eq!(s.report().cancel_in_flight_toxic_fills, 1);
        assert_eq!(s.report().maker_fills, 1);
    }
}
