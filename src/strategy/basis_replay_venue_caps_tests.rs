//! Milestone 17 regression suite: `research-replay` remaining-headroom & partial-allocator
//! clip downsizing (Pillar 17A) and opt-in per-venue leverage & margin-utilization risk caps
//! (Pillar 17B) across both `SameKernelSession` and legacy `ReplaySession`.

use super::*;
use crate::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, NormalizedLegBook, ResidualRecoveryPolicy,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use crate::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use crate::strategy::track02_allocator::{EdgePerQuotaConfig, Track02ExtensionsConfig};
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let b: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    let a: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: b[0].0,
        bid_sz: b[0].1,
        ask_px: a[0].0,
        ask_sz: a[0].1,
        bids: b,
        asks: a,
    }
}

fn frame_r(
    now_ms: u64,
    pb: &str,
    pa: &str,
    hb: &str,
    ha: &str,
    regime: SessionRegime,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: l2_book(now_ms, &[(pb, "50")], &[(pa, "50")]),
        hedge: l2_book(now_ms, &[(hb, "50")], &[(ha, "50")]),
        reference_oracle_px: None,
        regime,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn deep_frame(now_ms: u64, pb: &str, pa: &str, hb: &str, ha: &str) -> BasisReplayFrame {
    frame_r(now_ms, pb, pa, hb, ha, SessionRegime::UsRth)
}

fn base_cfg(
    primary_venue: &str,
    hedge_venue: &str,
    clip_usd: f64,
    min_size: &str,
    min_notional: f64,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: primary_venue.into(),
            hedge_venue_id: hedge_venue.into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd: clip_usd * 4.0,
            max_order_usd: clip_usd,
            max_total_notional_usd: clip_usd * 4.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 60_000,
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
            primary_entry_fee_bps: 1.0,
            primary_exit_fee_bps: 1.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints {
            primary_step_size: dec("0.01"),
            hedge_step_size: dec("0.01"),
            primary_min_order_size: dec(min_size),
            hedge_min_order_size: dec(min_size),
            primary_min_order_notional_usd: min_notional,
            hedge_min_order_notional_usd: min_notional,
            ..BasisLegConstraints::default()
        },
        window: ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 5_000,
            drain_end_ms: 5_000,
        },
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.25,
        primary_taker_fee_bps: 1.0,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::UsRth,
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

fn sym_spec(symbol: &str, venue_pair: &str, imr: Option<f64>) -> PortfolioSymbolSpec {
    PortfolioSymbolSpec {
        symbol: symbol.into(),
        venue_pair: venue_pair.into(),
        config_path: PathBuf::from(format!("{symbol}.json")),
        tape_path: PathBuf::from(format!("{symbol}.ndjson")),
        base_imr_fraction: imr,
        ..Default::default()
    }
}

fn assert_dual_parity(
    label: &str,
    sk: &PortfolioBasisReplayReport,
    lg: &PortfolioBasisReplayReport,
) {
    assert_eq!(sk.total_entries_filled, lg.total_entries_filled, "{label}");
    assert_eq!(sk.total_exits_filled, lg.total_exits_filled, "{label}");
    assert_eq!(
        sk.total_portfolio_notional_blocked_entries, lg.total_portfolio_notional_blocked_entries,
        "{label}"
    );
    assert_eq!(
        sk.track02_allocator_blocked_entries, lg.track02_allocator_blocked_entries,
        "{label}"
    );
    assert_eq!(
        sk.venue_cap_blocked_entries, lg.venue_cap_blocked_entries,
        "{label}"
    );
    assert_eq!(
        sk.total_portfolio_downsized_entries, lg.total_portfolio_downsized_entries,
        "{label}"
    );
    assert!(
        (sk.peak_portfolio_reserved_gross_notional_usd
            - lg.peak_portfolio_reserved_gross_notional_usd)
            .abs()
            < 1e-5,
        "{label}: peak reserved mismatch sk={} lg={}",
        sk.peak_portfolio_reserved_gross_notional_usd,
        lg.peak_portfolio_reserved_gross_notional_usd
    );
    for (s, l) in sk.symbols.iter().zip(lg.symbols.iter()) {
        assert_eq!(s.report.entries_filled, l.report.entries_filled, "{label}");
        assert_eq!(
            s.portfolio_downsized_entries, l.portfolio_downsized_entries,
            "{label}"
        );
        assert!(
            (s.report.terminal_inv_primary - l.report.terminal_inv_primary).abs() < 1e-9,
            "{label}: inv mismatch"
        );
    }
}

fn run_both(
    manifest: &PortfolioReplayManifest,
    cfgs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> (PortfolioBasisReplayReport, PortfolioBasisReplayReport) {
    let sk = run_same_kernel_portfolio_basis_replay(manifest, cfgs, streams.clone()).unwrap();
    let lg = run_portfolio_basis_replay(manifest, cfgs, streams).unwrap();
    (sk, lg)
}

#[test]
fn m17_gross_cap_remaining_headroom_downsizing_and_min_floor_parity() {
    // Gross cap = $150 ($75 one-side). SYM_A ($50 clip -> ~$98 gross) leaves ~$52 gross (~$26 one-side).
    // SYM_B ($50 clip, min=$10) downsizes to ~$25 one-side; SYM_C arrives with ~$2 remaining (<$10) -> blocked!
    let cfg_a = base_cfg("entropy", "lighter", 50.0, "0.01", 10.0);
    let cfg_b = base_cfg("entropy", "lighter", 50.0, "0.01", 10.0);
    let cfg_c = base_cfg("entropy", "lighter", 50.0, "0.01", 10.0);
    let streams = vec![
        vec![deep_frame(1_100, "99.98", "100.00", "100.15", "100.17")],
        vec![deep_frame(1_200, "99.98", "100.00", "100.15", "100.17")],
        vec![deep_frame(1_300, "99.98", "100.00", "100.15", "100.17")],
    ];

    let manifest_bin = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(150.0),
        allow_remaining_headroom_downsizing: false,
        entries: vec![
            sym_spec("A", "entropy-lighter", Some(0.20)),
            sym_spec("B", "entropy-lighter", Some(0.20)),
            sym_spec("C", "entropy-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let (sk_bin, lg_bin) = run_both(
        &manifest_bin,
        &[cfg_a.clone(), cfg_b.clone(), cfg_c.clone()],
        streams.clone(),
    );
    assert_dual_parity("gross_binary", &sk_bin, &lg_bin);
    assert_eq!(sk_bin.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_bin.symbols[1].report.entries_filled, 0);
    assert_eq!(sk_bin.symbols[2].report.entries_filled, 0);
    assert_eq!(sk_bin.total_portfolio_downsized_entries, 0);

    let mut manifest_down = manifest_bin;
    manifest_down.allow_remaining_headroom_downsizing = true;
    let (sk_d, lg_d) = run_both(
        &manifest_down,
        &[cfg_a.clone(), cfg_b, cfg_c.clone()],
        streams.clone(),
    );
    assert_dual_parity("gross_downsize", &sk_d, &lg_d);
    assert_eq!(sk_d.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_d.symbols[1].report.entries_filled, 1);
    assert_eq!(sk_d.symbols[1].portfolio_downsized_entries, 1);
    assert!(
        sk_d.symbols[1].report.terminal_inv_primary > 0.20
            && sk_d.symbols[1].report.terminal_inv_primary < 0.30,
        "expected downsized lot ~0.25, got {}",
        sk_d.symbols[1].report.terminal_inv_primary
    );
    assert_eq!(sk_d.symbols[2].report.entries_filled, 0);
    assert_eq!(sk_d.symbols[2].portfolio_notional_blocked_entries, 1);
    assert!(sk_d.peak_portfolio_reserved_gross_notional_usd <= 150.0 + 1e-4);

    // min_order_size (0.30 @ $100 = $30 > $26 remaining) MUST fail closed for B even though min_notional=$10,
    // leaving the ~$26 headroom intact for smaller-min-lot C (0.01) to downsize cleanly!
    let cfg_b_big_lot = base_cfg("entropy", "lighter", 50.0, "0.30", 10.0);
    let (sk_lot, lg_lot) = run_both(&manifest_down, &[cfg_a, cfg_b_big_lot, cfg_c], streams);
    assert_dual_parity("gross_min_lot_block", &sk_lot, &lg_lot);
    assert_eq!(sk_lot.symbols[1].report.entries_filled, 0);
    assert_eq!(sk_lot.symbols[1].portfolio_notional_blocked_entries, 1);
    assert_eq!(sk_lot.symbols[1].portfolio_downsized_entries, 0);
    assert_eq!(sk_lot.symbols[2].report.entries_filled, 1);
    assert_eq!(sk_lot.symbols[2].portfolio_downsized_entries, 1);
    assert_eq!(sk_lot.total_portfolio_downsized_entries, 1);
}

#[test]
fn m17_partial_allocator_quota_downsizing_and_sibling_non_starvation_parity() {
    // Gross cap = $200 ($100 one-side => $20 margin @ 0.20 IMR).
    // Sibling B (+20bp, clip=$60 => $12 margin) leaves $8 margin ($40 one-side) for Active A (+10bp, clip=$80, min=$10).
    // With downsizing=true, Active A takes downsized ~$40 clip without starving Sibling B's full $60 clip!
    let mut cfg_a = base_cfg("entropy", "lighter", 80.0, "0.01", 10.0);
    let mut cfg_b = base_cfg("entropy", "lighter", 60.0, "0.01", 10.0);
    cfg_a.window.eval_start_ms = 1_020;
    cfg_b.window.eval_start_ms = 1_020;

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(200.0),
        allow_remaining_headroom_downsizing: true,
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 1.0,
        }),
        entries: vec![
            sym_spec("A", "entropy-lighter", Some(0.20)),
            sym_spec("B", "entropy-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let streams = vec![
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            deep_frame(1_050, "99.98", "100.00", "100.12", "100.14"),
        ],
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.22", "100.24"),
            deep_frame(1_100, "99.98", "100.00", "100.22", "100.24"),
        ],
    ];
    let (sk, lg) = run_both(&manifest, &[cfg_a.clone(), cfg_b], streams.clone());
    assert_dual_parity("partial_allocator_downsize", &sk, &lg);
    assert_eq!(sk.symbols[0].report.entries_filled, 1);
    assert_eq!(sk.symbols[0].portfolio_downsized_entries, 1);
    assert!(
        sk.symbols[0].report.terminal_inv_primary >= 0.35
            && sk.symbols[0].report.terminal_inv_primary <= 0.42,
        "expected A downsized to ~0.40, got {}",
        sk.symbols[0].report.terminal_inv_primary
    );
    assert_eq!(sk.symbols[1].report.entries_filled, 1);
    assert_eq!(sk.symbols[1].portfolio_downsized_entries, 0);
    assert_eq!(sk.track02_allocator_blocked_entries, 0);
    assert!(sk.peak_portfolio_reserved_gross_notional_usd <= 200.0 + 1e-4);

    // When Sibling B wants $95 ($19 margin), leaving only $1 margin ($5 < $10 min) for A, A is blocked!
    let mut cfg_b_big = base_cfg("entropy", "lighter", 95.0, "0.01", 10.0);
    cfg_b_big.window.eval_start_ms = 1_020;
    let (sk2, lg2) = run_both(&manifest, &[cfg_a, cfg_b_big], streams);
    assert_dual_parity("partial_allocator_below_min", &sk2, &lg2);
    assert_eq!(sk2.symbols[0].report.entries_filled, 0);
    assert!(sk2.track02_allocator_blocked_entries >= 1);
    assert_eq!(sk2.symbols[1].report.entries_filled, 1);
}

