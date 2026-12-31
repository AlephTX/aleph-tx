//! Milestone 22 Round 2 dual-kernel (`Legacy` + `SameKernel`) regression tests closing
//! Carbon High Round 3 findings `[P1-2]` and `[P1-3]`:
//! - `[P1-2]` Counterexample A: synchronized `allocator_state.observed_books` when
//!   `cap_rotation.enabled && track02_allocator.is_some()` (including fresh oracle moves).
//! - `[P1-2]` Counterexample B: challenger first right of refusal across bare FIFO replay
//!   (0ms, 50ms delayed, and staggered timestamps), `ReplayFlatRankingMode::MarginEfficiency`,
//!   and `EdgePerQuotaAllocator` (with and without `venue_risk_caps`).
//! - `[P1-3]`: Replay `open_incumbent_snapshot` skips rate-limited incumbents
//!   (`SyntheticRateLimitBurst`) in favor of healthy siblings, and never inflates
//!   `cap_rotation_exits_emitted` or arms `cooldown_ms` when all incumbents are rate-limited.

use super::*;
use crate::strategy::basis_core::FundingSettlementConfig;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::track02_allocator::EdgePerQuotaConfig;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn bk(now_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let (b, a, s) = (dec(bid), dec(ask), dec("10"));
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: s,
        ask_px: a,
        ask_sz: s,
        bids: vec![(b, s)],
        asks: vec![(a, s)],
    }
}

fn fr(now_ms: u64, p: (&str, &str), h: (&str, &str), oracle: Option<&str>) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: bk(now_ms, p.0, p.1),
        hedge: bk(now_ms, h.0, h.1),
        reference_oracle_px: oracle.map(dec),
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: [Vec::new(), Vec::new()],
        fx_quote: None,
    }
}

fn sym_cfg(
    window: ReplayWindowSpec,
    primary_venue: &str,
    delay_ms: u64,
    require_oracle: bool,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: primary_venue.into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 2.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 100.0,
            max_order_usd: 100.0,
            max_total_notional_usd: 100.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 5.0,
            max_oracle_divergence_bps: 30.0,
            require_reference_oracle_for_entry: require_oracle,
            residual_policy: Default::default(),
            adl_delta_breaker: Default::default(),
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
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
            primary_min_order_size: dec("0.1"),
            primary_min_order_notional_usd: 10.0,
            hedge_step_size: dec("0.1"),
            hedge_min_order_size: dec("0.1"),
            hedge_min_order_notional_usd: 10.0,
            primary_full_close_min_size_exempt: true,
            hedge_full_close_min_size_exempt: true,
        },
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.50,
        primary_taker_fee_bps: 0.0,
        primary_maker_fee_bps: Some(0.0),
        hedge_taker_fee_bps: 0.0,
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        window,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            primary_order_delay_ms: delay_ms,
            hedge_order_delay_ms: delay_ms,
            drain_flatten_positions: false,
            enforce_roundtrip_fee_gate: false,
            roundtrip_fee_bps: Some(0.0),
            ..Default::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn entry(sym: &str, venue_pair: &str, imr: Option<f64>) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: sym.into(),
        venue_pair: venue_pair.into(),
        config_path: PathBuf::from(format!("{sym}.toml")),
        tape_path: PathBuf::from(format!("{sym}.json")),
        max_notional_usd_override: None,
        clip_usd_override: None,
        base_imr_fraction: imr,
        off_hours_imr_multiplier: None,
        ..Default::default()
    }
}

fn rot_cfg(cooldown_ms: u64) -> CapRotationConfig {
    CapRotationConfig {
        enabled: true,
        min_hold_dwell_ms: 5_000,
        min_net_rotation_gain_bps: 10.0,
        exit_edge_floor_bps: -10.0,
        max_incumbent_carry_bps: None,
        cooldown_ms,
        force_ioc: true,
        ..Default::default()
    }
}

