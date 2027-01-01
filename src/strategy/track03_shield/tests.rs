use super::*;
use crate::strategy::queue_priority_mm::QueuePriorityMmConfig;
use crate::strategy::track_shadow::{
    Track03ArmShadowConfig, Track03ShadowConfig, Track03ShadowSession, Track03Touch,
    Track03TradePrintInput, UtcSession,
};

#[test]
fn pending_cancel_queue_tracks_in_flight_and_drains_on_due_timestamp() {
    let mut q = PendingCancelQueue::new();
    assert!(q.is_empty());
    assert!(q.schedule("b0_1".to_string(), 1_000, 50));
    assert!(!q.schedule("b0_1".to_string(), 1_010, 50));
    assert!(q.schedule("a0_2".to_string(), 1_020, 50));
    assert!(q.is_pending("b0_1"));
    assert_eq!(q.len(), 2);

    assert!(q.drain_due(1_049).is_empty());
    assert_eq!(q.drain_due(1_050), vec!["b0_1".to_string()]);
    assert!(!q.is_pending("b0_1"));
    assert_eq!(q.len(), 1);
    assert!(q.remove("a0_2"));
    assert!(q.is_empty());
}

#[test]
fn lead_venue_cancel_shield_detects_directional_adverse_moves() {
    let shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
        adverse_move_bps: 2.0,
        min_ref_mid: 1.0,
        ..LeadVenueCancelShieldConfig::default()
    });
    assert!(!shield.should_cancel_bid(100.0, 99.99)); // 1 bps down
    assert!(shield.should_cancel_bid(100.0, 99.97)); // 3 bps down
    assert!(!shield.should_cancel_ask(100.0, 99.97)); // favorable for ask
    assert!(shield.should_cancel_ask(100.0, 100.03)); // 3 bps up
    assert_eq!(shield.adverse_move_bps(true, f64::NAN, 100.0), 0.0);
}

#[test]
fn dual_condition_shield_requires_half_spread_exceedance_and_directional_sweep() {
    let shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.5,
        min_ref_mid: 1.0,
        require_exceed_target_half_spread: true,
        half_spread_mult: 1.0,
        require_sweep_surge: true,
        sweep_burst_window_ms: 500,
        min_sweep_burst_notional_usd: 1_000.0,
        min_sweep_burst_prints: 1,
        ..LeadVenueCancelShieldConfig::default()
    });
    let mut tracker = DirectionalSweepTracker::new();

    // Target half-spread = 5 bps; a 3 bps drop is below half-spread even with sweep burst.
    tracker.record(1_000, false, 2_000.0);
    assert!(!shield.should_cancel_guarded(true, 100.0, 99.97, Some(5.0), 1_050, &tracker));

    // A 6 bps drop exceeds 5 bps half-spread, and sell sweep burst is active within 500ms -> cancel bid.
    assert!(shield.should_cancel_guarded(true, 100.0, 99.94, Some(5.0), 1_050, &tracker));

    // Directional isolation: buy burst does not threaten bids once sell burst expires outside 500ms.
    tracker.record(1_900, true, 5_000.0);
    assert!(!shield.should_cancel_guarded(true, 100.0, 99.94, Some(5.0), 2_000, &tracker));
    // But a 6 bps rally WITH the recent buy burst threatens asks!
    assert!(shield.should_cancel_guarded(false, 100.0, 100.06, Some(5.0), 2_000, &tracker));
}