#[test]
fn m17_venue_leverage_margin_util_caps_isolation_and_offhours_refresh_parity() {
    // Part A: small_dex equity=$100, max_leverage=1.5 ($150 cap), max_margin_util=0.80.
    // Pair 1 (small_dex x lighter, clip=$100) uses ~$99 on small_dex, leaving ~$51.
    // Pair 2 (small_dex x lighter, clip=$100) blocks in binary mode, downsizes to ~$50 in downsize mode.
    // Pair 3 (big_dex x lighter, clip=$100) fills freely in both modes (venue isolation)!
    let mut venues = BTreeMap::new();
    venues.insert(
        "small_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.5,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "big_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );

    let c1 = base_cfg("small_dex", "lighter", 100.0, "0.01", 10.0);
    let c2 = base_cfg("small_dex", "lighter", 100.0, "0.01", 10.0);
    let c3 = base_cfg("big_dex", "lighter", 100.0, "0.01", 10.0);
    let streams = vec![
        vec![deep_frame(1_100, "99.98", "100.00", "100.15", "100.17")],
        vec![deep_frame(1_200, "99.98", "100.00", "100.15", "100.17")],
        vec![deep_frame(1_300, "99.98", "100.00", "100.15", "100.17")],
    ];
    let mut manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            ..Default::default()
        }),
        entries: vec![
            sym_spec("S1", "small_dex-lighter", None),
            sym_spec("S2", "small_dex-lighter", None),
            sym_spec("B1", "big_dex-lighter", None),
        ],
        ..Default::default()
    };

    let (sk_bin, lg_bin) = run_both(
        &manifest,
        &[c1.clone(), c2.clone(), c3.clone()],
        streams.clone(),
    );
    assert_dual_parity("venue_lev_binary", &sk_bin, &lg_bin);
    assert_eq!(sk_bin.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_bin.symbols[1].report.entries_filled, 0);
    assert_eq!(sk_bin.symbols[2].report.entries_filled, 1);
    assert_eq!(sk_bin.venue_cap_blocked_entries, 1);

    manifest.allow_remaining_headroom_downsizing = true;
    let (sk_d, lg_d) = run_both(&manifest, &[c1, c2, c3], streams);
    assert_dual_parity("venue_lev_downsize", &sk_d, &lg_d);
    assert_eq!(sk_d.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_d.symbols[1].report.entries_filled, 1);
    assert_eq!(sk_d.symbols[1].portfolio_downsized_entries, 1);
    assert!(
        sk_d.symbols[1].report.terminal_inv_primary >= 0.48
            && sk_d.symbols[1].report.terminal_inv_primary <= 0.52,
        "expected S2 downsized to ~0.50 on small_dex, got {}",
        sk_d.symbols[1].report.terminal_inv_primary
    );
    assert_eq!(sk_d.symbols[2].report.entries_filled, 1);
    assert_eq!(sk_d.venue_cap_blocked_entries, 0);

    // Part B: Margin-utilization cap with off-hours IMR scaling WITHOUT track02_allocator!
    // tight_dex: equity=$100, max_leverage=5.0, max_margin_util=0.25 ($25 max margin), IMR=0.20, off_mult=2.0.
    // Pair 1 opens ~$60 during UsRth (uses $12 margin = 12%).
    // Timestamp moves to OffHours (use_dynamic_session_regime=true, 2026-12-28 22:00 UTC = OffHours):
    // Pair 1's existing ~$60 now consumes $24 margin (24% < 25%), leaving only $1 margin ($2.50 < $10 min)!
    // Pair 2 arriving in OffHours MUST be blocked by venue margin cap even though Pair 1 had no new frame!
    let rth_ms = 1_798_470_000_000_u64; // 2026-12-28 15:00:00 UTC = 10:00 EST (US RTH)
    let off_ms = 1_798_513_200_000_u64; // 2026-12-29 03:00:00 UTC = 22:00 EST (OffHours)
    assert_eq!(session_regime_at(rth_ms), SessionRegime::UsRth);
    assert_eq!(session_regime_at(off_ms), SessionRegime::OffHours);

    let mut m_venues = BTreeMap::new();
    m_venues.insert(
        "tight_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 5.0,
            max_margin_util: 0.25,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: Some(2.0),
        },
    );
    let mut mc1 = base_cfg("tight_dex", "lighter", 60.0, "0.01", 10.0);
    mc1.use_dynamic_session_regime = true;
    mc1.window = ReplayWindowSpec {
        warmup_start_ms: rth_ms,
        eval_start_ms: rth_ms,
        eval_end_ms: off_ms + 1_000,
        drain_end_ms: off_ms + 1_000,
    };
    let mc2 = mc1.clone();
    let m_manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: true,
        track02_allocator: None,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: m_venues,
            fail_closed_unknown_venue: false,
            ..Default::default()
        }),
        entries: vec![
            sym_spec("M1", "tight_dex-lighter", None),
            sym_spec("M2", "tight_dex-lighter", None),
        ],
        ..Default::default()
    };
    let m_streams = vec![
        vec![frame_r(
            rth_ms,
            "99.98",
            "100.00",
            "100.15",
            "100.17",
            SessionRegime::UsRth,
        )],
        vec![frame_r(
            off_ms,
            "99.98",
            "100.00",
            "100.15",
            "100.17",
            SessionRegime::OffHours,
        )],
    ];
    let (sk_m, lg_m) = run_both(&m_manifest, &[mc1, mc2], m_streams);
    assert_dual_parity("venue_offhours_margin_util", &sk_m, &lg_m);
    assert_eq!(sk_m.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_m.symbols[1].report.entries_filled, 0);
    assert_eq!(sk_m.venue_cap_blocked_entries, 1);
}