fn run_both(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    frames: &[Vec<BasisReplayFrame>],
) -> [(&'static str, PortfolioBasisReplayReport); 2] {
    [
        (
            "legacy",
            run_portfolio_basis_replay(manifest, configs, frames.to_vec()).unwrap(),
        ),
        (
            "same_kernel",
            run_same_kernel_portfolio_basis_replay(manifest, configs, frames.to_vec()).unwrap(),
        ),
    ]
}

fn three_sym_frames(t0: u64, t1: u64, staggered: bool, t2: u64) -> Vec<Vec<BasisReplayFrame>> {
    let flat = ("99.99", "100.00");
    let p_in = ("99.98", "100.00");
    let stag = u64::from(staggered);
    vec![
        // SYM_0: flat during SYM_1 entry (t0..t0+100), +7 bp peer across rotation & fill window
        vec![
            fr(t0, flat, flat, None),
            fr(t0 + 50, flat, flat, None),
            fr(t0 + 100, flat, flat, None),
            fr(t1, p_in, ("100.07", "100.09"), None),
            fr(t1 + 50, p_in, ("100.07", "100.09"), None),
            fr(t1 + 100, p_in, ("100.07", "100.09"), None),
            fr(t1 + 150, p_in, ("100.07", "100.09"), None),
            fr(t1 + 200, p_in, ("100.07", "100.09"), None),
            fr(t2, flat, flat, None),
        ],
        // SYM_1: enters $100 at t0 (L1@t0+50, L2@t0+100), stagnant -1 bp close at t1 (exits by t1+100)
        vec![
            fr(t0, p_in, ("100.20", "100.22"), None),
            fr(t0 + 50, p_in, ("100.20", "100.22"), None),
            fr(t0 + 100, p_in, ("100.20", "100.22"), None),
            fr(t1, ("99.99", "100.01"), ("99.98", "100.00"), None),
            fr(t1 + 50, ("99.99", "100.01"), ("99.98", "100.00"), None),
            fr(t1 + 100, ("99.99", "100.01"), ("99.98", "100.00"), None),
            fr(t2, flat, flat, None),
        ],
        // SYM_2: flat at t0..t0+100, +20 bp challenger at t1 and post-exit fill window (staggered +1ms)
        vec![
            fr(t0, flat, flat, None),
            fr(t0 + 50, flat, flat, None),
            fr(t0 + 100, flat, flat, None),
            fr(t1, p_in, ("100.20", "100.22"), None),
            fr(t1 + 50, p_in, ("100.20", "100.22"), None),
            fr(t1 + 100 + stag, p_in, ("100.20", "100.22"), None),
            fr(t1 + 150 + stag, p_in, ("100.20", "100.22"), None),
            fr(t1 + 200 + stag, p_in, ("100.20", "100.22"), None),
            fr(t2, flat, flat, None),
        ],
    ]
}

#[test]
fn m22_r2_p1_2_allocator_syncs_batch_books_with_fresh_oracle_dual_kernel() {
    // Carbon High Counterexample A: cap_rotation + track02_allocator, flat_ranking_mode = None.
    // SYM_1 jumps from mid 100 to mid 102 alongside oracle=102.00 (+25 bp). Unsynced stale
    // allocator books (~100 vs oracle 102 = 200 bp > 30 bp) would falsely reject SYM_1!
    let (t0, t1, t2) = (1_760_000_000_000_u64, 1_760_000_010_000, 1_760_000_015_000);
    let win = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0,
        eval_end_ms: t1,
        drain_end_ms: t2,
    };
    let configs = vec![
        sym_cfg(win, "trade_xyz", 0, true),
        sym_cfg(win, "trade_xyz", 0, true),
        sym_cfg(win, "trade_xyz", 0, true),
    ];
    let flat = ("99.99", "100.00");
    let frames = vec![
        vec![
            fr(t0, flat, flat, Some("100.00")),
            fr(
                t1,
                ("99.98", "100.00"),
                ("100.07", "100.09"),
                Some("100.00"),
            ),
            fr(t2, flat, flat, Some("100.00")),
        ],
        vec![
            fr(t0, flat, flat, Some("100.00")),
            fr(
                t1,
                ("101.98", "102.00"),
                ("102.26", "102.28"),
                Some("102.00"),
            ),
            fr(
                t2,
                ("101.99", "102.00"),
                ("101.99", "102.00"),
                Some("102.00"),
            ),
        ],
        vec![
            fr(
                t0,
                ("99.98", "100.00"),
                ("100.20", "100.22"),
                Some("100.00"),
            ),
            fr(t1, ("99.99", "100.01"), ("99.98", "100.00"), Some("100.00")),
            fr(t2, flat, flat, Some("100.00")),
        ],
    ];
    let manifest = PortfolioReplayManifest {
        entries: vec![
            entry("SYM_0", "trade_xyz_x_lighter", Some(0.20)),
            entry("SYM_1", "trade_xyz_x_lighter", Some(0.20)),
            entry("SYM_2", "trade_xyz_x_lighter", Some(0.20)),
        ],
        portfolio_max_gross_notional_usd: Some(200.0),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            max_single_symbol_quota_share: 1.0,
            off_hours_imr_multiplier: 1.0,
        }),
        cap_rotation: rot_cfg(30_000),
        ..Default::default()
    };

    for (name, rep) in run_both(&manifest, &configs, &frames) {
        assert_eq!(rep.total_cap_rotation_exits_emitted, 1, "{name}");
        assert_eq!(
            rep.symbols[2].report.cap_rotation_exits_emitted, 1,
            "{name}"
        );
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{name}: SYM_1 must win"
        );
        assert_eq!(
            rep.symbols[0].report.entries_filled, 0,
            "{name}: SYM_0 must not steal"
        );
    }
}

