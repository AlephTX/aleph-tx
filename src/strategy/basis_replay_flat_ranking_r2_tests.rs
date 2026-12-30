//! Milestone 20 R2 dual-kernel regression tests closing Carbon High Round 11 `[P1-3]`:
//! - Delayed-feed (`primary_feed_delay_ms = 50`) sibling with diverged reference oracle never
//!   phantom-blocks an executable peer when its delayed primary book ripens on a later tick.
//! - Non-zero `core.persist_ms > 0` sibling declining on `!primary_lease_ok` / diverged oracle
//!   (`!is_entry_persistence_armed()`) never phantom-blocks an executable peer.
//! - `core.persist_ms == 0` with `session_bands.non_rth.persist_ms = Some(200)` preserves
//!   sibling headroom reservation while legitimately arming persistence (`is_entry_persistence_armed()`),
//!   preventing inferior peers from stealing cap before persistence completes.

use super::*;
use crate::strategy::basis_core::{BasisSessionBandParams, BasisSessionBandsConfig};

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

fn mk_frame(
    now_ms: u64,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
    oracle: Option<&str>,
    primary_lease_ok: bool,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: oracle.map(dec),
        regime: SessionRegime::OffHours,
        primary_lease_ok,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn flat_f(now_ms: u64) -> BasisReplayFrame {
    mk_frame(
        now_ms,
        ("99.99", "10"),
        ("100.00", "10"),
        ("100.00", "10"),
        ("100.01", "10"),
        Some("100.00"),
        true,
    )
}

fn entry_f(
    now_ms: u64,
    h_bid: &str,
    h_ask: &str,
    oracle: Option<&str>,
    lease_ok: bool,
) -> BasisReplayFrame {
    mk_frame(
        now_ms,
        ("99.98", "10"),
        ("100.00", "10"),
        (h_bid, "10"),
        (h_ask, "10"),
        oracle,
        lease_ok,
    )
}

fn exit_f(now_ms: u64) -> BasisReplayFrame {
    mk_frame(
        now_ms,
        ("100.04", "10"),
        ("100.06", "10"),
        ("99.99", "10"),
        ("100.01", "10"),
        Some("100.02"),
        true,
    )
}

fn mk_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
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

fn run_both(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &[Vec<BasisReplayFrame>],
) -> PortfolioBasisReplayReport {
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
    for (s, l) in same.symbols.iter().zip(&legacy.symbols) {
        assert_eq!(s.report.entries_filled, l.report.entries_filled);
        assert_eq!(s.report.exits_filled, l.report.exits_filled);
    }
    same
}

#[test]
fn m20_r2_p1_3_delayed_feed_oracle_and_persist_ms_never_phantom_block_and_session_band_arming_reserves_cap()
 {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(210.0),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        entries: ["AAA", "BBB"]
            .map(|s| PortfolioSymbolSpec {
                symbol: s.into(),
                venue_pair: "entropy-lighter".into(),
                ..Default::default()
            })
            .to_vec(),
        ..Default::default()
    };

    // Subcase A (Carbon R11 P1-3 #1): Delayed feed (primary_feed_delay_ms = 50) + diverged oracle (120.00).
    // BBB declines at 4_700 & 4_800; when AAA ticks at 5_000, BBB's 4_800 primary book ripens,
    // yet causal observed_reference_oracle_px rejects BBB so AAA fills cleanly (0 phantom blocks)!
    let mut cfg_delayed = vec![mk_cfg(window), mk_cfg(window)];
    cfg_delayed[1].core.require_reference_oracle_for_entry = true;
    cfg_delayed[1].core.max_oracle_divergence_bps = 5.0;
    cfg_delayed[1].execution_latency.primary_feed_delay_ms = 50;
    let streams_delayed = vec![
        vec![
            flat_f(1_000),
            entry_f(5_000, "100.12", "100.14", Some("100.06"), true),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(4_700, "100.28", "100.30", Some("120.00"), true),
            entry_f(4_800, "100.28", "100.30", Some("120.00"), true),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let rep_a = run_both(&manifest, &cfg_delayed, &streams_delayed);
    assert_eq!(rep_a.symbols[0].report.entries_filled, 1);
    assert_eq!(rep_a.symbols[1].report.entries_filled, 0);
    assert_eq!(rep_a.flat_ranking_blocked_entries, 0);

    // Subcase B (Carbon R11 P1-3 #2): core.persist_ms = 200 with BBB declining on !primary_lease_ok
    // (armed_dir == None) at 4_800 -> AAA fills cleanly at 5_000 (0 phantom blocks)!
    let mut cfg_persist_decline = vec![mk_cfg(window), mk_cfg(window)];
    cfg_persist_decline[1].core.persist_ms = 200;
    let streams_lease_drop = vec![
        vec![
            flat_f(1_000),
            entry_f(5_000, "100.12", "100.14", Some("100.06"), true),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(4_800, "100.28", "100.30", Some("100.14"), false),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let rep_b = run_both(&manifest, &cfg_persist_decline, &streams_lease_drop);
    assert_eq!(rep_b.symbols[0].report.entries_filled, 1);
    assert_eq!(rep_b.symbols[1].report.entries_filled, 0);
    assert_eq!(rep_b.flat_ranking_blocked_entries, 0);

    // Subcase C (Carbon R11 P1-3 #3): core.persist_ms == 0 while session_bands.non_rth.persist_ms = Some(200).
    // BBB arms persistence at 4_800 (is_entry_persistence_armed() == true); inferior AAA (+12bp) at 4_900
    // MUST be blocked so BBB completes persistence and fills cleanly at 5_000!
    let mut cfg_band_arm = vec![mk_cfg(window), mk_cfg(window)];
    cfg_band_arm[1].core.persist_ms = 0;
    cfg_band_arm[1].core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            slippage_bps: 5.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            slippage_bps: 5.0,
            persist_ms: Some(200),
        },
    });
    let streams_band_arm = vec![
        vec![
            flat_f(1_000),
            entry_f(4_900, "100.12", "100.14", Some("100.06"), true),
            exit_f(7_000),
            flat_f(10_000),
            flat_f(11_000),
        ],
        vec![
            flat_f(1_000),
            entry_f(4_800, "100.28", "100.30", Some("100.14"), true),
            entry_f(5_000, "100.28", "100.30", Some("100.14"), true),
            exit_f(7_100),
            flat_f(10_000),
            flat_f(11_000),
        ],
    ];
    let rep_c = run_both(&manifest, &cfg_band_arm, &streams_band_arm);
    assert_eq!(
        rep_c.symbols[0].report.entries_filled, 0,
        "inferior AAA must NOT steal cap while BBB is arming session_bands persistence"
    );
    assert_eq!(
        rep_c.symbols[1].report.entries_filled, 1,
        "BBB must complete 200ms session_bands persistence and fill at 5_000"
    );
    assert!(rep_c.flat_ranking_blocked_entries >= 1);
}
