//! Milestone 17 Round 2 counterexample regression suite closing Orbit Carbon R5 findings:
//! - `[P1-1]` Live decision-time active symbol valuation inside `evaluate_portfolio_entry_gate`
//!   (preventing rally ladder-add venue/gross-cap overshoot & post-exit phantom blocks).
//! - `[P1-2]` Cumulative per-venue virtual budget inside `EdgePerQuotaAllocator` (preventing
//!   multi-sibling shared-venue double-counting from starving unrelated uncapped venues).
//! - `[P2-1]` Binary `venue_risk_caps` `paired_entry_cap_px` sibling symmetry & `SameKernelSession`
//!   passive ALO `min_executable_notional_usd` sibling floor symmetry.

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

fn deep_frame(now_ms: u64, pb: &str, pa: &str, hb: &str, ha: &str) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: l2_book(now_ms, &[(pb, "50")], &[(pa, "50")]),
        hedge: l2_book(now_ms, &[(hb, "50")], &[(ha, "50")]),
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

fn r2_cfg(
    primary_venue: &str,
    hedge_venue: &str,
    clip_usd: f64,
    max_notional_usd: f64,
    step: &str,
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
            max_notional_usd,
            max_order_usd: clip_usd,
            max_total_notional_usd: max_notional_usd,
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
            primary_step_size: dec(step),
            hedge_step_size: dec(step),
            primary_min_order_size: dec(step),
            hedge_min_order_size: dec(step),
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
        daily_loss_limit_pct: 0.50,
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

fn run_both(
    manifest: &PortfolioReplayManifest,
    cfgs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> (PortfolioBasisReplayReport, PortfolioBasisReplayReport) {
    let sk = run_same_kernel_portfolio_basis_replay(manifest, cfgs, streams.clone()).unwrap();
    let lg = run_portfolio_basis_replay(manifest, cfgs, streams).unwrap();
    assert_eq!(sk.total_entries_filled, lg.total_entries_filled);
    assert_eq!(sk.total_exits_filled, lg.total_exits_filled);
    assert_eq!(sk.venue_cap_blocked_entries, lg.venue_cap_blocked_entries);
    assert_eq!(
        sk.track02_allocator_blocked_entries,
        lg.track02_allocator_blocked_entries
    );
    assert_eq!(
        sk.total_portfolio_downsized_entries,
        lg.total_portfolio_downsized_entries
    );
    assert!(
        (sk.peak_portfolio_gross_notional_usd - lg.peak_portfolio_gross_notional_usd).abs() < 1e-4,
        "peak gross mismatch sk={} lg={}",
        sk.peak_portfolio_gross_notional_usd,
        lg.peak_portfolio_gross_notional_usd
    );
    (sk, lg)
}

#[test]
fn m17_r2_p1_1_live_active_valuation_prevents_rally_overshoot_and_post_exit_phantom_block() {
    // Counterexample 1a: small_dex cap = $100, portfolio gross cap = $200.
    // t0: SYM_0 enters 0.49 units @ $100 (~$49 on small_dex).
    // t1: Books rally +50% to $150 -> existing 0.49 units already consume $73.50 on small_dex
    //     (leaving only ~$26.50 headroom, NOT stale $51!).
    let mut venues = BTreeMap::new();
    venues.insert(
        "small_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );

    let cfg = r2_cfg("small_dex", "lighter", 50.0, 200.0, "0.01", 10.0);
    let rally_frames = vec![vec![
        deep_frame(1_100, "99.98", "100.00", "100.15", "100.17"),
        deep_frame(1_200, "149.98", "150.00", "150.30", "150.32"),
    ]];

    // Binary mode: t1 ladder add MUST be blocked (not allowed via stale $49 valuation!).
    let manifest_bin = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(200.0),
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues: venues.clone(),
            fail_closed_unknown_venue: true,
            ..Default::default()
        }),
        entries: vec![sym_spec("SYM0", "small_dex-lighter", Some(0.20))],
        ..Default::default()
    };
    let (sk_bin, _) = run_both(
        &manifest_bin,
        std::slice::from_ref(&cfg),
        rally_frames.clone(),
    );
    assert_eq!(sk_bin.total_entries_filled, 1);
    assert_eq!(sk_bin.total_portfolio_notional_blocked_entries, 1);
    assert!(sk_bin.peak_portfolio_gross_notional_usd <= 200.0 + 1e-4);

    // Downsizing mode: t1 ladder add MUST downsize to <= $26.42 so post-fill gross stays <= $200 & small_dex <= $100!
    let manifest_down = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: true,
        ..manifest_bin.clone()
    };
    let (sk_down, _) = run_both(&manifest_down, std::slice::from_ref(&cfg), rally_frames);
    assert_eq!(sk_down.total_entries_filled, 2);
    assert_eq!(sk_down.total_portfolio_downsized_entries, 1);
    assert!(
        sk_down.peak_portfolio_gross_notional_usd <= 200.0 + 1e-4,
        "downsize rally gross must stay <= $200, got {}",
        sk_down.peak_portfolio_gross_notional_usd
    );
    assert!(
        sk_down.symbols[0].report.terminal_inv_primary * 149.99 <= 100.0 + 1e-4,
        "small_dex exposure must stay <= $100, got {}",
        sk_down.symbols[0].report.terminal_inv_primary * 149.99
    );

    // Counterexample 1b: Price rallies > 2x to $210 so existing 0.49 units already exceed $100 cap -> MUST BLOCK even in downsizing mode!
    let extreme_frames = vec![vec![
        deep_frame(1_100, "99.98", "100.00", "100.15", "100.17"),
        deep_frame(1_200, "209.98", "210.00", "210.40", "210.42"),
    ]];
    let (sk_ext, _) = run_both(&manifest_down, std::slice::from_ref(&cfg), extreme_frames);
    assert_eq!(sk_ext.total_entries_filled, 1);
    assert_eq!(sk_ext.total_portfolio_notional_blocked_entries, 1);
    assert_eq!(sk_ext.total_portfolio_downsized_entries, 0);

    // Counterexample 1c: Same-frame delayed exit settles to flat (inv=0) at top of t2 while reversed
    // dislocation triggers fresh entry on t2 -> live active valuation sees inv=0 and ADMITS entry!
    let mut cfg_exit = r2_cfg("small_dex", "lighter", 95.0, 200.0, "0.01", 10.0);
    cfg_exit.execution_latency.primary_order_delay_ms = 20;
    cfg_exit.execution_latency.hedge_order_delay_ms = 20;
    let exit_reenter = vec![vec![
        deep_frame(1_000, "99.98", "100.00", "100.15", "100.17"), // enter Leg 1
        deep_frame(1_020, "99.98", "100.00", "100.15", "100.17"), // Leg 1 fills, Leg 2 dispatches
        deep_frame(1_040, "99.98", "100.00", "100.15", "100.17"), // Leg 2 fills (~$95 on small_dex)
        deep_frame(1_100, "100.10", "100.12", "99.98", "100.00"), // exit Leg 1 dispatches
        deep_frame(1_120, "100.10", "100.12", "99.98", "100.00"), // exit Leg 1 fills, exit Leg 2 dispatches
        deep_frame(1_140, "100.18", "100.20", "99.98", "100.00"), // exit Leg 2 settles flat -> fresh sell-primary entry on SAME frame!
        deep_frame(1_160, "100.18", "100.20", "99.98", "100.00"), // new entry Leg 1 fills
        deep_frame(1_180, "100.18", "100.20", "99.98", "100.00"), // new entry Leg 2 fills
    ]];
    let (sk_re, _) = run_both(&manifest_bin, &[cfg_exit], exit_reenter);
    assert_eq!(sk_re.total_exits_filled, 1);
    assert_eq!(
        sk_re.total_entries_filled, 2,
        "same-frame settled exit must free small_dex cap for immediate re-entry"
    );
    assert_eq!(sk_re.venue_cap_blocked_entries, 0);
}