#[test]
fn lagrangian_concentration_cap_widens_and_tapers_overweight_arm_only() {
    let mut ctrl = LagrangianTurnoverController::new(LagrangianControllerConfig {
        target_turnover_usd_per_min: 100_000.0,
        loss_budget_usd: 1_000.0,
        step_size: 0.5,
        max_lambda: 6.0,
        loss_penalty_gain: 1.0,
        max_symbol_turnover_share: Some(0.35),
        max_symbol_pnl_share: Some(0.40),
        concentration_penalty_gain: 8.0,
        concentration_min_portfolio_turnover_usd: 5_000.0,
        concentration_quote_taper_floor: Some(0.30),
        ..LagrangianControllerConfig::default()
    });
    // Below minimum portfolio turnover: no concentration taper yet.
    ctrl.observe_window_with_concentration(1_000.0, 0.0, 0.90, 0.90, 2_000.0);
    assert_eq!(ctrl.quote_size_scale(), 1.0);

    // Overweight arm (60% turnover/PnL share vs 35% cap -> excess 0.25) raises lambda & tapers down to 0.30 floor.
    ctrl.observe_window_with_concentration(100_000.0, 0.0, 0.60, 0.60, 20_000.0);
    assert!(ctrl.lambda() > 0.0);
    assert!((ctrl.quote_size_scale() - 0.30).abs() < 1e-9);

    // Recovery when share drops back inside cap.
    ctrl.observe_window_with_concentration(1_000.0, 0.0, 0.25, 0.25, 25_000.0);
    assert_eq!(ctrl.quote_size_scale(), 1.0);
}

