use aleph_tx::strategy::defense_fsm::{
    DefenseFsmConfig, DefenseState, DefenseTelemetrySnapshot, ResetBlockedReason,
};
use aleph_tx::strategy::queue_priority_mm::QueuePriorityMmConfig;
use aleph_tx::strategy::track_shadow::{
    Track03ArmShadowConfig, Track03RefPrintInput, Track03ShadowConfig, Track03ShadowSession,
    Track03Touch, Track03TradePrintInput, UtcSession,
};
use aleph_tx::strategy::track03_shield::{
    ArmWindowObservation, DirectionalSweepTracker, LagrangianControllerConfig,
    LagrangianTurnoverController, LeadVenueCancelShield, LeadVenueCancelShieldConfig,
    RefWindowAnchor,
};

fn base_track03_cfg(lagrangian: Option<LagrangianControllerConfig>) -> Track03ShadowConfig {
    Track03ShadowConfig {
        capital_usd: 10_000.0,
        daily_loss_limit_pct: 0.05,
        daily_loss_state_path: None,
        allowlisted_symbols: vec!["AAPL".to_string()],
        defense: None,
        declared_end_ms: None,
        terminal_drain_ms: None,
        capacity: None,
        arms: vec![Track03ArmShadowConfig {
            symbol: "AAPL".to_string(),
            symbol_id: 1006,
            target_exchange_id: 2,
            ref_exchange_ids: vec![7],
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            rebate_bps: 0.0,
            queue_ahead_fraction: 0.0,
            max_l1_depth_fraction: 0.50,
            ioc_exit_delay_ms: 0,
            cancel_delay_ms: 0,
            lagrangian_controller: lagrangian,
            allowed_utc_sessions: Some(vec![
                UtcSession::OvernightAsia,
                UtcSession::UsExtended,
                UtcSession::Weekend,
                UtcSession::UsRth,
            ]),
            account_fee_status: "public_tier0_unverified".to_string(),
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
                lead_cancel_threshold_bps: 50.0,
                max_queue_keep_ticks: 3,
                sweep_print_pull_ratio: 0.75,
                sweep_cooldown_ms: 1_200,
                submit_rtt_ms: 0.0,
                as_inventory_skew_gamma: 2.0,
                vol_spread_mult: 0.5,
                directional_markout_skew_mult: 1.0,
                quiet_regime_min_spread_to_vol: 0.80,
                quiet_regime_max_entry_vol_bps: None,
                max_book_age_ms: 500,
                max_session_loss_usd: 50.0,
                max_inventory_hold_ms: 15_000,
                require_fresh_reference: false,
                ..QueuePriorityMmConfig::default()
            },
            ..Track03ArmShadowConfig::default()
        }],
    }
}

#[test]
fn sweep_tracker_and_anchor_1ms_ring_have_exact_boundaries() {
    let mut tracker = DirectionalSweepTracker::new();
    tracker.record(1_000, false, 1_000.0);
    tracker.record(1_049, false, 1.0);
    let (usd1, cnt1) = tracker.burst_stats(1_501, 500, true);
    assert!(
        (usd1 - 1.0).abs() <= 1e-9 && cnt1 == 1,
        "t=1000 must drop out at t=1501 while t=1049 survives: usd={usd1}, cnt={cnt1}"
    );
    tracker.record(1_501, false, 1.0);
    let (usd2, cnt2) = tracker.burst_stats(1_501, 500, true);
    assert!((usd2 - 2.0).abs() <= 1e-9 && cnt2 == 2);

    tracker.record(502, false, 7.0);
    let (usd3, cnt3) = tracker.burst_stats(1_501, 1_000, true);
    assert!((usd3 - 1_009.0).abs() <= 1e-9 && cnt3 == 4);

    let mut anchor = RefWindowAnchor::new();
    let cfg = LeadVenueCancelShieldConfig {
        anchor_window_ms: 500,
        ..LeadVenueCancelShieldConfig::default()
    };
    let _ = anchor
        .observe(1_000, 100.09, 100.11, 20.0, 20.0, &cfg)
        .unwrap();
    let obs = anchor
        .observe(1_450, 99.99, 100.01, 20.0, 20.0, &cfg)
        .unwrap();
    assert!((obs.rolling_max_mid - 100.10).abs() <= 1e-9);
}

