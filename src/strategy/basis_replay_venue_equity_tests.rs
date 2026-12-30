//! Dual-kernel tests for Milestone 18 Pillar 18A: dynamic per-venue equity attribution
//! (per-leg realized PnL, fees, settled funding, and live MTM) inside `VenueCapsView`.

use super::*;
use crate::strategy::basis_core::BasisCoreConfig;
use crate::strategy::pair_basis::FxQuote;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn book(now_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let b = dec(bid);
    let a = dec(ask);
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: dec("50"),
        ask_px: a,
        ask_sz: dec("50"),
        bids: vec![(b, dec("50"))],
        asks: vec![(a, dec("50"))],
    }
}

fn mk_frame(now_ms: u64, p_bid: &str, p_ask: &str, h_bid: &str, h_ask: &str) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn eq_cfg(
    primary_venue: &str,
    hedge_venue: &str,
    clip_usd: f64,
    max_notional_usd: f64,
    min_notional_usd: f64,
) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: primary_venue.to_owned(),
            hedge_venue_id: hedge_venue.to_owned(),
            entry_bp: 5.0,
            exit_bp: 2.0,
            max_entry_bp: 500.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd,
            max_order_usd: clip_usd,
            max_total_notional_usd: max_notional_usd,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 10_000,
            max_hedge_book_age_ms: 10_000,
            max_venue_clock_skew_ms: 10_000,
            slippage_bps: 0.001,
            max_oracle_divergence_bps: 500.0,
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
            primary_min_order_size: dec("0.01"),
            hedge_min_order_size: dec("0.01"),
            primary_min_order_notional_usd: min_notional_usd,
            hedge_min_order_notional_usd: min_notional_usd,
            ..Default::default()
        },
        window: ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 10_000,
            drain_end_ms: 10_000,
        },
        initial_capital_usd: 10_000.0,
        daily_loss_limit_pct: 0.99,
        primary_taker_fee_bps: 1.0,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: false,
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
        symbol: symbol.to_owned(),
        venue_pair: venue_pair.to_owned(),
        base_imr_fraction: imr,
        ..Default::default()
    }
}

fn cap(equity_usd: f64, max_leverage: f64, max_margin_util: f64) -> ReplayVenueRiskCap {
    ReplayVenueRiskCap {
        equity_usd,
        max_leverage,
        max_margin_util,
        default_imr_fraction: Some(0.20),
        off_hours_imr_multiplier: None,
    }
}

