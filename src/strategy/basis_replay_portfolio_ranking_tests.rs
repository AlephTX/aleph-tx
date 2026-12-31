//! Milestone 15 (Pillar 15B) regression suite: M12–M14 live-aligned L2 crossing-VWAP,
//! monotonic L2 validation, remaining portfolio/per-symbol headroom, atomic minimum clip,
//! `session_bands` / `toxicity_guard` / `l2_depth_clip`, and sided cross-stablecoin FX parity
//! for multi-symbol `research-replay` (`EdgePerQuotaAllocator` in both legacy & same-kernel).

use super::*;
use crate::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, BasisSessionBandParams, BasisSessionBandsConfig,
    BasisToxicityGuardConfig, NormalizedLegBook, ResidualRecoveryPolicy, session_regime_at,
};
use crate::strategy::basis_replay::{
    BasisReplayConfig, BasisReplayFrame, PortfolioReplayManifest, PortfolioSymbolSpec,
    ReplayExecutionLatencyConfig, ReplayExecutionMode, run_portfolio_basis_replay,
    run_same_kernel_portfolio_basis_replay,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use crate::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use crate::strategy::track02_allocator::{
    EdgePerQuotaConfig, L2DepthClipConfig, Track02ExtensionsConfig,
};
use rust_decimal::Decimal;
use std::path::PathBuf;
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

fn mk_frame(now_ms: u64, primary: NormalizedLegBook, hedge: NormalizedLegBook) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary,
        hedge,
        reference_oracle_px: None,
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

fn base_replay_cfg(clip_usd: f64, min_size: &str, min_notional: f64) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd,
            max_notional_usd: clip_usd * 2.0,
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
            eval_end_ms: 2_000,
            drain_end_ms: 2_500,
        },
        initial_capital_usd: 500.0,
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
            drain_flatten_positions: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

fn two_sym_manifest(gross_cap: f64, max_share: f64) -> PortfolioReplayManifest {
    PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(gross_cap),
        shared_hedge_budget: None,
        quota_priority: None,
        synthetic_rate_limit_bursts: Vec::new(),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: max_share,
        }),
        evaluator_sha256: None,
        min_m_cum_trials: None,
        allow_remaining_headroom_downsizing: false,
        venue_risk_caps: None,
        funding_carry_ranking: Default::default(),
        flat_ranking_mode: None,
        cap_rotation: Default::default(),
        risk_cap_plan: None,
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "DEEP_A".into(),
                venue_pair: "entropy_x_lighter".into(),
                config_path: PathBuf::from("a.json"),
                tape_path: PathBuf::from("a.ndjson"),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.20),
                off_hours_imr_multiplier: None,
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "GHOST_B".into(),
                venue_pair: "entropy_x_lighter".into(),
                config_path: PathBuf::from("b.json"),
                tape_path: PathBuf::from("b.ndjson"),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.20),
                off_hours_imr_multiplier: None,
                ..Default::default()
            },
        ],
    }
}