#[test]
fn l1_collapse_rejects_dust_thinning_and_forbids_zero_print_surge() {
    let shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.0,
        require_lead_book_collapse: true,
        require_sweep_surge: false,
        lead_l1_collapse_ratio: 0.40,
        ..LeadVenueCancelShieldConfig::default()
    });
    let mut anchor = RefWindowAnchor::new();
    let _ = anchor
        .observe(1_000, 99.99, 100.01, 100.0, 100.0, &shield.cfg())
        .unwrap();
    let dust = anchor
        .observe(1_010, 99.98, 100.00, 99.99, 100.0, &shield.cfg())
        .unwrap();
    assert!(
        !dust.bid_l1_collapsed,
        "0.01% dust thinning must not trigger 40% collapse"
    );

    let surge_shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.0,
        require_sweep_surge: true,
        require_lead_book_collapse: false,
        min_sweep_burst_prints: 0,
        min_sweep_burst_notional_usd: 0.0,
        ..LeadVenueCancelShieldConfig::default()
    });
    assert_eq!(surge_shield.cfg().min_sweep_burst_prints, 1);
    let empty = DirectionalSweepTracker::new();
    assert_eq!(
        surge_shield.check_ref_anchor_sides(&dust, 99.95, 100.05, 1_010, &empty, &empty),
        (false, false)
    );

    let mut bad_cfg = base_track03_cfg(None);
    bad_cfg.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
        require_sweep_surge: true,
        min_sweep_burst_prints: 0,
        min_sweep_burst_notional_usd: 0.0,
        ..LeadVenueCancelShieldConfig::default()
    });
    assert!(Track03ShadowSession::new(bad_cfg.clone(), 20_500).is_err());

    bad_cfg.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
        anchor_window_ms: 1_200,
        ..LeadVenueCancelShieldConfig::default()
    });
    assert!(Track03ShadowSession::new(bad_cfg, 20_500).is_err());

    let mut ctrl = LagrangianTurnoverController::new(LagrangianControllerConfig {
        max_symbol_pnl_share: Some(0.10),
        concentration_penalty_gain: 100.0,
        concentration_min_portfolio_turnover_usd: 100.0,
        concentration_quote_taper_floor: Some(0.02),
        ..LagrangianControllerConfig::default()
    });
    ctrl.observe_arm_window_ewma(ArmWindowObservation {
        dt_ms: 60_000,
        inst_rate_per_min: 0.0,
        realized_loss_usd: 0.0,
        arm_turnover_usd: 1_000.0,
        port_turnover_usd: 1_000.0,
        arm_pnl_usd: 100.0,
        port_pos_pnl_usd: 100.0,
        port_total_pnl_usd: 100.0,
        max_arm_pnl_usd: 100.0,
    });
    assert!((ctrl.quote_size_scale() - 0.02).abs() <= 1e-9);
}