#[test]
fn m22_r2_p1_2_fifo_and_margin_efficiency_challenger_priority_0ms_and_50ms_dual_kernel() {
    let t0 = 1_760_000_000_000_u64;
    let (t1, t2) = (t0 + 10_000, t0 + 15_000);
    let win = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0,
        eval_end_ms: t1 + 500,
        drain_end_ms: t2,
    };
    let entries_3 = || {
        vec![
            entry("SYM_0", "trade_xyz_x_lighter", Some(0.05)),
            entry("SYM_1", "trade_xyz_x_lighter", Some(0.20)),
            entry("SYM_2", "trade_xyz_x_lighter", Some(0.20)),
        ]
    };

    // 1. Bare FIFO (0ms, 50ms delayed, and 50ms staggered t1+100 peer vs t1+101 challenger):
    for (delay_ms, staggered) in [(0_u64, false), (50_u64, false), (50_u64, true)] {
        let configs = vec![
            sym_cfg(win, "trade_xyz", delay_ms, false),
            sym_cfg(win, "trade_xyz", delay_ms, false),
            sym_cfg(win, "trade_xyz", delay_ms, false),
        ];
        let frames = three_sym_frames(t0, t1, staggered, t2);
        let manifest = PortfolioReplayManifest {
            entries: entries_3(),
            portfolio_max_gross_notional_usd: Some(200.0),
            cap_rotation: rot_cfg(30_000),
            ..Default::default()
        };
        for (name, rep) in run_both(&manifest, &configs, &frames) {
            assert_eq!(
                rep.symbols[1].report.cap_rotation_exits_emitted, 1,
                "{name} d={delay_ms} s={staggered}"
            );
            assert_eq!(
                rep.symbols[2].report.entries_filled, 1,
                "{name} d={delay_ms} s={staggered}: SYM_2 wins"
            );
            assert_eq!(
                rep.symbols[0].report.entries_filled, 0,
                "{name} d={delay_ms} s={staggered}: SYM_0 blocked"
            );
        }
    }

    // 2. MarginEfficiency flat ranking + EdgePerQuotaAllocator (without & with venue_risk_caps):
    //    SYM_0 (IMR=0.05, +7 bp, Eff=140) vs SYM_2 (IMR=0.20, +20 bp, Eff=100, challenger).
    let mut venues = BTreeMap::new();
    for v in ["trade_xyz", "lighter"] {
        venues.insert(
            v.to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 500.0,
                max_leverage: 10.0,
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
    }
    let vcaps = ReplayPortfolioVenueCapsConfig {
        venues,
        fail_closed_unknown_venue: true,
        dynamic_venue_equity: false,
    };
    let alloc = EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        max_single_symbol_quota_share: 1.0,
        off_hours_imr_multiplier: 1.0,
    };
    let modes = [
        (
            "flat_mgn_eff",
            Some(ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            }),
            None,
            None,
        ),
        ("alloc_no_vcaps", None, Some(alloc), None),
        ("alloc_vcaps", None, Some(alloc), Some(vcaps)),
    ];
    for delay_ms in [0_u64, 50_u64] {
        let configs = vec![
            sym_cfg(win, "trade_xyz", delay_ms, false),
            sym_cfg(win, "trade_xyz", delay_ms, false),
            sym_cfg(win, "trade_xyz", delay_ms, false),
        ];
        let frames = three_sym_frames(t0, t1, false, t2);
        for (label, flat_mode, track02_allocator, venue_risk_caps) in modes.clone() {
            let manifest = PortfolioReplayManifest {
                entries: entries_3(),
                portfolio_max_gross_notional_usd: Some(200.0),
                flat_ranking_mode: flat_mode,
                track02_allocator,
                venue_risk_caps,
                cap_rotation: rot_cfg(30_000),
                ..Default::default()
            };
            for (kname, rep) in run_both(&manifest, &configs, &frames) {
                assert_eq!(
                    rep.symbols[1].report.cap_rotation_exits_emitted, 1,
                    "{label}/{kname} d={delay_ms}"
                );
                assert_eq!(
                    rep.symbols[2].report.entries_filled, 1,
                    "{label}/{kname} d={delay_ms}: SYM_2 wins"
                );
                assert_eq!(
                    rep.symbols[0].report.entries_filled, 0,
                    "{label}/{kname} d={delay_ms}: SYM_0 blocked"
                );
            }
        }
    }
}