#[test]
fn replay_dust_l1_stub_and_corrupt_l2_sibling_never_starve_deep_candidate_in_both_kernels() {
    // Tight portfolio gross cap ($120 => $60 one-side => $12 margin @ 0.20 IMR): only ONE $50 clip fits!
    // GHOST_B advertises +50bp on L1 dust (0.01 < min_order_size 0.25) with gapped L2 at 101.00.
    // DEEP_A has genuine deep 50.0 qty at +15bp. Both same-kernel and legacy MUST let DEEP_A fill!
    let cfg_a = base_replay_cfg(50.0, "0.25", 15.0);
    let cfg_b = base_replay_cfg(50.0, "0.25", 15.0);
    let manifest = two_sym_manifest(120.0, 1.0);

    let frames_a = vec![
        mk_frame(
            1_000,
            l2_book(1_000, &[("99.98", "50")], &[("100.00", "50")]),
            l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]),
        ),
        mk_frame(
            1_050,
            l2_book(1_050, &[("99.98", "50")], &[("100.00", "50")]),
            l2_book(1_050, &[("100.15", "50")], &[("100.17", "50")]),
        ),
    ];
    let frames_b_dust = vec![mk_frame(
        1_000,
        l2_book(
            1_000,
            &[("99.45", "50")],
            &[("99.50", "0.01"), ("101.00", "50")],
        ),
        l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]),
    )];

    let sk = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b_dust.clone()],
    )
    .unwrap();
    let lg = run_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b_dust],
    )
    .unwrap();
    assert_eq!(sk.symbols[0].report.entries_filled, 1);
    assert_eq!(lg.symbols[0].report.entries_filled, 1);
    assert_eq!(sk.track02_allocator_blocked_entries, 0);
    assert_eq!(lg.track02_allocator_blocked_entries, 0);

    // Corrupt unsorted L2 asks (level 2 cheaper than best ask) on GHOST_B must also be rejected
    // by the portfolio allocator competitor scorer (warmup at t=1_000, DEEP_A enters at t=1_050)!
    let mut cfg_a_c = cfg_a.clone();
    let mut cfg_b_c = cfg_b.clone();
    cfg_a_c.window.eval_start_ms = 1_020;
    cfg_b_c.window.eval_start_ms = 1_020;
    let frames_b_corrupt = vec![mk_frame(
        1_000,
        l2_book(
            1_000,
            &[("99.45", "50")],
            &[("99.50", "50"), ("99.40", "50")],
        ),
        l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]),
    )];
    assert!(
        score_visible_replay_competitor(
            &cfg_b_c,
            1_050,
            &frames_b_corrupt[0].primary,
            &frames_b_corrupt[0].hedge,
            0.0,
            Some(60.0),
        )
        .is_none(),
        "corrupt unsorted L2 competitor must be rejected fail-closed"
    );
    let sk_c = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[cfg_a_c.clone(), cfg_b_c.clone()],
        vec![frames_a.clone(), frames_b_corrupt.clone()],
    )
    .unwrap();
    let lg_c = run_portfolio_basis_replay(
        &manifest,
        &[cfg_a_c, cfg_b_c],
        vec![frames_a, frames_b_corrupt],
    )
    .unwrap();
    assert_eq!(sk_c.symbols[0].report.entries_filled, 1);
    assert_eq!(lg_c.symbols[0].report.entries_filled, 1);
}

#[test]
fn replay_over_headroom_and_over_share_sibling_never_starve_smaller_fitting_candidate() {
    // Portfolio gross cap = $110 => $55 one-side headroom.
    // DEEP_A has clip=$40 (+15bp, fits $55 headroom); GHOST_B has clip=$80 (+45bp, exceeds $55!).
    // Both kernels MUST reject un-executable GHOST_B and fill DEEP_A!
    let cfg_a = base_replay_cfg(40.0, "0.01", 10.0);
    let cfg_b = base_replay_cfg(80.0, "0.01", 10.0);
    let manifest = two_sym_manifest(110.0, 1.0);
    let frames_a = vec![
        mk_frame(
            1_000,
            l2_book(1_000, &[("99.98", "50")], &[("100.00", "50")]),
            l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]),
        ),
        mk_frame(
            1_050,
            l2_book(1_050, &[("99.98", "50")], &[("100.00", "50")]),
            l2_book(1_050, &[("100.15", "50")], &[("100.17", "50")]),
        ),
    ];
    let frames_b = vec![mk_frame(
        1_000,
        l2_book(1_000, &[("99.53", "50")], &[("99.55", "50")]),
        l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]),
    )];
    let sk = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b.clone()],
    )
    .unwrap();
    let lg = run_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b.clone()],
    )
    .unwrap();
    assert_eq!(sk.symbols[0].report.entries_filled, 1);
    assert_eq!(lg.symbols[0].report.entries_filled, 1);

    // Now gross cap = $200 ($100 one-side), max_single_symbol_quota_share = 0.50 ($50 max/symbol):
    // GHOST_B ($80 clip > $50 share) cannot run atomically; DEEP_A ($40 <= $50) MUST still fill!
    let manifest_share = two_sym_manifest(200.0, 0.50);
    let sk2 = run_same_kernel_portfolio_basis_replay(
        &manifest_share,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b.clone()],
    )
    .unwrap();
    let lg2 =
        run_portfolio_basis_replay(&manifest_share, &[cfg_a, cfg_b], vec![frames_a, frames_b])
            .unwrap();
    assert_eq!(sk2.symbols[0].report.entries_filled, 1);
    assert_eq!(lg2.symbols[0].report.entries_filled, 1);
}

