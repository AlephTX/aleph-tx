use super::tests::{ll_touch, step_t1, t1_cfg, t3_cfg, t3_touch};
use super::*;
use crate::strategy::defense_fsm::BlockedSide;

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
        ..Track03OrderMeta::default()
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
            ..Track03OrderMeta::default()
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

#[test]
fn track03_defense_fsm_enforces_side_defense_halt_reset_and_preserves_exits() {
    let mut cfg = t3_cfg();
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.markout_shield_adverse_threshold_bps = 0.0;
    cfg.defense = Some(DefenseFsmConfig {
        side_defense_adverse_markout_bps: 1.5,
        reduce_only_adverse_markout_bps: 8.0,
        caution_vol_shock_ratio: 25.0,
        reduce_only_vol_shock_ratio: 50.0,
        halt_vol_shock_ratio: 100.0,
        halt_feed_staleness_ms: 4_500,
        min_dwell_ms: 2_000,
        ..DefenseFsmConfig::default()
    });
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    let out0 = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 20.0, t0), day)
        .unwrap()
        .unwrap();
    assert_eq!(out0.resting_orders, 2);

    assert!(
        s.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 50,
            price: 99.97,
            size: 20.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 50,
            utc_day: day,
        })
        .unwrap()
    );
    let t1 = t0 + 1_200;
    let out1 = s
        .on_target_bbo(1006, t1, t3_touch(99.82, 99.86, 20.0, t1), day)
        .unwrap()
        .unwrap();
    assert!(matches!(
        s.defense_state(),
        Some(DefenseState::SideDefense {
            blocked_side: BlockedSide::Buy
        })
    ));
    assert_eq!(out1.resting_orders, 1);
    assert_eq!(s.arms[0].scratch_resting[0].side, QuoteSide::Ask);
    assert!(s.arms[0].resting_meta[0].reduce_only);

    let t_halt = t1 + 5_100;
    assert!(
        s.on_target_bbo(1006, t_halt, t3_touch(99.82, 99.86, 20.0, t1), day)
            .unwrap()
            .is_none()
    );
    assert_eq!(s.defense_state(), Some(DefenseState::Halt));

    let t_rec = t_halt + 3_000;
    let out_halted = s
        .on_target_bbo(1006, t_rec, t3_touch(99.82, 99.86, 20.0, t_rec), day)
        .unwrap()
        .unwrap();
    assert_eq!(s.defense_state(), Some(DefenseState::Halt));
    assert!(out_halted.taker_exited || out_halted.resting_orders <= 1);

    let reset_snap = DefenseTelemetrySnapshot {
        now_ms: t_rec + 100,
        feed_staleness_ms: 0,
        feed_gap_ms: 100,
        vol_shock_ratio: 1.0,
        trailing_bid_markout_bps: 0.0,
        trailing_ask_markout_bps: 0.0,
        oracle_divergence_bps: 0.0,
        daily_loss_utilization: 0.0,
        budget_cooldown_active: false,
        budget_halted: false,
        clock_regressed_externally: false,
    };
    assert_eq!(
        s.acknowledge_defense_reset(&reset_snap),
        Ok(DefenseState::Normal)
    );
    assert_eq!(s.defense_state(), Some(DefenseState::Normal));
    let rep = s.report();
    assert!(rep.defense_state_transitions >= 3);
    assert!(rep.defense_blocked_entries >= 1);
}