#[test]
fn m22_r2_p1_3_rate_limited_incumbent_skipped_and_zero_counter_or_cooldown_inflation_dual_kernel() {
    let t0 = 1_760_000_000_000_u64;
    let (t1, t_after_rl, t2) = (t0 + 10_000, t0 + 16_000, t0 + 25_000);
    let win = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0,
        eval_end_ms: t_after_rl,
        drain_end_ms: t2,
    };
    let flat = ("99.99", "100.00");
    let p_in = ("99.98", "100.00");
    let burst = SyntheticRateLimitBurst {
        leg: PairedLeg::Primary,
        trigger_at_ms: t1,
        retry_after_ms: Some(5_000),
    };

    // Case 1: Two open incumbents (SYM_0 rate-limited at t1, SYM_1 healthy) + challenger SYM_2.
    let mut cfg0 = sym_cfg(win, "trade_xyz", 0, false);
    cfg0.execution_latency
        .synthetic_rate_limit_bursts
        .push(burst);
    let configs2 = vec![
        cfg0,
        sym_cfg(win, "extended", 0, false),
        sym_cfg(win, "extended", 0, false),
    ];
    let frames2 = vec![
        vec![
            fr(t0, p_in, ("100.20", "100.22"), None),
            fr(t1, ("99.995", "100.01"), ("99.98", "100.00"), None),
            fr(t2, flat, flat, None),
        ],
        vec![
            fr(t0, p_in, ("100.20", "100.22"), None),
            fr(t1, ("99.985", "100.01"), ("99.98", "100.00"), None),
            fr(t2, flat, flat, None),
        ],
        vec![
            fr(t0, flat, flat, None),
            fr(t1, p_in, ("100.25", "100.27"), None),
            fr(t2, flat, flat, None),
        ],
    ];
    let man2 = PortfolioReplayManifest {
        entries: vec![
            entry("SYM_0", "trade_xyz_x_lighter", Some(0.20)),
            entry("SYM_1", "extended_x_lighter", Some(0.20)),
            entry("SYM_2", "extended_x_lighter", Some(0.20)),
        ],
        portfolio_max_gross_notional_usd: Some(400.0),
        cap_rotation: rot_cfg(60_000),
        ..Default::default()
    };
    for (name, rep) in run_both(&man2, &configs2, &frames2) {
        assert_eq!(
            rep.symbols[0].report.cap_rotation_exits_emitted, 0,
            "{name}: RL SYM_0 skipped"
        );
        assert_eq!(
            rep.symbols[1].report.cap_rotation_exits_emitted, 1,
            "{name}: healthy SYM_1 rotates"
        );
        assert_eq!(
            rep.symbols[2].report.entries_filled, 1,
            "{name}: SYM_2 enters"
        );
    }

    // Case 2: Sole incumbent SYM_0 rate-limited at t1 for 5_000ms with cooldown_ms=60_000.
    // Must neither inflate counter nor arm 60s lockout; rotates cleanly at t_after_rl (t1 + 6_000).
    let mut cfg_only = sym_cfg(win, "trade_xyz", 0, false);
    cfg_only
        .execution_latency
        .synthetic_rate_limit_bursts
        .push(burst);
    let configs1 = vec![cfg_only, sym_cfg(win, "extended", 0, false)];
    let frames1 = vec![
        vec![
            fr(t0, p_in, ("100.20", "100.22"), None),
            fr(t1, ("99.99", "100.01"), ("99.98", "100.00"), None),
            fr(t_after_rl, ("99.99", "100.01"), ("99.98", "100.00"), None),
            fr(t2, flat, flat, None),
        ],
        vec![
            fr(t0, flat, flat, None),
            fr(t1, p_in, ("100.25", "100.27"), None),
            fr(t_after_rl, p_in, ("100.25", "100.27"), None),
            fr(t2, flat, flat, None),
        ],
    ];
    let man1 = PortfolioReplayManifest {
        entries: vec![
            entry("SYM_0", "trade_xyz_x_lighter", Some(0.20)),
            entry("SYM_1", "extended_x_lighter", Some(0.20)),
        ],
        portfolio_max_gross_notional_usd: Some(200.0),
        cap_rotation: rot_cfg(60_000),
        ..Default::default()
    };
    for (name, rep) in run_both(&man1, &configs1, &frames1) {
        assert_eq!(
            rep.symbols[0].report.cap_rotation_exits_emitted, 1,
            "{name}: rotates once after RL clears"
        );
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{name}: SYM_1 enters after RL clears"
        );
    }
}