#[test]
fn replay_scorer_enforces_session_bands_toxicity_l2_clip_sym_cap_and_sided_fx() {
    let ts = 1_000_u64;
    let p_book = l2_book(ts, &[("99.80", "50")], &[("99.82", "50")]);
    let h_book = l2_book(ts, &[("100.00", "50")], &[("100.02", "50")]);

    // 1. Baseline healthy book clears +18bp gross - 2bp fee = +16bp net.
    let mut cfg = base_replay_cfg(50.0, "0.01", 10.0);
    let base =
        score_visible_replay_competitor(&cfg, ts, &p_book, &h_book, 0.0, Some(100.0)).unwrap();
    assert!(base.net_edge_bp > 15.0 && base.executable_notional_usd <= 51.0);

    // 2. Exhausted per-symbol reserved gross ($200 gross = $100 one-side == max_notional $100) => None.
    assert!(
        score_visible_replay_competitor(&cfg, ts, &p_book, &h_book, 200.0, Some(100.0)).is_none()
    );

    // 3. Session band off-hours higher entry_bp (25bp > 16bp net) => None.
    cfg.tape_session_regime = SessionRegime::OffHours;
    cfg.core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            slippage_bps: 15.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 25.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            slippage_bps: 15.0,
            persist_ms: None,
        },
    });
    assert!(
        score_visible_replay_competitor(&cfg, ts, &p_book, &h_book, 0.0, Some(100.0)).is_none()
    );
    cfg.core.session_bands = None;

    // 4. Toxicity guard wide combined spread (4bp > 2bp limit) => None.
    cfg.core.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        max_entry_combined_spread_bps: 2.0,
        ..Default::default()
    };
    assert!(
        score_visible_replay_competitor(&cfg, ts, &p_book, &h_book, 0.0, Some(100.0)).is_none()
    );
    cfg.core.toxicity_guard.enabled = false;

    // 5. L2 depth clip on thin depth (0.10 * 25% = 0.025 < min_order_notional $10) => None.
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        l2_depth_clip: Some(L2DepthClipConfig {
            max_slippage_bps: 5.0,
            depth_utilization_fraction: 0.25,
            hard_max_clip_usd: 5_000.0,
        }),
        ..Default::default()
    });
    let thin_p = l2_book(ts, &[("99.80", "0.10")], &[("99.82", "0.10")]);
    let thin_h = l2_book(ts, &[("100.00", "0.10")], &[("100.02", "0.10")]);
    assert!(
        score_visible_replay_competitor(&cfg, ts, &thin_p, &thin_h, 0.0, Some(100.0)).is_none()
    );
    cfg.track02_extensions = None;

    // 6. Sided cross-stablecoin FxScaleTriple: raw 0bp books become +18bp net when buy_primary=0.9980,
    //    while adverse buy_primary=1.0020 kills the +18bp raw book cleanly.
    let parity_p = l2_book(ts, &[("99.99", "50")], &[("100.00", "50")]);
    let parity_h = l2_book(ts, &[("100.00", "50")], &[("100.01", "50")]);
    assert!(
        score_visible_replay_competitor_with_fx(
            &cfg,
            ts,
            &parity_p,
            &parity_h,
            0.0,
            Some(100.0),
            Some(FxScaleTriple::PARITY),
        )
        .is_none()
    );
    let fav_fx = FxScaleTriple {
        buy_primary: dec("0.9980"),
        sell_primary: dec("0.9978"),
        mid: dec("0.9979"),
    };
    let scored_fx = score_visible_replay_competitor_with_fx(
        &cfg,
        ts,
        &parity_p,
        &parity_h,
        0.0,
        Some(100.0),
        Some(fav_fx),
    )
    .unwrap();
    assert!(scored_fx.net_edge_bp > 15.0);
    let adv_fx = FxScaleTriple {
        buy_primary: dec("1.0025"),
        sell_primary: dec("1.0020"),
        mid: dec("1.00225"),
    };
    assert!(
        score_visible_replay_competitor_with_fx(
            &cfg,
            ts,
            &p_book,
            &h_book,
            0.0,
            Some(100.0),
            Some(adv_fx),
        )
        .is_none()
    );
}