fn run_both(
    label: &str,
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> PortfolioBasisReplayReport {
    let sk = run_same_kernel_portfolio_basis_replay(manifest, configs, streams.clone())
        .expect("same-kernel portfolio replay");
    let lg =
        run_portfolio_basis_replay(manifest, configs, streams).expect("legacy portfolio replay");
    assert_eq!(
        sk.total_entries_filled, lg.total_entries_filled,
        "{label}: entries parity"
    );
    assert_eq!(
        sk.total_exits_filled, lg.total_exits_filled,
        "{label}: exits parity"
    );
    assert_eq!(
        sk.venue_cap_blocked_entries, lg.venue_cap_blocked_entries,
        "{label}: venue_cap_blocked parity"
    );
    assert_eq!(
        sk.total_portfolio_downsized_entries, lg.total_portfolio_downsized_entries,
        "{label}: downsized parity"
    );
    assert_eq!(
        sk.track02_allocator_blocked_entries, lg.track02_allocator_blocked_entries,
        "{label}: allocator_blocked parity"
    );
    assert_eq!(
        sk.terminal_venue_equity_usd.keys().collect::<Vec<_>>(),
        lg.terminal_venue_equity_usd.keys().collect::<Vec<_>>(),
        "{label}: venue equity keys parity"
    );
    for (k, v_sk) in &sk.terminal_venue_equity_usd {
        let v_lg = lg.terminal_venue_equity_usd[k];
        assert!(
            (v_sk - v_lg).abs() < 1e-6,
            "{label}: terminal equity mismatch on {k}: sk={v_sk} lg={v_lg}"
        );
    }
    for (k, v_sk) in &sk.min_venue_equity_usd {
        let v_lg = lg.min_venue_equity_usd[k];
        assert!(
            (v_sk - v_lg).abs() < 1e-6,
            "{label}: min equity mismatch on {k}: sk={v_sk} lg={v_lg}"
        );
    }
    for (i, (s, l)) in sk.symbols.iter().zip(&lg.symbols).enumerate() {
        assert_eq!(
            s.report.entries_filled, l.report.entries_filled,
            "{label}: sym {i} entries"
        );
        assert!(
            (s.report.terminal_inv_primary - l.report.terminal_inv_primary).abs() < 1e-6,
            "{label}: sym {i} inv_p sk={} lg={}",
            s.report.terminal_inv_primary,
            l.report.terminal_inv_primary
        );
    }
    sk
}

#[test]
fn m18_dynamic_venue_equity_drawdown_tightens_and_profit_expands_headroom_dual_kernel() {
    // Part A: Siloed-venue MTM drawdown!
    // small_dex starts at equity=$100, max_leverage=2.0 ($200 cap).
    // S1 opens long 1.0 @ $100 on small_dex & short 1.0 @ $100.16 on lighter.
    // Price falls to $70 on BOTH venues -> portfolio net PnL ~$0, yet small_dex equity drops -$30
    // to ~$70 ($140 leverage cap, $70 existing -> only ~$70 headroom left!).
    // S2 ($100 clip) arrives at t=1300:
    // - Static equity: S2 fills full 1.0 ($100 <= $130 rem).
    // - Dynamic equity (binary): S2 BLOCKED!
    // - Dynamic equity (downsizing): S2 downsizes to ~$70, keeping small_dex notional <= 2*eff_equity!
    let mut venues = BTreeMap::new();
    venues.insert("small_dex".to_owned(), cap(100.0, 2.0, 0.90));
    venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.90));
    let c1 = eq_cfg("small_dex", "lighter", 100.0, 120.0, 10.0);
    let c2 = eq_cfg("small_dex", "lighter", 100.0, 120.0, 10.0);
    let streams = vec![
        vec![
            mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // S1 enters 1.0 @ $100
            mk_frame(1_200, "69.99", "70.01", "70.00", "70.02"),    // -$30 MTM on small_dex
        ],
        vec![mk_frame(1_300, "99.98", "100.00", "100.15", "100.17")], // S2 $100 clip
    ];

    let manifest_static = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: venues.clone(),
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: false,
        }),
        entries: vec![
            sym_spec("S1", "small_dex-lighter", Some(0.20)),
            sym_spec("S2", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let rep_static = run_both(
        "drawdown_static",
        &manifest_static,
        &[c1.clone(), c2.clone()],
        streams.clone(),
    );
    assert_eq!(rep_static.symbols[1].report.entries_filled, 1);
    assert!(rep_static.min_venue_equity_usd.is_empty());
    assert!(rep_static.terminal_venue_equity_usd.is_empty());
    let json_static = serde_json::to_string(&rep_static).expect("serialize static");
    assert!(!json_static.contains("terminal_venue_equity_usd"));
    assert!(!json_static.contains("min_venue_equity_usd"));

    let mut manifest_dyn = manifest_static.clone();
    manifest_dyn
        .venue_risk_caps
        .as_mut()
        .expect("caps")
        .dynamic_venue_equity = true;
    let rep_dyn_bin = run_both(
        "drawdown_dyn_binary",
        &manifest_dyn,
        &[c1.clone(), c2.clone()],
        streams.clone(),
    );
    assert_eq!(rep_dyn_bin.symbols[0].report.entries_filled, 1);
    assert_eq!(rep_dyn_bin.symbols[1].report.entries_filled, 0);
    assert_eq!(rep_dyn_bin.venue_cap_blocked_entries, 1);
    assert!(
        rep_dyn_bin.min_venue_equity_usd["small_dex"] < 70.5
            && rep_dyn_bin.min_venue_equity_usd["small_dex"] > 69.5,
        "expected small_dex trough ~$70.29 (0.99 * -$30 - fee), got {}",
        rep_dyn_bin.min_venue_equity_usd["small_dex"]
    );
    // Mid-MTM conservation: with open inventory, mid-MTM delta exceeds liquidation-basis
    // `portfolio_terminal_net_equity_delta_usd` by exactly the open-position close spread + exit fee.
    let net_delta = (rep_dyn_bin.terminal_venue_equity_usd["small_dex"] - 100.0)
        + (rep_dyn_bin.terminal_venue_equity_usd["lighter"] - 10_000.0);
    assert!(
        net_delta >= rep_dyn_bin.portfolio_terminal_net_equity_delta_usd
            && (net_delta - rep_dyn_bin.portfolio_terminal_net_equity_delta_usd) < 0.05,
        "per-venue mid-MTM delta {net_delta} diverged from liquidation delta {}",
        rep_dyn_bin.portfolio_terminal_net_equity_delta_usd
    );

    manifest_dyn.allow_remaining_headroom_downsizing = true;
    let rep_dyn_down = run_both("drawdown_dyn_downsize", &manifest_dyn, &[c1, c2], streams);
    assert_eq!(rep_dyn_down.symbols[1].report.entries_filled, 1);
    assert_eq!(rep_dyn_down.symbols[1].portfolio_downsized_entries, 1);
    assert!(
        rep_dyn_down.symbols[1].report.terminal_inv_primary >= 0.65
            && rep_dyn_down.symbols[1].report.terminal_inv_primary <= 0.71,
        "expected S2 downsized to ~$70 headroom (0.69-0.70 units), got {}",
        rep_dyn_down.symbols[1].report.terminal_inv_primary
    );

    // Part B: Realized profit on small_dex expands headroom!
    // small_dex equity=$50, max_leverage=1.0 ($50 cap).
    // S1 opens long 0.45 @ $100 ($45), rallies to $200 and exits (+$45 realized on small_dex -> equity ~$95!).
    // S2 ($80 clip) arrives at t=1400: blocked under static ($50), ADMITTED under dynamic (~$95)!
    let mut p_venues = BTreeMap::new();
    p_venues.insert("small_dex".to_owned(), cap(50.0, 1.0, 0.90));
    p_venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.90));
    let mut pc1 = eq_cfg("small_dex", "lighter", 45.0, 60.0, 10.0);
    pc1.core.max_order_usd = 200.0; // allow full 0.44-unit exit at $200 in one frame
    let pc2 = eq_cfg("small_dex", "lighter", 80.0, 100.0, 10.0);
    let p_streams = vec![
        vec![
            mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // enter long 0.45 @ $100
            mk_frame(1_200, "200.20", "200.22", "199.98", "200.00"), // exit @ $200.20 -> +$45 on small_dex
        ],
        vec![mk_frame(1_400, "99.98", "100.00", "100.15", "100.17")], // S2 $80 clip
    ];
    let mut p_manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: p_venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: false,
        }),
        entries: vec![
            sym_spec("P1", "small_dex-lighter", Some(0.20)),
            sym_spec("P2", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let p_static = run_both(
        "profit_static",
        &p_manifest,
        &[pc1.clone(), pc2.clone()],
        p_streams.clone(),
    );
    assert_eq!(p_static.symbols[0].report.exits_filled, 1);
    assert_eq!(p_static.symbols[1].report.entries_filled, 0);
    assert_eq!(p_static.venue_cap_blocked_entries, 1);

    p_manifest
        .venue_risk_caps
        .as_mut()
        .expect("caps")
        .dynamic_venue_equity = true;
    let p_dyn = run_both("profit_dynamic", &p_manifest, &[pc1, pc2], p_streams);
    assert_eq!(p_dyn.symbols[0].report.exits_filled, 1);
    assert_eq!(p_dyn.symbols[1].report.entries_filled, 1);
    assert_eq!(p_dyn.venue_cap_blocked_entries, 0);
    assert!(p_dyn.terminal_venue_equity_usd["small_dex"] > 94.0);
}

#[test]
fn m18_dynamic_venue_equity_depleted_venue_fails_closed_while_exits_stay_exempt() {
    // small_dex starts with $20 equity, max_leverage=5.0 ($100 initial cap).
    // S1 opens long 0.90 @ $100 ($90). Price crashes to $70 -> -$27 MTM -> eff_equity = -$7 <= 0!
    // S2 entry MUST fail closed even with downsizing enabled; S1 exit MUST remain exempt!
    let mut venues = BTreeMap::new();
    venues.insert("small_dex".to_owned(), cap(20.0, 5.0, 0.95));
    venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.95));
    let c1 = eq_cfg("small_dex", "lighter", 90.0, 120.0, 10.0);
    let c2 = eq_cfg("small_dex", "lighter", 20.0, 50.0, 10.0);
    let streams = vec![
        vec![
            mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // enter 0.90 @ $100
            mk_frame(1_200, "69.99", "70.01", "70.00", "70.02"),    // eff_equity = -$7 <= 0
            mk_frame(1_400, "70.12", "70.14", "69.98", "70.00"), // exit MUST succeed despite equity <= 0!
        ],
        vec![mk_frame(1_300, "99.98", "100.00", "100.15", "100.17")], // S2 MUST fail closed!
    ];
    let manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: true,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![
            sym_spec("S1", "small_dex-lighter", Some(0.20)),
            sym_spec("S2", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let rep = run_both("depleted_venue", &manifest, &[c1, c2], streams);
    assert_eq!(rep.symbols[0].report.entries_filled, 1);
    assert_eq!(rep.symbols[0].report.exits_filled, 1);
    assert!(rep.symbols[0].report.terminal_inv_primary.abs() < 1e-9);
    assert_eq!(rep.symbols[1].report.entries_filled, 0);
    assert_eq!(rep.venue_cap_blocked_entries, 1);
    assert!(
        rep.min_venue_equity_usd["small_dex"] < 0.0,
        "expected negative trough equity, got {}",
        rep.min_venue_equity_usd["small_dex"]
    );
}

#[test]
fn m18_dynamic_venue_equity_live_active_mtm_and_same_venue_no_double_count() {
    // Part A: Live active-symbol decision-time MTM override (no stale pre-frame equity!).
    // S0 enters 0.60 @ $100 ($60) on small_dex (equity=$50, max_leverage=2.0 -> $100 cap).
    // On the VERY NEXT frame (t=1200), price drops to $50 with wide entry edge:
    // - Stale Frame-1 equity ($50) would allow adding $60 ($30 existing + $60 = $90 <= $100).
    // - Live Frame-2 equity is $50 - $30 = $20 (cap = $40, existing = $30 -> only $10 rem)!
    // Binary mode MUST block; downsizing mode MUST cap to <= $10 (<= 0.20 units @ $50)!
    let mut venues = BTreeMap::new();
    venues.insert("small_dex".to_owned(), cap(50.0, 2.0, 0.90));
    venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.90));
    let c0 = eq_cfg("small_dex", "lighter", 60.0, 160.0, 5.0);
    let streams_a = vec![vec![
        mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // enter 0.60 @ $100
        mk_frame(1_200, "49.98", "50.00", "50.15", "50.17"), // live MTM -$30 + ladder add signal!
    ]];
    let mut m_a = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![sym_spec("S0", "small_dex-lighter", Some(0.20))],
        ..Default::default()
    };
    let rep_a_bin = run_both(
        "live_active_mtm_bin",
        &m_a,
        std::slice::from_ref(&c0),
        streams_a.clone(),
    );
    assert_eq!(rep_a_bin.total_entries_filled, 1);
    assert_eq!(rep_a_bin.venue_cap_blocked_entries, 1);

    m_a.allow_remaining_headroom_downsizing = true;
    let rep_a_down = run_both("live_active_mtm_down", &m_a, &[c0], streams_a);
    assert_eq!(rep_a_down.total_entries_filled, 2);
    assert_eq!(rep_a_down.total_portfolio_downsized_entries, 1);
    let final_small_ntl = rep_a_down.symbols[0].report.terminal_inv_primary * 50.0;
    let final_small_eq = rep_a_down.terminal_venue_equity_usd["small_dex"];
    assert!(
        final_small_ntl <= final_small_eq * 2.0 + 1e-4,
        "post-add small_dex notional {final_small_ntl} must stay <= 2x live equity {}",
        final_small_eq * 2.0
    );

    // Part B: primary_venue == hedge_venue attributes each leg ONCE (no double-counting!).
    let mut sv_venues = BTreeMap::new();
    sv_venues.insert("hyperliquid".to_owned(), cap(100.0, 2.0, 0.90));
    let c_sv = eq_cfg("HyperLiquid", " hyperliquid ", 50.0, 120.0, 10.0);
    let streams_sv = vec![vec![
        mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // +0.50 / -0.50
        mk_frame(1_200, "139.99", "140.01", "140.00", "140.02"), // primary +$20, hedge -$20 -> net ~$0
    ]];
    let m_sv = PortfolioReplayManifest {
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: sv_venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![sym_spec("SAMEV", "hl-hl", Some(0.20))],
        ..Default::default()
    };
    let rep_sv = run_both("same_venue_eq_conservation", &m_sv, &[c_sv], streams_sv);
    let hl_delta = rep_sv.terminal_venue_equity_usd["hyperliquid"] - 100.0;
    // Exact analytical mid-MTM on 0.49 units: +0.49*(140.00-100.00) - 0.49*(140.01-100.15) - 0.0049 = +0.0637.
    assert!(
        (hl_delta - 0.0637).abs() < 1e-4,
        "offsetting long/short legs on same venue must sum cleanly without double-counting, got {hl_delta}"
    );
    assert!(
        hl_delta >= rep_sv.portfolio_terminal_net_equity_delta_usd
            && (hl_delta - rep_sv.portfolio_terminal_net_equity_delta_usd) < 0.03,
        "same-venue mid-MTM delta {hl_delta} vs liquidation delta {}",
        rep_sv.portfolio_terminal_net_equity_delta_usd
    );
}

