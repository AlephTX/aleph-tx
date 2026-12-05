use aleph_tx::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, BasisSessionBandParams, BasisSessionBandsConfig,
    FundingClockSample, NormalizedLegBook, ResidualRecoveryPolicy, session_regime_at,
};
use aleph_tx::strategy::basis_replay::{
    AdlShockEvent, BasisReplayConfig, BasisReplayFrame, BasisReplayReport,
    LighterStandardLegBudgetConfig, OrphanUnwindConfig, PortfolioBasisReplayReport,
    PortfolioQuotaPriorityConfig, PortfolioReplayManifest, PortfolioSymbolSpec,
    ReplayExecutionLatencyConfig, ReplayExecutionMode, ReplayLegBudgetConfig,
    SyntheticRateLimitBurst, run_basis_tape_file, run_basis_tape_file_legacy,
    run_continuous_basis_replay, run_portfolio_basis_manifest_file,
    run_portfolio_basis_manifest_file_legacy, run_portfolio_basis_replay,
    run_same_kernel_basis_replay, run_same_kernel_portfolio_basis_replay,
    run_track02_same_event_parity,
};
use aleph_tx::strategy::kalman_basis::SessionRegime;
use aleph_tx::strategy::pipeline_driver::ReplayWindowSpec;
use aleph_tx::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use aleph_tx::strategy::track02_allocator::{
    EdgePerQuotaConfig, FundingCarryExitConfig, HybridHedgePlanner, L2DepthClipConfig,
    Track02ExtensionsConfig,
};
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn l2_book(now_ms: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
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

fn frame_l1(
    now_ms: u64,
    pb: &str,
    pa: &str,
    hb: &str,
    ha: &str,
    oracle: Option<&str>,
    adl_shock: Option<AdlShockEvent>,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: l2_book(now_ms, &[(pb, "10.0")], &[(pa, "10.0")]),
        hedge: l2_book(now_ms, &[(hb, "10.0")], &[(ha, "10.0")]),
        reference_oracle_px: oracle.map(dec),
        regime: session_regime_at(now_ms),
        primary_lease_ok: true,
        adl_shock,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
    }
}

fn base_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 45.0,
            persist_ms: 100,
            post_trade_refresh_lock: false,
            clip_usd: 50.0,
            max_notional_usd: 150.0,
            max_order_usd: 50.0,
            max_total_notional_usd: 150.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 40.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.90,
            primary_exit_fee_bps: 0.90,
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
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 0.90,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::OffHours,
        use_dynamic_session_regime: true,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            drain_flatten_positions: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
    }
}

fn assert_golden_parity(label: &str, ref_rep: &BasisReplayReport, sk_rep: &BasisReplayReport) {
    assert_eq!(
        ref_rep.warmup_ticks, sk_rep.warmup_ticks,
        "{label}: warmup_ticks mismatch"
    );
    assert_eq!(
        ref_rep.eval_ticks, sk_rep.eval_ticks,
        "{label}: eval_ticks mismatch"
    );
    assert_eq!(
        ref_rep.drain_ticks, sk_rep.drain_ticks,
        "{label}: drain_ticks mismatch"
    );
    assert_eq!(
        ref_rep.entries_filled, sk_rep.entries_filled,
        "{label}: entries_filled mismatch"
    );
    assert_eq!(
        ref_rep.exits_filled, sk_rep.exits_filled,
        "{label}: exits_filled mismatch"
    );
    assert_eq!(
        ref_rep.orphan_unwind_fills, sk_rep.orphan_unwind_fills,
        "{label}: orphan_unwind_fills mismatch"
    );
    assert_eq!(
        ref_rep.drain_flatten_fills, sk_rep.drain_flatten_fills,
        "{label}: drain_flatten_fills mismatch"
    );
    assert_eq!(
        ref_rep.oracle_blocked_ticks, sk_rep.oracle_blocked_ticks,
        "{label}: oracle_blocked_ticks mismatch"
    );
    assert_eq!(
        ref_rep.rate_limit_blocked_entries, sk_rep.rate_limit_blocked_entries,
        "{label}: rate_limit_blocked_entries mismatch"
    );
    assert!(
        (ref_rep.terminal_inv_primary - sk_rep.terminal_inv_primary).abs() < 1e-9,
        "{label}: terminal_inv_primary ref={} sk={}",
        ref_rep.terminal_inv_primary,
        sk_rep.terminal_inv_primary
    );
    assert!(
        (ref_rep.terminal_inv_hedge - sk_rep.terminal_inv_hedge).abs() < 1e-9,
        "{label}: terminal_inv_hedge ref={} sk={}",
        ref_rep.terminal_inv_hedge,
        sk_rep.terminal_inv_hedge
    );
    assert!(
        (ref_rep.net_cash_usd - sk_rep.net_cash_usd).abs() < 1e-6,
        "{label}: net_cash_usd diff {} >= 1e-6 (ref={}, sk={})",
        (ref_rep.net_cash_usd - sk_rep.net_cash_usd).abs(),
        ref_rep.net_cash_usd,
        sk_rep.net_cash_usd
    );
    assert!(
        (ref_rep.fees_usd - sk_rep.fees_usd).abs() < 1e-6,
        "{label}: fees_usd diff (ref={}, sk={})",
        ref_rep.fees_usd,
        sk_rep.fees_usd
    );
}