#[test]
fn lead_first_delayed_sweep_cancels_immediately_and_shm_cross_does_not_forge_sweep() {
    let mk_session = || {
        let mut cfg = base_track03_cfg(None);
        cfg.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
            adverse_move_bps: 1.5,
            require_sweep_surge: true,
            require_lead_book_collapse: false,
            sweep_burst_window_ms: 500,
            min_sweep_burst_notional_usd: 50.0,
            min_sweep_burst_prints: 1,
            anchor_window_ms: 500,
            ..LeadVenueCancelShieldConfig::default()
        });
        let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();
        let _ = sess.on_reference_touch(
            1006,
            7,
            1_000,
            Track03Touch {
                bid: 99.99,
                ask: 100.01,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 1_000,
            },
        );
        // Same-ms L1 size drop (50 -> 5) is NOT dropped by last_sample dedup.
        assert!(sess.on_reference_touch(
            1006,
            7,
            1_000,
            Track03Touch {
                bid: 99.99,
                ask: 100.01,
                bid_sz: 5.0,
                ask_sz: 50.0,
                recv_ms: 1_000,
            },
        ));
        let _ = sess.on_target_bbo(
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
        );
        // Lead moves down -4 bps BEFORE sweep prints exist -> no cancel yet.
        let _ = sess.on_reference_touch(
            1006,
            7,
            1_020,
            Track03Touch {
                bid: 99.95,
                ask: 99.97,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 1_020,
            },
        );
        assert_eq!(sess.report().lead_shield_cancels, 0);
        sess
    };

    let mut s_ref = mk_session();
    assert!(
        !s_ref.on_reference_trade_print_with_recv(Track03RefPrintInput {
            symbol_id: 1006,
            exchange_id: 7,
            now_ms: 1_120,
            recv_ms: 1_125,
            price: 99.96,
            size: 1.0,
            is_buy_aggressor: false,
        })
    );
    assert!(
        s_ref.on_reference_trade_print_with_recv(Track03RefPrintInput {
            symbol_id: 1006,
            exchange_id: 7,
            now_ms: 1_120,
            recv_ms: 1_120,
            price: 99.96,
            size: 1.0,
            is_buy_aggressor: false,
        })
    );
    assert!(s_ref.report().lead_shield_cancels >= 1);

    let mut s_tgt = mk_session();
    let _ = s_tgt.on_trade_print(Track03TradePrintInput {
        symbol_id: 1006,
        now_ms: 1_120,
        price: 99.98,
        size: 1.0,
        is_buy_aggressor: false,
        recv_ms: 1_120,
        utc_day: 20_500,
    });
    assert!(s_tgt.report().lead_shield_cancels >= 1);

    let mut s_shm = mk_session();
    let _ = s_shm.on_bbo_cross_diagnostic(
        1006,
        1_120,
        Track03Touch {
            bid: 99.90,
            ask: 99.94,
            bid_sz: 5.0,
            ask_sz: 5.0,
            recv_ms: 1_120,
        },
        20_500,
    );
    assert_eq!(s_shm.report().lead_shield_cancels, 0);
}

#[test]
fn keep_action_cancels_oversized_resting_quotes_while_preserving_reduce_only() {
    let mut cfg = base_track03_cfg(Some(LagrangianControllerConfig {
        max_symbol_pnl_share: Some(0.10),
        concentration_penalty_gain: 50.0,
        concentration_min_portfolio_turnover_usd: 100.0,
        concentration_quote_taper_floor: Some(0.40),
        ..LagrangianControllerConfig::default()
    }));
    cfg.arms[0].strategy.as_inventory_skew_gamma = 0.0;
    cfg.arms[0].strategy.sweep_cooldown_ms = 0;
    cfg.arms[0].strategy.max_inventory_hold_ms = 120_000;
    let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();

    let touch_at = |ts_ms: u64| Track03Touch {
        bid: 99.95,
        ask: 100.05,
        bid_sz: 50.0,
        ask_sz: 50.0,
        recv_ms: ts_ms,
    };
    let step1 = sess
        .on_target_bbo(1006, 1_000, touch_at(1_000), 20_500)
        .unwrap()
        .unwrap();
    assert_eq!(step1.placed, 2);

    // Complete 1 round trip (+2.0 buy, -2.0 sell) inside initial <1000ms window to log profit & turnover >= $100.
    assert!(
        sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: 1_100,
            price: 99.90,
            size: 2.0,
            is_buy_aggressor: false,
            recv_ms: 1_100,
            utc_day: 20_500,
        })
        .unwrap()
    );
    assert!(
        sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: 1_200,
            price: 100.10,
            size: 2.0,
            is_buy_aggressor: true,
            recv_ms: 1_200,
            utc_day: 20_500,
        })
        .unwrap()
    );
    // Re-post unscaled bid & ask (dt = 300 < 1000ms), buy 2.00 -> pure reduce-only Ask(2.00) + entry Bid(2.00).
    let _ = sess.on_target_bbo(1006, 1_300, touch_at(1_300), 20_500);
    assert!(
        sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: 1_400,
            price: 99.90,
            size: 2.0,
            is_buy_aggressor: false,
            recv_ms: 1_400,
            utc_day: 20_500,
        })
        .unwrap()
    );
    let step_repost = sess
        .on_target_bbo(1006, 1_500, touch_at(1_500), 20_500)
        .unwrap()
        .unwrap();
    assert_eq!(step_repost.placed, 1);
    assert_eq!(step_repost.resting_orders, 2);

    // At t=61_500 (dt >= 60s), concentration penalty lowers quote_size_scale to 0.40:
    // Keep cancels oversized entry Bid (2.00 > 0.80) while preserving pure reduce-only Ask (2.00 <= pos 2.00)!
    let step_taper = sess
        .on_target_bbo(1006, 61_500, touch_at(61_500), 20_500)
        .unwrap()
        .unwrap();
    assert!(
        step_taper.cancelled >= 1,
        "oversized Keep entry quote must be cancelled under concentration taper: {step_taper:?}"
    );
    assert!(
        step_taper.kept >= 1,
        "pure reduce-only Keep closing quote must remain resting: {step_taper:?}"
    );
}