#[test]
fn legacy_shield_and_lagrangian_configs_deserialize_with_defaults() {
    let shield_cfg: LeadVenueCancelShieldConfig =
        serde_json::from_str(r#"{"adverse_move_bps": 1.5, "min_ref_mid": 0.001}"#).unwrap();
    assert!(!shield_cfg.require_exceed_target_half_spread);
    assert!(!shield_cfg.require_sweep_surge);
    assert_eq!(shield_cfg.half_spread_mult, 1.0);
    assert_eq!(shield_cfg.sweep_burst_window_ms, 500);

    let lag_cfg: LagrangianControllerConfig = serde_json::from_str(
        r#"{"target_turnover_usd_per_min": 5000.0, "loss_budget_usd": 50.0, "step_size": 0.25, "max_lambda": 4.0, "loss_penalty_gain": 2.0}"#,
    )
    .unwrap();
    assert!(lag_cfg.max_symbol_turnover_share.is_none());
    assert!(lag_cfg.max_symbol_pnl_share.is_none());
    assert_eq!(lag_cfg.concentration_quote_taper_floor, None);
    assert_eq!(lag_cfg.effective_concentration_taper_floor(), 1.0);
    let lag_with_cap = LagrangianControllerConfig {
        max_symbol_pnl_share: Some(0.45),
        ..lag_cfg
    };
    assert_eq!(lag_with_cap.effective_concentration_taper_floor(), 0.25);
}

#[test]
fn lagrangian_controller_and_deterministic_jitter_behave_bounds_safely() {
    let mut ctrl = LagrangianTurnoverController::default();
    assert_eq!(ctrl.lambda(), 0.0);
    ctrl.observe_window(15_000.0, 90.0);
    assert!(ctrl.spread_adjustment_bps() > 0.0);
    assert!(!ctrl.loss_budget_exhausted(90.0));
    assert!(ctrl.loss_budget_exhausted(100.0));

    assert_eq!(deterministic_jitter_ms(42, 7, 0), 0);
    let a = deterministic_jitter_ms(42, 7, 25);
    let b = deterministic_jitter_ms(42, 7, 25);
    assert_eq!(a, b);
    assert!(a <= 25);
}

fn t3_session(
    cancel_delay_ms: u64,
    lagrangian_controller: Option<LagrangianControllerConfig>,
) -> Track03ShadowSession {
    let cfg = Track03ShadowConfig {
        capital_usd: 10_000.0,
        daily_loss_limit_pct: 0.05,
        daily_loss_state_path: None,
        allowlisted_symbols: vec!["AAPL".to_string()],
        arms: vec![Track03ArmShadowConfig {
            symbol: "AAPL".to_string(),
            symbol_id: 1006,
            target_exchange_id: 2,
            ref_exchange_ids: vec![7],
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            rebate_bps: 0.0,
            queue_ahead_fraction: 0.0,
            allowed_utc_sessions: Some(vec![
                UtcSession::OvernightAsia,
                UtcSession::UsExtended,
                UtcSession::Weekend,
                UtcSession::UsRth,
            ]),
            account_fee_status: "public_tier0_unverified".to_string(),
            ioc_exit_delay_ms: 0,
            cancel_delay_ms,
            lagrangian_controller,
            max_l1_depth_fraction: 0.50,
            strategy: QueuePriorityMmConfig {
                tick_size: 0.01,
                lot_size: 0.01,
                min_notional_usd: 10.0,
                maker_fee_bps: 0.0,
                quote_notional_usd: 200.0,
                max_position_notional_usd: 400.0,
                ladder_levels: 1,
                min_penny_spread_ticks: 99,
                min_entry_edge_bps: 0.10,
                lead_cancel_threshold_bps: 1.50,
                max_queue_keep_ticks: 3,
                sweep_print_pull_ratio: 0.75,
                sweep_cooldown_ms: 1_200,
                submit_rtt_ms: 0.0,
                as_inventory_skew_gamma: 2.0,
                vol_spread_mult: 0.5,
                directional_markout_skew_mult: 1.0,
                quiet_regime_min_spread_to_vol: 0.80,
                quiet_regime_max_entry_vol_bps: None,
                max_book_age_ms: 5_000,
                max_session_loss_usd: 50.0,
                max_inventory_hold_ms: 15_000,
                require_fresh_reference: false,
                ..QueuePriorityMmConfig::default()
            },
            ..Track03ArmShadowConfig::default()
        }],
        defense: None,
        ..Track03ShadowConfig::default()
    };
    Track03ShadowSession::new(cfg, 20_500).expect("valid Track 03 shadow session")
}

#[test]
fn track03_report_retains_lagrangian_peak_after_pacing_relaxes() {
    let mut session = t3_session(
        0,
        Some(LagrangianControllerConfig {
            target_turnover_usd_per_min: 5_000.0,
            ..LagrangianControllerConfig::default()
        }),
    );
    let book = Track03Touch {
        bid: 99.95,
        ask: 100.05,
        bid_sz: 50.0,
        ask_sz: 50.0,
        recv_ms: 1_010,
    };
    session.on_target_bbo(1006, 1_010, book, 20_500).unwrap();
    assert!(
        session
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: 1_110,
                price: 99.90,
                size: 10.0,
                is_buy_aggressor: false,
                recv_ms: 1_110,
                utc_day: 20_500,
            })
            .unwrap()
    );
    let mut report_at = |now_ms| {
        let touch = Track03Touch {
            recv_ms: now_ms,
            ..book
        };
        session.on_target_bbo(1006, now_ms, touch, 20_500).unwrap();
        session.report()
    };
    let during_pacing = report_at(2_010);
    let mut after_pacing = during_pacing.clone();
    for step in 1_u64..=8 {
        after_pacing = report_at(2_010 + step * 30_000);
    }
    assert!(during_pacing.lagrangian_max_lambda > 0.0);
    assert_eq!(after_pacing.lagrangian_max_lambda, 0.0);
    let json = serde_json::to_value(after_pacing).unwrap();
    assert_eq!(
        json["lagrangian_peak_lambda"],
        during_pacing.lagrangian_max_lambda
    );
}