#[test]
fn m17_same_venue_primary_equals_hedge_double_leg_accounting_and_exits_exempt_parity() {
    // Primary and hedge are on the SAME venue (case/whitespace variant "HyperLiquid" vs " hyperliquid ").
    // Venue cap: equity=$100, max_leverage=1.0 => $100 total venue notional => at most $50 one-side!
    let mut venues = BTreeMap::new();
    venues.insert(
        "hyperliquid".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    let cfg = base_cfg("HyperLiquid", " hyperliquid ", 80.0, "0.01", 10.0);
    let streams = vec![vec![
        deep_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // enter
        deep_frame(1_200, "99.98", "100.00", "100.15", "100.17"), // blocked while at 100% cap
        deep_frame(1_300, "100.10", "100.12", "99.98", "100.00"), // exit MUST be exempt!
        deep_frame(1_400, "99.98", "100.00", "100.15", "100.17"), // re-enter after exit frees venue
    ]];

    let mut manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            ..Default::default()
        }),
        entries: vec![sym_spec("SAMEV", "hl-hl", None)],
        ..Default::default()
    };
    let (sk_bin, lg_bin) = run_both(&manifest, std::slice::from_ref(&cfg), streams.clone());
    assert_dual_parity("same_venue_binary", &sk_bin, &lg_bin);
    assert_eq!(sk_bin.total_entries_filled, 0);
    assert!(sk_bin.venue_cap_blocked_entries >= 3);

    manifest.allow_remaining_headroom_downsizing = true;
    let (sk_d, lg_d) = run_both(&manifest, &[cfg], streams);
    assert_dual_parity("same_venue_downsize_and_exit", &sk_d, &lg_d);
    assert_eq!(sk_d.total_entries_filled, 2);
    assert_eq!(sk_d.total_exits_filled, 1);
    assert_eq!(sk_d.total_portfolio_downsized_entries, 2);
    assert_eq!(sk_d.venue_cap_blocked_entries, 1);
    assert!(
        sk_d.peak_portfolio_reserved_gross_notional_usd <= 100.0 + 1e-4,
        "same-venue 2-leg exposure must stay <= $100 cap, got {}",
        sk_d.peak_portfolio_reserved_gross_notional_usd
    );
}