#[test]
fn track03_capacity_shared_quota_blocks_entries_but_exempts_cancels_and_exits() {
    use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig};
    use crate::strategy::track03_shield::Track03CapacityConfig;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut cfg = p1_t3_cfg();
    cfg.arms[0].strategy.submit_rtt_ms = 0.0;
    cfg.arms[0].cancel_delay_ms = 0;
    cfg.arms[0].ioc_exit_delay_ms = 0;
    cfg.arms[0].strategy.max_inventory_hold_ms = 500;
    cfg.allowlisted_symbols = vec!["AAPL".to_string(), "META".to_string()];
    let mut arm2 = cfg.arms[0].clone();
    arm2.symbol = "META".to_string();
    arm2.symbol_id = 1007;
    cfg.arms.push(arm2);
    cfg.capacity = Some(Track03CapacityConfig {
        declared_start_ms: Some(t0),
        block_entries_before_declared_start: true,
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 3,
            entry_soft_cap_pct: 67, // soft limit = 2
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        portfolio_max_gross_notional_usd: None,
        reserve_cancel_headroom: false,
        ..Track03CapacityConfig::default()
    });
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    // Tick 1 places AAPL Bid+Ask (weight 2 == soft limit).
    let o1 = s
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
        .unwrap()
        .unwrap();
    assert_eq!(o1.placed, 2);

    // Second arm META attempts to open fresh entries under shared quota -> strictly blocked!
    let o_meta = s
        .on_target_bbo(1007, t0 + 20, t3_touch(99.98, 100.02, 50.0, t0 + 20), day)
        .unwrap()
        .unwrap();
    assert_eq!(o_meta.placed, 0);
    assert!(s.report().capacity.quota_blocked_entries >= 2);

    // Fill AAPL bid (+long), then shift price up -> cancel & IOC exit remain exempt even past hard limit!
    assert!(
        s.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 50,
            price: 99.97,
            size: 10.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 50,
            utc_day: day,
        })
        .unwrap()
    );
    let o2 = s
        .on_target_bbo(
            1006,
            t0 + 100,
            t3_touch(100.18, 100.22, 50.0, t0 + 100),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(o2.cancelled >= 1);

    // Force IOC exit at hold timeout despite exhausted entry quota!
    let o3 = s
        .on_target_bbo(
            1006,
            t0 + 700,
            t3_touch(100.18, 100.22, 50.0, t0 + 700),
            day,
        )
        .unwrap()
        .unwrap();
    assert!(o3.taker_exited);
    assert!(s.report().capacity.peak_1m_budget_weight >= 3);
}

#[test]
fn track03_capacity_portfolio_gross_cap_limits_simultaneous_multi_arm_exposure() {
    use crate::strategy::track03_shield::Track03CapacityConfig;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut base = p1_t3_cfg();
    base.arms[0].strategy.submit_rtt_ms = 0.0;
    base.allowlisted_symbols = vec!["AAPL".to_string(), "META".to_string()];
    let mut arm2 = base.arms[0].clone();
    arm2.symbol = "META".to_string();
    arm2.symbol_id = 1007;
    base.arms.push(arm2);

    let mut uncapped = Track03ShadowSession::new(base.clone(), day).unwrap();
    uncapped
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
        .unwrap();
    uncapped
        .on_target_bbo(1007, t0 + 10, t3_touch(99.98, 100.02, 50.0, t0 + 10), day)
        .unwrap();
    assert!(
        uncapped
            .report()
            .capacity
            .peak_portfolio_worst_case_exposure_usd
            >= 750.0
    );

    base.capacity = Some(Track03CapacityConfig {
        portfolio_max_gross_notional_usd: Some(400.0),
        ..Track03CapacityConfig::default()
    });
    let mut capped = Track03ShadowSession::new(base, day).unwrap();
    capped
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
        .unwrap();
    let o_meta = capped
        .on_target_bbo(1007, t0 + 10, t3_touch(99.98, 100.02, 50.0, t0 + 10), day)
        .unwrap()
        .unwrap();
    assert_eq!(o_meta.placed, 0);
    let rep = capped.report();
    assert!(rep.capacity.peak_portfolio_worst_case_exposure_usd <= 400.0 + 1e-6);
    assert!(rep.capacity.portfolio_cap_blocked_entries >= 2);
}

