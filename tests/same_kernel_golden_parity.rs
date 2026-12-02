use aleph_tx::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, BasisSessionBandParams, BasisSessionBandsConfig,
    NormalizedLegBook, ResidualRecoveryPolicy, session_regime_at,
};
use aleph_tx::strategy::basis_replay::{
    AdlShockEvent, BasisReplayConfig, BasisReplayFrame, BasisReplayReport,
    LighterStandardLegBudgetConfig, OrphanUnwindConfig, PortfolioReplayManifest,
    PortfolioSymbolSpec, ReplayExecutionLatencyConfig, ReplayExecutionMode, ReplayLegBudgetConfig,
    SyntheticRateLimitBurst, run_continuous_basis_replay, run_portfolio_basis_replay,
    run_same_kernel_basis_replay, run_track02_same_event_parity,
};
use aleph_tx::strategy::kalman_basis::SessionRegime;
use aleph_tx::strategy::pipeline_driver::ReplayWindowSpec;
use aleph_tx::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use aleph_tx::strategy::track02_allocator::EdgePerQuotaConfig;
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