#[test]
fn m17_venue_capped_sibling_never_starves_uncapped_peer_and_validation() {
    // Sibling B (+35bp on small_dex, already exhausted by S0) MUST NOT starve Active A (+12bp on big_dex)
    // in either binary or downsizing mode!
    let mut venues = BTreeMap::new();
    venues.insert(
        "small_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.0,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "big_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.80,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );

    let mut cfg_s0 = base_cfg("small_dex", "lighter", 98.0, "0.01", 10.0);
    let mut cfg_a = base_cfg("big_dex", "lighter", 50.0, "0.01", 10.0);
    let mut cfg_b = base_cfg("small_dex", "lighter", 50.0, "0.01", 10.0);
    cfg_s0.window.eval_start_ms = 1_010;
    cfg_a.window.eval_start_ms = 1_020;
    cfg_b.window.eval_start_ms = 1_020;

    let streams = vec![
        vec![deep_frame(1_010, "99.98", "100.00", "100.15", "100.17")], // fills ~$97 on small_dex
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            deep_frame(1_050, "99.98", "100.00", "100.14", "100.16"), // +12bp net on big_dex
        ],
        vec![deep_frame(1_000, "99.63", "99.65", "100.00", "100.02")], // +35bp on exhausted small_dex
    ];

    for downsize in [false, true] {
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(320.0), // $160 one-side ($97 used -> $63 left: only ONE $50 fits!)
            allow_remaining_headroom_downsizing: downsize,
            track02_allocator: Some(EdgePerQuotaConfig {
                min_net_edge_bps: 1.0,
                off_hours_imr_multiplier: 1.0,
                max_single_symbol_quota_share: 1.0,
            }),
            venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
                venues: venues.clone(),
                fail_closed_unknown_venue: true,
                ..Default::default()
            }),
            entries: vec![
                sym_spec("S0", "small_dex-lighter", Some(0.20)),
                sym_spec("A", "big_dex-lighter", Some(0.20)),
                sym_spec("B", "small_dex-lighter", Some(0.20)),
            ],
            ..Default::default()
        };
        let (sk, lg) = run_both(
            &manifest,
            &[cfg_s0.clone(), cfg_a.clone(), cfg_b.clone()],
            streams.clone(),
        );
        assert_dual_parity(
            if downsize {
                "venue_non_starve_downsize"
            } else {
                "venue_non_starve_binary"
            },
            &sk,
            &lg,
        );
        assert_eq!(sk.symbols[0].report.entries_filled, 1);
        assert_eq!(sk.symbols[1].report.entries_filled, 1);
        assert_eq!(sk.track02_allocator_blocked_entries, 0);
    }

    // Fail-closed unknown venue blocks unlisted venue while listed venue fills.
    let cfg_unknown = base_cfg("mystery_dex", "lighter", 50.0, "0.01", 10.0);
    let manifest_fc = PortfolioReplayManifest {
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            ..Default::default()
        }),
        entries: vec![sym_spec("UNK", "mystery-lighter", Some(0.20))],
        ..Default::default()
    };
    let (sk_u, lg_u) = run_both(
        &manifest_fc,
        &[cfg_unknown],
        vec![vec![deep_frame(
            1_100, "99.98", "100.00", "100.15", "100.17",
        )]],
    );
    assert_dual_parity("unknown_venue_fail_closed", &sk_u, &lg_u);
    assert_eq!(sk_u.total_entries_filled, 0);
    assert_eq!(sk_u.venue_cap_blocked_entries, 1);

    // Config validation rejects duplicate normalized keys, bad equity/leverage/util, and preserves legacy JSON compat.
    let mut dup = BTreeMap::new();
    let valid_cap = ReplayVenueRiskCap {
        equity_usd: 100.0,
        max_leverage: 2.0,
        max_margin_util: 0.8,
        default_imr_fraction: None,
        off_hours_imr_multiplier: None,
    };
    dup.insert("Lighter".to_owned(), valid_cap.clone());
    dup.insert(" lighter ".to_owned(), valid_cap.clone());
    assert!(
        ReplayPortfolioVenueCapsConfig {
            venues: dup,
            fail_closed_unknown_venue: false,
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        ReplayVenueRiskCap {
            max_margin_util: 1.5,
            ..valid_cap.clone()
        }
        .validate("x")
        .is_err()
    );
    assert!(
        ReplayVenueRiskCap {
            equity_usd: f64::NAN,
            ..valid_cap
        }
        .validate("x")
        .is_err()
    );
    let legacy: PortfolioReplayManifest = serde_json::from_str(
        r#"{"entries":[{"symbol":"NVDA","venue_pair":"io-l","config_path":"c.json","tape_path":"t.ndjson"}]}"#,
    )
    .unwrap();
    assert!(!legacy.allow_remaining_headroom_downsizing);
    assert!(legacy.venue_risk_caps.is_none());
}