#[test]
fn track03_shadow_cancel_delay_models_in_flight_toxic_fill() {
    let run = |delay_ms: u64| {
        let mut sess = t3_session(delay_ms, None);
        // Reference quote establishes lead mid = 100.00.
        let _ = sess.on_reference_touch(
            1006,
            7,
            1_000,
            Track03Touch {
                bid: 99.95,
                ask: 100.05,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 1_000,
            },
        );
        // Target quote places Bid@99.95 / Ask@100.05.
        let step1 = sess
            .on_target_bbo(
                1006,
                1_010,
                Track03Touch {
                    bid: 99.95,
                    ask: 100.05,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: 1_010,
                },
                20_500,
            )
            .expect("step1 ok")
            .expect("step1 active");
        assert!(step1.placed >= 1, "expected initial resting quote");
        // Adverse reference jump down to 99.70 triggers Cancel on resting Bid at t=2_000.
        let _ = sess.on_reference_touch(
            1006,
            7,
            2_000,
            Track03Touch {
                bid: 99.65,
                ask: 99.75,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 2_000,
            },
        );
        let step2 = sess
            .on_target_bbo(
                1006,
                2_000,
                Track03Touch {
                    bid: 99.95,
                    ask: 100.05,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: 2_000,
                },
                20_500,
            )
            .expect("step2 ok")
            .expect("step2 active");
        assert!(step2.cancelled >= 1, "expected adverse lead move cancel");
        // Toxic sell trade trades through 99.95 at t=2_020 (before 50ms cancel arrives).
        let _ = sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: 2_020,
            price: 99.90,
            size: 10.0,
            is_buy_aggressor: false,
            recv_ms: 2_020,
            utc_day: 20_500,
        });
        sess.report()
    };

    let zero_report = run(0);
    assert_eq!(zero_report.cancel_in_flight_toxic_fills, 0);

    let delayed_report = run(50);
    assert!(
        delayed_report.cancel_in_flight_toxic_fills >= 1,
        "expected at least one cancel-in-flight toxic fill when cancel_delay_ms=50, got {:?}",
        delayed_report.cancel_in_flight_toxic_fills
    );
}

#[test]
fn multi_ref_static_basis_produces_zero_ping_pong_and_sliced_drop_fires() {
    let mut cfg = t3_session(0, None).config().clone();
    cfg.arms[0].ref_exchange_ids = vec![7, 10];
    cfg.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.5,
        anchor_window_ms: 250,
        require_lead_book_collapse: true,
        ..LeadVenueCancelShieldConfig::default()
    });
    cfg.arms[0].strategy.lead_cancel_threshold_bps = 50.0;
    let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();

    let t0 = 10_000;
    let _ = sess.on_target_bbo(
        1006,
        t0,
        Track03Touch {
            bid: 99.95,
            ask: 100.05,
            bid_sz: 50.0,
            ask_sz: 50.0,
            recv_ms: t0,
        },
        20_500,
    );
    // Alternate between Arcus (7, mid=100.00) and TradeXYZ (10, mid=100.05 = +5bp basis).
    for i in 0..8_u64 {
        let ts7 = t0 + i * 100;
        let _ = sess.on_reference_touch(
            1006,
            7,
            ts7,
            Track03Touch {
                bid: 99.99,
                ask: 100.01,
                bid_sz: 10.0,
                ask_sz: 10.0,
                recv_ms: ts7,
            },
        );
        let ts10 = ts7 + 50;
        let _ = sess.on_reference_touch(
            1006,
            10,
            ts10,
            Track03Touch {
                bid: 100.04,
                ask: 100.06,
                bid_sz: 10.0,
                ask_sz: 10.0,
                recv_ms: ts10,
            },
        );
    }
    assert_eq!(
        sess.report().lead_shield_cancels,
        0,
        "static cross-venue basis must produce 0 ping-pong cancels"
    );

    // Small 0.5 bps tick step stays below adverse_move_bps=1.5 bps threshold (no cancel).
    let _ = sess.on_reference_touch(
        1006,
        7,
        t0 + 820,
        Track03Touch {
            bid: 99.985,
            ask: 100.005,
            bid_sz: 20.0,
            ask_sz: 10.0,
            recv_ms: t0 + 820,
        },
    );
    assert_eq!(sess.report().lead_shield_cancels, 0);

    // Sliced multi-tick drop on venue 7 with thinning L1 depth triggers bid cancel via 250ms anchor!
    for (dt, b, a, sz) in [
        (50_u64, 99.982, 100.002, 12.0),
        (100, 99.974, 99.994, 7.0),
        (150, 99.966, 99.986, 4.0),
    ] {
        let _ = sess.on_reference_touch(
            1006,
            7,
            t0 + 800 + dt,
            Track03Touch {
                bid: b,
                ask: a,
                bid_sz: sz,
                ask_sz: 10.0,
                recv_ms: t0 + 800 + dt,
            },
        );
    }
    assert!(
        sess.report().lead_shield_cancels >= 1,
        "multi-tick sliced drop on lead venue must trigger rolling-anchor shield cancel"
    );

    // Lead-venue trade print via on_reference_trade_print satisfies causal dual check even without L1 collapse.
    let mut cfg2 = t3_session(0, None).config().clone();
    cfg2.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.5,
        require_lead_book_collapse: true,
        require_sweep_surge: true,
        sweep_burst_window_ms: 500,
        min_sweep_burst_notional_usd: 500.0,
        min_sweep_burst_prints: 1,
        ..LeadVenueCancelShieldConfig::default()
    });
    cfg2.arms[0].strategy.lead_cancel_threshold_bps = 50.0;
    let mut sess2 = Track03ShadowSession::new(cfg2, 20_500).unwrap();
    let _ = sess2.on_target_bbo(
        1006,
        t0,
        Track03Touch {
            bid: 99.95,
            ask: 100.05,
            bid_sz: 50.0,
            ask_sz: 50.0,
            recv_ms: t0,
        },
        20_500,
    );
    let _ = sess2.on_reference_touch(
        1006,
        7,
        t0,
        Track03Touch {
            bid: 99.99,
            ask: 100.04,
            bid_sz: 10.0,
            ask_sz: 10.0,
            recv_ms: t0,
        },
    );
    assert!(sess2.on_reference_trade_print(1006, 7, t0 + 10, 99.99, 10.0, false));
    // Ask-only spread tightening keeps bid L1 intact (bid==prev_bid, bid_sz unchanged -> non-collapsed),
    // isolating lead_sweep_tracker burst as the sole cancel trigger!
    let _ = sess2.on_reference_touch(
        1006,
        7,
        t0 + 20,
        Track03Touch {
            bid: 99.99,
            ask: 99.995,
            bid_sz: 10.0,
            ask_sz: 10.0,
            recv_ms: t0 + 20,
        },
    );
    assert!(sess2.report().lead_shield_cancels >= 1);
}

