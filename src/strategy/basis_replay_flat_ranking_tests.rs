//! Milestone 20 Pillar 20B dual-kernel regression tests: opt-in no-allocator sibling flat-entry
//! ranking (`ReplayFlatRankingMode::{NetEdgeBps, MarginEfficiency}`), `FundingCarryRankingConfig`
//! parity, same-timestamp exit preemption, cross-timestamp sibling arbitration, downsizing, and
//! phantom-block prevention across both legacy and same-kernel replay.

use super::*;
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn book(now_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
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

#[allow(clippy::too_many_arguments)]
fn frame_with_meta(
    now_ms: u64,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
    oracle: Option<&str>,
    funding_clock: Option<FundingClockSample>,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: oracle.map(dec),
        regime: SessionRegime::OffHours,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn flat_f(now_ms: u64) -> BasisReplayFrame {
    frame_with_meta(
        now_ms,
        ("99.99", "10"),
        ("100.00", "10"),
        ("100.00", "10"),
        ("100.01", "10"),
        Some("100.00"),
        None,
    )
}

/// Long-primary entry frame where `h_bid = 100.00 + edge_bp / 100` (approx `edge_bp` raw).
fn entry_f(
    now_ms: u64,
    h_bid: &str,
    h_ask: &str,
    oracle: Option<&str>,
    clock: Option<FundingClockSample>,
) -> BasisReplayFrame {
    frame_with_meta(
        now_ms,
        ("99.98", "10"),
        ("100.00", "10"),
        (h_bid, "10"),
        (h_ask, "10"),
        oracle,
        clock,
    )
}

/// Clean exit frame for a long-primary position (`p_bid > h_ask`, ~+3 bp exit edge, below entry_bp).
fn exit_f(now_ms: u64) -> BasisReplayFrame {
    frame_with_meta(
        now_ms,
        ("100.04", "10"),
        ("100.06", "10"),
        ("99.99", "10"),
        ("100.01", "10"),
        Some("100.02"),
        None,
    )
}

fn mk_cfg(
    window: ReplayWindowSpec,
    primary_venue: &str,
    hedge_venue: &str,
    clip_usd: f64,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: primary_venue.into(),
            hedge_venue_id: hedge_venue.into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd: clip_usd,
            max_order_usd: clip_usd,
            max_total_notional_usd: clip_usd,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 5.0,
            max_oracle_divergence_bps: 50.0,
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
        constraints: BasisLegConstraints {
            primary_step_size: dec("0.1"),
            hedge_step_size: dec("0.1"),
            primary_min_order_size: dec("0.1"),
            hedge_min_order_size: dec("0.1"),
            primary_min_order_notional_usd: 35.0,
            hedge_min_order_notional_usd: 35.0,
            ..BasisLegConstraints::default()
        },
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
            drain_flatten_positions: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn run_both_kernels(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &[Vec<BasisReplayFrame>],
) -> (PortfolioBasisReplayReport, PortfolioBasisReplayReport) {
    manifest.validate().expect("manifest valid");
    let legacy =
        run_portfolio_basis_replay(manifest, configs, streams.to_vec()).expect("legacy replay");
    let same = run_same_kernel_portfolio_basis_replay(manifest, configs, streams.to_vec())
        .expect("same-kernel replay");
    assert_eq!(same.total_entries_filled, legacy.total_entries_filled);
    assert_eq!(same.total_exits_filled, legacy.total_exits_filled);
    assert_eq!(
        same.flat_ranking_blocked_entries,
        legacy.flat_ranking_blocked_entries
    );
    assert_eq!(
        same.total_portfolio_downsized_entries,
        legacy.total_portfolio_downsized_entries
    );
    for (s, l) in same.symbols.iter().zip(&legacy.symbols) {
        assert_eq!(
            s.report.entries_filled, l.report.entries_filled,
            "symbol {} entries parity",
            s.symbol
        );
        assert_eq!(
            s.report.exits_filled, l.report.exits_filled,
            "symbol {} exits parity",
            s.symbol
        );
        assert_eq!(
            s.portfolio_downsized_entries, l.portfolio_downsized_entries,
            "symbol {} downsized parity",
            s.symbol
        );
    }
    (legacy, same)
}

#[test]
fn m20_p20b_same_ts_net_edge_margin_efficiency_and_funding_carry_dual_kernel() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let configs = vec![
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
    ];

    // Part A: Same timestamp t=3_000, sym 0 has +12 bp, sym 1 has +28 bp; gross cap fits only 1 ($210).
    let streams_a = vec![
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.12", "100.14", Some("100.06"), None),
            exit_f(5_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.28", "100.30", Some("100.14"), None),
            exit_f(5_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let base_entries = vec![
        PortfolioSymbolSpec {
            symbol: "AAA".into(),
            venue_pair: "entropy-lighter".into(),
            base_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: Some(2.0),
            ..Default::default()
        },
        PortfolioSymbolSpec {
            symbol: "BBB".into(),
            venue_pair: "entropy-lighter".into(),
            base_imr_fraction: Some(0.10),
            off_hours_imr_multiplier: Some(1.0),
            ..Default::default()
        },
    ];

    // Legacy None: arbitrary sym_idx=0 wins despite inferior +12bp vs +28bp.
    let m_legacy = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        entries: base_entries.clone(),
        ..Default::default()
    };
    let (_, same_legacy) = run_both_kernels(&m_legacy, &configs, &streams_a);
    assert_eq!(same_legacy.symbols[0].report.entries_filled, 1);
    assert_eq!(same_legacy.symbols[1].report.entries_filled, 0);

    // NetEdgeBps: BBB (+28bp) preempts AAA (+12bp) at t=3_000 in both kernels.
    let m_net = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: base_entries.clone(),
        ..Default::default()
    };
    let (_, same_net) = run_both_kernels(&m_net, &configs, &streams_a);
    assert_eq!(same_net.symbols[0].report.entries_filled, 0);
    assert_eq!(same_net.symbols[1].report.entries_filled, 1);

    // Part B: MarginEfficiency + off-hours IMR vs FundingCarry flip.
    // AAA: +24bp, eff_imr = 0.20 * 2.0 = 0.40 => eff = 60.
    // BBB: +18bp, eff_imr = 0.10 * 1.0 = 0.10 => eff = 180 -> BBB wins even though raw 18 < 24!
    let streams_b = vec![
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.24", "100.26", Some("100.12"), None),
            exit_f(5_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.18", "100.20", Some("100.09"), None),
            exit_f(5_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let m_eff = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.5,
        }),
        entries: base_entries.clone(),
        ..Default::default()
    };
    let (_, same_eff) = run_both_kernels(&m_eff, &configs, &streams_b);
    assert_eq!(same_eff.symbols[0].report.entries_filled, 0);
    assert_eq!(same_eff.symbols[1].report.entries_filled, 1);

    // Now give BBB imminent -15bp adverse primary funding -> adj = 18 - 15 = +3bp -> eff = 30 < 60 -> AAA wins!
    let adverse_bbb_clock = Some(FundingClockSample {
        next_settlement_ms: 3_100,
        primary_funding_bps_per_period: 15.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(15.0 * 24.0),
        hedge_daily_carry_bps: Some(0.0),
        carry_rates_synchronous: true,
    });
    let streams_c = vec![
        streams_b[0].clone(),
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.18", "100.20", Some("100.09"), adverse_bbb_clock),
            exit_f(5_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let m_carry = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.5,
        }),
        funding_carry_ranking: FundingCarryRankingConfig {
            enabled: true,
            expected_hold_hours: 1.0,
            imminent_settlement_horizon_ms: 600_000,
            imminent_settlement_weight: 1.0,
            ..Default::default()
        },
        entries: base_entries,
        ..Default::default()
    };
    let (_, same_carry) = run_both_kernels(&m_carry, &configs, &streams_c);
    assert_eq!(same_carry.symbols[0].report.entries_filled, 1);
    assert_eq!(same_carry.symbols[1].report.entries_filled, 0);
}

#[test]
fn m20_p20b_same_ts_open_exit_preempts_flat_entry_and_frees_headroom_dual_kernel() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let configs = vec![
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
    ];
    // sym 1 enters at t=3_000 filling the entire $210 gross cap, then exits at t=5_000.
    // sym 0 ONLY gets an entry opportunity at the EXACT same t=5_000 timestamp.
    let streams = vec![
        vec![
            flat_f(1_000),
            flat_f(3_000),
            entry_f(5_000, "100.20", "100.22", Some("100.10"), None),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.20", "100.22", Some("100.10"), None),
            exit_f(5_000),
            flat_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let entries = vec![
        PortfolioSymbolSpec {
            symbol: "AAA".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        },
        PortfolioSymbolSpec {
            symbol: "BBB".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        },
    ];

    // Without flat_ranking_mode, sym 0 pops before sym 1 at t=5_000 and is blocked.
    let m_none = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        entries: entries.clone(),
        ..Default::default()
    };
    let (_, same_none) = run_both_kernels(&m_none, &configs, &streams);
    assert_eq!(same_none.symbols[1].report.entries_filled, 1);
    assert_eq!(same_none.symbols[1].report.exits_filled, 1);
    assert_eq!(same_none.symbols[0].report.entries_filled, 0);

    // With flat_ranking_mode, open sym 1 runs FIRST at t=5_000 (Tier 1), freeing headroom for sym 0!
    let m_ranked = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries,
        ..Default::default()
    };
    let (_, same_ranked) = run_both_kernels(&m_ranked, &configs, &streams);
    assert_eq!(same_ranked.symbols[1].report.entries_filled, 1);
    assert_eq!(same_ranked.symbols[1].report.exits_filled, 1);
    assert_eq!(same_ranked.symbols[0].report.entries_filled, 1);
    assert_eq!(same_ranked.symbols[0].report.exits_filled, 1);
}

#[test]
fn m20_p20b_async_sibling_arbitration_downsizing_and_no_phantom_block_dual_kernel() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let configs = vec![
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
    ];
    let entries = ["AAA", "BBB", "CCC"]
        .map(|s| PortfolioSymbolSpec {
            symbol: s.into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        })
        .to_vec();

    // Part A: CCC opens at 3_000 ($200 gross), BBB (+28bp) ticks at 4_800 (blocked by CCC),
    // CCC exits at 4_900, AAA (+12bp) ticks alone at 5_000, BBB ticks again at 5_100.
    let streams_async = vec![
        vec![
            flat_f(1_000),
            entry_f(5_000, "100.12", "100.14", Some("100.06"), None),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(4_800, "100.28", "100.30", Some("100.14"), None),
            entry_f(5_100, "100.28", "100.30", Some("100.14"), None),
            exit_f(7_100),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.20", "100.22", Some("100.10"), None),
            exit_f(4_900),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];

    // Atomic ($210 gross cap): BBB reserves headroom at 5_000 -> AAA blocked, BBB fills at 5_100.
    let m_atomic = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: entries.clone(),
        ..Default::default()
    };
    let (_, same_atomic) = run_both_kernels(&m_atomic, &configs, &streams_async);
    assert_eq!(same_atomic.symbols[0].report.entries_filled, 0);
    assert_eq!(same_atomic.symbols[1].report.entries_filled, 1);
    assert!(same_atomic.flat_ranking_blocked_entries >= 1);

    // Downsizing ($320 gross cap => $160 one-side): CCC holds $300 gross at 3_000 (leaving $10 < $35
    // so BBB is blocked at 4_800 even with downsizing), CCC exits at 4_900, then at 5_000 BBB reserves
    // ~$90 one-side so AAA downsizes to ~$60 >= $35, leaving full room for BBB at 5_100!
    let mut configs_down = configs.clone();
    configs_down[2] = mk_cfg(window, "entropy", "lighter", 160.0);
    let m_downsize = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(320.0),
        allow_remaining_headroom_downsizing: true,
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: entries.clone(),
        ..Default::default()
    };
    let (_, same_down) = run_both_kernels(&m_downsize, &configs_down, &streams_async);
    assert_eq!(same_down.symbols[0].report.entries_filled, 1);
    assert_eq!(same_down.symbols[0].portfolio_downsized_entries, 1);
    assert_eq!(same_down.symbols[1].report.entries_filled, 1);
    assert_eq!(same_down.symbols[1].portfolio_downsized_entries, 0);

    // Part B: No phantom block when BBB declined entry on its own (oracle divergence at 4_800).
    let mut cfg_no_phantom = configs[0..2].to_vec();
    cfg_no_phantom[1].core.require_reference_oracle_for_entry = true;
    cfg_no_phantom[1].core.max_oracle_divergence_bps = 5.0;
    let streams_no_phantom = vec![
        vec![
            flat_f(1_000),
            entry_f(5_000, "100.12", "100.14", Some("100.06"), None),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            // Oracle far from 100.14 -> BBB declines on its own at 4_800 (NOT gate-blocked).
            entry_f(4_800, "100.28", "100.30", Some("120.00"), None),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let m_no_phantom = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: entries[0..2].to_vec(),
        ..Default::default()
    };
    let (_, same_np) = run_both_kernels(&m_no_phantom, &cfg_no_phantom, &streams_no_phantom);
    assert_eq!(
        same_np.symbols[0].report.entries_filled, 1,
        "declined sibling BBB must not phantom-block AAA"
    );
    assert_eq!(same_np.symbols[1].report.entries_filled, 0);
    assert_eq!(same_np.flat_ranking_blocked_entries, 0);
}