#[test]
fn track03_capacity_declared_start_ms_meters_and_blocks_warmup_orders() {
    use crate::strategy::track03_shield::Track03CapacityConfig;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut cfg = p1_t3_cfg();
    cfg.arms[0].strategy.submit_rtt_ms = 0.0;
    cfg.capacity = Some(Track03CapacityConfig {
        declared_start_ms: Some(t0 + 5_000),
        block_entries_before_declared_start: false,
        ..Track03CapacityConfig::default()
    });
    let mut metered = Track03ShadowSession::new(cfg.clone(), day).unwrap();
    metered
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
        .unwrap();
    assert!(
        metered
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: t0 + 50,
                price: 99.97,
                size: 10.0,
                is_buy_aggressor: false,
                recv_ms: t0 + 50,
                utc_day: day,
            })
            .unwrap()
    );
    let rep_m = metered.report();
    assert!(rep_m.capacity.orders_before_declared_start >= 2);
    assert!(rep_m.capacity.fills_before_declared_start >= 1);
    assert!(rep_m.capacity.qualified_maker_volume_usd.is_none());
    assert!((rep_m.capacity.unverified_maker_volume_usd - rep_m.maker_volume_usd).abs() < 1e-9);

    cfg.capacity
        .as_mut()
        .unwrap()
        .block_entries_before_declared_start = true;
    let mut gated = Track03ShadowSession::new(cfg, day).unwrap();
    let o_pre = gated
        .on_target_bbo(1006, t0, t3_touch(99.98, 100.02, 50.0, t0), day)
        .unwrap()
        .unwrap();
    assert_eq!(o_pre.placed, 0);
    assert_eq!(gated.report().capacity.orders_before_declared_start, 0);
    let o_post = gated
        .on_target_bbo(
            1006,
            t0 + 5_000,
            t3_touch(99.98, 100.02, 50.0, t0 + 5_000),
            day,
        )
        .unwrap()
        .unwrap();
    assert_eq!(o_post.placed, 2);
}

#[test]
fn track03_reserve_cancel_headroom_keeps_churning_quotes_inside_venue_limit() {
    use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig};
    use crate::strategy::track03_shield::Track03CapacityConfig;

    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let run = |reserve: bool| {
        let mut cfg = p1_t3_cfg();
        cfg.arms[0].strategy.submit_rtt_ms = 0.0;
        cfg.arms[0].cancel_delay_ms = 0;
        cfg.allowlisted_symbols = vec!["AAPL".to_string(), "META".to_string()];
        let mut arm2 = cfg.arms[0].clone();
        arm2.symbol = "META".to_string();
        arm2.symbol_id = 1007;
        cfg.arms.push(arm2);
        cfg.capacity = Some(Track03CapacityConfig {
            order_budget: Some(OrderBudgetConfig {
                window_ms: 60_000,
                max_weight_per_window: 12,
                entry_soft_cap_pct: 75,
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            reserve_cancel_headroom: reserve,
            ..Track03CapacityConfig::default()
        });
        let mut s = Track03ShadowSession::new(cfg, day).unwrap();
        // Oscillate both books 20 ticks every 100ms for 30s so resting quotes are repeatedly cancelled.
        for k in 0..300_u64 {
            let now = t0 + k * 100;
            let shift = if k % 2 == 0 { 0.0 } else { 0.20 };
            for sid in [1006_u16, 1007] {
                let _ = s
                    .on_target_bbo(
                        sid,
                        now,
                        t3_touch(99.98 + shift, 100.02 + shift, 50.0, now),
                        day,
                    )
                    .unwrap();
            }
        }
        s.report().capacity
    };
    let plain = run(false);
    let reserved = run(true);
    assert_eq!(reserved.quota_feasible, Some(true), "{reserved:?}");
    assert!(reserved.peak_1m_budget_weight <= 12, "{reserved:?}");
    assert!(reserved.quota_blocked_entries >= 1);
    assert!(plain.peak_1m_budget_weight >= reserved.peak_1m_budget_weight);
}

#[test]
fn track03_reduce_only_print_cannot_reverse_position_across_retired_and_live_bids() {
    let t0 = 1_795_564_800_000;
    let day = utc_day_from_ms(t0);
    let mut s = setup_retired_and_active_bids(t0, day, 5.0, 0.0, 5.0);
    let arm = &mut s.arms[0];
    arm.record_fill(Track03FillRecord {
        ts_ms: t0,
        side: QuoteSide::Ask,
        fill_px: 100.0,
        fill_qty: 3.0,
        role: Track03FillRole::Taker,
        mid_now: 100.0,
        notify_markout_shield: false,
    });
    arm.resting_meta[0].reduce_only = true;
    arm.retired_resting[0].meta.reduce_only = true;
    let filled = s
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 165,
            recv_ms: t0 + 150,
            price: 99.99,
            size: 15.0,
            is_buy_aggressor: false,
            utc_day: day,
        })
        .unwrap();
    assert!(filled);
    assert_eq!(s.report().arms[0].position_qty, 0.0);
    assert_eq!(s.report().maker_volume_usd, 300.0);
}