#[test]
fn full_l1_tick_wipeout_marks_collapse_even_with_thicker_l2_and_guards_tick0() {
    let cfg = LeadVenueCancelShieldConfig::default();
    let mut a = RefWindowAnchor::default();
    let obs0 = a.observe(1_000, 100.00, 100.04, 10.0, 10.0, &cfg).unwrap();
    assert!(!obs0.bid_l1_collapsed && !obs0.ask_l1_collapsed);
    // Ask-only tightening (bid unchanged, bid_sz intact) must NOT mark bid L1 collapse.
    let obs1 = a.observe(1_010, 100.00, 100.01, 10.0, 10.0, &cfg).unwrap();
    assert!(!obs1.bid_l1_collapsed && !obs1.ask_l1_collapsed);
    // Full bid tick wipeout (bid < prev_bid, ask > prev_bid) with 5x thicker L2 MUST collapse!
    let obs2 = a.observe(1_020, 99.99, 100.01, 50.0, 10.0, &cfg).unwrap();
    assert!(obs2.bid_l1_collapsed && !obs2.ask_l1_collapsed);
    // Symmetric full ask tick wipeout (ask > prev_ask, bid < prev_ask) with 5x thicker L2 MUST collapse!
    let mut a2 = RefWindowAnchor::default();
    let _ = a2.observe(1_000, 99.99, 100.01, 10.0, 10.0, &cfg).unwrap();
    let obs3 = a2.observe(1_020, 99.99, 100.02, 10.0, 50.0, &cfg).unwrap();
    assert!(obs3.ask_l1_collapsed && !obs3.bid_l1_collapsed);
}