#[test]
fn keep_action_respects_size_hysteresis_without_churning_queue() {
    for (taper_floor, expect_cancel) in [(0.85_f64, false), (0.40_f64, true)] {
        let mut cfg = base_track03_cfg(Some(LagrangianControllerConfig {
            max_symbol_pnl_share: Some(0.10),
            concentration_penalty_gain: 0.0,
            concentration_min_portfolio_turnover_usd: 100.0,
            concentration_quote_taper_floor: Some(taper_floor),
            keep_size_hysteresis_ratio: 0.25,
            ..LagrangianControllerConfig::default()
        }));
        cfg.arms[0].strategy.as_inventory_skew_gamma = 0.0;
        cfg.arms[0].strategy.sweep_cooldown_ms = 0;
        cfg.arms[0].strategy.max_inventory_hold_ms = 120_000;
        let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();

        let touch_at = |ts_ms: u64| Track03Touch {
            bid: 99.95,
            ask: 100.05,
            bid_sz: 50.0,
            ask_sz: 50.0,
            recv_ms: ts_ms,
        };
        let _ = sess.on_target_bbo(1006, 1_000, touch_at(1_000), 20_500);
        for (ts_ms, px, is_buy_agg) in [(1_100_u64, 99.90, false), (1_200, 100.10, true)] {
            assert!(
                sess.on_trade_print(Track03TradePrintInput {
                    symbol_id: 1006,
                    now_ms: ts_ms,
                    price: px,
                    size: 2.0,
                    is_buy_aggressor: is_buy_agg,
                    recv_ms: ts_ms,
                    utc_day: 20_500,
                })
                .unwrap()
            );
        }
        let _ = sess.on_target_bbo(1006, 1_300, touch_at(1_300), 20_500);
        assert!(
            sess.on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: 1_400,
                price: 99.90,
                size: 2.0,
                is_buy_aggressor: false,
                recv_ms: 1_400,
                utc_day: 20_500,
            })
            .unwrap()
        );
        let repost = sess
            .on_target_bbo(1006, 1_500, touch_at(1_500), 20_500)
            .unwrap()
            .unwrap();
        assert_eq!(repost.resting_orders, 2);

        let step = sess
            .on_target_bbo(1006, 61_500, touch_at(61_500), 20_500)
            .unwrap()
            .unwrap();
        if expect_cancel {
            assert!(
                step.cancelled >= 1,
                "expected cancel at floor={taper_floor}: {step:?}"
            );
        } else {
            assert_eq!(
                step.cancelled, 0,
                "expected hysteresis keep at floor={taper_floor}: {step:?}"
            );
            assert_eq!(step.kept, 2);
            assert_eq!(step.resting_orders, 2);
        }
    }
}

