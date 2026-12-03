use super::*;
use crate::strategy::basis_core::{BasisSessionBandParams, BasisSessionBandsConfig};
use crate::strategy::track02_allocator::EdgePerQuotaConfig;

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn mk_book(ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ms, ms, dec(bid), dec("50"), dec(ask), dec("50")).unwrap()
}

fn mk_frame(now_ms: u64, p_bid: &str, p_ask: &str, h_bid: &str, h_ask: &str) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: mk_book(now_ms, p_bid, p_ask),
        hedge: mk_book(now_ms, h_bid, h_ask),
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
    }
}

fn base_same_kernel_cfg(start_ms: u64, end_ms: u64) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 60.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 500.0,
            max_order_usd: 100.0,
            max_total_notional_usd: 500.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 600_000,
            max_primary_book_age_ms: 1_000,
            max_hedge_book_age_ms: 1_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 100.0,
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
        constraints: BasisLegConstraints::default(),
        window: ReplayWindowSpec {
            warmup_start_ms: start_ms,
            eval_start_ms: start_ms,
            eval_end_ms: end_ms,
            drain_end_ms: end_ms,
        },
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 0.0,
        hedge_taker_fee_bps: 0.0,
        tape_session_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
    }
}

#[test]
fn same_kernel_preserves_five_dollar_max_order_cap_without_inflating_to_ten() {
    let mut cfg = base_same_kernel_cfg(1_000, 2_000);
    cfg.core.clip_usd = 5.0;
    cfg.core.max_order_usd = 5.0;
    cfg.constraints.primary_step_size = dec("0.001");
    cfg.constraints.primary_min_order_size = dec("0.001");
    cfg.constraints.hedge_step_size = dec("0.001");
    cfg.constraints.hedge_min_order_size = dec("0.001");
    cfg.constraints.primary_min_order_notional_usd = 4.0;
    cfg.constraints.hedge_min_order_notional_usd = 4.0;

    let frames = vec![mk_frame(1_000, "99.99", "100.00", "100.20", "100.21")];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(rep.entries_filled, 1);
    assert!(
        rep.peak_gross_notional_usd <= 10.5 && rep.peak_gross_notional_usd >= 9.0,
        "paired ~$4.90 per leg (~$9.80 gross) must NOT inflate to ~$19.80 ($10/leg), got {}",
        rep.peak_gross_notional_usd
    );
}

#[test]
fn same_kernel_preserves_fixed_usrth_and_session_band_persist_ms() {
    let mut cfg = base_same_kernel_cfg(1_000, 3_000);
    cfg.use_dynamic_session_regime = false;
    cfg.tape_session_regime = SessionRegime::UsRth;
    cfg.core.persist_ms = 0;
    cfg.core.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            slippage_bps: 8.0,
            persist_ms: Some(100),
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 30.0,
            exit_bp: 0.0,
            max_entry_bp: 45.0,
            slippage_bps: 8.0,
            persist_ms: Some(500),
        },
    });
    // Spread is ~10 bps: blocked by non_rth (30 bp) at epoch=1_000 unless fixed UsRth (5 bp) + persist_ms=100 is honored!
    let frames = vec![
        mk_frame(1_000, "99.99", "100.00", "100.10", "100.11"),
        mk_frame(1_100, "99.99", "100.00", "100.10", "100.11"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(
        rep.entries_filled, 1,
        "UsRth 5bp + persist 100ms should enter at t=1100"
    );
}

#[test]
fn same_kernel_leg1_terminal_feeds_delayed_hedge_book_into_leg2_repricing() {
    let mut cfg = base_same_kernel_cfg(1_000, 1_100);
    cfg.execution_latency.primary_feed_delay_ms = 0;
    cfg.execution_latency.hedge_feed_delay_ms = 50;
    cfg.execution_latency.primary_order_delay_ms = 20;
    cfg.execution_latency.hedge_order_delay_ms = 0;
    cfg.core.slippage_bps = 5.0;

    // t=1000: both visible and delayed hedge bid = 100.20 -> Leg1 buys at 100.00 (`exec=1020`).
    // t=1020: raw hedge jumps to 101.00, while 50ms-delayed hedge is STILL 100.20 (from t=970/1000)!
    // If leg1_terminal leaks raw hedge 101.00, leg2 limit = 101*(1-5bp) -> fills at 101.00!
    // If leg1_terminal feeds delayed hedge 100.20, leg2 limit = 100.20*(1-5bp)=100.1499 and FAILS against raw 100.00/101.00 when raw bid drops to 99.50!
    let frames = vec![
        mk_frame(1_000, "99.99", "100.00", "100.20", "100.21"),
        mk_frame(1_020, "99.99", "100.00", "99.80", "99.81"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    // Leg2 sell limit from delayed 100.20 is ~100.15 > raw bid 99.80 -> MUST miss delayed book, NOT chase down to 99.80!
    assert_eq!(
        rep.entries_filled, 0,
        "Leg2 must reprice from 50ms-delayed 100.20 (miss 99.80), not raw un-delayed 99.80"
    );
}

#[test]
fn portfolio_allocator_ranks_competitors_using_delayed_books_in_both_kernels() {
    let mut cfg_a = base_same_kernel_cfg(1_000, 1_100);
    cfg_a.core.clip_usd = 50.0;
    cfg_a.core.max_notional_usd = 50.0;
    cfg_a.core.max_order_usd = 50.0;
    cfg_a.core.max_total_notional_usd = 50.0;
    cfg_a.initial_capital_usd = 250.0;

    let mut cfg_b = cfg_a.clone();
    cfg_b.execution_latency.hedge_feed_delay_ms = 50;

    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(250.0),
        shared_hedge_budget: None,
        quota_priority: None,
        synthetic_rate_limit_bursts: Vec::new(),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 0.45,
        }),
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYM_A".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from("a.json"),
                tape_path: PathBuf::from("a.ndjson"),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.20),
            },
            PortfolioSymbolSpec {
                symbol: "SYM_B".to_owned(),
                venue_pair: "entropy_x_lighter".to_owned(),
                config_path: PathBuf::from("b.json"),
                tape_path: PathBuf::from("b.ndjson"),
                max_notional_usd_override: None,
                clip_usd_override: None,
                base_imr_fraction: Some(0.20),
            },
        ],
    };

    // SYM_B sees +8bp delayed at t=1000, raw jumps to +50bp at t=1010 (visible at t=1060).
    // At t=1020 SYM_A arrives with +15bp: SYM_A > delayed SYM_B (+8bp), so allocator MUST allow SYM_A!
    let frames_a = vec![
        mk_frame(1_000, "99.99", "100.00", "100.01", "100.02"),
        mk_frame(1_020, "99.99", "100.00", "100.15", "100.16"),
    ];
    let frames_b = vec![
        mk_frame(1_000, "99.99", "100.00", "100.08", "100.09"),
        mk_frame(1_010, "99.99", "100.00", "100.50", "100.51"),
    ];

    let rep_sk = run_same_kernel_portfolio_basis_replay(
        &manifest,
        &[cfg_a.clone(), cfg_b.clone()],
        vec![frames_a.clone(), frames_b.clone()],
    )
    .unwrap();
    let rep_lg =
        run_portfolio_basis_replay(&manifest, &[cfg_a, cfg_b], vec![frames_a, frames_b]).unwrap();
    assert_eq!(rep_sk.symbols[0].report.entries_filled, 1);
    assert_eq!(rep_lg.symbols[0].report.entries_filled, 1);
}

