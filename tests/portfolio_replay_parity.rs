//! Paired parity tests comparing legacy `run_portfolio_basis_replay` against
//! same-kernel `run_same_kernel_portfolio_basis_replay` across orders, fills,
//! synthetic 429 cooldowns (with and without `Retry-After`), portfolio caps, and
//! terminal inventory conservation (`W7-2`).

use aleph_tx::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, NormalizedLegBook, ResidualRecoveryPolicy,
    session_regime_at,
};
use aleph_tx::strategy::basis_replay::{
    BasisReplayConfig, BasisReplayFrame, BasisReplayReport, LighterStandardLegBudgetConfig,
    OrphanUnwindConfig, PortfolioBasisReplayReport, PortfolioQuotaPriorityConfig,
    PortfolioReplayManifest, PortfolioSymbolSpec, ReplayExecutionLatencyConfig,
    ReplayExecutionMode, ReplayLegBudgetConfig, SyntheticRateLimitBurst,
    run_portfolio_basis_replay, run_same_kernel_portfolio_basis_replay,
};
use aleph_tx::strategy::kalman_basis::SessionRegime;
use aleph_tx::strategy::pipeline_driver::ReplayWindowSpec;
use aleph_tx::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use aleph_tx::strategy::track02_allocator::EdgePerQuotaConfig;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn l1_book(now_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: dec(bid.0),
        bid_sz: dec(bid.1),
        ask_px: dec(ask.0),
        ask_sz: dec(ask.1),
        bids: vec![(dec(bid.0), dec(bid.1))],
        asks: vec![(dec(ask.0), dec(ask.1))],
    }
}

