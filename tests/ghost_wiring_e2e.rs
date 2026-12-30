use aleph_tx::hedging::HedgeSide;
use aleph_tx::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, FundingClockSample, NormalizedLegBook,
    ResidualRecoveryPolicy,
};
use aleph_tx::strategy::basis_replay::{
    BasisReplayConfig, BasisReplayFrame, OrphanUnwindConfig, PortfolioReplayManifest,
    PortfolioSymbolSpec, ReplayExecutionLatencyConfig, ReplayExecutionMode,
    run_portfolio_basis_replay, run_same_kernel_basis_replay,
};
use aleph_tx::strategy::kalman_basis::SessionRegime;
use aleph_tx::strategy::lead_lag_taker::{LeadLagAction, LeadLagTakerConfig};
use aleph_tx::strategy::pipeline_driver::ReplayWindowSpec;
use aleph_tx::strategy::quant_alpha_v2::{
    MonotonicToxicityConfig, QuantAlphaV2Config, SectorResidualConfig, VolNormalizerConfig,
};
use aleph_tx::strategy::queue_priority_mm::QueuePriorityMmConfig;
use aleph_tx::strategy::relative_value::{
    Book, Level, MakerFirstConfig, MakerFirstEvent, PaperScenario, Strategy, run_maker_first,
};
use aleph_tx::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use aleph_tx::strategy::track_shadow::{
    LeadLagTouch, Track01ArmShadowConfig, Track01BboPairInput, Track01ShadowConfig,
    Track01ShadowSession, Track03ArmShadowConfig, Track03ShadowConfig, Track03ShadowSession,
    Track03Touch, Track03TradePrintInput, utc_day_from_ms,
};
use aleph_tx::strategy::track02_allocator::{
    EdgePerQuotaConfig, FundingCarryExitConfig, HybridHedgePlanner, L2DepthClipConfig,
    Track02ExtensionsConfig,
};
use aleph_tx::strategy::track03_shield::{LagrangianControllerConfig, LeadVenueCancelShieldConfig};
use aleph_tx::venues::VenueRegistry;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}
fn l2(now_ms: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let b: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, q)| (dec(p), dec(q))).collect();
    let a: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, q)| (dec(p), dec(q))).collect();
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b[0].0,
        bid_sz: b[0].1,
        ask_px: a[0].0,
        ask_sz: a[0].1,
        bids: b,
        asks: a,
    }
}

fn t1_base_cfg(quant_alpha: Option<QuantAlphaV2Config>) -> Track01ShadowConfig {
    let strat = LeadLagTakerConfig {
        theta_bps: 4.0,
        tau_ms: 2_000,
        hold_ms: 1_000,
        taker_delay_ms: 0,
        warmup_ms: 500,
        max_dev_bps: 200.0,
        ..LeadLagTakerConfig::default()
    };
    Track01ShadowConfig {
        replay_window: None,
        capital_usd: 10_000.0,
        daily_loss_limit_pct: 0.05,
        daily_loss_state_path: None,
        allowlisted_symbols: vec!["ETH".into(), "BTC".into()],
        arms: vec![
            Track01ArmShadowConfig {
                symbol: "ETH".into(),
                symbol_id: 1002,
                ref_exchange_id: 6,
                confirm_ref_exchange_id: None,
                tgt_exchange_id: 2,
                clip_usd: 400.0,
                max_l1_depth_fraction: 0.50,
                taker_fee_bps: 1.0,
                passive_exit: None,
                strategy: strat,
            },
            Track01ArmShadowConfig {
                symbol: "BTC".into(),
                symbol_id: 1001,
                ref_exchange_id: 6,
                confirm_ref_exchange_id: None,
                tgt_exchange_id: 2,
                clip_usd: 400.0,
                max_l1_depth_fraction: 0.50,
                taker_fee_bps: 1.0,
                passive_exit: None,
                strategy: strat,
            },
        ],
        defense: None,
        quant_alpha,
    }
}