#[test]
fn m18_dynamic_venue_equity_same_kernel_funding_settlement_shifts_venue_cap() {
    // SameKernelSession settled funding shifts siloed venue equity!
    // small_dex equity=$100, max_leverage=1.0 ($100 cap).
    // S1 opens long 0.80 @ $100 on small_dex, short 0.80 on lighter.
    // At t=1200, authoritative funding settles: primary pays 2500 bps (-$20 on small_dex),
    // hedge receives 2500 bps (+$20 on lighter) -> portfolio PnL ~$0, small_dex equity ~$80!
    // S1 exits flat at t=1300; S2 ($90 clip) arrives at t=1400:
    // - Static equity: S2 fills ($90 <= $100).
    // - Dynamic equity (binary): S2 BLOCKED ($90 > ~$80)!
    // - Dynamic equity (downsizing): S2 downsizes to ~$80!
    let mut venues = BTreeMap::new();
    venues.insert("small_dex".to_owned(), cap(100.0, 1.0, 0.90));
    venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.90));
    let c1 = eq_cfg("small_dex", "lighter", 80.0, 120.0, 10.0);
    let c2 = eq_cfg("small_dex", "lighter", 90.0, 120.0, 10.0);
    let mut settle_f = mk_frame(1_200, "99.99", "100.01", "100.00", "100.02");
    settle_f.leg_settlements = [
        vec![LegSettledFunding {
            at_ms: 1_200,
            rate: dec("0.25"),
            oracle_price: dec("100.0"),
            settlement_currency: "USDC".to_owned(),
            pricing_basis: "settled_oracle".to_owned(),
            witness: None,
        }],
        vec![LegSettledFunding {
            at_ms: 1_200,
            rate: dec("0.25"),
            oracle_price: dec("100.0"),
            settlement_currency: "USDC".to_owned(),
            pricing_basis: "settled_oracle".to_owned(),
            witness: None,
        }],
    ];
    let streams = vec![
        vec![
            mk_frame(1_100, "99.98", "100.00", "100.15", "100.17"), // enter 0.80 @ $100
            settle_f,                                               // -$20 small_dex, +$20 lighter
            mk_frame(1_300, "100.10", "100.12", "99.98", "100.00"), // exit flat
        ],
        vec![mk_frame(1_400, "99.98", "100.00", "100.15", "100.17")], // S2 $90 clip
    ];

    let mut manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: false,
        }),
        entries: vec![
            sym_spec("S1", "small_dex-lighter", Some(0.20)),
            sym_spec("S2", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let sk_static = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[c1.clone(), c2.clone()],
        streams.clone(),
    )
    .expect("sk static");
    assert_eq!(sk_static.symbols[1].report.entries_filled, 1);

    manifest
        .venue_risk_caps
        .as_mut()
        .expect("caps")
        .dynamic_venue_equity = true;
    let sk_dyn_bin = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[c1.clone(), c2.clone()],
        streams.clone(),
    )
    .expect("sk dyn bin");
    assert_eq!(sk_dyn_bin.symbols[0].report.exits_filled, 1);
    assert_eq!(sk_dyn_bin.symbols[1].report.entries_filled, 0);
    assert_eq!(sk_dyn_bin.venue_cap_blocked_entries, 1);
    assert!(
        sk_dyn_bin.terminal_venue_equity_usd["small_dex"] < 80.5
            && sk_dyn_bin.terminal_venue_equity_usd["small_dex"] > 79.5,
        "expected small_dex ~$80 after -$20 funding, got {}",
        sk_dyn_bin.terminal_venue_equity_usd["small_dex"]
    );
    let net_delta = (sk_dyn_bin.terminal_venue_equity_usd["small_dex"] - 100.0)
        + (sk_dyn_bin.terminal_venue_equity_usd["lighter"] - 10_000.0);
    assert!(
        (net_delta - sk_dyn_bin.portfolio_terminal_net_equity_delta_usd).abs() < 1e-6,
        "funding equity conservation violated: sum={net_delta} vs port={}",
        sk_dyn_bin.portfolio_terminal_net_equity_delta_usd
    );

    manifest.allow_remaining_headroom_downsizing = true;
    let sk_dyn_down =
        run_same_kernel_portfolio_basis_replay(&manifest, &[c1, c2], streams).expect("sk down");
    assert_eq!(sk_dyn_down.symbols[1].report.entries_filled, 1);
    assert_eq!(sk_dyn_down.symbols[1].portfolio_downsized_entries, 1);
    assert!(
        sk_dyn_down.symbols[1].report.terminal_inv_primary >= 0.78
            && sk_dyn_down.symbols[1].report.terminal_inv_primary <= 0.81,
        "expected S2 downsized to ~$80 funding-adjusted equity, got {}",
        sk_dyn_down.symbols[1].report.terminal_inv_primary
    );
}