#[test]
fn compact_sweep_tracker_and_anchor_conserve_notional_under_heavy_burst_and_rebase() {
    // 1) >60 distinct-ms prints within 500ms after a $10k sweep conserve total notional and
    //    never evict the $10k sweep.
    let mut tracker = DirectionalSweepTracker::new();
    tracker.record(1_000, false, 10_000.0);
    for i in 1..=75_u64 {
        tracker.record(1_000 + i * 2, false, 1.0);
    }
    let (usd, cnt) = tracker.burst_stats(1_150, 500, true);
    assert!(
        (usd - 10_075.0).abs() <= 1e-9,
        "must conserve all notional under >60 distinct-ms dust storm: {usd}"
    );
    assert_eq!(cnt, 76);

    // 2) Long-horizon >12 day jump rebases cleanly without i32 overflow.
    let jump_ts = 1_000 + 1_100_000_000_u64;
    tracker.record(jump_ts, false, 250.0);
    tracker.record(jump_ts + 25, false, 50.0);
    let (jump_usd, jump_cnt) = tracker.burst_stats(jump_ts + 25, 500, true);
    assert!((jump_usd - 300.0).abs() <= 1e-9);
    assert_eq!(jump_cnt, 2);

    // 3) >48 strictly monotone dropping ticks within 500ms preserve the exact t=1000 peak.
    let mut anchor = RefWindowAnchor::new();
    let cfg = LeadVenueCancelShieldConfig {
        anchor_window_ms: 500,
        ..LeadVenueCancelShieldConfig::default()
    };
    for i in 0..=60_u64 {
        let mid = 100.60 - (i as f64) * 0.01;
        let obs = anchor
            .observe(1_000 + i * 5, mid - 0.01, mid + 0.01, 20.0, 20.0, &cfg)
            .unwrap();
        assert!((obs.rolling_max_mid - 100.60).abs() <= 1e-9);
    }
}

