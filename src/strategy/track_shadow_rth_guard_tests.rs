use super::tests::{t3_cfg, t3_touch};
use super::{Track03ShadowSession, Track03TradePrintInput, UtcSession, utc_day_from_ms};
use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig};
use crate::strategy::rwa_calendar::{SessionCalendarMode, et_date_minute_to_utc_ms};
use crate::strategy::track03_shield::Track03CapacityConfig;
use chrono::NaiveDate;

fn et_ms(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> u64 {
    let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
    et_date_minute_to_utc_ms(date, hh * 60 + mm).unwrap()
}

#[test]
fn track03_pre_rth_open_lead_cancels_quiet_opening_quotes_and_preserves_reduce_only() {
    let mut cfg = t3_cfg();
    cfg.session_calendar_mode = Some(SessionCalendarMode::NyseActualHours);
    cfg.pre_rth_open_cancel_lead_ms = 5_000;
    cfg.rth_open_blackout_ms = 0;
    cfg.arms[0].cancel_delay_ms = 300;
    cfg.arms[0].allowed_utc_sessions = Some(vec![
        UtcSession::OvernightAsia,
        UtcSession::UsExtended,
        UtcSession::Weekend,
    ]);
    cfg.arms[0].strategy.min_penny_spread_ticks = 99;
    cfg.arms[0].strategy.min_entry_edge_bps = 0.05;
    cfg.arms[0].strategy.max_position_notional_usd = 1_000.0;
    cfg.arms[0].strategy.as_inventory_skew_gamma = 0.0;
    cfg.arms[0].strategy.inventory_skew_bps_per_full_limit = 0.0;
    cfg.arms[0].strategy.directional_markout_skew_mult = 0.0;
    cfg.arms[0].strategy.max_book_age_ms = 10_000;

    // Tue 2026-12-29 09:30:00 ET = 14:30:00 UTC (normal winter EST trading day).
    let open_ms = et_ms(2026, 12, 29, 9, 30);
    let t_pre = open_ms - 10_000; // 09:29:50 ET (UsExtended, outside 5s lead)
    let day = utc_day_from_ms(t_pre);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Place resting opening bid + ask at 09:29:50 ET.
    let out = s
        .on_target_bbo(1006, t_pre, t3_touch(99.98, 100.02, 20.0, t_pre), day)
        .unwrap()
        .unwrap();
    assert!(!out.session_gated);
    assert!(out.placed >= 2);

    // Fill the bid at 09:29:51 ET so we hold a long position, then post a reduce-only ask + opening bid
    // at 09:29:53 ET (past sweep_cooldown_ms = 1_200 ms).
    assert!(
        s.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t_pre + 1_000,
            price: 99.97,
            size: 10.0,
            is_buy_aggressor: false,
            recv_ms: t_pre + 1_000,
            utc_day: day,
        })
        .unwrap()
    );
    let t_re = t_pre + 3_000; // 09:29:53 ET
    let out_re = s
        .on_target_bbo(1006, t_re, t3_touch(99.98, 100.02, 20.0, t_re), day)
        .unwrap()
        .unwrap();
    let pos_before = s.report().arms[0].position_qty;
    assert!(pos_before > 1.5);
    assert_eq!(
        out_re.resting_orders, 2,
        "must have both opening bid and reduce-only ask resting before pre-open lead"
    );

    // Book goes completely quiet from 09:29:53.5 through 09:30:00.010 ET.
    // Wall-clock housekeeping at 09:29:55.000 ET must cancel the opening bid while keeping the reduce-only ask!
    let t_lead = open_ms - 5_000;
    let hk_cancels = s.on_wall_clock_housekeeping(t_lead, day);
    assert!(
        hk_cancels >= 1,
        "expected pre-open lead cancel on quiet book"
    );

    // 300ms later (09:29:55.300 ET), housekeeping drains the pending cancel so opening bid is retired.
    let _ = s.on_wall_clock_housekeeping(t_lead + 300, day);

    // Opening-bell downward sweep print at 09:30:00.010 ET must NOT fill the retired opening bid!
    let filled_toxic = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: open_ms + 10,
            price: 99.50,
            size: 50.0,
            is_buy_aggressor: false,
            recv_ms: open_ms + 10,
            utc_day: day,
        })
        .unwrap();
    assert!(
        !filled_toxic,
        "retired opening bid must not suffer toxic fill at 09:30:00.010 ET"
    );
    assert_eq!(s.report().cancel_in_flight_toxic_fills, 0);

    // Meanwhile the reduce-only exit ask remained alive and fills on an upward print at 09:30:00.020 ET!
    let filled_exit = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: open_ms + 20,
            price: 100.10,
            size: 50.0,
            is_buy_aggressor: true,
            recv_ms: open_ms + 20,
            utc_day: day,
        })
        .unwrap();
    assert!(
        filled_exit,
        "reduce-only exit ask must survive pre-open lead"
    );
    let rep_exit = s.report();
    assert_eq!(rep_exit.cycles, 1);
    assert!(
        rep_exit.arms[0].position_qty < pos_before - 1.5,
        "surviving reduce-only ask must unwind position (before={pos_before}, after={})",
        rep_exit.arms[0].position_qty
    );

    // Confirm wall-clock housekeeping did not poison target_feed.last_now_ms for a tick at t_lead - 100.
    // (A fresh snapshot arriving after housekeeping with now_ms == open_ms + 50 still succeeds.)
    let post_out = s
        .on_target_bbo(
            1006,
            open_ms + 50,
            t3_touch(99.98, 100.02, 20.0, open_ms + 50),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(
        post_out.session_gated,
        "UsRth at 09:30:00.050 ET stays gated"
    );
    assert_eq!(post_out.placed, 0);
}