#[test]
fn m17_r2_p1_2_multi_sibling_shared_venue_never_double_counts_or_starves_other_venue() {
    // Exact Carbon R5 [P1-2] Counterexample:
    // gross_cap = $240 ($120 one-side => $24 avail_margin @ 0.20 IMR).
    // small_dex cap = $60 (equity=$100, max_leverage=0.60); big_dex & lighter uncapped.
    // Flat siblings S1 (+35bp, $60) & S2 (+30bp, $60) share small_dex -> max $60 ($12 margin) combined!
    // Active A (+15bp, $60) on big_dex MUST receive remaining $12 margin and FILL in BOTH modes & kernels!
    let mut venues = BTreeMap::new();
    venues.insert(
        "small_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 0.60,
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

    let mut cfg_s1 = r2_cfg("small_dex", "lighter", 60.0, 120.0, "0.01", 10.0);
    let mut cfg_s2 = r2_cfg("small_dex", "lighter", 60.0, 120.0, "0.01", 10.0);
    let mut cfg_a = r2_cfg("big_dex", "lighter", 60.0, 120.0, "0.01", 10.0);
    cfg_s1.window.eval_start_ms = 1_020;
    cfg_s2.window.eval_start_ms = 1_020;
    cfg_a.window.eval_start_ms = 1_020;

    let streams = vec![
        vec![deep_frame(1_000, "99.63", "99.65", "100.00", "100.02")], // S1 +35bp on small_dex
        vec![deep_frame(1_000, "99.68", "99.70", "100.00", "100.02")], // S2 +30bp on small_dex
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            deep_frame(1_050, "99.98", "100.00", "100.15", "100.17"), // A +15bp on big_dex
        ],
    ];

    for downsize in [false, true] {
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(240.0),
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
                sym_spec("S1", "small_dex-lighter", Some(0.20)),
                sym_spec("S2", "small_dex-lighter", Some(0.20)),
                sym_spec("A", "big_dex-lighter", Some(0.20)),
            ],
            ..Default::default()
        };
        let (sk, _) = run_both(
            &manifest,
            &[cfg_s1.clone(), cfg_s2.clone(), cfg_a.clone()],
            streams.clone(),
        );
        assert_eq!(
            sk.symbols[2].report.entries_filled, 1,
            "downsize={downsize}: Active A on big_dex MUST NOT be starved by S1+S2 double-counting small_dex"
        );
        assert_eq!(sk.track02_allocator_blocked_entries, 0);
    }

    // Shared-venue partial-downsize check: S1 ($40) + S2 ($40 -> downsized to $20) on small_dex ($60 cap)
    // consume $60 ($12 margin) combined, leaving $12 margin so A ($60 on big_dex) STILL fills full clip!
    let mut cfg_s1_40 = cfg_s1.clone();
    let mut cfg_s2_40 = cfg_s2.clone();
    cfg_s1_40.core.clip_usd = 40.0;
    cfg_s1_40.core.max_order_usd = 40.0;
    cfg_s2_40.core.clip_usd = 40.0;
    cfg_s2_40.core.max_order_usd = 40.0;
    let manifest_partial = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(240.0),
        allow_remaining_headroom_downsizing: true,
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
            sym_spec("S1", "small_dex-lighter", Some(0.20)),
            sym_spec("S2", "small_dex-lighter", Some(0.20)),
            sym_spec("A", "big_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let (sk_p, _) = run_both(&manifest_partial, &[cfg_s1_40, cfg_s2_40, cfg_a], streams);
    assert_eq!(sk_p.symbols[2].report.entries_filled, 1);
    assert_eq!(sk_p.symbols[2].portfolio_downsized_entries, 0);
    assert_eq!(sk_p.track02_allocator_blocked_entries, 0);

    // Same-venue preemption: when Active A is ALSO on small_dex (+15bp) with plenty of portfolio margin ($400),
    // higher-edge Sibling S1 (+35bp, $60) claims small_dex's $60 cap and blocks A cleanly!
    let mut cfg_a_small = r2_cfg("small_dex", "lighter", 60.0, 120.0, "0.01", 10.0);
    cfg_a_small.window.eval_start_ms = 1_020;
    let manifest_preempt = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(400.0),
        allow_remaining_headroom_downsizing: true,
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 1.0,
        }),
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: true,
            ..Default::default()
        }),
        entries: vec![
            sym_spec("S1", "small_dex-lighter", Some(0.20)),
            sym_spec("A", "small_dex-lighter", Some(0.20)),
        ],
        ..Default::default()
    };
    let preempt_streams = vec![
        vec![deep_frame(1_000, "99.63", "99.65", "100.00", "100.02")],
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            deep_frame(1_050, "99.98", "100.00", "100.15", "100.17"),
        ],
    ];
    let (sk_pre, _) = run_both(&manifest_preempt, &[cfg_s1, cfg_a_small], preempt_streams);
    assert_eq!(sk_pre.symbols[1].report.entries_filled, 0);
    assert!(sk_pre.track02_allocator_blocked_entries >= 1);
}