#[test]
fn sweep_tracker_buckets_prevent_dust_eviction_and_l1_collapse_fires_at_t0() {
    let mut tracker = DirectionalSweepTracker::new();
    tracker.record(1_000, false, 10_000.0);
    for i in 1..=40_u64 {
        tracker.record(1_000 + i * 5, false, 1.0);
    }
    let (usd, cnt) = tracker.burst_stats(1_250, 500, true);
    assert!(
        usd >= 10_040.0,
        "dust prints must not evict $10k sweep: {usd}"
    );
    assert_eq!(cnt, 41);

    let mut anchor = RefWindowAnchor::new();
    let shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.5,
        require_exceed_target_half_spread: true,
        require_lead_book_collapse: true,
        lead_l1_collapse_ratio: 0.40,
        ..LeadVenueCancelShieldConfig::default()
    });
    let empty = DirectionalSweepTracker::new();
    let obs0 = anchor
        .observe(1_000, 99.99, 100.01, 100.0, 100.0, &shield.cfg())
        .unwrap();
    assert_eq!(
        shield.check_ref_anchor_sides(&obs0, 99.98, 100.02, 1_000, &empty, &empty),
        (false, false)
    );
    // Lead venue sweep-through (cur_ask 99.96 <= prev_bid 99.99) triggers bid cancel at t=0 with 0 prints!
    let obs1 = anchor
        .observe(1_020, 99.94, 99.96, 100.0, 100.0, &shield.cfg())
        .unwrap();
    assert!(obs1.bid_l1_collapsed);
    assert_eq!(
        shield.check_ref_anchor_sides(&obs1, 99.98, 100.02, 1_020, &empty, &empty),
        (true, false)
    );

    // 2-step toxic sequence over shared 250ms window:
    // Step 1 (t=2_040): -1.0bp move with 80% bid depletion (20 -> 4) sets collapse memory (< 1.5bp, no cancel yet).
    // Step 2 (t=2_080): another -0.8bp (-1.8bp cumulative) with slightly thicker bid (5 > 4, ask > prev_bid) fires!
    let mut anchor2 = RefWindowAnchor::new();
    let _ = anchor2
        .observe(2_000, 99.99, 100.01, 20.0, 20.0, &shield.cfg())
        .unwrap();
    let step1 = anchor2
        .observe(2_040, 99.98, 100.00, 4.0, 20.0, &shield.cfg())
        .unwrap();
    assert!(step1.bid_l1_collapsed);
    assert_eq!(
        shield.check_ref_anchor_sides(&step1, 99.99, 100.01, 2_040, &empty, &empty),
        (false, false)
    );
    let step2 = anchor2
        .observe(2_080, 99.972, 99.992, 5.0, 20.0, &shield.cfg())
        .unwrap();
    assert!(step2.bid_l1_collapsed);
    assert_eq!(
        shield.check_ref_anchor_sides(&step2, 99.99, 100.01, 2_080, &empty, &empty),
        (true, false)
    );
    anchor2.reset_side(true, step2.cur_mid);
    let quiet = anchor2
        .observe(2_100, 99.972, 99.992, 5.0, 20.0, &shield.cfg())
        .unwrap();
    assert!(!quiet.bid_l1_collapsed);
}

