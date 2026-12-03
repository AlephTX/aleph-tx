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
        concentration_quote_taper_floor: 0.30,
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
    assert_eq!(lag_cfg.concentration_quote_taper_floor, 1.0);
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
        declared_end_ms: None,
        terminal_drain_ms: None,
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
    let after_pacing = report_at(3_010);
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