#[test]
fn multi_window_warmup_eval_drain_and_l2_depletion_golden_parity() {
    let mut cfg = base_cfg(ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 5_000,
        drain_end_ms: 6_000,
    });
    cfg.execution_latency.enable_book_depletion = true;

    let frames = vec![
        // Warmup window [1000, 2000): wide spread MUST NOT enter, only primes persist timer.
        frame_l1(
            1_000,
            "99.99",
            "100.00",
            "100.18",
            "100.20",
            Some("100.00"),
            None,
        ),
        frame_l1(
            1_200,
            "99.99",
            "100.00",
            "100.18",
            "100.20",
            Some("100.00"),
            None,
        ),
        // Eval window [2000, 5000]: thin top ask (0.30) + L2 ask (0.70 @ 100.02) partial/multi-level VWAP
        BasisReplayFrame {
            now_ms: 2_000,
            primary: l2_book(
                2_000,
                &[("99.99", "1.0")],
                &[("100.00", "0.30"), ("100.02", "2.0")],
            ),
            hedge: l2_book(
                2_000,
                &[("100.18", "2.0"), ("100.16", "2.0")],
                &[("100.20", "2.0")],
            ),
            reference_oracle_px: Some(dec("100.00")),
            regime: session_regime_at(2_000),
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
        },
        // Unchanged books at 2200 (depleted top ask -> starts persist) and 2350 -> second clip enters!
        BasisReplayFrame {
            now_ms: 2_200,
            primary: l2_book(
                2_200,
                &[("99.99", "1.0")],
                &[("100.00", "0.30"), ("100.02", "2.0")],
            ),
            hedge: l2_book(
                2_200,
                &[("100.18", "2.0"), ("100.16", "2.0")],
                &[("100.20", "2.0")],
            ),
            reference_oracle_px: Some(dec("100.00")),
            regime: session_regime_at(2_200),
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
        },
        BasisReplayFrame {
            now_ms: 2_350,
            primary: l2_book(
                2_350,
                &[("99.99", "1.0")],
                &[("100.00", "0.30"), ("100.02", "2.0")],
            ),
            hedge: l2_book(
                2_350,
                &[("100.18", "2.0"), ("100.16", "2.0")],
                &[("100.20", "2.0")],
            ),
            reference_oracle_px: Some(dec("100.00")),
            regime: session_regime_at(2_350),
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
        },
        // Exit in eval window (closes Entry 1).
        frame_l1(
            3_500,
            "100.10",
            "100.12",
            "100.04",
            "100.06",
            Some("100.08"),
            None,
        ),
        // Second eval entry window [4000, 4200] -> primes persist (100ms) and enters Entry 2!
        frame_l1(
            4_000,
            "99.99",
            "100.00",
            "100.18",
            "100.20",
            Some("100.00"),
            None,
        ),
        frame_l1(
            4_200,
            "99.99",
            "100.00",
            "100.18",
            "100.20",
            Some("100.00"),
            None,
        ),
        // Drain window (5000, 6000]: blocks new entries AND flattens open Entry 2 inventory.
        frame_l1(
            5_200,
            "99.99",
            "100.00",
            "100.18",
            "100.20",
            Some("100.00"),
            None,
        ),
        frame_l1(
            5_800,
            "100.00",
            "100.02",
            "100.00",
            "100.02",
            Some("100.01"),
            None,
        ),
    ];

    let ref_rep = run_continuous_basis_replay(&cfg, &frames).expect("reference replay");
    let sk_rep = run_same_kernel_basis_replay(&cfg, &frames).expect("same-kernel replay");
    assert_golden_parity("multi_window_warmup_eval_drain", &ref_rep, &sk_rep);
    assert!(
        ref_rep.entries_filled >= 2,
        "expected multiple entries, got {ref_rep:#?}"
    );
    assert!(
        ref_rep.exits_filled >= 1,
        "expected exit fill, got {ref_rep:#?}"
    );
    assert!(
        ref_rep.drain_flatten_fills >= 2,
        "expected drain flatten fills, got {ref_rep:#?}"
    );
    assert_eq!(ref_rep.warmup_ticks, 2);
    assert!(ref_rep.terminal_inv_primary.abs() <= 1e-9);
    assert!(ref_rep.terminal_inv_hedge.abs() <= 1e-9);
}

#[test]
fn session_bands_rate_limits_and_oracle_trap_golden_parity() {
    let mut off_ts = 1_700_000_000_000u64;
    while session_regime_at(off_ts) != SessionRegime::OffHours {
        off_ts += 3_600_000;
    }
    let mut rth_ts = off_ts + 3_600_000;
    while session_regime_at(rth_ts) != SessionRegime::UsRth {
        rth_ts += 3_600_000;
    }

    let mut cfg = base_cfg(ReplayWindowSpec {
        warmup_start_ms: off_ts,
        eval_start_ms: off_ts,
        eval_end_ms: rth_ts + 20_000,
        drain_end_ms: rth_ts + 20_000,
    });
    cfg.core.persist_ms = 0;
    cfg.core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            slippage_bps: 8.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 14.0,
            exit_bp: 0.0,
            max_entry_bp: 45.0,
            slippage_bps: 8.0,
            persist_ms: None,
        },
    });
    cfg.execution_latency.hedge_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig {
            window_ms: 60_000,
            max_creates_per_window: 40,
            max_cancels_per_window: 40,
            max_rest_per_window: 60,
            entry_soft_cap_pct: 100,
            cooldown_ms_on_rate_limit: 60_000,
            max_consecutive_rate_limits_before_halt: 3,
        },
    ));
    cfg.execution_latency.synthetic_rate_limit_bursts = vec![SyntheticRateLimitBurst {
        trigger_at_ms: rth_ts + 2_000,
        leg: PairedLeg::Hedge,
        retry_after_ms: None,
    }];

    let frames = vec![
        // OffHours: 9 bps spread < 15.8 bps Non-RTH hurdle -> blocked
        frame_l1(
            off_ts,
            "99.99",
            "100.00",
            "100.09",
            "100.10",
            Some("100.05"),
            None,
        ),
        // US_RTH: oracle diverges by 80 bps > 40 bps max -> oracle_blocked
        frame_l1(
            rth_ts,
            "99.99",
            "100.00",
            "100.15",
            "100.16",
            Some("100.90"),
            None,
        ),
        // US_RTH: valid oracle -> enters
        frame_l1(
            rth_ts + 1_000,
            "99.99",
            "100.00",
            "100.15",
            "100.16",
            Some("100.05"),
            None,
        ),
        // US_RTH post-429 burst: new entry blocked by rate limit
        frame_l1(
            rth_ts + 2_500,
            "99.99",
            "100.00",
            "100.15",
            "100.16",
            Some("100.05"),
            None,
        ),
        // US_RTH: exempt reduce-only exit during 429 cooldown
        frame_l1(
            rth_ts + 4_000,
            "100.10",
            "100.12",
            "100.04",
            "100.06",
            Some("100.08"),
            None,
        ),
    ];

    let ref_rep = run_continuous_basis_replay(&cfg, &frames).expect("reference replay");
    let sk_rep = run_same_kernel_basis_replay(&cfg, &frames).expect("same-kernel replay");
    assert_eq!(ref_rep.entries_filled, 1);
    assert_eq!(ref_rep.exits_filled, 1);
    assert_eq!(ref_rep.oracle_blocked_ticks, 1);
    assert_eq!(ref_rep.rate_limit_blocked_entries, 1);
    assert_golden_parity("session_bands_rate_limits_oracle", &ref_rep, &sk_rep);
}