fn frame(
    now_ms: u64,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: l1_book(now_ms, p_bid, p_ask),
        hedge: l1_book(now_ms, h_bid, h_ask),
        reference_oracle_px: Some(dec("100.05")),
        regime: session_regime_at(now_ms),
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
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
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 80.0,
            max_notional_usd: 160.0,
            max_order_usd: 80.0,
            max_total_notional_usd: 160.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 15.0,
            max_oracle_divergence_bps: 60.0,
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
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn assert_single_parity(label: &str, leg: &BasisReplayReport, sk: &BasisReplayReport) {
    assert_eq!(
        (leg.warmup_ticks, leg.eval_ticks, leg.drain_ticks),
        (sk.warmup_ticks, sk.eval_ticks, sk.drain_ticks),
        "{label}: ticks mismatch"
    );
    assert_eq!(leg.entries_filled, sk.entries_filled, "{label}: entries");
    assert_eq!(leg.exits_filled, sk.exits_filled, "{label}: exits");
    assert_eq!(
        leg.orphan_unwind_fills, sk.orphan_unwind_fills,
        "{label}: orphan_unwind_fills"
    );
    assert_eq!(
        leg.drain_flatten_fills, sk.drain_flatten_fills,
        "{label}: drain_flatten_fills"
    );
    assert_eq!(
        leg.rate_limit_blocked_entries, sk.rate_limit_blocked_entries,
        "{label}: rate_limit_blocked_entries"
    );
    assert!(
        (leg.terminal_inv_primary - sk.terminal_inv_primary).abs() < 1e-9,
        "{label}: terminal_inv_primary leg={} sk={}",
        leg.terminal_inv_primary,
        sk.terminal_inv_primary
    );
    assert!(
        (leg.terminal_inv_hedge - sk.terminal_inv_hedge).abs() < 1e-9,
        "{label}: terminal_inv_hedge leg={} sk={}",
        leg.terminal_inv_hedge,
        sk.terminal_inv_hedge
    );
    assert!(
        (leg.realized_pnl_usd - sk.realized_pnl_usd).abs() < 1e-6,
        "{label}: realized_pnl_usd leg={} sk={}",
        leg.realized_pnl_usd,
        sk.realized_pnl_usd
    );
    assert!(
        (leg.fees_usd - sk.fees_usd).abs() < 1e-6,
        "{label}: fees_usd leg={} sk={}",
        leg.fees_usd,
        sk.fees_usd
    );
    assert!(
        (leg.net_cash_usd - sk.net_cash_usd).abs() < 1e-6,
        "{label}: net_cash_usd leg={} sk={}",
        leg.net_cash_usd,
        sk.net_cash_usd
    );
}

fn assert_portfolio_parity(
    label: &str,
    leg: &PortfolioBasisReplayReport,
    sk: &PortfolioBasisReplayReport,
) {
    assert_eq!(leg.symbol_count, sk.symbol_count, "{label}: symbol_count");
    assert_eq!(
        leg.total_entries_filled, sk.total_entries_filled,
        "{label}: total_entries_filled"
    );
    assert_eq!(
        leg.total_exits_filled, sk.total_exits_filled,
        "{label}: total_exits_filled"
    );
    assert_eq!(
        leg.total_orphan_unwind_fills, sk.total_orphan_unwind_fills,
        "{label}: total_orphan_unwind_fills"
    );
    assert_eq!(
        leg.total_rate_limit_blocked_entries, sk.total_rate_limit_blocked_entries,
        "{label}: total_rate_limit_blocked_entries"
    );
    assert_eq!(
        leg.total_portfolio_notional_blocked_entries, sk.total_portfolio_notional_blocked_entries,
        "{label}: total_portfolio_notional_blocked_entries"
    );
    assert_eq!(
        leg.track02_allocator_blocked_entries, sk.track02_allocator_blocked_entries,
        "{label}: track02_allocator_blocked_entries"
    );
    assert_eq!(
        leg.venue_cap_blocked_entries, sk.venue_cap_blocked_entries,
        "{label}: venue_cap_blocked_entries"
    );
    assert_eq!(
        leg.total_portfolio_downsized_entries, sk.total_portfolio_downsized_entries,
        "{label}: total_portfolio_downsized_entries"
    );
    assert_eq!(
        leg.unhedged_terminal_residual_symbols, sk.unhedged_terminal_residual_symbols,
        "{label}: unhedged_terminal_residual_symbols"
    );
    assert_eq!(
        leg.terminal_drain_verified, sk.terminal_drain_verified,
        "{label}: terminal_drain_verified"
    );
    assert!(
        (leg.portfolio_realized_pnl_usd - sk.portfolio_realized_pnl_usd).abs() < 1e-6,
        "{label}: portfolio_realized_pnl leg={} sk={}",
        leg.portfolio_realized_pnl_usd,
        sk.portfolio_realized_pnl_usd
    );
    assert!(
        (leg.portfolio_fees_usd - sk.portfolio_fees_usd).abs() < 1e-6,
        "{label}: portfolio_fees leg={} sk={}",
        leg.portfolio_fees_usd,
        sk.portfolio_fees_usd
    );
    assert!(
        (leg.portfolio_net_cash_usd - sk.portfolio_net_cash_usd).abs() < 1e-6,
        "{label}: portfolio_net_cash leg={} sk={}",
        leg.portfolio_net_cash_usd,
        sk.portfolio_net_cash_usd
    );
    assert!(
        (leg.portfolio_terminal_net_equity_delta_usd - sk.portfolio_terminal_net_equity_delta_usd)
            .abs()
            < 1e-6,
        "{label}: terminal_net_equity_delta leg={} sk={}",
        leg.portfolio_terminal_net_equity_delta_usd,
        sk.portfolio_terminal_net_equity_delta_usd
    );
    assert!(
        (leg.portfolio_traded_notional_usd - sk.portfolio_traded_notional_usd).abs() < 1e-6,
        "{label}: traded_notional leg={} sk={}",
        leg.portfolio_traded_notional_usd,
        sk.portfolio_traded_notional_usd
    );
    assert!(
        (leg.peak_portfolio_gross_notional_usd - sk.peak_portfolio_gross_notional_usd).abs() < 1e-6,
        "{label}: peak_portfolio_gross leg={} sk={}",
        leg.peak_portfolio_gross_notional_usd,
        sk.peak_portfolio_gross_notional_usd
    );
    for (metric, legacy, same) in [
        (
            "reserved gross",
            leg.peak_portfolio_reserved_gross_notional_usd,
            sk.peak_portfolio_reserved_gross_notional_usd,
        ),
        (
            "entry reservation",
            leg.peak_portfolio_entry_reserved_gross_notional_usd,
            sk.peak_portfolio_entry_reserved_gross_notional_usd,
        ),
        (
            "drawdown",
            leg.max_portfolio_drawdown_usd,
            sk.max_portfolio_drawdown_usd,
        ),
    ] {
        assert!(
            (legacy - same).abs() < 1e-6,
            "{label} {metric}: {legacy} != {same}"
        );
    }
    for (l, s) in leg.symbols.iter().zip(sk.symbols.iter()) {
        assert_eq!(l.symbol, s.symbol);
        assert_eq!(
            l.portfolio_notional_blocked_entries,
            s.portfolio_notional_blocked_entries
        );
        assert_single_parity(&format!("{label}:{}", l.symbol), &l.report, &s.report);
    }
}

#[test]
fn portfolio_synthetic_429_without_retry_after_matches_legacy_cooldown_and_inventory() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 80_000,
        drain_end_ms: 85_000,
    };
    let cfg_a = base_cfg(window);
    let cfg_b = base_cfg(window);

    let sym_a = vec![
        frame(
            1_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.01", "2.0"),
        ),
        frame(
            2_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            5_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            20_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            66_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            70_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            82_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
        frame(
            85_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ];
    let sym_b = vec![
        frame(
            1_100,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.01", "2.0"),
        ),
        frame(
            2_100,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            10_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            21_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            67_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            71_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            85_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ];

    for (tag, burst_leg) in [
        ("primary_none_retry", PairedLeg::Primary),
        ("hedge_none_retry", PairedLeg::Hedge),
    ] {
        let manifest = PortfolioReplayManifest {
            synthetic_rate_limit_bursts: vec![SyntheticRateLimitBurst {
                trigger_at_ms: 5_000,
                leg: burst_leg,
                retry_after_ms: None,
            }],
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "SYMA".into(),
                    venue_pair: "entropy-lighter".into(),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "SYMB".into(),
                    venue_pair: "entropy-lighter".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let leg = run_portfolio_basis_replay(
            &manifest,
            &[cfg_a.clone(), cfg_b.clone()],
            vec![sym_a.clone(), sym_b.clone()],
        )
        .expect("legacy replay");
        let sk = run_same_kernel_portfolio_basis_replay(
            &manifest,
            &[cfg_a.clone(), cfg_b.clone()],
            vec![sym_a.clone(), sym_b.clone()],
        )
        .expect("same-kernel replay");

        assert_portfolio_parity(tag, &leg, &sk);
        assert_eq!(sk.total_rate_limit_blocked_entries, 2);
        assert_eq!(sk.total_entries_filled, 4);
        assert_eq!(sk.total_exits_filled, 4);
        assert_eq!(sk.unhedged_terminal_residual_symbols, 0);
        for sym in &sk.symbols {
            assert!(sym.report.terminal_inv_primary.abs() <= 1e-9);
            assert!(sym.report.terminal_inv_hedge.abs() <= 1e-9);
        }
    }
}

#[test]
fn portfolio_shared_budget_cap_allocator_and_delayed_fills_match_legacy() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 90_000,
        drain_end_ms: 95_000,
    };
    let mut cfg_a = base_cfg(window);
    cfg_a.core.clip_usd = 60.0;
    cfg_a.core.max_order_usd = 60.0;
    cfg_a.execution_latency.hedge_order_delay_ms = 40;
    cfg_a.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 10,
        protective_limit_bps: 20.0,
        max_retries: 3,
        retry_interval_ms: 10,
        max_hold_ms: 1_000,
    };
    let cfg_b = cfg_a.clone();

    let sym_a = vec![
        frame(
            1_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.01", "2.0"),
        ),
        frame(
            3_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            4_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            4_040,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.10", "2.0"),
            ("100.12", "2.0"),
        ),
        frame(
            10_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            10_040,
            ("100.03", "2.0"),
            ("100.05", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            12_500,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            23_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            84_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            84_040,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.10", "2.0"),
            ("100.12", "2.0"),
        ),
        frame(
            88_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            88_040,
            ("100.03", "2.0"),
            ("100.05", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            95_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ];
    let sym_b = vec![
        frame(
            1_100,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("100.00", "2.0"),
            ("100.01", "2.0"),
        ),
        frame(
            3_100,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            4_100,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            4_140,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.10", "2.0"),
            ("100.12", "2.0"),
        ),
        frame(
            10_100,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            10_140,
            ("100.03", "2.0"),
            ("100.05", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            85_000,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.14", "2.0"),
            ("100.16", "2.0"),
        ),
        frame(
            85_040,
            ("99.98", "2.0"),
            ("100.00", "2.0"),
            ("100.10", "2.0"),
            ("100.12", "2.0"),
        ),
        frame(
            89_000,
            ("100.12", "2.0"),
            ("100.14", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            89_040,
            ("100.03", "2.0"),
            ("100.05", "2.0"),
            ("100.00", "2.0"),
            ("100.02", "2.0"),
        ),
        frame(
            95_000,
            ("99.99", "2.0"),
            ("100.00", "2.0"),
            ("99.99", "2.0"),
            ("100.01", "2.0"),
        ),
    ];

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
        // A single 80 USD order needs 24 USD of off-hours margin; two concurrent pairs exceed the allocation.
        portfolio_max_gross_notional_usd: Some(350.0),
        synthetic_rate_limit_bursts: vec![
            SyntheticRateLimitBurst {
                // Two flat symbols see an entry signal during this shared cooldown.
                trigger_at_ms: 3_000,
                leg: PairedLeg::Hedge,
                retry_after_ms: Some(500),
            },
            SyntheticRateLimitBurst {
                trigger_at_ms: 22_000,
                leg: PairedLeg::Primary,
                retry_after_ms: None,
            },
        ],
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
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYMA".into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYMB".into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let leg = run_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![sym_a.clone(), sym_b.clone()],
    )
    .expect("legacy replay");
    let sk = run_same_kernel_portfolio_basis_replay(&manifest, &[cfg_a, cfg_b], vec![sym_a, sym_b])
        .expect("same-kernel replay");

    assert_portfolio_parity("shared_budget_and_mixed_429", &leg, &sk);
    assert!(
        sk.total_entries_filled >= 2,
        "expected >=2 entries, got {} (exits={}, rl_blocked={}, port_blocked={})",
        sk.total_entries_filled,
        sk.total_exits_filled,
        sk.total_rate_limit_blocked_entries,
        sk.total_portfolio_notional_blocked_entries
    );
    assert!(sk.total_exits_filled >= 1);
    assert!(sk.total_rate_limit_blocked_entries >= 2);
}

#[path = "portfolio_replay_parity/cooldown_clock.rs"]
mod cooldown_clock;