#[test]
fn track03_late_authoritative_print_survives_halt_and_same_snapshot_preserves_ioc_capacity() {
    let t0 = 1_795_564_800_000;
    let day = utc_day_from_ms(t0);
    let mut s = setup_retired_and_active_bids(t0, day, 5.0, 0.0, 5.0);
    s.halted = true;
    assert!(
        s.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 165,
            recv_ms: t0 + 150,
            price: 99.99,
            size: 2.0,
            is_buy_aggressor: false,
            utc_day: day,
        })
        .unwrap()
    );
    assert_eq!(s.report().arms[0].position_qty, 2.0);
    s.arms[0].rem_bid_sz = 0.0;
    let touch = s.arms[0].last_valid_target_touch.unwrap();
    s.on_target_bbo(1006, t0 + 170, touch, day).unwrap();
    assert_eq!(s.arms[0].rem_bid_sz, 0.0);
}

#[test]
fn track03_cross_arm_loss_brake_dispatches_on_the_triggering_event() {
    let t = 1_795_564_800_000;
    let day = utc_day_from_ms(t);
    let mut cfg = t3_cfg();
    cfg.daily_loss_limit_pct = 0.001;
    cfg.arms[0].cancel_delay_ms = 200;
    let mut other = cfg.arms[0].clone();
    other.symbol = "META".into();
    other.symbol_id = 1007;
    cfg.allowlisted_symbols.push(other.symbol.clone());
    cfg.arms.push(other);
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();
    for symbol_id in [1006, 1007] {
        s.on_target_bbo(symbol_id, t, t3_touch(99.98, 100.02, 20.0, t), day)
            .unwrap();
    }
    let print = |symbol_id, now_ms, recv_ms| Track03TradePrintInput {
        symbol_id,
        now_ms,
        recv_ms,
        price: 99.0,
        size: 10.0,
        is_buy_aggressor: false,
        utc_day: day,
    };
    assert!(s.on_trade_print(print(1007, t + 50, t + 50)).unwrap());
    s.on_target_bbo(1007, t + 1000, t3_touch(89.98, 90.02, 20.0, t + 1000), day)
        .unwrap();
    assert!(s.is_halted());
    assert_eq!(s.arms[0].cancels, 2);
    for quote in &s.arms[0].scratch_resting {
        assert_eq!(
            s.arms[0].pending_cancels.sent_at_ms(&quote.client_id),
            Some(t + 1000)
        );
    }
    s.clear_arm_quotes(1006, t + 1050);
    assert_eq!(s.arms[0].cancels, 2);
    let report = s.report();
    assert_eq!(report.capacity.peak_1m_cancel_events, report.cancels);
    s.clear_arm_quotes(1006, t + 1200);
    assert!(s.on_trade_print(print(1006, t + 1220, t + 1199)).unwrap());
    assert!(!s.on_trade_print(print(1006, t + 1221, t + 1200)).unwrap());
    assert_eq!(s.report().cancel_in_flight_toxic_fills, 1);
}