#[test]
fn m17_passive_alo_downsizing_and_post_429_no_false_downsize_count() {
    // 1. Passive ALO Leg 1 downsizes cleanly under tight gross cap and respects resting limit min_notional.
    let mut cfg = base_cfg("entropy", "lighter", 80.0, "0.01", 10.0);
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        ..Default::default()
    });
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(80.0), // $40 one-side => downsizes $80 clip to ~$39
        allow_remaining_headroom_downsizing: true,
        entries: vec![sym_spec("PAS", "entropy-lighter", Some(0.20))],
        ..Default::default()
    };
    let frames = vec![
        deep_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // rests ALO buy at 99.98
        deep_frame(1_200, "99.95", "99.96", "100.15", "100.17"),  // strict cross fills ALO buy
        deep_frame(1_300, "99.95", "99.96", "100.15", "100.17"),
    ];
    let rep =
        run_same_kernel_portfolio_basis_replay(&manifest, &[cfg.clone()], vec![frames]).unwrap();
    assert_eq!(rep.total_entries_filled, 1);
    assert_eq!(rep.total_portfolio_downsized_entries, 1);
    assert!(
        rep.symbols[0].report.terminal_inv_primary >= 0.35
            && rep.symbols[0].report.terminal_inv_primary <= 0.41
    );
    assert!(rep.peak_portfolio_reserved_gross_notional_usd <= 80.0 + 1e-4);

    // 2. When a 429 burst blocks the entry AFTER AllowCapped, total_portfolio_downsized_entries MUST stay 0!
    let mut cfg_rl = base_cfg("entropy", "lighter", 80.0, "0.01", 10.0);
    cfg_rl
        .execution_latency
        .synthetic_rate_limit_bursts
        .push(SyntheticRateLimitBurst {
            trigger_at_ms: 1_050,
            leg: PairedLeg::Hedge,
            retry_after_ms: Some(1_000),
        });
    let rl_frames = vec![vec![deep_frame(
        1_100, "99.98", "100.00", "100.15", "100.17",
    )]];
    let (sk_rl, lg_rl) = run_both(&manifest, &[cfg_rl], rl_frames);
    assert_dual_parity("post_429_no_false_downsize", &sk_rl, &lg_rl);
    assert_eq!(sk_rl.total_entries_filled, 0);
    assert_eq!(sk_rl.total_rate_limit_blocked_entries, 1);
    assert_eq!(sk_rl.total_portfolio_downsized_entries, 0);
}