#[test]
fn m17_r2_p2_1_binary_venue_cap_mid_bound_and_passive_alo_sibling_floor_symmetry() {
    // 1. Binary venue_risk_caps sell-primary mid-bound symmetry:
    // Book 100.14 / 100.50 (mid = 100.32), h_ask = 100.00, slippage = 0.001bp, clip = 50.07 -> qty = 0.50.
    // Raw p_lim*qty = $50.07 <= v_rem ($50.10), while conservative cap_px*qty = 0.50*100.32 = $50.16 > $50.10!
    // Sibling scorer MUST reject under use_conservative_cap_px=true (matching active gate)!
    let mut cfg_sell = r2_cfg("small_dex", "lighter", 50.07, 100.0, "0.01", 10.0);
    cfg_sell.core.slippage_bps = 0.001;
    let p_sell = l2_book(1_050, &[("100.14", "50")], &[("100.50", "50")]);
    let h_sell = l2_book(1_050, &[("99.98", "50")], &[("100.00", "50")]);
    let state_sell = same_kernel_portfolio::ReplayCompetitorState::flat(&cfg_sell, 1_050);
    assert!(
        same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &cfg_sell,
            1_050,
            &p_sell,
            &h_sell,
            0.0,
            Some(50.10),
            state_sell,
            None,
            None,
            Default::default(),
            false,
            true,
        )
        .is_none(),
        "binary venue_risk_caps sibling scorer must include primary mid_px_upper() matching active gate"
    );

    // 2. Passive-ALO SameKernelSession sibling min_executable_notional_usd floor symmetry:
    // Wide spread bid=99.00, ask=100.10, step=0.10, min_notional=$10.00, dir_buy=true (h_bid=100.30).
    // IOC floor is 0.10 lot ($10.03), whereas passive ALO Buy rests at bid=99.00 where 0.10*99=$9.90 < $10,
    // so true passive floor is 0.20 lot (>=$20.00)!
    let mut cfg_pas = r2_cfg("entropy", "lighter", 50.0, 100.0, "0.10", 10.0);
    cfg_pas.primary_maker_fee_bps = Some(0.30);
    cfg_pas.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        ..Default::default()
    });
    let p_wide = l2_book(1_050, &[("99.00", "50")], &[("100.10", "50")]);
    let h_wide = l2_book(1_050, &[("100.30", "50")], &[("100.32", "50")]);
    let mut state_pas = same_kernel_portfolio::ReplayCompetitorState::flat(&cfg_pas, 1_050);
    state_pas.passive_primary_leg1 = true;
    let sc_pas = same_kernel_portfolio::score_visible_replay_competitor_with_state(
        &cfg_pas,
        1_050,
        &p_wide,
        &h_wide,
        0.0,
        Some(50.0),
        state_pas,
        None,
        None,
        Default::default(),
        true,
        true,
    )
    .expect("passive sibling with $50 headroom must score");
    assert!(
        sc_pas.min_executable_notional_usd >= 20.0,
        "passive ALO sibling min floor must require 0.20 lot (>=$20), got {}",
        sc_pas.min_executable_notional_usd
    );
    // With only $15 headroom, passive ALO sibling cannot post 0.20 lot -> MUST be skipped!
    assert!(
        same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &cfg_pas,
            1_050,
            &p_wide,
            &h_wide,
            0.0,
            Some(15.0),
            state_pas,
            None,
            None,
            Default::default(),
            true,
            true,
        )
        .is_none(),
        "passive ALO sibling below 0.20-lot resting min_notional floor must be skipped"
    );
}