#[test]
fn m20_p20b_validation_and_shared_venue_caps_tail_rerank_dual_kernel() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    // Validation guards: cannot combine flat_ranking_mode with track02_allocator; mult >= 1.0.
    let bad_combo = PortfolioReplayManifest {
        track02_allocator: Some(EdgePerQuotaConfig::default()),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: vec![PortfolioSymbolSpec {
            symbol: "AAA".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(bad_combo.validate().is_err());

    let bad_mult = PortfolioReplayManifest {
        flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 0.5,
        }),
        entries: vec![PortfolioSymbolSpec {
            symbol: "AAA".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(bad_mult.validate().is_err());

    // 3 symbols at same timestamp t=3_000 sharing constrained venue `entropy`:
    // entropy equity=$150, max_leverage=1.0 => $150 total one-side on entropy.
    // AAA (+10bp, imr 0.25 -> eff 40), BBB (+24bp, imr 0.20 -> eff 120), CCC (+18bp, imr 0.10 -> eff 180).
    // Expected under MarginEfficiency + downsizing: CCC fills full (~$100), tail reranks,
    // BBB downsizes into remaining ~$50, AAA gets blocked!
    let configs = vec![
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
        mk_cfg(window, "entropy", "lighter", 100.0),
    ];
    let streams = vec![
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.10", "100.12", Some("100.05"), None),
            exit_f(6_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.24", "100.26", Some("100.12"), None),
            exit_f(6_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(3_000, "100.18", "100.20", Some("100.09"), None),
            exit_f(6_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let mut venues = BTreeMap::new();
    venues.insert(
        "entropy".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 150.0,
            max_leverage: 1.0,
            max_margin_util: 0.90,
            default_imr_fraction: None,
            off_hours_imr_multiplier: None,
        },
    );
    let manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: true,
        flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.0,
        }),
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: false,
            dynamic_venue_equity: false,
        }),
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "AAA".into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(0.25),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "BBB".into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "CCC".into(),
                venue_pair: "entropy-lighter".into(),
                base_imr_fraction: Some(0.10),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (_, same) = run_both_kernels(&manifest, &configs, &streams);
    assert_eq!(
        same.symbols[2].report.entries_filled, 1,
        "CCC (eff=180) fills full"
    );
    assert_eq!(same.symbols[2].portfolio_downsized_entries, 0);
    assert_eq!(
        same.symbols[1].report.entries_filled, 1,
        "BBB (eff=120) fills downsized"
    );
    assert_eq!(same.symbols[1].portfolio_downsized_entries, 1);
    assert_eq!(
        same.symbols[0].report.entries_filled, 0,
        "AAA (eff=40) blocked"
    );
}