fn deep_frame(ts: u64, pb: &str, pa: &str, hb: &str, ha: &str) -> BasisReplayFrame {
    mk_frame(
        ts,
        l2_book(ts, &[(pb, "50")], &[(pa, "50")]),
        l2_book(ts, &[(hb, "50")], &[(ha, "50")]),
    )
}

fn run_both_kernels(
    manifest: &PortfolioReplayManifest,
    cfgs: &[BasisReplayConfig],
    frames: Vec<Vec<BasisReplayFrame>>,
) -> (
    crate::strategy::basis_replay::PortfolioBasisReplayReport,
    crate::strategy::basis_replay::PortfolioBasisReplayReport,
) {
    let sk = run_same_kernel_portfolio_basis_replay(manifest, cfgs, frames.clone()).unwrap();
    let lg = run_portfolio_basis_replay(manifest, cfgs, frames).unwrap();
    (sk, lg)
}

#[test]
fn m15_r2_active_candidate_uses_session_bands_and_l2_vwap_in_both_kernels() {
    // 1a. session_bands inversion guard: core.entry_bp = 5.0, non_rth.entry_bp = 12.0, rt_fee = 2.0.
    // During OffHours, A (+15.0bp gross => +13.0bp net) MUST beat B (+14.2bp gross => +12.2bp net).
    let bands = BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            slippage_bps: 15.0,
            persist_ms: None,
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 12.0,
            exit_bp: 0.0,
            max_entry_bp: 100.0,
            slippage_bps: 15.0,
            persist_ms: None,
        },
    };
    let mut cfg_a = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_a.core.entry_bp = 5.0;
    cfg_a.core.session_bands = Some(bands);
    cfg_a.tape_session_regime = SessionRegime::OffHours;
    cfg_a.window.eval_start_ms = 1_020;
    let cfg_b = cfg_a.clone();
    let manifest = two_sym_manifest(120.0, 1.0);
    let (sk, lg) = run_both_kernels(
        &manifest,
        &[cfg_a, cfg_b],
        vec![
            vec![
                deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
                deep_frame(1_050, "99.98", "100.00", "100.15", "100.17"),
            ],
            vec![deep_frame(1_000, "99.98", "100.00", "100.142", "100.162")],
        ],
    );
    assert_eq!(sk.symbols[0].report.entries_filled, 1);
    assert_eq!(lg.symbols[0].report.entries_filled, 1);
    assert_eq!(sk.track02_allocator_blocked_entries, 0);
    assert_eq!(lg.track02_allocator_blocked_entries, 0);

    // 1b. Phantom boost guard: active_band.entry_bp = 4.0 < core.entry_bp = 12.0, min_net_edge = 6.0.
    // A has +7.0bp gross (+5.0bp net < 6.0bp min_net_edge) and MUST be blocked (no +8bp phantom boost).
    let mut cfg_low = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_low.core.entry_bp = 12.0;
    cfg_low.tape_session_regime = SessionRegime::OffHours;
    cfg_low.core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: bands.us_rth,
        non_rth: BasisSessionBandParams {
            entry_bp: 4.0,
            ..bands.non_rth
        },
    });
    let mut manifest_min = two_sym_manifest(120.0, 1.0);
    manifest_min
        .track02_allocator
        .as_mut()
        .unwrap()
        .min_net_edge_bps = 6.0;
    let (sk_low, lg_low) = run_both_kernels(
        &manifest_min,
        &[cfg_low.clone(), cfg_low],
        vec![
            vec![deep_frame(1_050, "99.98", "100.00", "100.07", "100.09")],
            vec![deep_frame(1_000, "99.98", "100.00", "100.00", "100.02")],
        ],
    );
    assert_eq!(sk_low.symbols[0].report.entries_filled, 0);
    assert_eq!(lg_low.symbols[0].report.entries_filled, 0);
    assert!(sk_low.track02_allocator_blocked_entries >= 1);
    assert!(lg_low.track02_allocator_blocked_entries >= 1);

    // 1c. Active candidate L1 dust tip (+40bp on 0.02, +10bp on 0.48 => +11.2bp VWAP gross / +9.2bp net)
    // MUST lose to deep sibling B (+16bp gross / +14bp net) in BOTH kernels!
    let mut cfg_tip_a = base_replay_cfg(50.0, "0.01", 10.0);
    let mut cfg_tip_b = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_tip_a.window.eval_start_ms = 1_020;
    cfg_tip_b.window.eval_start_ms = 1_020;
    cfg_tip_a.core.slippage_bps = 45.0;
    let (sk_tip, lg_tip) = run_both_kernels(
        &manifest,
        &[cfg_tip_a, cfg_tip_b],
        vec![
            vec![
                deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
                mk_frame(
                    1_050,
                    l2_book(
                        1_050,
                        &[("99.58", "50")],
                        &[("99.60", "0.02"), ("99.90", "50")],
                    ),
                    l2_book(1_050, &[("100.00", "50")], &[("100.02", "50")]),
                ),
            ],
            vec![deep_frame(1_000, "99.82", "99.84", "100.00", "100.02")],
        ],
    );
    assert_eq!(sk_tip.symbols[0].report.entries_filled, 0);
    assert_eq!(lg_tip.symbols[0].report.entries_filled, 0);
    assert!(sk_tip.track02_allocator_blocked_entries >= 1);
    assert!(lg_tip.track02_allocator_blocked_entries >= 1);
}