#[test]
fn m18_r2_p2_2_cross_stablecoin_primary_funding_scales_by_fx_in_same_kernel() {
    // Carbon R7 [P2-2]: USDH primary / USDC hedge at USDH/USDC = 0.80 -> +25 USDH funding
    // scales to +$20 Hedge-USD (NOT +$25), so small_dex equity is ~$120 and S2 ($123) blocks!
    use crate::strategy::pair_basis::FxQuote;
    let mut venues = BTreeMap::new();
    venues.insert(
        "small_dex".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 100.0,
            max_leverage: 1.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    venues.insert(
        "lighter".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 10_000.0,
            max_leverage: 5.0,
            max_margin_util: 0.90,
            default_imr_fraction: Some(0.20),
            off_hours_imr_multiplier: None,
        },
    );
    let mk_fx_cfg = |clip: f64| {
        let mut c = r2_cfg("small_dex", "lighter", clip, 250.0, "0.01", 10.0);
        c.core.max_order_usd = 250.0;
        c.core.primary_entry_fee_bps = 0.0;
        c.core.primary_exit_fee_bps = 0.0;
        c.primary_taker_fee_bps = 0.0;
        c.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
            enabled: true,
            max_fx_age_ms: 5_000,
            max_depeg_bps: 3_000.0,
        });
        c
    };
    let with_fx = |mut f: BasisReplayFrame, r: f64| {
        f.fx_quote = Some(FxQuote::new(r, 1.0, f.now_ms).with_sided_bbo(r, r, 1.0, 1.0));
        f
    };
    // Primary native $123.75 * 0.80 = $99.00 Hedge-USD vs hedge $99.20 -> qty=1.00 ($99.22 <= $100 cap)!
    let f1 = with_fx(
        deep_frame(1_100, "123.73", "123.75", "99.20", "99.22"),
        0.80,
    );
    let mut f2_oracle = with_fx(
        deep_frame(1_200, "123.74", "123.76", "99.00", "99.02"),
        0.80,
    );
    f2_oracle.leg_settlements[0].push(LegSettledFunding {
        at_ms: 1_200,
        rate: dec("-0.25"),
        oracle_price: dec("100.0"),
        settlement_currency: "USDH".to_owned(),
        pricing_basis: "settled_oracle".to_owned(),
        witness: None,
    });
    let mut f2_witness = f2_oracle.clone();
    f2_witness.leg_settlements[0][0].witness =
        Some(crate::strategy::relative_value::WitnessedSettlement {
            at_ms: 1_200,
            exchange_time_ms: 1_200,
            available_at_ms: None,
            rate: dec("-0.25"),
            long_cash_low_per_base: dec("25.0"),
            long_cash_high_per_base: dec("25.0"),
        });
    let f3 = with_fx(
        deep_frame(1_300, "124.00", "124.02", "98.98", "99.00"),
        0.80,
    );
    let f_s2 = with_fx(
        deep_frame(1_400, "123.73", "123.75", "99.20", "99.22"),
        0.80,
    );

    let manifest = PortfolioReplayManifest {
        allow_remaining_headroom_downsizing: false,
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
    for (tag, f2) in [("oracle", f2_oracle), ("witness", f2_witness)] {
        let rep = run_same_kernel_portfolio_basis_replay(
            &manifest,
            &[mk_fx_cfg(99.5), mk_fx_cfg(123.0)],
            vec![vec![f1.clone(), f2, f3.clone()], vec![f_s2.clone()]],
        )
        .expect("sk fx funding");
        let small_eq = rep.terminal_venue_equity_usd["small_dex"];
        assert!(
            small_eq > 119.5 && small_eq < 121.0,
            "{tag}: got {small_eq}"
        );
        assert_eq!(
            (
                rep.symbols[0].report.exits_filled,
                rep.symbols[1].report.entries_filled,
                rep.venue_cap_blocked_entries
            ),
            (1, 0, 1),
            "{tag}"
        );
        let sum_delta = (small_eq - 100.0) + (rep.terminal_venue_equity_usd["lighter"] - 10_000.0);
        assert!(
            (rep.portfolio_realized_funding_net_usd - 20.0).abs() < 1e-6,
            "{tag}: expected scaled funding +$20, got {}",
            rep.portfolio_realized_funding_net_usd
        );
        assert!(
            (sum_delta - rep.portfolio_net_cash_with_realized_funding_usd).abs() < 1e-6,
            "{tag}: sum_delta={sum_delta} vs net_cash_with_funding={}",
            rep.portfolio_net_cash_with_realized_funding_usd
        );
    }

    // Premium FX = 1.05: -25 USDH funding paid books -$26.25 Hedge-USD (not -$25.00)!
    let p1 = with_fx(deep_frame(1_100, "94.26", "94.28", "99.20", "99.22"), 1.05);
    let mut p2 = with_fx(deep_frame(1_200, "94.27", "94.29", "99.00", "99.02"), 1.05);
    p2.leg_settlements[0].push(LegSettledFunding {
        at_ms: 1_200,
        rate: dec("0.25"),
        oracle_price: dec("100.0"),
        settlement_currency: "USDH".to_owned(),
        pricing_basis: "settled_oracle".to_owned(),
        witness: None,
    });
    let p3 = with_fx(deep_frame(1_300, "94.48", "94.50", "98.98", "99.00"), 1.05);
    let rep_prem = run_same_kernel_portfolio_basis_replay(
        &PortfolioReplayManifest {
            entries: vec![sym_spec("P1", "small_dex-lighter", Some(0.20))],
            ..manifest
        },
        &[mk_fx_cfg(99.5)],
        vec![vec![p1, p2, p3]],
    )
    .expect("sk fx prem");
    assert_eq!(rep_prem.total_exits_filled, 1);
    assert!(
        rep_prem.terminal_venue_equity_usd["small_dex"] < 74.5,
        "got {}",
        rep_prem.terminal_venue_equity_usd["small_dex"]
    );
}