#[test]
fn delayed_leg2_orphan_unwind_and_adl_shock_golden_parity() {
    let mut cfg = base_cfg(ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 10_000,
        drain_end_ms: 10_000,
    });
    cfg.core.persist_ms = 0;
    cfg.core.max_notional_usd = 50.0;
    cfg.core.max_total_notional_usd = 50.0;
    cfg.execution_latency.primary_order_delay_ms = 0;
    cfg.execution_latency.hedge_order_delay_ms = 40;
    cfg.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 10,
        protective_limit_bps: 20.0,
        max_retries: 3,
        retry_interval_ms: 10,
        max_hold_ms: 1_000,
    };

    // Window A: Leg 1 enters at 2000ms, Leg 2 misses at 2040ms, bounded unwind flattens Primary at 2050ms;
    // Window B: re-enters at 3000ms, Leg 2 fills at 3040ms, ADL shock at 4000ms reduces Primary 50%,
    // surviving Hedge reduces at 4000/4050ms.
    let frames = vec![
        frame_l1(
            2_000,
            "99.98",
            "100.00",
            "100.12",
            "100.14",
            Some("100.05"),
            None,
        ),
        frame_l1(
            2_040,
            "99.98",
            "100.00",
            "99.50",
            "99.52",
            Some("99.80"),
            None,
        ),
        frame_l1(
            2_050,
            "99.98",
            "100.00",
            "99.50",
            "99.52",
            Some("99.80"),
            None,
        ),
        frame_l1(
            3_000,
            "99.98",
            "100.00",
            "100.12",
            "100.14",
            Some("100.05"),
            None,
        ),
        frame_l1(
            3_040,
            "99.98",
            "100.00",
            "100.12",
            "100.14",
            Some("100.05"),
            None,
        ),
        frame_l1(
            4_000,
            "100.00",
            "100.02",
            "100.02",
            "100.04",
            Some("100.02"),
            Some(AdlShockEvent {
                leg: PairedLeg::Primary,
                cut_fraction: 0.5,
            }),
        ),
        frame_l1(
            4_050,
            "100.10",
            "100.12",
            "100.04",
            "100.06",
            Some("100.08"),
            None,
        ),
    ];

    let ref_rep = run_continuous_basis_replay(&cfg, &frames).expect("reference replay");
    let sk_rep = run_same_kernel_basis_replay(&cfg, &frames).expect("same-kernel replay");
    assert_eq!(ref_rep.orphan_unwind_fills, 1);
    assert_eq!(ref_rep.entries_filled, 1);
    assert_eq!(ref_rep.non_reduce_only_residual_orders, 0);
    assert_golden_parity("delayed_leg2_orphan_and_adl", &ref_rep, &sk_rep);
}

#[test]
fn built_in_track02_same_event_parity_passes() {
    let rep = run_track02_same_event_parity().expect("track02 parity suite");
    assert!(rep.all_passed, "parity failures: {:#?}", rep.scenarios);
    assert_eq!(rep.scenarios_passed, rep.scenarios_total);
}

#[test]
fn portfolio_quota_ignores_another_symbols_stale_quote() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 12_000,
        drain_end_ms: 14_000,
    };
    let mut high = base_cfg(window);
    high.core.clip_usd = 150.0;
    high.core.max_order_usd = 150.0;
    high.core.persist_ms = 20_000;
    let mut low = base_cfg(window);
    low.core.clip_usd = 80.0;
    low.core.max_order_usd = 80.0;
    low.core.persist_ms = 0;
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(400.0),
        track02_allocator: Some(EdgePerQuotaConfig {
            max_single_symbol_quota_share: 0.90,
            ..Default::default()
        }),
        entries: [("HIGH", 0.10), ("LOW", 0.20)]
            .map(|(symbol, imr)| PortfolioSymbolSpec {
                symbol: symbol.into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(imr),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    };
    let run = |high_ms| {
        run_portfolio_basis_replay(
            &manifest,
            &[high.clone(), low.clone()],
            vec![
                vec![frame_l1(
                    high_ms, "99.98", "100.00", "100.25", "100.27", None, None,
                )],
                vec![frame_l1(
                    8_500, "99.98", "100.00", "100.14", "100.16", None, None,
                )],
            ],
        )
        .expect("synthetic portfolio replays")
    };
    let fresh = run(8_000);
    assert_eq!(fresh.symbols[1].report.entries_filled, 0);
    assert!(fresh.track02_allocator_blocked_entries > 0);

    let stale = run(2_200);
    assert_eq!(stale.track02_allocator_blocked_entries, 0);
    assert_eq!(stale.symbols[1].report.entries_filled, 1);
}