#[test]
fn decoupled_concentration_and_ex_self_drag_guard_do_not_cancel_on_profitable_sparse_arm() {
    let mut meta = LagrangianTurnoverController::new(LagrangianControllerConfig {
        target_turnover_usd_per_min: 100_000.0,
        loss_budget_usd: 1_000.0,
        step_size: 0.5,
        max_lambda: 6.0,
        loss_penalty_gain: 2.0,
        max_symbol_pnl_share: Some(0.45),
        concentration_penalty_gain: 4.0,
        concentration_min_portfolio_turnover_usd: 5_000.0,
        concentration_quote_taper_floor: None, // auto-resolves to 0.25
        enable_losing_arm_drag_guard: true,
        ..LagrangianControllerConfig::default()
    });
    // Profitable META with zero fills in this second (inst_rate=0 -> lambda gradient=-2.0) and 60% PnL share.
    meta.observe_arm_window_ewma(ArmWindowObservation {
        dt_ms: 1_000,
        inst_rate_per_min: 0.0,
        realized_loss_usd: 0.0,
        arm_turnover_usd: 6_000.0,
        port_turnover_usd: 10_000.0,
        arm_pnl_usd: 60.0,
        port_pos_pnl_usd: 100.0,
        port_total_pnl_usd: 50.0,
        max_arm_pnl_usd: 60.0,
    });
    assert!(meta.conc_spread_bps() > 0.0);
    assert!(meta.spread_adjustment_bps() > 0.0);
    assert!(
        meta.quote_size_scale() < 1.0 && meta.quote_size_scale() >= 0.25,
        "default taper floor 0.25 must engage without explicit floor config: {}",
        meta.quote_size_scale()
    );

    // Losing AAPL arm when Ex-Top1 is HEALTHY (> 0) must NOT trigger drag_guard!
    let mut aapl = LagrangianTurnoverController::new(LagrangianControllerConfig {
        max_symbol_pnl_share: Some(0.45),
        enable_losing_arm_drag_guard: true,
        losing_arm_drag_gain: 2.0,
        ..LagrangianControllerConfig::default()
    });
    aapl.observe_arm_window_ewma(ArmWindowObservation {
        dt_ms: 1_000,
        inst_rate_per_min: 1_000.0,
        realized_loss_usd: 2.0,
        arm_turnover_usd: 2_000.0,
        port_turnover_usd: 10_000.0,
        arm_pnl_usd: -2.0,
        port_pos_pnl_usd: 17.0,
        port_total_pnl_usd: 15.0,
        max_arm_pnl_usd: 10.0, // ex_top1 = 15.0 - 10.0 = +5.0 > 0
    });
    assert_eq!(aapl.drag_spread_bps(), 0.0);
    assert_eq!(aapl.quote_size_scale(), 1.0);

    // Losing AAPL arm while Ex-Top1 <= 0 triggers drag widening & taper.
    aapl.observe_arm_window_ewma(ArmWindowObservation {
        dt_ms: 1_000,
        inst_rate_per_min: 1_000.0,
        realized_loss_usd: 2.0,
        arm_turnover_usd: 2_000.0,
        port_turnover_usd: 10_000.0,
        arm_pnl_usd: -2.0,
        port_pos_pnl_usd: 10.0,
        port_total_pnl_usd: 8.0,
        max_arm_pnl_usd: 10.0, // ex_top1 = 8.0 - 10.0 = -2.0 <= 0
    });
    assert!(aapl.drag_spread_bps() > 0.0);
    assert!(aapl.quote_size_scale() < 1.0);
}

#[test]
fn compute_print_fill_qty_conserves_rem_print_across_queue_ahead() {
    // At touch: q=7, ord_qty=5, print=10 -> 7 absorbed by queue ahead, 3 filled, 0 left in rem_print.
    let mut rem = 10.0;
    let mut qa = 7.0;
    let fill = compute_print_fill_qty(QuoteSide::Bid, 100.0, 5.0, 1e-6, 100.0, &mut rem, &mut qa);
    assert!((fill - 3.0).abs() < 1e-12);
    assert!((qa - 0.0).abs() < 1e-12);
    assert!((rem - 0.0).abs() < 1e-12);

    // At touch with surplus: q=7, ord_qty=5, print=15 -> 7 queue + 5 fill = 12 consumed, 3 left.
    let mut rem2 = 15.0;
    let mut qa2 = 7.0;
    let fill2 =
        compute_print_fill_qty(QuoteSide::Bid, 100.0, 5.0, 1e-6, 100.0, &mut rem2, &mut qa2);
    assert!((fill2 - 5.0).abs() < 1e-12);
    assert!((qa2 - 0.0).abs() < 1e-12);
    assert!((rem2 - 3.0).abs() < 1e-12);

    // Sub-queue print: q=7, print=4 -> 0 fill, q=3, rem=0.
    let mut rem3 = 4.0;
    let mut qa3 = 7.0;
    let fill3 =
        compute_print_fill_qty(QuoteSide::Bid, 100.0, 5.0, 1e-6, 100.0, &mut rem3, &mut qa3);
    assert_eq!(fill3, 0.0);
    assert!((qa3 - 3.0).abs() < 1e-12);
    assert_eq!(rem3, 0.0);

    // Trade-through consumes fill from rem_print directly and clears stale queue_ahead.
    let mut rem4 = 6.0;
    let mut qa4 = 10.0;
    let fill4 =
        compute_print_fill_qty(QuoteSide::Bid, 100.0, 4.0, 1e-6, 99.95, &mut rem4, &mut qa4);
    assert!((fill4 - 4.0).abs() < 1e-12);
    assert_eq!(qa4, 0.0);
    assert!((rem4 - 2.0).abs() < 1e-12);
}