#[test]
fn m17_sell_primary_mid_bound_and_exact_1e6_slack_parity() {
    // Sell-primary with tiny slippage_bps = 0.001, p_bid = 100.14, p_ask = 100.20 (p_mid = 100.17 > p_bid),
    // h_ask = 100.00 (h_lim = 100.00001 < p_mid). Gross cap = $100.17 ($50.085 one-side => exact 0.50 @ $100.17 with +1e-6 slack!).
    let mut cfg = base_cfg("entropy", "lighter", 80.0, "0.01", 10.0);
    cfg.core.slippage_bps = 0.001;
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(100.17),
        allow_remaining_headroom_downsizing: true,
        entries: vec![sym_spec("SELLP", "entropy-lighter", Some(0.20))],
        ..Default::default()
    };
    let streams = vec![vec![deep_frame(
        1_100, "100.14", "100.20", "99.98", "100.00",
    )]];
    let (sk, lg) = run_both(&manifest, &[cfg.clone()], streams.clone());
    assert_dual_parity("sell_primary_exact_boundary", &sk, &lg);
    assert_eq!(sk.total_entries_filled, 1);
    assert_eq!(sk.total_portfolio_downsized_entries, 1);
    assert!((sk.symbols[0].report.terminal_inv_primary + 0.50).abs() < 1e-9);
    assert!(sk.peak_portfolio_gross_notional_usd <= 100.17 + 1e-4);

    // Tightening cap by $0.05 below 0.50 * 100.17 forces step-down to 0.49 so post-fill MTM stays <= cap!
    let manifest_tight = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(100.12),
        ..manifest
    };
    let (sk2, lg2) = run_both(&manifest_tight, &[cfg], streams);
    assert_dual_parity("sell_primary_mid_bound_stepdown", &sk2, &lg2);
    assert_eq!(sk2.total_entries_filled, 1);
    assert!((sk2.symbols[0].report.terminal_inv_primary + 0.49).abs() < 1e-9);
    assert!(sk2.peak_portfolio_gross_notional_usd <= 100.12 + 1e-4);
}