fn perp_ndjson_line(
    now_ms: u64,
    symbol: &str,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
) -> String {
    serde_json::json!({
        "now_ms": now_ms,
        "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": format!("io:{symbol}"),
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": p_bid.0, "contracts": p_bid.1 }],
                    "asks": [{ "price": p_ask.0, "contracts": p_ask.1 }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            },
            {
                "book": {
                    "market": symbol,
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": h_bid.0, "contracts": h_bid.1 }],
                    "asks": [{ "price": h_ask.0, "contracts": h_ask.1 }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            }
        ]
    })
    .to_string()
}

fn assert_portfolio_parity(
    label: &str,
    leg_rep: &PortfolioBasisReplayReport,
    sk_rep: &PortfolioBasisReplayReport,
) {
    assert_eq!(
        leg_rep.symbol_count, sk_rep.symbol_count,
        "{label}: symbol_count"
    );
    assert_eq!(
        leg_rep.total_entries_filled, sk_rep.total_entries_filled,
        "{label}: total_entries_filled"
    );
    assert_eq!(
        leg_rep.total_exits_filled, sk_rep.total_exits_filled,
        "{label}: total_exits_filled"
    );
    assert_eq!(
        leg_rep.total_orphan_unwind_fills, sk_rep.total_orphan_unwind_fills,
        "{label}: total_orphan_unwind_fills\nLEG={leg_rep:#?}\nSK={sk_rep:#?}"
    );
    assert_eq!(
        leg_rep.total_rate_limit_blocked_entries, sk_rep.total_rate_limit_blocked_entries,
        "{label}: total_rate_limit_blocked_entries"
    );
    assert_eq!(
        leg_rep.total_portfolio_notional_blocked_entries,
        sk_rep.total_portfolio_notional_blocked_entries,
        "{label}: total_portfolio_notional_blocked_entries"
    );
    assert_eq!(
        leg_rep.track02_allocator_blocked_entries, sk_rep.track02_allocator_blocked_entries,
        "{label}: track02_allocator_blocked_entries"
    );
    assert!(
        (leg_rep.portfolio_realized_pnl_usd - sk_rep.portfolio_realized_pnl_usd).abs() < 1e-6,
        "{label}: realized_pnl leg={} sk={}",
        leg_rep.portfolio_realized_pnl_usd,
        sk_rep.portfolio_realized_pnl_usd
    );
    assert!(
        (leg_rep.portfolio_fees_usd - sk_rep.portfolio_fees_usd).abs() < 1e-6,
        "{label}: fees leg={} sk={}",
        leg_rep.portfolio_fees_usd,
        sk_rep.portfolio_fees_usd
    );
    assert!(
        (leg_rep.portfolio_net_cash_usd - sk_rep.portfolio_net_cash_usd).abs() < 1e-6,
        "{label}: net_cash leg={} sk={}",
        leg_rep.portfolio_net_cash_usd,
        sk_rep.portfolio_net_cash_usd
    );
    assert!(
        (leg_rep.portfolio_terminal_net_equity_delta_usd
            - sk_rep.portfolio_terminal_net_equity_delta_usd)
            .abs()
            < 1e-6,
        "{label}: terminal_net_equity_delta leg={} sk={}",
        leg_rep.portfolio_terminal_net_equity_delta_usd,
        sk_rep.portfolio_terminal_net_equity_delta_usd
    );
    assert!(
        (leg_rep.portfolio_traded_notional_usd - sk_rep.portfolio_traded_notional_usd).abs() < 1e-6,
        "{label}: traded_notional leg={} sk={}",
        leg_rep.portfolio_traded_notional_usd,
        sk_rep.portfolio_traded_notional_usd
    );
    for (l, s) in leg_rep.symbols.iter().zip(sk_rep.symbols.iter()) {
        assert_eq!(l.symbol, s.symbol);
        assert_eq!(
            l.portfolio_notional_blocked_entries,
            s.portfolio_notional_blocked_entries
        );
        assert_eq!(
            l.report.track02_depth_clipped_entries,
            s.report.track02_depth_clipped_entries
        );
        assert_golden_parity(&format!("{label}:{}", l.symbol), &l.report, &s.report);
    }
}

fn build_portfolio_parity_fixture(
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 19_000,
        drain_end_ms: 20_000,
    };
    let mut cfg_a = base_cfg(window);
    cfg_a.core.persist_ms = 0;
    cfg_a.core.clip_usd = 80.0;
    cfg_a.core.max_order_usd = 80.0;
    cfg_a.core.max_notional_usd = 80.0;
    cfg_a.core.max_total_notional_usd = 80.0;
    cfg_a.execution_latency.hedge_order_delay_ms = 40;
    cfg_a.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 10,
        protective_limit_bps: 20.0,
        max_retries: 3,
        retry_interval_ms: 10,
        max_hold_ms: 1_000,
    };
    cfg_a.track02_extensions = Some(Track02ExtensionsConfig {
        l2_depth_clip: Some(L2DepthClipConfig {
            max_slippage_bps: 5.0,
            depth_utilization_fraction: 0.25,
            hard_max_clip_usd: 200.0,
        }),
        hybrid_hedge: Some(HybridHedgePlanner::default()),
        hybrid_max_passive_wait_ms: 5,
        funding_carry_exit: Some(FundingCarryExitConfig {
            convergence_complete_bps: 12.0,
            ..FundingCarryExitConfig::default()
        }),
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    });

    let mut cfg_b = base_cfg(window);
    cfg_b.core.persist_ms = 0;
    cfg_b.core.clip_usd = 80.0;
    cfg_b.core.max_order_usd = 80.0;
    cfg_b.core.max_notional_usd = 160.0;
    cfg_b.core.max_total_notional_usd = 160.0;
    cfg_b.track02_extensions = cfg_a.track02_extensions;

    let tape_a = [
        // Warmup
        perp_ndjson_line(
            1_000,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        // Eval entry 1: Leg 1 fills at 100.00, Leg 2 misses at 2040 -> orphan unwind at 2040/2050
        perp_ndjson_line(
            2_000,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        perp_ndjson_line(
            2_040,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("99.50", "2.0"),
            ("99.52", "2.0"),
        ),
        perp_ndjson_line(
            2_050,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("99.50", "2.0"),
            ("99.52", "2.0"),
        ),
        // Eval entry 2: fills both legs cleanly (clipped by L2DepthClipSizer); settlement frame at 4040 fills Leg 2 without opening a dangling clip
        perp_ndjson_line(
            4_000,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        perp_ndjson_line(
            4_040,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.07", "2.0"),
            ("100.09", "2.0"),
        ),
        // t=8000: rem_bps = 15 > 12 -> HoldForCarry; t=10000: rem_bps = 10 <= 12 -> ExitPairIoc fills!
        perp_ndjson_line(
            8_000,
            "SYMA",
            ("100.15", "2.0"),
            ("100.17", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        perp_ndjson_line(
            10_000,
            "SYMA",
            ("100.10", "2.0"),
            ("100.12", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        perp_ndjson_line(
            10_040,
            "SYMA",
            ("100.07", "2.0"),
            ("100.09", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        // Entry attempt during shared 429 burst cooldown (trigger_at=12_000, retry=2_000) -> blocked in portfolio, settles cleanly in single-symbol
        perp_ndjson_line(
            12_500,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        perp_ndjson_line(
            12_540,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.07", "2.0"),
            ("100.09", "2.0"),
        ),
        perp_ndjson_line(
            19_500,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
        perp_ndjson_line(
            19_540,
            "SYMA",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ]
    .join("\n");

    let tape_b = [
        perp_ndjson_line(
            1_100,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        // Blocked while SYMA holds margin / headroom (t=5_000, t=6_000)
        perp_ndjson_line(
            5_000,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.16", "2.0"),
            ("100.18", "2.0"),
        ),
        perp_ndjson_line(
            6_000,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.16", "2.0"),
            ("100.18", "2.0"),
        ),
        // After SYMA exits at 10_040, SYMB enters cleanly at 10_500 and exits at 11_500 before 429 burst
        perp_ndjson_line(
            10_500,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.16", "2.0"),
            ("100.18", "2.0"),
        ),
        perp_ndjson_line(
            11_500,
            "SYMB",
            ("100.10", "2.0"),
            ("100.12", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        // Blocked by shared HTTP 429 cooldown (trigger_at=12_000, retry=2_000)
        perp_ndjson_line(
            12_800,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.16", "2.0"),
            ("100.18", "2.0"),
        ),
        perp_ndjson_line(
            19_600,
            "SYMB",
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ]
    .join("\n");

    std::fs::create_dir_all(dir).expect("create fixture dir");
    let cfg_a_path = dir.join("syma_cfg.json");
    let cfg_b_path = dir.join("symb_cfg.json");
    let tape_a_path = dir.join("syma.ndjson");
    let tape_b_path = dir.join("symb.ndjson");
    let manifest_path = dir.join("manifest.json");
    std::fs::write(&cfg_a_path, serde_json::to_string_pretty(&cfg_a).unwrap()).unwrap();
    std::fs::write(&cfg_b_path, serde_json::to_string_pretty(&cfg_b).unwrap()).unwrap();
    std::fs::write(&tape_a_path, format!("{tape_a}\n")).unwrap();
    std::fs::write(&tape_b_path, format!("{tape_b}\n")).unwrap();

    let manifest = PortfolioReplayManifest {
        shared_hedge_budget: Some(ReplayLegBudgetConfig::LighterStandard(
            LighterStandardLegBudgetConfig {
                window_ms: 60_000,
                max_creates_per_window: 10,
                max_cancels_per_window: 10,
                max_rest_per_window: 20,
                entry_soft_cap_pct: 75,
                cooldown_ms_on_rate_limit: 2_000,
                max_consecutive_rate_limits_before_halt: 5,
            },
        )),
        portfolio_max_gross_notional_usd: Some(250.0),
        synthetic_rate_limit_bursts: vec![SyntheticRateLimitBurst {
            trigger_at_ms: 12_000,
            leg: PairedLeg::Hedge,
            retry_after_ms: Some(2_000),
        }],
        quota_priority: Some(PortfolioQuotaPriorityConfig {
            high_water_pct: 20.0,
            notional_reserve_frac: 0.30,
            high_water_extra_edge_bps: 2.0,
        }),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 0.5,
            off_hours_imr_multiplier: 1.5,
            max_single_symbol_quota_share: 0.80,
        }),
        evaluator_sha256: None,
        min_m_cum_trials: None,
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYMA".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: std::path::PathBuf::from("syma_cfg.json"),
                tape_path: std::path::PathBuf::from("syma.ndjson"),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYMB".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: std::path::PathBuf::from("symb_cfg.json"),
                tape_path: std::path::PathBuf::from("symb.ndjson"),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
        ],
    };
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    (manifest_path, cfg_a_path, tape_a_path)
}

#[test]
fn portfolio_manifest_same_kernel_matches_legacy_within_1e6_with_extensions_and_429() {
    let dir = std::env::temp_dir().join(format!("aleph_sk_port_parity_{}", std::process::id()));
    let (manifest_path, cfg_a_path, tape_a_path) = build_portfolio_parity_fixture(&dir);

    let sk_port = run_portfolio_basis_manifest_file(&manifest_path).expect("same-kernel portfolio");
    let leg_port =
        run_portfolio_basis_manifest_file_legacy(&manifest_path).expect("legacy portfolio");
    assert_portfolio_parity("portfolio_manifest_ext_429", &leg_port, &sk_port);
    assert!(sk_port.total_entries_filled >= 2);
    assert!(sk_port.total_exits_filled >= 2);
    assert!(sk_port.total_orphan_unwind_fills >= 1);
    assert!(sk_port.total_rate_limit_blocked_entries >= 1);
    assert!(sk_port.symbols[0].report.track02_depth_clipped_entries >= 1);

    let sk_single = run_basis_tape_file(&cfg_a_path, &tape_a_path).expect("same-kernel single");
    let leg_single = run_basis_tape_file_legacy(&cfg_a_path, &tape_a_path).expect("legacy single");
    assert_golden_parity("basis_tape_file_default_vs_legacy", &leg_single, &sk_single);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_file_entry_points_preserve_implicit_simultaneous_mode() {
    let dir = std::env::temp_dir().join(format!("aleph_simultaneous_{}", std::process::id()));
    let (manifest_path, cfg_path, tape_path) = build_portfolio_parity_fixture(&dir);
    let mut cfg: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    cfg["execution_latency"]
        .as_object_mut()
        .unwrap()
        .remove("execution_mode")
        .expect("fixture specifies sequential mode");
    std::fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();

    let single = run_basis_tape_file(&cfg_path, &tape_path).unwrap();
    let original_single = run_basis_tape_file_legacy(&cfg_path, &tape_path).unwrap();
    let mixed_err = run_portfolio_basis_manifest_file(&manifest_path)
        .unwrap_err()
        .to_string();
    assert!(
        mixed_err.contains("mixed execution_mode portfolio manifests"),
        "default portfolio entry must reject mixed modes: {mixed_err}"
    );
    let original_portfolio = run_portfolio_basis_manifest_file_legacy(&manifest_path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(original_single.entries_filled > 0);
    assert!(original_portfolio.total_entries_filled > 0);
    assert_eq!(
        single, original_single,
        "implicit simultaneous single-symbol replay must preserve original report"
    );
}

#[test]
fn same_kernel_portfolio_exercises_hybrid_hedge_l2_clip_and_carry_exit() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 15_000,
        drain_end_ms: 16_000,
    };
    let mut cfg = base_cfg(window);
    cfg.core.persist_ms = 0;
    cfg.core.clip_usd = 100.0;
    cfg.core.max_order_usd = 100.0;
    cfg.core.max_notional_usd = 200.0;
    cfg.core.max_total_notional_usd = 200.0;
    cfg.execution_latency.primary_order_delay_ms = 0;
    cfg.execution_latency.hedge_order_delay_ms = 40;
    cfg.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 10,
        protective_limit_bps: 20.0,
        max_retries: 3,
        retry_interval_ms: 10,
        max_hold_ms: 1_000,
    };
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        l2_depth_clip: Some(L2DepthClipConfig {
            max_slippage_bps: 5.0,
            depth_utilization_fraction: 0.25,
            hard_max_clip_usd: 200.0,
        }),
        hybrid_hedge: Some(HybridHedgePlanner::default()),
        funding_carry_exit: Some(FundingCarryExitConfig::default()),
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    });
    let manifest = PortfolioReplayManifest {
        entries: vec![PortfolioSymbolSpec {
            symbol: "EXT".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let f_carry_hold = frame_l1(
        8_000,
        "100.20",
        "100.22",
        "100.00",
        "100.02",
        Some("100.11"),
        None,
    );
    let mut f_carry_hold = f_carry_hold;
    f_carry_hold.funding_clock = Some(FundingClockSample {
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: 0.5, // +12 bps/day > min_carry=2.0 -> HoldForCarry
        next_settlement_ms: 1_808_000,
        ..FundingClockSample::default()
    });
    let mut f_carry_urgent = frame_l1(
        10_000,
        "100.20",
        "100.22",
        "100.00",
        "100.02",
        Some("100.11"),
        None,
    );
    f_carry_urgent.funding_clock = Some(FundingClockSample {
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 0.0, // -24 bps/day <= adverse=-4 -> UrgentFlatten
        next_settlement_ms: 1_810_000,
        ..FundingClockSample::default()
    });
    let mut f_entry = BasisReplayFrame {
        primary: l2_book(2_000, &[("99.98", "2.0")], &[("100.00", "2.0")]),
        hedge: l2_book(2_000, &[("100.14", "2.0")], &[("100.16", "2.0")]),
        ..frame_l1(
            2_000,
            "99.98",
            "100.00",
            "100.14",
            "100.16",
            Some("100.06"),
            None,
        )
    };
    f_entry.now_ms = 2_000;
    let frames = vec![
        // Leg 1 fills at 100.00 (clipped by L2DepthClipSizer: 25% of $200 = $50 < $100);
        // Leg 2 misses at 2040 because Hedge ask/bid moved slightly to 100.02/100.04
        // while keeping positive hedge edge -> PlaceBoundedHedge triggers HybridHedgePlanner!
        f_entry,
        frame_l1(
            2_040,
            "99.98",
            "100.00",
            "100.02",
            "100.04",
            Some("100.03"),
            None,
        ),
        frame_l1(
            2_050,
            "99.98",
            "100.00",
            "100.02",
            "100.04",
            Some("100.03"),
            None,
        ),
        // Bounded hedge missed at 2_050 (passive); retry at 2_070 flattens or hedge fills at 100.03/100.05 -> Idle!
        frame_l1(
            2_070,
            "99.98",
            "100.00",
            "99.50",
            "99.52",
            Some("99.80"),
            None,
        ),
        // Fresh clean paired entry at 4_000 (both legs fill at 0..40ms) -> open position for carry exit check
        frame_l1(
            4_000,
            "99.98",
            "100.00",
            "100.14",
            "100.16",
            Some("100.06"),
            None,
        ),
        frame_l1(
            4_040,
            "99.98",
            "100.00",
            "100.14",
            "100.16",
            Some("100.06"),
            None,
        ),
        f_carry_hold,
        f_carry_urgent,
    ];
    let rep = run_same_kernel_portfolio_basis_replay(&manifest, &[cfg], vec![frames])
        .expect("same-kernel portfolio with extensions");
    let sym = &rep.symbols[0].report;
    assert!(sym.track02_depth_clipped_entries >= 1);
    assert!(sym.track02_hybrid_hedge_plans >= 1);
    assert!(sym.track02_carry_holds >= 1);
    assert!(sym.track02_carry_urgent_flattens >= 1);
}

#[test]
fn cli_basis_and_shadow_mcum_trials_and_legacy_flag_roundtrip() {
    let dir = std::env::temp_dir().join(format!("aleph_cli_mcum_{}", std::process::id()));
    let (manifest_path, cfg_a_path, tape_a_path) = build_portfolio_parity_fixture(&dir);
    let cross_bin = env!("CARGO_BIN_EXE_cross_venue");

    let run_cross = |args: &[&str], env_val: Option<&str>| -> serde_json::Value {
        let mut cmd = std::process::Command::new(cross_bin);
        cmd.args(args);
        if let Some(v) = env_val {
            cmd.env("ALEPH_MCUM_TRIALS", v);
        } else {
            cmd.env_remove("ALEPH_MCUM_TRIALS");
        }
        let out = cmd.output().expect("spawn cross_venue");
        assert!(
            out.status.success(),
            "cross_venue {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("parse cross_venue json")
    };

    let c_a = cfg_a_path.to_str().unwrap();
    let t_a = tape_a_path.to_str().unwrap();
    let m_p = manifest_path.to_str().unwrap();

    let single_unset = run_cross(&["basis-replay", c_a, t_a], None);
    assert!(single_unset.get("m_cum_trials_applied").is_none());
    let single_set = run_cross(&["basis-replay", "--legacy-replay", c_a, t_a], Some("17"));
    assert_eq!(single_set["m_cum_trials_applied"], serde_json::json!(17));

    let port_unset = run_cross(&["basis-portfolio-replay", m_p], None);
    assert!(port_unset.get("m_cum_trials_applied").is_none());
    let port_set = run_cross(
        &["basis-portfolio-replay", "--legacy-replay", m_p],
        Some("17"),
    );
    assert_eq!(port_set["m_cum_trials_applied"], serde_json::json!(17));

    let shadow_bin = env!("CARGO_BIN_EXE_track01_track02_shadow");
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let shadow_cfg = manifest_dir.join("examples/track03_lighter_rh_standard_shadow.toml");
    let shadow_tape = dir.join("shadow.jsonl");
    let t0 = 1_700_000_000_000_u64;
    std::fs::write(
        &shadow_tape,
        format!(
            "{{\"kind\":\"track3_bbo\",\"symbol_id\":1006,\"now_ms\":{t0},\"bid\":99.98,\"ask\":100.02,\"bid_sz\":10.0,\"ask_sz\":10.0,\"recv_ms\":{t0}}}\n"
        ),
    )
    .unwrap();

    let run_shadow = |env_val: Option<&str>| -> serde_json::Value {
        let mut cmd = std::process::Command::new(shadow_bin);
        cmd.args([
            "--track",
            "3",
            "--config",
            shadow_cfg.to_str().unwrap(),
            "--replay",
            shadow_tape.to_str().unwrap(),
        ]);
        if let Some(v) = env_val {
            cmd.env("ALEPH_MCUM_TRIALS", v);
        } else {
            cmd.env_remove("ALEPH_MCUM_TRIALS");
        }
        let out = cmd.output().expect("spawn track01_track02_shadow");
        assert!(
            out.status.success(),
            "shadow cli failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("parse shadow json")
    };

    let sh_unset = run_shadow(None);
    assert!(sh_unset.get("m_cum_trials_applied").is_none());
    let sh_set = run_shadow(Some("17"));
    assert_eq!(sh_set["m_cum_trials_applied"], serde_json::json!(17));

    // Preserve user `max_order_usd` below `clip_usd_override` instead of raising it.
    let mut cfg: aleph_tx::strategy::basis_replay::BasisReplayConfig =
        serde_json::from_str(&std::fs::read_to_string(&cfg_a_path).unwrap()).unwrap();
    cfg.core.max_order_usd = 5.0;
    let spec = aleph_tx::strategy::basis_replay::PortfolioSymbolSpec {
        symbol: "AAPL".into(),
        venue_pair: "xyz-lighter".into(),
        config_path: cfg_a_path.clone(),
        tape_path: tape_a_path.clone(),
        max_notional_usd_override: None,
        clip_usd_override: Some(10.0),
        base_imr_fraction: None,
    };
    spec.apply_overrides(&mut cfg).unwrap();
    assert!((cfg.core.max_order_usd - 5.0).abs() < 1e-9);
    assert!((cfg.core.clip_usd - 10.0).abs() < 1e-9);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn same_kernel_funding_settles_at_pre_trade_inventory_and_settled_oracle_evidence() {
    use aleph_tx::strategy::relative_value::{
        Book as RvBook, Frame as RvFrame, FundingForecast, FundingPoint, FundingSettlement,
        Level as RvLevel, MarketFrame as RvMarketFrame, Oracle as RvOracle,
        OracleMode as RvOracleMode,
    };
    let mk_rv_frame = |now_ms: u64,
                       p_bid: &str,
                       p_ask: &str,
                       h_bid: &str,
                       h_ask: &str,
                       next_settle_ms: u64,
                       fc_rate: &str,
                       settled_rate: Option<(&str, &str)>|
     -> RvFrame {
        let fc_r = dec(fc_rate);
        let settled = settled_rate
            .map(|(r, px)| {
                vec![FundingSettlement {
                    at_ms: 2_000,
                    rate: dec(r),
                    oracle_price: dec(px),
                }]
            })
            .unwrap_or_default();
        let oracle = |ts: u64| RvOracle {
            price: dec("100.00"),
            timestamp_ms: ts,
            mode: RvOracleMode::LiveExternal,
        };
        let leg = |mkt: &str, bid: &str, ask: &str, fc_r: Decimal, s: Vec<FundingSettlement>| {
            RvMarketFrame {
                book: RvBook {
                    market: mkt.into(),
                    timestamp_ms: now_ms,
                    receipt_ms: None,
                    tradable: true,
                    bids: vec![RvLevel {
                        price: dec(bid),
                        contracts: dec("10.0"),
                    }],
                    asks: vec![RvLevel {
                        price: dec(ask),
                        contracts: dec("10.0"),
                    }],
                    bounds: None,
                    available_notional: dec("50000"),
                },
                oracle: oracle(now_ms),
                forecast: Some(FundingForecast {
                    observed_at_ms: now_ms,
                    payments: vec![FundingPoint {
                        at_ms: next_settle_ms,
                        rate: fc_r,
                        uncertainty_bps: Decimal::ZERO,
                        oracle_price: dec("100.00"),
                    }],
                }),
                settled: s,
                witnessed_settlements: Vec::new(),
            }
        };
        RvFrame {
            now_ms,
            reference: oracle(now_ms),
            equity_session: None,
            legs: [
                leg("p", p_bid, p_ask, fc_r, settled),
                leg("h", h_bid, h_ask, Decimal::ZERO, Vec::new()),
            ],
        }
    };

    // Case 1: Flat through t=2000 settlement, then enter at t=2100 -> realized funding MUST be 0.0
    // across missing / +30bp / -30bp settled evidence!
    for settled_case in [None, Some(("0.003", "100.00")), Some(("-0.003", "100.00"))] {
        let rv_frames = vec![
            mk_rv_frame(
                1_900, "99.99", "100.00", "99.99", "100.00", 2_000, "0.001", None,
            ),
            mk_rv_frame(
                2_000,
                "99.99",
                "100.00",
                "99.99",
                "100.00",
                3_000,
                "0.001",
                settled_case,
            ),
            mk_rv_frame(
                2_100, "99.99", "100.00", "100.20", "100.22", 3_000, "0.001", None,
            ),
        ];
        let b_frames = aleph_tx::strategy::basis_replay::basis_frames_from_perp_frames(
            &rv_frames,
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let mut cfg = base_cfg(ReplayWindowSpec {
            warmup_start_ms: 1_900,
            eval_start_ms: 1_900,
            eval_end_ms: 2_200,
            drain_end_ms: 2_200,
        });
        cfg.core.persist_ms = 0;
        cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        cfg.execution_latency.drain_flatten_positions = false;
        let rep = run_same_kernel_basis_replay(&cfg, &b_frames).unwrap();
        assert_eq!(rep.entries_filled, 1);
        if let Some(attr) = rep.funding_attribution {
            assert_eq!(attr.realized_funding_net_usd, 0.0);
            assert_eq!(attr.settlement_events, 0);
        }
    }

    // Case 2: Open BEFORE t=2000 settlement: missing vs +30bp vs -30bp produce 3 distinct outcomes.
    let run_open_case = |settled_case: Option<(&str, &str)>| {
        let rv_frames = vec![
            mk_rv_frame(
                1_900, "99.99", "100.00", "100.20", "100.22", 2_000, "0.001", None,
            ),
            mk_rv_frame(
                2_000,
                "99.99",
                "100.00",
                "100.20",
                "100.22",
                3_000,
                "0.001",
                settled_case,
            ),
            mk_rv_frame(
                2_100, "99.99", "100.00", "100.20", "100.22", 3_000, "0.001", None,
            ),
        ];
        let b_frames = aleph_tx::strategy::basis_replay::basis_frames_from_perp_frames(
            &rv_frames,
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let mut cfg = base_cfg(ReplayWindowSpec {
            warmup_start_ms: 1_900,
            eval_start_ms: 1_900,
            eval_end_ms: 2_200,
            drain_end_ms: 2_200,
        });
        cfg.core.persist_ms = 0;
        cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
        cfg.execution_latency.drain_flatten_positions = false;
        run_same_kernel_basis_replay(&cfg, &b_frames).unwrap()
    };
    let r_miss = run_open_case(None);
    let r_pos = run_open_case(Some(("0.003", "100.00")));
    let r_neg = run_open_case(Some(("-0.003", "100.00")));
    assert_eq!(
        r_miss
            .funding_attribution
            .as_ref()
            .unwrap()
            .realized_funding_net_usd,
        0.0
    );
    let pos_net = r_pos
        .funding_attribution
        .as_ref()
        .unwrap()
        .realized_funding_net_usd;
    let neg_net = r_neg
        .funding_attribution
        .as_ref()
        .unwrap()
        .realized_funding_net_usd;
    assert!(pos_net < 0.0, "+30bp long primary pays funding: {pos_net}");
    assert!(
        neg_net > 0.0,
        "-30bp long primary receives funding: {neg_net}"
    );
    assert!((pos_net + neg_net).abs() < 1e-9);
}

#[test]
fn portfolio_same_kernel_wires_realized_funding_into_drawdown_and_settlement_currency() {
    let dir = std::env::temp_dir().join("aleph_tx_t2_funding_portfolio_dd_test");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut cfg = base_cfg(ReplayWindowSpec {
        warmup_start_ms: 1_900,
        eval_start_ms: 1_900,
        eval_end_ms: 2_300,
        drain_end_ms: 2_300,
    });
    cfg.core.persist_ms = 0;
    cfg.primary_taker_fee_bps = 0.0;
    cfg.hedge_taker_fee_bps = 0.0;
    cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
    cfg.execution_latency.drain_flatten_positions = false;
    let cfg_path = dir.join("cfg.json");
    let tape_path = dir.join("tape.ndjson");
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    // Two frames: enter at t=1900, pay large positive funding (+500 bps = 5%) on long primary at t=2000,
    // causing intraday equity drawdown without any price change, while resolving real USDC currency.
    let f1 = serde_json::json!({
        "now_ms": 1_900,
        "reference": {"price": "100.05", "timestamp_ms": 1_900, "mode": "internal"},
        "equity_session": null,
        "legs": [
            {
                "book": {"market": "io:ETH", "timestamp_ms": 1_900, "tradable": true,
                         "bids": [{"price": "99.99", "contracts": "10.0"}],
                         "asks": [{"price": "100.00", "contracts": "10.0"}],
                         "bounds": null, "available_notional": "50000"},
                "oracle": {"price": "100.00", "timestamp_ms": 1_900, "mode": "internal"},
                "forecast": {"observed_at_ms": 1_900, "payments": [{"at_ms": 2_000, "rate": "0.001", "uncertainty_bps": "0", "oracle_price": "100.00"}]},
                "settled": []
            },
            {
                "book": {"market": "110", "timestamp_ms": 1_900, "tradable": true,
                         "bids": [{"price": "100.20", "contracts": "10.0"}],
                         "asks": [{"price": "100.22", "contracts": "10.0"}],
                         "bounds": null, "available_notional": "50000"},
                "oracle": {"price": "100.00", "timestamp_ms": 1_900, "mode": "internal"},
                "forecast": {"observed_at_ms": 1_900, "payments": [{"at_ms": 2_000, "rate": "0", "uncertainty_bps": "0", "oracle_price": "100.00"}]},
                "settled": []
            }
        ]
    });
    let f2 = serde_json::json!({
        "now_ms": 2_000,
        "reference": {"price": "100.05", "timestamp_ms": 2_000, "mode": "internal"},
        "equity_session": null,
        "legs": [
            {
                "book": {"market": "io:ETH", "timestamp_ms": 2_000, "tradable": true,
                         "bids": [{"price": "99.99", "contracts": "10.0"}],
                         "asks": [{"price": "100.00", "contracts": "10.0"}],
                         "bounds": null, "available_notional": "50000"},
                "oracle": {"price": "100.00", "timestamp_ms": 2_000, "mode": "internal"},
                "forecast": {"observed_at_ms": 2_000, "payments": [{"at_ms": 3_000, "rate": "0", "uncertainty_bps": "0", "oracle_price": "100.00"}]},
                "settled": [{"at_ms": 2_000, "rate": "0.05", "oracle_price": "100.00"}]
            },
            {
                "book": {"market": "110", "timestamp_ms": 2_000, "tradable": true,
                         "bids": [{"price": "100.20", "contracts": "10.0"}],
                         "asks": [{"price": "100.22", "contracts": "10.0"}],
                         "bounds": null, "available_notional": "50000"},
                "oracle": {"price": "100.00", "timestamp_ms": 2_000, "mode": "internal"},
                "forecast": {"observed_at_ms": 2_000, "payments": [{"at_ms": 3_000, "rate": "0", "uncertainty_bps": "0", "oracle_price": "100.00"}]},
                "settled": [{"at_ms": 2_000, "rate": "0", "oracle_price": "100.00"}]
            }
        ]
    });
    std::fs::write(&tape_path, format!("{f1}\n{f2}\n")).unwrap();
    let manifest_path = dir.join("manifest.json");
    let manifest = PortfolioReplayManifest {
        shared_hedge_budget: None,
        portfolio_max_gross_notional_usd: None,
        synthetic_rate_limit_bursts: Vec::new(),
        quota_priority: None,
        track02_allocator: None,
        evaluator_sha256: None,
        min_m_cum_trials: None,
        entries: vec![PortfolioSymbolSpec {
            symbol: "ETH".into(),
            venue_pair: "entropy-lighter".into(),
            config_path: std::path::PathBuf::from("cfg.json"),
            tape_path: std::path::PathBuf::from("tape.ndjson"),
            max_notional_usd_override: None,
            clip_usd_override: None,
            base_imr_fraction: None,
        }],
    };
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let rep = run_portfolio_basis_manifest_file(&manifest_path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(rep.portfolio_realized_funding_net_usd < -1.0);
    assert!(
        (rep.portfolio_net_cash_with_realized_funding_usd
            - (rep.portfolio_net_cash_usd + rep.portfolio_realized_funding_net_usd))
            .abs()
            < 1e-9
    );
    assert_eq!(rep.portfolio_unverified_settlement_slots, 0);
    assert!(
        rep.max_portfolio_drawdown_usd >= rep.portfolio_realized_funding_net_usd.abs() - 1e-6,
        "intraday drawdown ({}) must include negative realized funding ({})",
        rep.max_portfolio_drawdown_usd,
        rep.portfolio_realized_funding_net_usd
    );
    let attr = rep.symbols[0].report.funding_attribution.as_ref().unwrap();
    assert_eq!(attr.primary_settlement_currency, "USDC");
    assert_eq!(attr.hedge_settlement_currency, "USDC");
}