#[test]
fn ghost_wiring_track01_alpha_blocks_toxicity_low_vol_z_and_sector_common_moves() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    // 1. Toxicity blocking in Track01ShadowSession vs OFF baseline.
    let tox_cfg = QuantAlphaV2Config {
        toxicity: Some(MonotonicToxicityConfig {
            w_spread: 0.6,
            w_imbalance: 0.6,
            w_flow: 0.8,
            temperature: 1.0,
            block_threshold: 0.45,
        }),
        ..QuantAlphaV2Config::default()
    };
    let mut off = Track01ShadowSession::new(t1_base_cfg(None), day).unwrap();
    let mut on = Track01ShadowSession::new(t1_base_cfg(Some(tox_cfg)), day).unwrap();

    for i in 0..8_u64 {
        let now = t0 + i * 200;
        let inp = Track01BboPairInput {
            symbol_id: 1002,
            now_ms: now,
            ref_touch: LeadLagTouch {
                bid: 99.99,
                ask: 100.01,
                recv_ms: now,
            },
            tgt_touch: LeadLagTouch {
                bid: 99.99,
                ask: 100.01,
                recv_ms: now,
            },
            tgt_bid_sz: 20.0,
            tgt_ask_sz: 20.0,
            utc_day: day,
        };
        let _ = off.on_bbo_pair(inp).unwrap();
        let _ = on.on_bbo_pair(inp).unwrap();
    }
    // Reference jumps +12 bps while target widens 5x with severe imbalance & one-sided flow.
    let spike_ms = t0 + 1_800;
    let spike = Track01BboPairInput {
        symbol_id: 1002,
        now_ms: spike_ms,
        ref_touch: LeadLagTouch {
            bid: 100.11,
            ask: 100.13,
            recv_ms: spike_ms,
        },
        tgt_touch: LeadLagTouch {
            bid: 99.90,
            ask: 100.10,
            recv_ms: spike_ms,
        },
        tgt_bid_sz: 0.2,
        tgt_ask_sz: 40.0,
        utc_day: day,
    };
    let act_off = off.on_bbo_pair(spike).unwrap();
    let act_on = on.on_bbo_pair(spike).unwrap();
    assert!(matches!(act_off, Some(LeadLagAction::Enter { .. })));
    assert!(
        matches!(act_on, Some(LeadLagAction::Idle)),
        "toxicity gate must block toxic opening entry: {act_on:?}"
    );
    // Advance past hold_ms=1000 with calm touch so `off` closes its open trade while `on` stays flat.
    let exit_ms = spike_ms + 1_500;
    let calm_exit = Track01BboPairInput {
        symbol_id: 1002,
        now_ms: exit_ms,
        ref_touch: LeadLagTouch {
            bid: 100.00,
            ask: 100.02,
            recv_ms: exit_ms,
        },
        tgt_touch: LeadLagTouch {
            bid: 100.00,
            ask: 100.02,
            recv_ms: exit_ms,
        },
        tgt_bid_sz: 20.0,
        tgt_ask_sz: 20.0,
        utc_day: day,
    };
    let _ = off.on_bbo_pair(calm_exit).unwrap();
    let _ = on.on_bbo_pair(calm_exit).unwrap();
    let rep_off = off.report();
    let rep_on = on.report();
    assert!(rep_off.trades > rep_on.trades);
    assert!(rep_on.quant_alpha_blocks >= 1);
    assert!(
        rep_on.arms[0]
            .quant_alpha
            .as_ref()
            .unwrap()
            .toxicity_blocked_entries
            >= 1
    );

    // 2. VolNormalizedSignal z-score gate & SectorResidualFilter cross-arm residualization.
    let vol_sec_cfg = QuantAlphaV2Config {
        vol_normalizer: Some(VolNormalizerConfig {
            ewma_lambda: 0.5,
            vol_floor: 1e-4,
            z_clip: 6.0,
            min_samples: 3,
        }),
        min_vol_normalized_z: Some(5.5),
        sector_residual: Some(SectorResidualConfig::default()),
        min_sector_residual_bps: Some(15.0),
        toxicity: None,
    };
    let mut on_vs = Track01ShadowSession::new(t1_base_cfg(Some(vol_sec_cfg)), day).unwrap();
    for i in 0..8_u64 {
        let now = t0 + i * 200;
        let jump = if i >= 6 { 0.15 } else { 0.0 };
        for sym_id in [1002_u16, 1001_u16] {
            let p = if sym_id == 1002 {
                100.0 + (i as f64) * 0.01
            } else {
                200.0 + (i as f64) * 0.02
            };
            let _ = on_vs.on_bbo_pair(Track01BboPairInput {
                symbol_id: sym_id,
                now_ms: now,
                ref_touch: LeadLagTouch {
                    bid: p - 0.01 + jump * if sym_id == 1002 { 1.0 } else { 2.0 },
                    ask: p + 0.01 + jump * if sym_id == 1002 { 1.0 } else { 2.0 },
                    recv_ms: now,
                },
                tgt_touch: LeadLagTouch {
                    bid: p - 0.01,
                    ask: p + 0.01,
                    recv_ms: now,
                },
                tgt_bid_sz: 20.0,
                tgt_ask_sz: 20.0,
                utc_day: day,
            });
        }
    }
    let rep_vs = on_vs.report();
    assert!(rep_vs.quant_alpha_blocks > 0);
    assert!(
        rep_vs.arms[0]
            .quant_alpha
            .as_ref()
            .unwrap()
            .vol_blocked_entries
            > 0
    );

    // 3. MakerFirst integration reports quant_alpha_v2 toxicity block counts cleanly.
    let mut pair = serde_json::from_str::<PaperScenario>(include_str!(
        "../examples/crypto_funding_paper.json"
    ))
    .unwrap()
    .pair;
    pair.strategy = Strategy::BasisReversion;
    pair.legs[0].taker_fee_bps = Decimal::ZERO;
    pair.legs[1].taker_fee_bps = Decimal::ZERO;
    let mut mf_cfg = MakerFirstConfig {
        pair,
        maker_leg: 0,
        start_ms: 1_000_000,
        trade_from_ms: None,
        end_ms: 1_005_000,
        transport_ms: 10,
        fill_notice_ms: 10,
        maker_create_delay_ms: 0,
        maker_cancel_delay_ms: 10,
        taker_delay_ms: [0, 0],
        trade_clock_guard_ms: 0,
        conservative_cancel_guard: false,
        trade_delivery_grace_ms: 50,
        quote_lifetime_ms: 800,
        reprice_ms: 100,
        hold_ms: 1_000,
        unhedged_timeout_ms: 1_000,
        drain_ms: 2_000,
        flat_at_funding: None,
        require_net_edge: false,
        entry_side: Some(HedgeSide::Buy),
        turnover_posture: None,
        passive_offset: None,
        turnover_feedback: None,
        hedged_exit: None,
        paired_cash_exit: None,
        diagnose_cycles: false,
        diagnose_entry_hedge: false,
        hedge_ioc_policy: None,
        maker_fee_bps: Decimal::ZERO,
        quote_notional: Decimal::from(100),
        latency_reserve_bps: Decimal::ZERO,
        hedge_protection_bps: None,
        closing_hedge_protection_bps: None,
        basis_risk_reserve: None,
        basis_reversion: None,
        entry_flow_filter: None,
        entry_book_filter: None,
        opening_max_levels: 1,
        aggregate_sub_minimum_fills: false,
        allow_sub_minimum_top_up_unwind: false,
        enforce_equity_session_gate: false,
        queue_model: None,
        entry_markout_gate: None,
        funding_settlement: None,
        carry_drift_adjustment: None,
        slow_cascade: None,
        kalman_basis: None,
        inventory_ladder: None,
        entry_edge_persistence: None,
        post_fill_book_refresh: None,
        order_latency: None,
        quant_alpha_v2: None,
    };
    let mk_mf_book = |c: &MakerFirstConfig, at: u64, spread: &str, bid_sz: &str, ask_sz: &str| {
        let half: Decimal = spread.parse().unwrap();
        let m0 = dec("1000.0");
        MakerFirstEvent::Book {
            at_ms: at,
            books: [0, 1].map(|i| Book {
                market: c.pair.legs[i].market.clone(),
                timestamp_ms: at,
                receipt_ms: None,
                tradable: true,
                bids: vec![Level {
                    price: m0 - half,
                    contracts: if i == 0 { dec(bid_sz) } else { dec("1.0") },
                }],
                asks: vec![Level {
                    price: m0 + half,
                    contracts: if i == 0 { dec(ask_sz) } else { dec("10.0") },
                }],
                bounds: None,
                available_notional: Decimal::from(500),
            }),
            reference: None,
            equity_session: None,
            leg_oracles: None,
        }
    };
    mf_cfg.trade_from_ms = Some(1_000_450);
    mf_cfg.quote_lifetime_ms = 200;
    mf_cfg.reprice_ms = 50;
    let mk_ev_mf = |c: &MakerFirstConfig| {
        vec![
            MakerFirstEvent::TradeFeed {
                at_ms: 1_000_000,
                leg: 0,
                online: true,
            },
            mk_mf_book(c, 1_000_000, "0.10", "5.0", "5.0"),
            mk_mf_book(c, 1_000_100, "0.10", "5.0", "5.0"),
            // Previous opening quote expires by 1_000_400 (lifetime=200ms + cancel=10ms).
            mk_mf_book(c, 1_000_500, "2.50", "0.05", "50.0"),
            MakerFirstEvent::End { at_ms: 1_005_000 },
        ]
    };
    let mf_off = run_maker_first(
        &mf_cfg,
        mk_ev_mf(&mf_cfg).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();
    mf_cfg.quant_alpha_v2 = Some(tox_cfg);
    let mf_on = run_maker_first(
        &mf_cfg,
        mk_ev_mf(&mf_cfg).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();
    assert!(mf_off.quant_alpha_v2.is_none());
    let qa_rep = mf_on
        .quant_alpha_v2
        .expect("quant_alpha_v2 report populated");
    assert!(
        qa_rep.toxicity_blocked_entries >= 1,
        "qa_rep={qa_rep:?}, blocked={:?}",
        mf_on.entry_blocked
    );
    assert!(
        *mf_on
            .entry_blocked
            .get("quant_alpha_toxicity")
            .unwrap_or(&0)
            >= 1
    );
}

fn t2_base_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 45.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 150.0,
            max_notional_usd: 300.0,
            max_order_usd: 300.0,
            max_total_notional_usd: 300.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 10.0,
            max_oracle_divergence_bps: 100.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints::default(),
        window,
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.10,
        primary_taker_fee_bps: 0.0,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::OffHours,
        use_dynamic_session_regime: false,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            drain_flatten_positions: false,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

#[test]
fn ghost_wiring_track02_depth_clip_carry_exit_hybrid_and_portfolio_allocator() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mk_f = |now_ms: u64,
                pb: &str,
                pa: &str,
                psz: &str,
                hb: &str,
                ha: &str,
                hsz: &str,
                fc: Option<FundingClockSample>| BasisReplayFrame {
        now_ms,
        primary: l2(now_ms, &[(pb, psz)], &[(pa, psz)]),
        hedge: l2(now_ms, &[(hb, hsz)], &[(ha, hsz)]),
        reference_oracle_px: Some(dec("100.05")),
        regime: SessionRegime::OffHours,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: fc,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    };

    // 1. L2DepthClipSizer clips clip notional & FundingCarryExitDecision holds then urgently flattens.
    let fc_pos = Some(FundingClockSample {
        next_settlement_ms: 10_000,
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: 5.0,
        ..FundingClockSample::default()
    });
    let fc_neg = Some(FundingClockSample {
        next_settlement_ms: 10_000,
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: -5.0,
        ..FundingClockSample::default()
    });
    let frames = vec![
        mk_f(
            2_000, "99.98", "100.00", "0.50", "100.20", "100.22", "10.0", fc_pos,
        ),
        // Basis converged slightly (+0.2 bp exit edge -> would exit under OFF, holds under carry).
        mk_f(
            4_000, "100.03", "100.05", "5.0", "100.01", "100.03", "5.0", fc_pos,
        ),
        // Adverse funding flip at same tight exit spread -> UrgentFlatten closes with widenend limit!
        mk_f(
            6_000, "100.03", "100.05", "5.0", "100.01", "100.03", "5.0", fc_neg,
        ),
    ];
    let mut off_cfg = t2_base_cfg(win);
    let mut on_cfg = t2_base_cfg(win);
    on_cfg.track02_extensions = Some(Track02ExtensionsConfig {
        l2_depth_clip: Some(L2DepthClipConfig {
            max_slippage_bps: 5.0,
            depth_utilization_fraction: 0.50, // 0.50 * $50 L1 = $25 clipped vs $150 desired
            hard_max_clip_usd: 500.0,
        }),
        hybrid_hedge: None,
        hybrid_max_passive_wait_ms: 200,
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 2.0,
            convergence_complete_bps: 0.5,
            adverse_carry_flatten_bps_per_day: -5.0,
            max_hold_hours: 72.0,
            ..FundingCarryExitConfig::default()
        }),
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    });
    let rep_off = run_same_kernel_basis_replay(&off_cfg, &frames).unwrap();
    let rep_on = run_same_kernel_basis_replay(&on_cfg, &frames).unwrap();
    assert!(rep_on.traded_notional_usd < rep_off.traded_notional_usd);
    assert!(rep_on.track02_depth_clipped_entries >= 1);
    assert!(rep_on.track02_carry_holds >= 1);
    assert!(rep_on.track02_carry_urgent_flattens >= 1);

    // 1b. Hourly carry unit regression: +0.25 bps/hr = +6.0 bps/day (> 5.0 Hold) and -0.20 bps/hr = -4.8 bps/day (<= -3.0 Flatten).
    let mut hr_cfg = on_cfg.clone();
    hr_cfg.track02_extensions = Some(Track02ExtensionsConfig {
        hybrid_max_passive_wait_ms: 200,
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 5.0,
            convergence_complete_bps: 0.5,
            adverse_carry_flatten_bps_per_day: -3.0,
            max_hold_hours: 72.0,
            hold_until_convergence_complete: false,
        }),
        funding_period_ms: Some(3_600_000),
        ..Track02ExtensionsConfig::default()
    });
    let fc_hr_pos = Some(FundingClockSample {
        next_settlement_ms: 10_000,
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: 0.25,
        ..FundingClockSample::default()
    });
    let fc_hr_neg = Some(FundingClockSample {
        next_settlement_ms: 10_000,
        primary_funding_bps_per_period: 0.20,
        hedge_funding_bps_per_period: 0.0,
        ..FundingClockSample::default()
    });
    let hr_frames = vec![
        mk_f(
            2_000, "99.98", "100.00", "2.0", "100.20", "100.22", "10.0", fc_hr_pos,
        ),
        mk_f(
            4_000, "100.03", "100.05", "5.0", "100.01", "100.03", "5.0", fc_hr_pos,
        ),
        mk_f(
            6_000, "100.03", "100.05", "5.0", "100.01", "100.03", "5.0", fc_hr_neg,
        ),
    ];
    let rep_hr = run_same_kernel_basis_replay(&hr_cfg, &hr_frames).unwrap();
    assert!(
        rep_hr.track02_carry_holds >= 1 && rep_hr.track02_carry_urgent_flattens >= 1,
        "hourly carry unit conversion failed: {rep_hr:?}"
    );

    // 2. HybridHedgePlanner activates during bounded orphan unwind.
    let mut orphan_cfg = t2_base_cfg(win);
    orphan_cfg.execution_latency.hedge_order_delay_ms = 20;
    orphan_cfg.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 100,
        protective_limit_bps: 8.0,
        max_retries: 2,
        retry_interval_ms: 50,
        max_hold_ms: 1_000,
    };
    orphan_cfg.track02_extensions = Some(Track02ExtensionsConfig {
        l2_depth_clip: None,
        hybrid_hedge: Some(HybridHedgePlanner::default()),
        hybrid_max_passive_wait_ms: 200,
        funding_carry_exit: None,
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    });
    let orphan_frames = vec![
        mk_f(
            2_000, "99.98", "100.00", "5.0", "100.20", "100.22", "5.0", None,
        ),
        mk_f(
            2_020, "99.98", "100.00", "5.0", "100.05", "100.07", "5.0", None,
        ), // Leg 2 misses (<100.10) without triggering -8bp immediate abort
        mk_f(
            2_150, "99.99", "100.01", "5.0", "100.18", "100.20", "5.0", None,
        ),
    ];
    let rep_orphan = run_same_kernel_basis_replay(&orphan_cfg, &orphan_frames).unwrap();
    assert!(rep_orphan.track02_hybrid_hedge_plans >= 1);

    // 3. Portfolio EdgePerQuotaAllocator prioritizes high-efficiency symbol and blocks weak symbol.
    let dir = std::env::temp_dir().join(format!("aleph_ghost_t2_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("dummy.toml");
    let tape_path = dir.join("dummy.ndjson");
    std::fs::write(&cfg_path, "").unwrap();
    std::fs::write(&tape_path, "").unwrap();
    let make_manifest = |alloc: Option<EdgePerQuotaConfig>| PortfolioReplayManifest {
        shared_hedge_budget: None,
        portfolio_max_gross_notional_usd: Some(400.0),
        synthetic_rate_limit_bursts: Vec::new(),
        quota_priority: None,
        track02_allocator: alloc,
        evaluator_sha256: None,
        min_m_cum_trials: None,
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: None,
        funding_carry_ranking: Default::default(),
        flat_ranking_mode: None,
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "HIGH_EFF".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: cfg_path.clone(),
                tape_path: tape_path.clone(),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.10),
                off_hours_imr_multiplier: None,
            },
            PortfolioSymbolSpec {
                symbol: "LOW_EFF".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: cfg_path.clone(),
                tape_path: tape_path.clone(),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.80),
                off_hours_imr_multiplier: None,
            },
        ],
    };
    off_cfg.core.persist_ms = 0;
    let mut c_high = off_cfg.clone();
    c_high.core.clip_usd = 80.0;
    let mut c_low = off_cfg.clone();
    c_low.core.clip_usd = 80.0;
    let s_high = vec![mk_f(
        2_000, "99.98", "100.00", "5.0", "100.25", "100.27", "5.0", None,
    )];
    let s_low = vec![mk_f(
        2_000, "99.98", "100.00", "5.0", "100.07", "100.09", "5.0", None,
    )];
    let port_off = run_portfolio_basis_replay(
        &make_manifest(None),
        &[c_high.clone(), c_low.clone()],
        vec![s_high.clone(), s_low.clone()],
    )
    .unwrap();
    let port_on = run_portfolio_basis_replay(
        &make_manifest(Some(EdgePerQuotaConfig {
            min_net_edge_bps: 10.0,
            off_hours_imr_multiplier: 1.5,
            max_single_symbol_quota_share: 0.90,
        })),
        &[c_high, c_low],
        vec![s_high, s_low],
    )
    .unwrap();
    assert_eq!(port_off.track02_allocator_blocked_entries, 0);
    assert!(port_on.track02_allocator_blocked_entries >= 1);
    assert!(port_on.symbols[0].report.entries_filled >= 1);
    assert_eq!(port_on.symbols[1].report.entries_filled, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ghost_wiring_track03_lead_shield_lagrangian_and_jitter_alter_execution() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let strategy = QueuePriorityMmConfig {
        quote_notional_usd: 100.0,
        max_position_notional_usd: 500.0,
        min_entry_edge_bps: -10.0,
        as_inventory_skew_gamma: 0.0,
        vol_spread_mult: 0.0,
        directional_markout_skew_mult: 0.0,
        quiet_regime_min_spread_to_vol: 0.0,
        quiet_regime_max_entry_vol_bps: None,
        lead_cancel_threshold_bps: 50.0, // isolate LeadVenueCancelShield vs existing threshold
        max_book_age_ms: 10_000,
        ..QueuePriorityMmConfig::default()
    };

    let arm_off = Track03ArmShadowConfig {
        symbol: "ETH".into(),
        symbol_id: 1006,
        target_exchange_id: 2,
        ref_exchange_ids: vec![7],
        cancel_delay_ms: 150,
        strategy: strategy.clone(),
        ..Track03ArmShadowConfig::default()
    };
    let arm_on = Track03ArmShadowConfig {
        lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
            adverse_move_bps: 2.0,
            min_ref_mid: 1.0,
            ..LeadVenueCancelShieldConfig::default()
        }),
        lagrangian_controller: Some(LagrangianControllerConfig {
            target_turnover_usd_per_min: 10.0,
            loss_budget_usd: 20.0,
            step_size: 1.0,
            max_lambda: 6.0,
            loss_penalty_gain: 2.0,
            ..LagrangianControllerConfig::default()
        }),
        quote_refresh_jitter_seed: Some(77),
        max_quote_refresh_jitter_ms: 200,
        ..arm_off.clone()
    };
    let mk_t3_cfg = |arm: Track03ArmShadowConfig| Track03ShadowConfig {
        capital_usd: 10_000.0,
        daily_loss_limit_pct: 0.05,
        allowlisted_symbols: vec!["ETH".into()],
        arms: vec![arm],
        ..Track03ShadowConfig::default()
    };

    let mut s_off = Track03ShadowSession::new(mk_t3_cfg(arm_off), day).unwrap();
    let mut s_on = Track03ShadowSession::new(mk_t3_cfg(arm_on), day).unwrap();

    // Establish initial reference touch and resting target quotes.
    let ref0 = Track03Touch {
        bid: 99.99,
        ask: 100.01,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t0,
    };
    let tgt0 = Track03Touch {
        bid: 99.98,
        ask: 100.02,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t0,
    };
    assert!(s_off.on_reference_touch(1006, 7, t0, ref0));
    assert!(s_on.on_reference_touch(1006, 7, t0, ref0));
    let _ = s_off.on_target_bbo(1006, t0, tgt0, day).unwrap();
    let _ = s_on.on_target_bbo(1006, t0, tgt0, day).unwrap();

    // Jitter pacing: rapid target touch updates at t0 + 1ms are deferred in `s_on` vs `s_off`.
    let tgt1 = Track03Touch {
        bid: 99.99,
        ask: 100.03,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t0 + 1,
    };
    let _ = s_off.on_target_bbo(1006, t0 + 1, tgt1, day).unwrap();
    let _ = s_on.on_target_bbo(1006, t0 + 1, tgt1, day).unwrap();
    let rep_jitter_on = s_on.report();
    assert!(
        rep_jitter_on.arms[0].jitter_deferred_ticks >= 1
            || rep_jitter_on.orders_placed <= s_off.report().orders_placed
    );

    // Lead-venue drops sharply (-5 bps) -> LeadVenueCancelShield schedules bid cancel via PendingCancelQueue (delay 150ms).
    let ref_drop = Track03Touch {
        bid: 99.94,
        ask: 99.96,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t0 + 50,
    };
    assert!(s_off.on_reference_touch(1006, 7, t0 + 50, ref_drop));
    assert!(s_on.on_reference_touch(1006, 7, t0 + 50, ref_drop));
    assert_eq!(s_off.report().lead_shield_cancels, 0);
    assert!(s_on.report().lead_shield_cancels >= 1);

    // While bid cancel is in flight (t0 + 100 < t0 + 50 + 150), trade-through toxic fill lands and increments cancel_in_flight_toxic_fills!
    assert!(
        s_on.on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 100,
            price: 99.95,
            size: 5.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 100,
            utc_day: day,
        })
        .unwrap()
    );
    let rep_inflight = s_on.report();
    assert!(rep_inflight.arms[0].cancel_in_flight_toxic_fills >= 1);

    // Advance >= 60s to trigger Lagrangian window update and force adverse realized loss + excess turnover.
    let t_exit = t0 + 62_000;
    let tgt_loss = Track03Touch {
        bid: 99.00,
        ask: 99.04,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t_exit,
    };
    let _ = s_on.on_target_bbo(1006, t_exit, tgt_loss, day).unwrap();
    let _ = s_on
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t_exit + 5,
            price: 99.05,
            size: 5.0,
            is_buy_aggressor: true,
            recv_ms: t_exit + 5,
            utc_day: day,
        })
        .unwrap();
    let t_next = t_exit + 62_000;
    let tgt_next = Track03Touch {
        bid: 99.02,
        ask: 99.06,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t_next,
    };
    let _ = s_on.on_target_bbo(1006, t_next, tgt_next, day).unwrap();
    let rep_final = s_on.report();
    assert!(
        rep_final.lagrangian_max_lambda > 0.0,
        "expected positive Lagrangian lambda: {rep_final:?}"
    );
    assert!(rep_final.arms[0].lagrangian_spread_adjustment_bps > 0.0);

    // Dual-condition shield holds on minor/unsurged drift and cancels only when jump >= half-spread AND sweep burst occurs.
    let dual_arm = Track03ArmShadowConfig {
        symbol: "ETH".into(),
        symbol_id: 1006,
        target_exchange_id: 2,
        ref_exchange_ids: vec![7],
        cancel_delay_ms: 0,
        lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
            adverse_move_bps: 1.5,
            min_ref_mid: 1.0,
            require_exceed_target_half_spread: true,
            half_spread_mult: 1.0,
            require_sweep_surge: true,
            sweep_burst_window_ms: 500,
            min_sweep_burst_notional_usd: 500.0,
            min_sweep_burst_prints: 1,
            ..LeadVenueCancelShieldConfig::default()
        }),
        strategy: strategy.clone(),
        ..Track03ArmShadowConfig::default()
    };
    let mut s_dual = Track03ShadowSession::new(
        Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            allowlisted_symbols: vec!["ETH".into()],
            arms: vec![dual_arm],
            ..Track03ShadowConfig::default()
        },
        day,
    )
    .unwrap();
    let _ = s_dual.on_reference_touch(1006, 7, t0, ref0);
    // Target half-spread = 5 bps (99.95 / 100.05).
    let tgt_wide = Track03Touch {
        bid: 99.95,
        ask: 100.05,
        bid_sz: 20.0,
        ask_sz: 20.0,
        recv_ms: t0,
    };
    let _ = s_dual.on_target_bbo(1006, t0, tgt_wide, day).unwrap();
    // Large 8 bps drop without any sell sweep surge -> suppressed!
    let _ = s_dual.on_reference_touch(
        1006,
        7,
        t0 + 20,
        Track03Touch {
            bid: 99.91,
            ask: 99.93,
            bid_sz: 20.0,
            ask_sz: 20.0,
            recv_ms: t0 + 20,
        },
    );
    assert_eq!(s_dual.report().lead_shield_cancels, 0);
    // Sell sweep ($599.88 >= $500) at 99.98 (inside touch above penny bid@99.96) + another 8 bps drop -> dual condition fires!
    let _ = s_dual
        .on_trade_print(Track03TradePrintInput {
            symbol_id: 1006,
            now_ms: t0 + 40,
            price: 99.98,
            size: 6.0,
            is_buy_aggressor: false,
            recv_ms: t0 + 40,
            utc_day: day,
        })
        .unwrap();
    let _ = s_dual.on_reference_touch(
        1006,
        7,
        t0 + 60,
        Track03Touch {
            bid: 99.83,
            ask: 99.85,
            bid_sz: 20.0,
            ask_sz: 20.0,
            recv_ms: t0 + 60,
        },
    );
    assert!(s_dual.report().lead_shield_cancels >= 1);

    // Multi-arm concentration cap raises lambda on overweight arm while keeping underweight arm unpenalized.
    let mk_conc_arm = |sym: &str, sid: u16| Track03ArmShadowConfig {
        symbol: sym.into(),
        symbol_id: sid,
        target_exchange_id: 2,
        ref_exchange_ids: vec![7],
        cancel_delay_ms: 0,
        lagrangian_controller: Some(LagrangianControllerConfig {
            target_turnover_usd_per_min: 100_000.0,
            loss_budget_usd: 500.0,
            step_size: 1.0,
            max_lambda: 6.0,
            loss_penalty_gain: 0.5,
            max_symbol_turnover_share: Some(0.40),
            max_symbol_pnl_share: None,
            concentration_penalty_gain: 10.0,
            concentration_min_portfolio_turnover_usd: 200.0,
            concentration_quote_taper_floor: Some(0.40),
            ..LagrangianControllerConfig::default()
        }),
        strategy: strategy.clone(),
        ..Track03ArmShadowConfig::default()
    };
    let mut s_conc = Track03ShadowSession::new(
        Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            allowlisted_symbols: vec!["META".into(), "AAPL".into()],
            arms: vec![mk_conc_arm("META", 1006), mk_conc_arm("AAPL", 1007)],
            ..Track03ShadowConfig::default()
        },
        day,
    )
    .unwrap();
    let _ = s_conc.on_reference_touch(1006, 7, t0, ref0);
    let _ = s_conc.on_reference_touch(1007, 7, t0, ref0);
    let _ = s_conc.on_target_bbo(1006, t0, tgt0, day).unwrap();
    let _ = s_conc.on_target_bbo(1007, t0, tgt0, day).unwrap();
    // Generate >$500 maker turnover on META alone (100% turnover share vs 40% cap).
    for step in 1_u64..=6 {
        let ts = t0 + step * 500;
        let _ = s_conc
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1006,
                now_ms: ts,
                price: 99.98,
                size: 1.0,
                is_buy_aggressor: false,
                recv_ms: ts,
                utc_day: day,
            })
            .unwrap();
        for sid in [1006, 1007] {
            let _ = s_conc
                .on_target_bbo(
                    sid,
                    ts,
                    Track03Touch {
                        recv_ms: ts,
                        ..tgt0
                    },
                    day,
                )
                .unwrap();
        }
    }
    let conc_rep = s_conc.report();
    assert!(
        conc_rep.arms[0].lagrangian_lambda > conc_rep.arms[1].lagrangian_lambda,
        "expected overweight META lambda > AAPL lambda: {conc_rep:?}"
    );
    assert_eq!(conc_rep.arms[1].lagrangian_lambda, 0.0);
}