#[test]
fn same_kernel_records_200ms_cancel_in_flight_toxic_fill_and_preserves_budget_windows() {
    let mut cfg = base_same_kernel_cfg(1_000, 1_500);
    cfg.execution_latency.primary_order_delay_ms = 20;
    cfg.execution_latency.cancel_delay_ms = 200;
    // t=1000: Leg1 Buy limit=~100.08 submitted (`exec=1020`), misses ask=100.20 at t=1020 -> cancel sent (`ack=1220`).
    // t=1100 (< 1220): ask drops to 99.90, trading through pending cancel -> toxic fill recorded!
    let frames = vec![
        mk_frame(1_000, "99.99", "100.00", "100.20", "100.21"),
        mk_frame(1_020, "100.19", "100.20", "100.35", "100.36"),
        mk_frame(1_100, "99.89", "99.90", "100.20", "100.21"),
        mk_frame(1_300, "99.89", "99.90", "100.20", "100.21"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert!(
        rep.cancel_in_flight_toxic_fills >= 1,
        "200ms pending cancel must catch cross-through fill at t=1100"
    );

    // Explicit empty hedge_order_budget allows >40 creates in <60s without hidden LighterStandard 40/min limit;
    // explicit 500ms budget window recovers at +550ms instead of 60s.
    let mut unlim_cfg = base_same_kernel_cfg(1_000, 5_600);
    let mut unlim_frames = Vec::new();
    for i in 0..45u64 {
        let t_en = 1_000 + i * 100;
        let t_ex = t_en + 50;
        unlim_frames.push(mk_frame(t_en, "99.99", "100.00", "100.20", "100.21"));
        unlim_frames.push(mk_frame(t_ex, "100.20", "100.21", "99.99", "100.00"));
    }
    let rep_unlim = run_same_kernel_basis_replay(&unlim_cfg, &unlim_frames).unwrap();
    assert!(
        rep_unlim.entries_filled > 40,
        "empty hedge_order_budget must not apply hidden 40/60s cap (filled={})",
        rep_unlim.entries_filled
    );

    unlim_cfg.execution_latency.hedge_order_budget = Some(ReplayLegBudgetConfig::LighterStandard(
        LighterStandardLegBudgetConfig {
            window_ms: 500,
            max_creates_per_window: 1,
            max_cancels_per_window: 1,
            max_rest_per_window: 1,
            entry_soft_cap_pct: 100,
            cooldown_ms_on_rate_limit: 500,
            max_consecutive_rate_limits_before_halt: 3,
        },
    ));
    unlim_cfg.execution_latency.sequential_first_leg = PairedLeg::Hedge;
    let short_frames = vec![
        mk_frame(1_000, "99.99", "100.00", "100.20", "100.21"), // enters #1
        mk_frame(1_100, "100.20", "100.21", "99.99", "100.00"), // exits #1
        mk_frame(1_200, "99.99", "100.00", "100.20", "100.21"), // blocked in 500ms window
        mk_frame(1_600, "99.99", "100.00", "100.20", "100.21"), // recovers after 500ms!
    ];
    let rep_short = run_same_kernel_basis_replay(&unlim_cfg, &short_frames).unwrap();
    assert_eq!(
        rep_short.entries_filled, 2,
        "500ms budget window must recover at t=1600"
    );
}