#[test]
fn track03_net_beta_cap_blocks_excess_same_side_across_arms_and_cancels_on_breach() {
    let mut cfg = t3_session(0, None).config().clone();
    let mut arm0 = cfg.arms[0].clone();
    arm0.symbol_id = 1;
    arm0.symbol = "ARM0".to_string();
    let mut arm1 = arm0.clone();
    arm1.symbol_id = 2;
    arm1.symbol = "ARM1".to_string();
    cfg.allowlisted_symbols = vec!["ARM0".to_string(), "ARM1".to_string()];
    cfg.arms = vec![arm0, arm1];
    cfg.capacity = Some(Track03CapacityConfig {
        portfolio_max_net_notional_usd: Some(250.0),
        ..Track03CapacityConfig::default()
    });
    let mut session = Track03ShadowSession::new(cfg, 20_500).unwrap();
    let touch = Track03Touch {
        bid: 99.95,
        ask: 100.05,
        bid_sz: 50.0,
        ask_sz: 50.0,
        recv_ms: 1_000,
    };
    let o0 = session
        .on_target_bbo(1, 1_000, touch, 20_500)
        .unwrap()
        .unwrap();
    assert_eq!(o0.placed, 2); // Arm 0 places bid ($200) and ask ($200) within $250 net cap.
    let o1 = session
        .on_target_bbo(2, 1_000, touch, 20_500)
        .unwrap()
        .unwrap();
    // Arm 1 is blocked on BOTH same-side bids and asks ($200+$200 > $250).
    assert_eq!(o1.placed, 0);

    // Fill Arm 0 bid for 2.0 contracts (+$200 long pos), leaving ask resting (-$200 -> +$200 short_net_wc if flat).
    assert!(
        session
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1,
                recv_ms: 1_010,
                now_ms: 1_010,
                utc_day: 20_500,
                price: 99.90,
                size: 2.0,
                is_buy_aggressor: false,
            })
            .unwrap()
    );
    // Now signed net is +$200: Arm 1 opening ASK has short_net_wc = -$200, so opening ASK is admitted,
    // while opening BID (long_net_wc = +$200, +$200 > $250) stays blocked!
    let t2 = Track03Touch {
        recv_ms: 1_020,
        ..touch
    };
    let o2 = session
        .on_target_bbo(2, 1_020, t2, 20_500)
        .unwrap()
        .unwrap();
    assert_eq!(o2.placed, 1);

    // Arm 0 has +$200 long pos and reserve_cancel_headroom=true (default); its reduce-only ASK exit
    // MUST bypass the net cap when repriced past max_queue_keep_ticks (100.05 -> 99.95).
    let o0_exit = session
        .on_target_bbo(
            1,
            1_030,
            Track03Touch {
                bid: 99.85,
                ask: 99.95,
                recv_ms: 1_030,
                ..touch
            },
            20_500,
        )
        .unwrap()
        .unwrap();
    assert!(o0_exit.placed >= 1);
    assert!(o0_exit.resting_orders >= 1);

    let rep = session.report();
    assert_eq!(rep.capacity.portfolio_net_cap_usd, Some(250.0));
    assert!(rep.capacity.portfolio_net_cap_blocked_entries >= 3);
    assert!((rep.capacity.peak_portfolio_signed_net_abs_usd - 200.0).abs() < 1.0);
}