#[test]
fn m18_dynamic_venue_equity_allocator_non_starvation_and_fx_conservation() {
    // Part A: With EdgePerQuotaAllocator + dynamic_venue_equity=true, small_dex suffers drawdown
    // from S0 so sibling B (+35bp on small_dex) is venue-blocked by shrunken dynamic equity and
    // NEVER starves active A (+15bp on big_dex)!
    let mut venues = BTreeMap::new();
    venues.insert("small_dex".to_owned(), cap(100.0, 1.0, 0.90));
    venues.insert("big_dex".to_owned(), cap(10_000.0, 5.0, 0.90));
    venues.insert("lighter".to_owned(), cap(10_000.0, 5.0, 0.90));
    let mut cfg_s0 = eq_cfg("small_dex", "lighter", 90.0, 120.0, 10.0);
    let mut cfg_a = eq_cfg("big_dex", "lighter", 60.0, 120.0, 10.0);
    let mut cfg_b = eq_cfg("small_dex", "lighter", 60.0, 120.0, 10.0);
    cfg_s0.window.eval_start_ms = 1_010;
    cfg_a.window.eval_start_ms = 1_050;
    cfg_b.window.eval_start_ms = 1_050;

    let streams = vec![
        vec![
            mk_frame(1_010, "99.98", "100.00", "100.15", "100.17"), // S0 enters 0.90 @ $100
            mk_frame(1_030, "69.99", "70.01", "70.00", "70.02"), // -$27 MTM -> small_dex eq ~$73, exp=$63 -> only $10 left (<$60)
        ],
        vec![
            mk_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            mk_frame(1_060, "99.98", "100.00", "100.15", "100.17"), // Active A +15bp on big_dex
        ],
        vec![mk_frame(1_000, "99.63", "99.65", "100.00", "100.02")], // Sibling B +35bp on small_dex
    ];
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(280.0), // $140 one-side ($63 used -> $77 left: only ONE $60 fits!)
        allow_remaining_headroom_downsizing: false,
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 1.0,
        }),
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![
            sym_spec("S0", "small_dex-lighter", Some(0.20)),
            sym_spec("A", "big_dex-lighter", Some(0.20)),
            sym_spec("B", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let rep = run_both(
        "alloc_dynamic_eq",
        &manifest,
        &[cfg_s0, cfg_a, cfg_b],
        streams,
    );
    assert_eq!(rep.symbols[0].report.entries_filled, 1);
    assert_eq!(rep.symbols[1].report.entries_filled, 1);
    assert_eq!(rep.track02_allocator_blocked_entries, 0);

    // Part B: Cross-stablecoin FX settlement preserves exact per-venue equity conservation!
    let mut fx_venues = BTreeMap::new();
    fx_venues.insert("arcus".to_owned(), cap(500.0, 2.0, 0.90));
    fx_venues.insert("lighter".to_owned(), cap(500.0, 2.0, 0.90));
    let mut cfg_fx = eq_cfg("arcus", "lighter", 100.0, 150.0, 10.0);
    cfg_fx.core.max_order_usd = 200.0; // allow full 0.99-unit exit at $105 in one frame
    cfg_fx.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 5_000,
        max_depeg_bps: 500.0,
    });
    let mut f1 = mk_frame(1_100, "99.98", "100.00", "100.25", "100.27");
    f1.fx_quote = Some(FxQuote::new(1.00075, 1.0, 1_100).with_sided_bbo(1.0005, 1.0010, 1.0, 1.0));
    // Hold open on f2 (FX-scaled primary bid 104.76 * 1.0020 = 104.97 < hedge ask 105.02 -> no exit)
    let mut f2 = mk_frame(1_200, "104.76", "104.78", "105.00", "105.02");
    f2.fx_quote = Some(FxQuote::new(1.00225, 1.0, 1_200).with_sided_bbo(1.0020, 1.0025, 1.0, 1.0));
    let m_fx = PortfolioReplayManifest {
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: fx_venues,
            fail_closed_unknown_venue: true,
            dynamic_venue_equity: true,
        }),
        entries: vec![sym_spec("FX1", "arcus-lighter", Some(0.20))],
        ..Default::default()
    };
    let rep_fx = run_both(
        "fx_venue_eq_conservation",
        &m_fx,
        std::slice::from_ref(&cfg_fx),
        vec![vec![f1.clone(), f2.clone()]],
    );
    assert_eq!(rep_fx.total_entries_filled, 1);
    let sum_fx_delta = (rep_fx.terminal_venue_equity_usd["arcus"] - 500.0)
        + (rep_fx.terminal_venue_equity_usd["lighter"] - 500.0);
    assert!(
        sum_fx_delta >= rep_fx.portfolio_terminal_net_equity_delta_usd
            && (sum_fx_delta - rep_fx.portfolio_terminal_net_equity_delta_usd) < 0.08,
        "FX per-venue mid-MTM delta {sum_fx_delta} diverged from liquidation delta {}",
        rep_fx.portfolio_terminal_net_equity_delta_usd
    );
    // Also verify exact flat-terminal FX conservation (mid-MTM == liquidation to 1e-6 when flat)!
    let mut f3 = mk_frame(1_300, "105.25", "105.27", "105.00", "105.02");
    f3.fx_quote = Some(FxQuote::new(1.00225, 1.0, 1_300).with_sided_bbo(1.0020, 1.0025, 1.0, 1.0));
    let rep_fx_flat = run_both(
        "fx_venue_eq_flat_conservation",
        &m_fx,
        &[cfg_fx],
        vec![vec![f1, f2, f3]],
    );
    assert_eq!(rep_fx_flat.total_exits_filled, 1);
    assert!(rep_fx_flat.symbols[0].report.terminal_inv_primary.abs() < 1e-9);
    let sum_fx_flat = (rep_fx_flat.terminal_venue_equity_usd["arcus"] - 500.0)
        + (rep_fx_flat.terminal_venue_equity_usd["lighter"] - 500.0);
    assert!(
        (sum_fx_flat - rep_fx_flat.portfolio_terminal_net_equity_delta_usd).abs() < 1e-6,
        "flat FX per-venue conservation violated: sum={sum_fx_flat} vs port={}",
        rep_fx_flat.portfolio_terminal_net_equity_delta_usd
    );
    assert!(rep_fx.terminal_venue_equity_usd["arcus"] > 504.0);
    assert!(rep_fx.terminal_venue_equity_usd["lighter"] < 496.0);
}