#[test]
fn track03_multi_arm_defense_fsm_preserves_bit_identical_additivity() {
    let mut base_cfg = base_track03_cfg(None);
    base_cfg.arms[0].strategy.min_penny_spread_ticks = 4;
    base_cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    base_cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    base_cfg.arms[0]
        .strategy
        .markout_shield_adverse_threshold_bps = 0.0;
    base_cfg.arms[0].strategy.max_book_age_ms = 5_000;
    base_cfg.arms[0].strategy.max_inventory_hold_ms = 120_000;

    base_cfg.defense = Some(DefenseFsmConfig {
        min_dwell_ms: 3_000,
        side_defense_adverse_markout_bps: 1.5,
        reduce_only_adverse_markout_bps: 15.0,
        caution_vol_shock_ratio: 25.0,
        reduce_only_vol_shock_ratio: 50.0,
        halt_vol_shock_ratio: 100.0,
        caution_feed_gap_ms: 2_500,
        caution_feed_staleness_ms: 5_000,
        reduce_only_feed_staleness_ms: 10_000,
        halt_feed_staleness_ms: 20_000,
        caution_size_scale: 0.50,
        recovery_hysteresis_ratio: 0.80,
        ..DefenseFsmConfig::default()
    });

    let mut clean_arm = base_cfg.arms[0].clone();
    clean_arm.symbol = "SYM_CLEAN".to_string();
    clean_arm.symbol_id = 1006;
    let mut toxic_arm = base_cfg.arms[0].clone();
    toxic_arm.symbol = "SYM_TOXIC".to_string();
    toxic_arm.symbol_id = 1007;

    let mut combined_cfg = base_cfg.clone();
    combined_cfg.allowlisted_symbols = vec!["SYM_CLEAN".to_string(), "SYM_TOXIC".to_string()];
    combined_cfg.arms = vec![clean_arm.clone(), toxic_arm.clone()];

    let mut clean_cfg = base_cfg.clone();
    clean_cfg.allowlisted_symbols = vec!["SYM_CLEAN".to_string()];
    clean_cfg.arms = vec![clean_arm];

    let mut toxic_cfg = base_cfg;
    toxic_cfg.allowlisted_symbols = vec!["SYM_TOXIC".to_string()];
    toxic_cfg.arms = vec![toxic_arm];

    #[derive(Clone, Copy)]
    enum Ev {
        Bbo {
            sid: u16,
            ts: u64,
            bid: f64,
            ask: f64,
        },
        Print {
            sid: u16,
            ts: u64,
            px: f64,
            sz: f64,
            buy_agg: bool,
        },
    }
    let t0 = 1_795_564_800_000_u64;
    let day = 20_790_i32;
    let touch = |b: f64, a: f64, ts: u64| Track03Touch {
        bid: b,
        ask: a,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: ts,
    };

    let mut stream = vec![
        Ev::Bbo {
            sid: 1006,
            ts: t0,
            bid: 99.95,
            ask: 100.05,
        },
        Ev::Bbo {
            sid: 1007,
            ts: t0,
            bid: 99.95,
            ask: 100.05,
        },
        // Toxic arm fills Bid, then drops -14 bps -> enters SideDefense(Buy) at t0+1200.
        Ev::Print {
            sid: 1007,
            ts: t0 + 100,
            px: 99.94,
            sz: 2.0,
            buy_agg: false,
        },
        Ev::Bbo {
            sid: 1007,
            ts: t0 + 1_200,
            bid: 99.82,
            ask: 99.86,
        },
    ];
    // Dense healthy ticks + round trip on SYM_CLEAN past min_dwell_ms = 3_000ms.
    for k in 1..=8_u64 {
        let ts = t0 + 1_000 + k * 500;
        stream.push(Ev::Bbo {
            sid: 1006,
            ts,
            bid: 99.95,
            ask: 100.05,
        });
        if k == 1 {
            stream.push(Ev::Print {
                sid: 1006,
                ts: ts + 50,
                px: 99.94,
                sz: 2.0,
                buy_agg: false,
            });
        } else if k == 2 {
            stream.push(Ev::Print {
                sid: 1006,
                ts: ts + 50,
                px: 100.06,
                sz: 2.0,
                buy_agg: true,
            });
        }
    }
    // Toxic arm resumes after 3,500ms gap (>= 2,500ms caution gap) + toxic bid print after SYM_CLEAN healthy ticks.
    stream.push(Ev::Bbo {
        sid: 1007,
        ts: t0 + 4_700,
        bid: 99.82,
        ask: 99.86,
    });
    stream.push(Ev::Print {
        sid: 1007,
        ts: t0 + 4_800,
        px: 99.81,
        sz: 2.0,
        buy_agg: false,
    });
    stream.push(Ev::Bbo {
        sid: 1007,
        ts: t0 + 5_100,
        bid: 99.82,
        ask: 99.86,
    });

    let run = |cfg: Track03ShadowConfig| {
        let mut sess = Track03ShadowSession::new(cfg, day).unwrap();
        for ev in &stream {
            match *ev {
                Ev::Bbo { sid, ts, bid, ask } => {
                    let _ = sess.on_target_bbo(sid, ts, touch(bid, ask, ts), day);
                }
                Ev::Print {
                    sid,
                    ts,
                    px,
                    sz,
                    buy_agg,
                } => {
                    let _ = sess.on_trade_print(Track03TradePrintInput {
                        symbol_id: sid,
                        now_ms: ts,
                        price: px,
                        size: sz,
                        is_buy_aggressor: buy_agg,
                        recv_ms: ts,
                        utc_day: day,
                    });
                }
            }
        }
        sess.report()
    };

    let rep_both = run(combined_cfg);
    let rep_clean = run(clean_cfg);
    let rep_toxic = run(toxic_cfg);

    let c_both = rep_both
        .arms
        .iter()
        .find(|a| a.symbol == "SYM_CLEAN")
        .unwrap();
    let t_both = rep_both
        .arms
        .iter()
        .find(|a| a.symbol == "SYM_TOXIC")
        .unwrap();
    let c_solo = &rep_clean.arms[0];
    let t_solo = &rep_toxic.arms[0];

    assert_eq!(c_both.defense_transitions, 0);
    assert_eq!(c_both.defense_blocked_entries, 0);
    assert!(t_both.defense_transitions >= 1);
    assert!(t_both.defense_blocked_entries >= 1);

    for (b, s, name) in [(c_both, c_solo, "SYM_CLEAN"), (t_both, t_solo, "SYM_TOXIC")] {
        assert_eq!(b.fills, s.fills, "{name} fills");
        assert_eq!(b.cancels, s.cancels, "{name} cancels");
        assert_eq!(
            b.defense_transitions, s.defense_transitions,
            "{name} defense_transitions"
        );
        assert_eq!(
            b.defense_blocked_entries, s.defense_blocked_entries,
            "{name} defense_blocked_entries"
        );
        assert!(
            (b.maker_volume_usd - s.maker_volume_usd).abs() <= 1e-12,
            "{name} vol"
        );
        assert!(
            (b.realized_pnl_usd - s.realized_pnl_usd).abs() <= 1e-12,
            "{name} realized"
        );
        assert!(
            (b.unrealized_pnl_usd - s.unrealized_pnl_usd).abs() <= 1e-12,
            "{name} unrealized"
        );
    }
}