#[test]
fn track03_rth_open_blackout_blocks_post_open_and_skips_nyse_holidays() {
    let mut cfg = t3_cfg();
    cfg.session_calendar_mode = Some(SessionCalendarMode::NyseActualHours);
    cfg.pre_rth_open_cancel_lead_ms = 5_000;
    cfg.rth_open_blackout_ms = 300_000;
    cfg.arms[0].allowed_utc_sessions = None; // 24/7 including UsRth
    cfg.arms[0].strategy.min_entry_edge_bps = 0.05;

    // Normal weekday Tue 2026-12-29: blocked inside [09:29:55, 09:35:00), allowed at 09:35:00.
    let open_ms = et_ms(2026, 12, 29, 9, 30);
    let day = utc_day_from_ms(open_ms);
    let mut s = Track03ShadowSession::new(cfg.clone(), day).unwrap();

    let blocked = s
        .on_target_bbo(
            1006,
            open_ms + 60_000,
            t3_touch(99.98, 100.02, 20.0, open_ms + 60_000),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(blocked.session_gated);
    assert_eq!(blocked.placed, 0);

    let resumed = s
        .on_target_bbo(
            1006,
            open_ms + 300_000,
            t3_touch(99.98, 100.02, 20.0, open_ms + 300_000),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(!resumed.session_gated);
    assert!(resumed.placed >= 1);

    // Christmas Day holiday 2026-12-25 09:31 ET: NOT blocked!
    let xmas_ms = et_ms(2026, 12, 25, 9, 31);
    let xmas_day = utc_day_from_ms(xmas_ms);
    let mut s_hol = Track03ShadowSession::new(cfg, xmas_day).unwrap();
    let hol_out = s_hol
        .on_target_bbo(
            1006,
            xmas_ms,
            t3_touch(99.98, 100.02, 20.0, xmas_ms),
            xmas_day,
        )
        .unwrap()
        .unwrap();
    assert!(!hol_out.session_gated);
    assert!(hol_out.placed >= 1);
}

#[test]
fn track03_housekeeping_respects_hard_429_cooldown_and_flushes_after_expiry() {
    let mut cfg = t3_cfg();
    cfg.allowlisted_symbols = vec!["AAPL".to_string(), "AMZN".to_string()];
    cfg.session_calendar_mode = Some(SessionCalendarMode::NyseActualHours);
    cfg.pre_rth_open_cancel_lead_ms = 5_000;
    cfg.arms[0].strategy.min_entry_edge_bps = 0.05;
    let mut arm1 = cfg.arms[0].clone();
    arm1.symbol = "AMZN".to_string();
    arm1.symbol_id = 1007;
    cfg.arms.push(arm1);
    cfg.capacity = Some(Track03CapacityConfig {
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 4,
            entry_soft_cap_pct: 100,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        reserve_cancel_headroom: false,
        enforce_hard_429_cooldown_ms: Some(10_000),
        ..Track03CapacityConfig::default()
    });
    let open_ms = et_ms(2026, 12, 29, 9, 30);
    let t0 = open_ms - 8_000;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Place 2 opening quotes on AAPL (weight=2) and 2 on AMZN (weight=4, at limit).
    let out0 = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    let out1 = s
        .on_target_bbo(1007, t0 + 10, t3_touch(99.98, 100.02, 20.0, t0 + 10), day)
        .unwrap()
        .unwrap();
    assert_eq!(out0.resting_orders, 2);
    assert_eq!(out1.resting_orders, 2);

    // Price jump on AMZN cancels its 2 quotes -> weight becomes 6 > 4 -> trips hard-429 cooldown
    // while AAPL STILL has 2 live resting opening quotes!
    let _ = s
        .on_target_bbo(
            1007,
            t0 + 100,
            t3_touch(100.50, 100.54, 20.0, t0 + 100),
            day,
        )
        .unwrap();
    assert!(s.report().capacity.hard_429_triggers >= 1);

    // During cooldown [t0+100, t0+10_100), housekeeping marks AAPL's 2 opening quotes deferred.
    let during_cd = s.on_wall_clock_housekeeping(open_ms - 5_000, day);
    assert_eq!(during_cd, 0);

    // Once cooldown expires (> t0 + 10_100), housekeeping flushes both deferred AAPL cancels!
    let after_cd = s.on_wall_clock_housekeeping(t0 + 10_200, day);
    assert_eq!(
        after_cd, 2,
        "both deferred AAPL opening cancels must flush after 429 cooldown"
    );
}