#[test]
fn m22_r3_p1_1_allocator_staggered_low_imr_peer_cannot_steal_gross_cap_dual_kernel() {
    // Carbon High Round 4 [P1-1] exact counterexample:
    // portfolio_max_gross_notional_usd = Some(200.0) ($100 one-side, cap_margin = $20),
    // delay_ms = 50, staggered = true (SYM_0 ticks at t1+100, SYM_2 challenger ticks at t1+101):
    // SYM_2 has IMR = 0.10 (+20 bp -> $10 margin), SYM_0 has IMR = 0.05 (+7 bp -> $5 margin).
    // Even though $5 <= ($20 - $10) margin remains, SYM_2 claims the entire $100 one-side gross
    // notional headroom, so SYM_0 MUST be blocked under BOTH `alloc_no_vcaps` AND `alloc_vcaps`
    // (and with both `downsizing = false` and `downsizing = true`)!
    let t0 = 1_760_000_000_000_u64;
    let (t1, t2) = (t0 + 10_000, t0 + 15_000);
    let win = ReplayWindowSpec {
        warmup_start_ms: t0,
        eval_start_ms: t0,
        eval_end_ms: t1 + 500,
        drain_end_ms: t2,
    };
    let mut configs = vec![
        sym_cfg(win, "trade_xyz", 50, false),
        sym_cfg(win, "trade_xyz", 50, false),
        sym_cfg(win, "trade_xyz", 50, false),
    ];
    for c in &mut configs {
        c.constraints.primary_min_order_notional_usd = 20.0;
        c.constraints.hedge_min_order_notional_usd = 20.0;
    }
    let mut frames = three_sym_frames(t0, t1, true, t2);
    // Drop SYM_2's t1+50 frame so SYM_0 attacks at BOTH t1+50 (mid-exit partial headroom) AND
    // t1+100 (full post-exit headroom) before challenger SYM_2 arrives at t1+101!
    frames[2].retain(|f| f.now_ms != t1 + 50);
    let mut venues = BTreeMap::new();
    for v in ["trade_xyz", "lighter"] {
        venues.insert(
            v.to_owned(),
            ReplayVenueRiskCap {
                equity_usd: 500.0,
                max_leverage: 10.0,
                max_margin_util: 0.90,
                default_imr_fraction: None,
                off_hours_imr_multiplier: None,
            },
        );
    }
    let vcaps = ReplayPortfolioVenueCapsConfig {
        venues,
        fail_closed_unknown_venue: true,
        dynamic_venue_equity: false,
    };
    let alloc = EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        max_single_symbol_quota_share: 1.0,
        off_hours_imr_multiplier: 1.0,
    };
    for downsizing in [false, true] {
        for (label, venue_risk_caps) in [
            ("alloc_no_vcaps", None),
            ("alloc_vcaps", Some(vcaps.clone())),
        ] {
            let manifest = PortfolioReplayManifest {
                entries: vec![
                    entry("SYM_0", "trade_xyz_x_lighter", Some(0.05)),
                    entry("SYM_1", "trade_xyz_x_lighter", Some(0.20)),
                    entry("SYM_2", "trade_xyz_x_lighter", Some(0.10)),
                ],
                portfolio_max_gross_notional_usd: Some(200.0),
                allow_remaining_headroom_downsizing: downsizing,
                track02_allocator: Some(alloc),
                venue_risk_caps,
                cap_rotation: rot_cfg(30_000),
                ..Default::default()
            };
            for (kname, rep) in run_both(&manifest, &configs, &frames) {
                assert_eq!(
                    rep.symbols[1].report.cap_rotation_exits_emitted, 1,
                    "{label}/{kname} ds={downsizing}"
                );
                assert_eq!(
                    rep.symbols[2].report.entries_filled, 1,
                    "{label}/{kname} ds={downsizing}: SYM_2 challenger must win gross cap"
                );
                assert_eq!(
                    rep.symbols[0].report.entries_filled, 0,
                    "{label}/{kname} ds={downsizing}: low-IMR SYM_0 must not steal gross cap"
                );
            }
        }
    }
}