#[test]
fn m15_r2_exiting_warmup_and_cooldown_siblings_never_starve_flat_candidate_in_both_kernels() {
    // 2a. Exiting opposite-inventory sibling: B enters long primary ($100 gross) at t=1_050;
    // B's delayed book becomes exit-favorable (p_bid=100.25, h_ask=100.00) at t=1_105 while B still
    // holds long primary. Flat A (+15bp) arriving at t=1_105 MUST NOT be starved by B's exit book!
    let cfg_a = base_replay_cfg(50.0, "0.01", 10.0);
    let mut cfg_b = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_b.execution_latency.primary_feed_delay_ms = 50;
    cfg_b.execution_latency.hedge_feed_delay_ms = 50;
    let (sk_exit, lg_exit) = run_both_kernels(
        &two_sym_manifest(220.0, 1.0),
        &[cfg_a.clone(), cfg_b],
        vec![
            vec![
                deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
                deep_frame(1_105, "99.98", "100.00", "100.15", "100.17"),
            ],
            vec![
                deep_frame(1_000, "99.78", "99.80", "100.00", "100.02"),
                deep_frame(1_050, "99.78", "99.80", "100.00", "100.02"),
                deep_frame(1_055, "100.25", "100.27", "99.98", "100.00"),
            ],
        ],
    );
    assert_eq!(sk_exit.symbols[1].report.entries_filled, 1);
    assert_eq!(lg_exit.symbols[1].report.entries_filled, 1);
    assert_eq!(sk_exit.symbols[0].report.entries_filled, 1);
    assert_eq!(lg_exit.symbols[0].report.entries_filled, 1);
    assert_eq!(sk_exit.track02_allocator_blocked_entries, 0);
    assert_eq!(lg_exit.track02_allocator_blocked_entries, 0);

    // 2b. Warmup sibling (eval_start_ms = 2_000) with +30bp book MUST NOT block flat A at t=1_050.
    let mut cfg_b_warm = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_b_warm.window.eval_start_ms = 2_000;
    cfg_b_warm.window.eval_end_ms = 2_200;
    let manifest_tight = two_sym_manifest(120.0, 1.0);
    let frames_warm = vec![
        vec![
            deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
            deep_frame(1_050, "99.98", "100.00", "100.15", "100.17"),
        ],
        vec![deep_frame(1_000, "99.68", "99.70", "100.00", "100.02")],
    ];
    let (sk_warm, lg_warm) = run_both_kernels(
        &manifest_tight,
        &[cfg_a.clone(), cfg_b_warm],
        frames_warm.clone(),
    );
    assert_eq!(sk_warm.symbols[0].report.entries_filled, 1);
    assert_eq!(lg_warm.symbols[0].report.entries_filled, 1);

    // 2c. Rate-limit cooldown sibling at t=1_050 MUST NOT block flat A; and laddering state
    // enforces allowed_dirs, ladder_add_penalty_bp, and max_hold_ms exit preemption.
    let mut cfg_b_rl = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_b_rl.window.eval_start_ms = 1_020;
    cfg_b_rl.execution_latency.synthetic_rate_limit_bursts.push(
        crate::strategy::basis_replay::SyntheticRateLimitBurst {
            leg: PairedLeg::Primary,
            trigger_at_ms: 1_050,
            retry_after_ms: Some(5_000),
        },
    );
    let (sk_rl, lg_rl) = run_both_kernels(&manifest_tight, &[cfg_a, cfg_b_rl], frames_warm);
    assert_eq!(sk_rl.symbols[0].report.entries_filled, 1);
    assert_eq!(lg_rl.symbols[0].report.entries_filled, 1);

    let mut cfg_lad = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_lad.core.ladder_floor_frac = 0.25;
    cfg_lad.core.ladder_scale_bps = 12.0;
    let p_same = l2_book(1_050, &[("99.78", "50")], &[("99.80", "50")]);
    let h_same = l2_book(1_050, &[("100.00", "50")], &[("100.02", "50")]);
    let flat_sc = score_visible_replay_competitor_with_state(
        &cfg_lad,
        1_050,
        &p_same,
        &h_same,
        0.0,
        Some(100.0),
        ReplayCompetitorState::flat(&cfg_lad, 1_050),
        None,
        None,
        Default::default(),
        false,
        false,
    )
    .unwrap();
    let long_state = ReplayCompetitorState {
        inv_primary: dec("0.50"),
        entry_open_ms: Some(1_000),
        ..ReplayCompetitorState::flat(&cfg_lad, 1_050)
    };
    let lad_sc = score_visible_replay_competitor_with_state(
        &cfg_lad,
        1_050,
        &p_same,
        &h_same,
        100.0,
        Some(100.0),
        long_state,
        None,
        None,
        Default::default(),
        false,
        false,
    )
    .unwrap();
    assert!(lad_sc.net_edge_bp + 3.0 < flat_sc.net_edge_bp);
    assert!(
        score_visible_replay_competitor_with_state(
            &cfg_lad,
            1_000 + cfg_lad.core.max_hold_ms,
            &p_same,
            &h_same,
            100.0,
            Some(100.0),
            long_state,
            None,
            None,
            Default::default(),
            false,
            false,
        )
        .is_none()
    );
}