#[test]
fn on_trade_print_triggers_shield_cancel_immediately_after_prior_lead_move() {
    let mut cfg = base_track03_cfg(None);
    cfg.arms[0].lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
        adverse_move_bps: 2.0,
        anchor_window_ms: 500,
        min_sweep_burst_notional_usd: 100.0,
        min_sweep_burst_prints: 1,
        require_lead_book_collapse: false,
        ..LeadVenueCancelShieldConfig::default()
    });
    let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();
    let touch = |bid: f64, ask: f64, ms: u64| Track03Touch {
        bid,
        ask,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: ms,
    };
    assert!(sess.on_reference_touch(1006, 7, 1_000, touch(99.98, 100.02, 1_000)));
    let _ = sess
        .on_target_bbo(1006, 1_000, touch(99.98, 100.02, 1_000), 20_500)
        .unwrap();
    // Lead venue drops by ~8 bps at t=1_050 (before target sweep).
    assert!(sess.on_reference_touch(1006, 7, 1_050, touch(99.90, 99.94, 1_050)));
    // Target aggressive sell sweep arrives at t=1_100 WITHOUT any subsequent ref BBO.
    let _ = sess
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: 1_100,
            price: 99.98,
            size: 2.0,
            is_buy_aggressor: false,
            recv_ms: 1_100,
            utc_day: 20_500,
        })
        .unwrap();
    assert!(
        sess.report().lead_shield_cancels >= 1,
        "lead-first + target sweep must trigger shield cancel immediately on on_trade_print"
    );
}

#[test]
fn anchor_deque_evicts_by_configured_window_not_1000ms() {
    let mut anchor = RefWindowAnchor::new();
    let cfg = LeadVenueCancelShieldConfig {
        anchor_window_ms: 250,
        ..LeadVenueCancelShieldConfig::default()
    };
    // 65 small downward steps at 12ms spacing span 768ms (> 250ms, < 1000ms).
    // Stale ticks outside [t_last - 250, t_last] must be evicted at head before filling the 48-slot deque
    // so recent ticks inside the 250ms window are NEVER dropped by interior compaction.
    let mut last_obs = None;
    let step = 12_u64;
    let n = 65_u64;
    for i in 0..n {
        let ts = 10_000 + i * step;
        let mid = 100.00 - (i as f64) * 0.01;
        last_obs = anchor.observe(ts, mid - 0.01, mid + 0.01, 20.0, 20.0, &cfg);
    }
    let obs = last_obs.expect("valid last observation");
    // Earliest sample within 250ms of t_last is i where (n - 1 - i) * 12 <= 250 -> i = 64 - 20 = 44.
    let expected_first_i = (n - 1) - (250 / step);
    let expected_max = 100.00 - (expected_first_i as f64) * 0.01;
    assert!(
        (obs.rolling_max_mid - expected_max).abs() <= 1e-9,
        "rolling_max_mid={} expected={expected_max}",
        obs.rolling_max_mid
    );
}

#[test]
fn sweep_tracker_stays_ms_exact_across_boundary_above_60_distinct_ms() {
    let mut tracker = DirectionalSweepTracker::new();
    // Large print right at boundary t=10_000, followed by 99 distinct-ms dust prints (100 > 60 slots).
    tracker.record(10_000, false, 10_000.0);
    for ts in 10_001..=10_099_u64 {
        tracker.record(ts, false, 1.0);
    }

    // At now=10_250 with 250ms window, t=10_000 IS inside [10_000, 10_250].
    let (in_usd, in_cnt) = tracker.burst_stats(10_250, 250, true);
    assert!((in_usd - 10_099.0).abs() <= 1e-9, "in_usd={in_usd}");
    assert_eq!(in_cnt, 100);

    // At now=10_251, t=10_000 MUST drop cleanly out of [10_001, 10_251] without coalescing into t=10_001!
    let (out_usd, out_cnt) = tracker.burst_stats(10_251, 250, true);
    assert!((out_usd - 99.0).abs() <= 1e-9, "out_usd={out_usd}");
    assert_eq!(out_cnt, 99);
}

#[test]
fn track03_acknowledge_defense_reset_is_atomic_across_multiple_arms() {
    let mut cfg = base_track03_cfg(None);
    cfg.arms[0].strategy.min_penny_spread_ticks = 4;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg.arms[0].strategy.quiet_regime_min_spread_to_vol = 0.0;
    cfg.arms[0].strategy.max_book_age_ms = 4_000;
    cfg.defense = Some(DefenseFsmConfig {
        min_dwell_ms: 3_000,
        halt_feed_staleness_ms: 5_000,
        caution_vol_shock_ratio: 25.0,
        reduce_only_vol_shock_ratio: 50.0,
        halt_vol_shock_ratio: 100.0,
        ..DefenseFsmConfig::default()
    });
    let arm0 = cfg.arms[0].clone();
    let mut arm1 = arm0.clone();
    arm1.symbol = "MSFT".to_string();
    arm1.symbol_id = 1007;
    cfg.allowlisted_symbols = vec!["AAPL".to_string(), "MSFT".to_string()];
    cfg.arms = vec![arm0, arm1];

    let t0 = 1_795_564_800_000_u64;
    let day = 20_790_i32;
    let touch = |ms: u64, recv_ms: u64| {
        let _ = ms;
        Track03Touch {
            bid: 99.95,
            ask: 100.05,
            bid_sz: 20.0,
            ask_sz: 20.0,
            recv_ms,
        }
    };
    let snap = |now_ms: u64| DefenseTelemetrySnapshot {
        now_ms,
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

    let mut sess = Track03ShadowSession::new(cfg, day).unwrap();
    assert!(
        sess.on_target_bbo(1006, t0, touch(t0, t0), day)
            .unwrap()
            .is_some()
    );
    assert!(
        sess.on_target_bbo(1007, t0, touch(t0, t0), day)
            .unwrap()
            .is_some()
    );

    // Halt arm 1006 at t0+6_000 (recv=t0 -> 6s stale), keep arm 1007 healthy at t0+6_000.
    assert!(
        sess.on_target_bbo(1006, t0 + 6_000, touch(t0 + 6_000, t0), day)
            .unwrap()
            .is_none()
    );
    assert!(
        sess.on_target_bbo(1007, t0 + 6_000, touch(t0 + 6_000, t0 + 6_000), day)
            .unwrap()
            .is_some()
    );
    assert_eq!(sess.defense_state(), Some(DefenseState::Halt));

    // Halt arm 1007 later at t0+8_000 (recv=t0+2_000 -> 6s stale).
    assert!(
        sess.on_target_bbo(1007, t0 + 8_000, touch(t0 + 8_000, t0 + 2_000), day)
            .unwrap()
            .is_none()
    );

    // At t0+9_500: arm 1006 dwell=3_500ms (>= 3_000ms), arm 1007 dwell=1_500ms (< 3_000ms).
    let t_mid = t0 + 9_500;
    let trans_arm0_before = sess.report().arms[0].defense_transitions;
    let blocked_arm0_before = sess.report().arms[0].defense_blocked_entries;
    assert_eq!(
        sess.acknowledge_defense_reset(&snap(t_mid)),
        Err(ResetBlockedReason::DwellNotElapsed {
            remaining_ms: 1_500
        })
    );
    assert_eq!(sess.defense_state(), Some(DefenseState::Halt));
    assert_eq!(sess.report().arms[0].defense_transitions, trans_arm0_before);

    // Prove arm 1006 was NOT partially reset: healthy tick at t_mid+100 must STILL block entries!
    let out_blocked = sess
        .on_target_bbo(1006, t_mid + 100, touch(t_mid + 100, t_mid + 100), day)
        .unwrap()
        .unwrap();
    assert_eq!(out_blocked.placed, 0);
    assert!(sess.report().arms[0].defense_blocked_entries > blocked_arm0_before);

    // Once all halted arms pass min_dwell_ms (t0+11_500 -> arm 1007 dwell=3_500ms), both reset atomically.
    let t_ok = t0 + 11_500;
    assert_eq!(
        sess.acknowledge_defense_reset(&snap(t_ok)),
        Ok(DefenseState::Normal)
    );
    assert_eq!(sess.defense_state(), Some(DefenseState::Normal));
    let out_resumed = sess
        .on_target_bbo(1006, t_ok + 100, touch(t_ok + 100, t_ok + 100), day)
        .unwrap()
        .unwrap();
    assert_eq!(out_resumed.placed, 2);
}