#[test]
fn m15_r2_competitor_cap_qty_uses_protective_limit_bound_matching_basis_core() {
    // Exact Carbon R1 P1-3 boundary counterexample:
    // clip=$50, max_order=$50, step=0.01, slippage=25bp, p_ask=99.80, h_bid=100.00, gross_cap=$100 ($50 one-side).
    // p_lim = 99.80 * 1.0025 = 100.0495 => floor(50 / 100.0495, 0.01) = 0.49 => $49.024255 <= $50.0!
    let mut cfg_b = base_replay_cfg(50.0, "0.01", 10.0);
    cfg_b.core.slippage_bps = 25.0;
    cfg_b.window.eval_start_ms = 1_020;
    let mut cfg_a = cfg_b.clone();
    cfg_a.core.clip_usd = 40.0;
    cfg_a.core.max_order_usd = 40.0;

    let p_b = l2_book(1_000, &[("99.78", "50")], &[("99.80", "50")]);
    let h_b = l2_book(1_000, &[("100.00", "50")], &[("100.02", "50")]);
    let sc = score_visible_replay_competitor(&cfg_b, 1_050, &p_b, &h_b, 0.0, Some(50.0)).expect(
        "protective-limit bound must size 0.49 ($49.024 <= $50.0) instead of disqualifying 0.50",
    );
    assert!(sc.executable_notional_usd <= 50.0 && sc.executable_notional_usd > 48.5);
    assert!(sc.net_edge_bp > 17.5);

    // End-to-end both kernels under $100 gross cap: +18bp sibling B MUST block inferior +8bp peer A!
    let (sk, lg) = run_both_kernels(
        &two_sym_manifest(100.0, 1.0),
        &[cfg_a, cfg_b],
        vec![
            vec![
                deep_frame(1_000, "99.98", "100.00", "100.00", "100.02"),
                deep_frame(1_050, "99.98", "100.00", "100.10", "100.12"),
            ],
            vec![mk_frame(1_000, p_b, h_b)],
        ],
    );
    assert_eq!(sk.symbols[0].report.entries_filled, 0);
    assert_eq!(lg.symbols[0].report.entries_filled, 0);
    assert!(sk.track02_allocator_blocked_entries >= 1);
    assert!(lg.track02_allocator_blocked_entries >= 1);
}
