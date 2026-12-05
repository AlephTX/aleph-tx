use super::*;
use crate::strategy::basis_core::{BasisSessionBandParams, BasisSessionBandsConfig};
use crate::strategy::track02_allocator::EdgePerQuotaConfig;
#[path = "basis_replay_decision_clock_tests.rs"]
mod decision_clock_tests;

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
        leg_settlements: Default::default(),
    }
}

pub(super) fn base_same_kernel_cfg(start_ms: u64, end_ms: u64) -> BasisReplayConfig {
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
        primary_maker_fee_bps: None,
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
        evaluator_sha256: None,
        min_m_cum_trials: None,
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
fn same_kernel_ioc_single_shot_does_not_rematch_while_alo_keeps_cancel_in_flight_toxic_fill() {
    // 1. IOC Leg1 misses at exec=1020 and is immediately canceled — later price improvement MUST NOT fill!
    let mut cfg = base_same_kernel_cfg(1_000, 1_500);
    cfg.execution_latency.primary_order_delay_ms = 20;
    cfg.execution_latency.cancel_delay_ms = 200;
    let frames = vec![
        mk_frame(1_000, "99.99", "100.00", "100.20", "100.21"),
        mk_frame(1_020, "100.19", "100.20", "100.35", "100.36"),
        mk_frame(1_100, "99.89", "99.90", "100.20", "100.21"),
        mk_frame(1_300, "99.89", "99.90", "100.20", "100.21"),
    ];
    let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(rep.entries_filled, 0, "IOC miss must cancel immediately");
    assert_eq!(rep.cancel_in_flight_toxic_fills, 0);
    assert_eq!(rep.terminal_inv_primary, 0.0);

    // Same single-shot IOC invariant must hold under portfolio replay!
    let mut port_cfg = cfg.clone();
    port_cfg.initial_capital_usd = 250.0;
    port_cfg.core.clip_usd = 50.0;
    port_cfg.core.max_order_usd = 50.0;
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(250.0),
        shared_hedge_budget: None,
        quota_priority: None,
        synthetic_rate_limit_bursts: Vec::new(),
        track02_allocator: None,
        evaluator_sha256: None,
        min_m_cum_trials: None,
        entries: vec![PortfolioSymbolSpec {
            symbol: "SYM_IOC".to_owned(),
            venue_pair: "entropy_x_lighter".to_owned(),
            config_path: PathBuf::from("ioc.json"),
            tape_path: PathBuf::from("ioc.ndjson"),
            max_notional_usd_override: None,
            clip_usd_override: None,
            base_imr_fraction: None,
        }],
    };
    let port_rep =
        run_same_kernel_portfolio_basis_replay(&manifest, &[port_cfg], vec![frames.clone()])
            .unwrap();
    assert_eq!(port_rep.symbols[0].report.entries_filled, 0);
    assert_eq!(port_rep.symbols[0].report.cancel_in_flight_toxic_fills, 0);

    // 2. Resting ALO with cancel_delay_ms=200 CAN take a cancel-in-flight toxic fill before cancel ack.
    let mut sess = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
    sess.step_frame_with_gate(&frames[0], None).unwrap();
    let _ = sess
        .submit_and_dispatch(
            SameKernelSubmitReq {
                kind: SameKernelOrderKind::EmergencyReduce { reduce_only: false },
                leg: crate::strategy::sequential_basis::SequentialLeg::Entropy,
                client_id: "alo-test-1".to_owned(),
                is_buy: true,
                qty: dec("0.5"),
                limit_price: dec("100.05"),
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
            },
            &frames[0],
        )
        .unwrap();
    for frame in &frames[1..] {
        sess.step_frame_with_gate(frame, None).unwrap();
    }
    let alo_rep = sess.finalize_with_portfolio_stats().unwrap().0;
    assert!(
        alo_rep.cancel_in_flight_toxic_fills >= 1,
        "resting ALO must catch cross-through fill while cancel is in flight"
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

#[test]
fn track02_async_8h_vs_1h_funding_computes_paired_daily_carry_without_false_flatten() {
    use crate::strategy::basis_core::FundingSettlementConfig;
    use crate::strategy::basis_replay::PerpFrame;
    use crate::strategy::relative_value::{
        Book, FundingForecast, FundingPoint, Level, MarketFrame, Oracle, OracleMode,
    };
    use crate::strategy::track02_allocator::{
        FundingCarryExitConfig, FundingCarryExitDecision, Track02ExtensionsConfig,
        evaluate_track02_carry_exit_from_clock,
    };
    let mk_rv_book = |ms: u64, market: &str, bid: &str, ask: &str| Book {
        market: market.into(),
        timestamp_ms: ms,
        receipt_ms: None,
        tradable: true,
        bids: vec![Level {
            price: dec(bid),
            contracts: dec("20"),
        }],
        asks: vec![Level {
            price: dec(ask),
            contracts: dec("20"),
        }],
        bounds: None,
        available_notional: dec("50000"),
    };
    let mk_pt = |at_ms: u64, rate: &str| FundingPoint {
        at_ms,
        rate: dec(rate),
        uncertainty_bps: dec("0"),
        oracle_price: dec("100"),
    };
    let now = 10_000_000_u64;
    // Primary settles every 8h (+1 bp = +3 bps/day), hedge settles every 1h (+0.4 bp = +9.6 bps/day)
    // Net paired daily carry when long primary = +9.6 - 3.0 = +6.6 bps/day (HOLD!).
    let f_pos = PerpFrame {
        now_ms: now,
        equity_session: None,
        legs: [
            MarketFrame {
                book: mk_rv_book(now, "p", "99.98", "100.00"),
                oracle: Oracle {
                    price: dec("99.99"),
                    timestamp_ms: now,
                    mode: OracleMode::LiveExternal,
                },
                forecast: Some(FundingForecast {
                    observed_at_ms: now,
                    payments: vec![
                        mk_pt(now + 1_000_000, "0.0001"),
                        mk_pt(now + 1_000_000 + 28_800_000, "0.0001"),
                    ],
                }),
                settled: Vec::new(),
                witnessed_settlements: Vec::new(),
            },
            MarketFrame {
                book: mk_rv_book(now, "h", "100.10", "100.12"),
                oracle: Oracle {
                    price: dec("100.11"),
                    timestamp_ms: now,
                    mode: OracleMode::LiveExternal,
                },
                forecast: Some(FundingForecast {
                    observed_at_ms: now,
                    payments: vec![
                        mk_pt(now + 200_000, "0.00004"),
                        mk_pt(now + 200_000 + 3_600_000, "0.00004"),
                    ],
                }),
                settled: Vec::new(),
                witnessed_settlements: Vec::new(),
            },
        ],
        reference: Oracle::MISSING_CAPTURE,
    };
    let mut f_neg = f_pos.clone();
    f_neg.legs[1].forecast.as_mut().unwrap().payments = vec![
        mk_pt(now + 200_000, "-0.00004"),
        mk_pt(now + 200_000 + 3_600_000, "-0.00004"),
    ];
    let b_frames = basis_frames_from_perp_frames(
        &[
            f_pos,
            PerpFrame {
                now_ms: now + 100,
                ..f_neg
            },
        ],
        0,
        Decimal::ONE,
        Decimal::ONE,
        SessionRegime::OffHours,
    )
    .unwrap();
    let ext = Track02ExtensionsConfig {
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 2.0,
            convergence_complete_bps: 0.4,
            adverse_carry_flatten_bps_per_day: -4.0,
            max_hold_hours: 72.0,
            hold_until_convergence_complete: false,
        }),
        ..Track02ExtensionsConfig::default()
    };
    // +6.6 bps/day -> HoldForCarry (NOT false UrgentFlatten!)
    assert_eq!(
        evaluate_track02_carry_exit_from_clock(&ext, b_frames[0].funding_clock, true, 0.2, 60_000),
        Some(FundingCarryExitDecision::HoldForCarry)
    );
    // -12.6 bps/day -> UrgentFlatten
    assert_eq!(
        evaluate_track02_carry_exit_from_clock(&ext, b_frames[1].funding_clock, true, 0.2, 60_000),
        Some(FundingCarryExitDecision::UrgentFlatten)
    );
    // Missing funding context must remain None rather than fabricating 0.0 carry.
    assert_eq!(
        evaluate_track02_carry_exit_from_clock(&ext, None, true, 0.2, 60_000),
        None
    );
    let _ = FundingSettlementConfig::default();
}

#[test]
fn track02_carry_timeout_independence_adverse_preconvergence_exit_and_hybrid_ioc_slice() {
    use crate::strategy::track02_allocator::{
        FundingCarryExitConfig, HybridHedgePlanner, Track02ExtensionsConfig,
    };

    // 1. max_hold_ms=60_000 timeout is NEVER vetoed by positive HoldForCarry;
    //    AND adverse -24 bps/day carry urgently exits even while basis spread has NOT converged!
    let mut cfg = base_same_kernel_cfg(1_000, 70_000);
    cfg.core.max_hold_ms = 60_000;
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 2.0,
            convergence_complete_bps: 0.4,
            adverse_carry_flatten_bps_per_day: -4.0,
            max_hold_hours: 72.0,
            hold_until_convergence_complete: true,
        }),
        funding_periods_per_day: 24.0,
        ..Track02ExtensionsConfig::default()
    });
    let fc_good = Some(FundingClockSample {
        next_settlement_ms: 1_800_000,
        primary_funding_bps_per_period: 0.0,
        hedge_funding_bps_per_period: 0.5, // +12 bps/day
        ..FundingClockSample::default()
    });
    let mut f_en = mk_frame(1_000, "99.98", "100.00", "100.14", "100.16");
    f_en.funding_clock = fc_good;
    let mut f_to = mk_frame(62_000, "99.98", "100.00", "100.14", "100.16"); // basis unconverged!
    f_to.funding_clock = fc_good;
    let rep_to = run_same_kernel_basis_replay(&cfg, &[f_en.clone(), f_to]).unwrap();
    assert_eq!(
        rep_to.exits_filled, 1,
        "carry must not veto core max_hold_ms timeout"
    );

    let mut f_adv = mk_frame(5_000, "99.98", "100.00", "100.14", "100.16"); // basis still unconverged!
    f_adv.funding_clock = Some(FundingClockSample {
        next_settlement_ms: 1_800_000,
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 0.0, // -24 bps/day <= -4.0
        ..FundingClockSample::default()
    });
    let rep_adv = run_same_kernel_basis_replay(&cfg, &[f_en, f_adv]).unwrap();
    assert_eq!(
        rep_adv.exits_filled, 1,
        "adverse carry must exit before basis convergence"
    );
    assert!(rep_adv.track02_carry_urgent_flattens >= 1);

    // 2. HybridHedgePlanner splits urgent IOC slice across spread (50ms immediate fill)
    //    instead of putting full orphan qty at passive touch as IOC and timing out at 0 fills.
    let mut hyb = base_same_kernel_cfg(1_000, 5_000);
    hyb.core.clip_usd = 100.0;
    hyb.core.max_order_usd = 100.0;
    hyb.core.max_notional_usd = 500.0;
    hyb.execution_latency.primary_order_delay_ms = 0;
    hyb.execution_latency.hedge_order_delay_ms = 50;
    hyb.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 0,
        protective_limit_bps: 15.0,
        max_retries: 3,
        retry_interval_ms: 50,
        max_hold_ms: 1_000,
    };
    hyb.track02_extensions = Some(Track02ExtensionsConfig {
        hybrid_hedge: Some(HybridHedgePlanner {
            ioc_escalation_threshold_base: 5.0,
            tight_spread_bps: 3.0,
            min_passive_fraction_when_calm: 0.70,
        }),
        ..Track02ExtensionsConfig::default()
    });
    let rep_hyb = run_same_kernel_basis_replay(
        &hyb,
        &[
            mk_frame(1_000, "99.98", "100.00", "100.20", "100.22"), // Leg1 fills
            mk_frame(1_050, "99.98", "100.00", "100.06", "100.08"), // Leg2 misses slightly, PlaceBoundedHedge triggers!
            mk_frame(1_100, "99.98", "100.00", "100.06", "100.08"), // urgent IOC slice executes cleanly!
            mk_frame(1_200, "99.98", "100.00", "100.06", "100.08"),
        ],
    )
    .unwrap();
    assert!(rep_hyb.track02_hybrid_hedge_plans >= 1);
    assert!(
        rep_hyb.orphan_unwind_fills >= 1,
        "hybrid hedge urgent IOC slice must fill across spread instead of 0-fill timeout: {rep_hyb:?}"
    );
}

#[test]
fn portfolio_manifest_accepts_min_m_cum_trials_and_enforces_cli_floor() {
    let raw = serde_json::json!({
        "portfolio_max_gross_notional_usd": 500.0,
        "min_m_cum_trials": 1094,
        "evaluator_sha256": "ab".repeat(32),
        "entries": [{
            "symbol": "AAPL",
            "venue_pair": "entropy_x_lighter",
            "config_path": "cfg.json",
            "tape_path": "tape.ndjson"
        }]
    });
    let manifest: PortfolioReplayManifest =
        serde_json::from_value(raw).expect("deny_unknown_fields must allow min_m_cum_trials");
    assert_eq!(manifest.min_m_cum_trials, Some(1094));
    manifest
        .validate()
        .expect("positive min_m_cum_trials valid");

    let mut invalid_pin = manifest.clone();
    invalid_pin.evaluator_sha256 = Some("AB".repeat(32));
    assert!(
        invalid_pin
            .validate()
            .unwrap_err()
            .to_string()
            .contains("evaluator_sha256")
    );

    let mut zero_manifest = manifest.clone();
    zero_manifest.min_m_cum_trials = Some(0);
    let err = zero_manifest.validate().unwrap_err().to_string();
    assert!(
        err.contains("min_m_cum_trials must be > 0"),
        "unexpected error: {err}"
    );

    let dir = std::env::temp_dir().join(format!(
        "aleph_manifest_mcum_cli_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp manifest dir");

    let mut cfg = base_same_kernel_cfg(1_000, 10_000);
    cfg.execution_latency.primary_order_delay_ms = 0;
    cfg.execution_latency.hedge_order_delay_ms = 0;
    let tape_line = serde_json::json!({
        "now_ms": 2_000,
        "reference": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": "io:AAPL",
                    "timestamp_ms": 2_000,
                    "tradable": true,
                    "bids": [{ "price": "99.98", "contracts": "5" }],
                    "asks": [{ "price": "100.00", "contracts": "5" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" }
            },
            {
                "book": {
                    "market": "AAPL",
                    "timestamp_ms": 2_000,
                    "tradable": true,
                    "bids": [{ "price": "100.20", "contracts": "5" }],
                    "asks": [{ "price": "100.22", "contracts": "5" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" }
            }
        ]
    });
    std::fs::write(dir.join("cfg.json"), serde_json::to_string(&cfg).unwrap()).unwrap();
    std::fs::write(dir.join("tape.ndjson"), format!("{tape_line}\n")).unwrap();
    let manifest_path = dir.join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let report_json = run_portfolio_replay_cli_args(&[manifest_path
        .to_string_lossy()
        .into_owned()])
    .expect("cross_venue basis-portfolio-replay CLI path must succeed with min_m_cum_trials");
    let expected_floor = read_mcum_trials_env().map_or(1094, |e| e.max(1094));
    assert_eq!(
        report_json["m_cum_trials_applied"].as_u64(),
        Some(expected_floor)
    );
    assert_eq!(effective_mcum_trials(None, None), None);
    assert_eq!(effective_mcum_trials(Some(50), None), Some(50));
    assert_eq!(effective_mcum_trials(None, Some(1094)), Some(1094));
    assert_eq!(effective_mcum_trials(Some(50), Some(1094)), Some(1094));
    assert_eq!(effective_mcum_trials(Some(2000), Some(1094)), Some(2000));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn track02_same_event_parity_all_scenarios_pass() {
    let rep = run_track02_same_event_parity().expect("Track 02 parity suite should run");
    assert_eq!(rep.schema, "alephtx_track02_same_event_parity_v1");
    assert_eq!(rep.scenarios_total, 4);
    assert_eq!(rep.scenarios_passed, 4);
    assert!(
        rep.all_passed,
        "all Track 02 same-event parity scenarios must pass: {:#?}",
        rep.scenarios
    );
}

#[test]
fn track02_sequential_ioc_single_shot_parity_and_mixed_portfolio_rejection() {
    // 1. Feed the same missed-IOC-then-cross tape (SequentialBounded + cancel_delay_ms=200)
    //    to both same-kernel and legacy ReplaySession: both enforce single-shot IOC (0 fills).
    let frames = vec![
        mk_frame(1_950, "99.88", "99.90", "100.12", "100.14"),
        mk_frame(2_000, "100.03", "100.05", "100.12", "100.14"),
        mk_frame(2_100, "99.92", "99.94", "100.00", "100.02"),
    ];
    let mut seq_cfg = base_same_kernel_cfg(1_950, 2_200);
    seq_cfg.execution_latency.execution_mode = ReplayExecutionMode::SequentialBounded;
    seq_cfg.execution_latency.primary_feed_delay_ms = 50;
    seq_cfg.execution_latency.cancel_delay_ms = 200;
    seq_cfg.execution_latency.orphan_unwind.enabled = true;

    let rep_sk = run_same_kernel_basis_replay(&seq_cfg, &frames).unwrap();
    let rep_leg = run_continuous_basis_replay(&seq_cfg, &frames).unwrap();
    for (label, rep) in [("same_kernel", &rep_sk), ("legacy_sequential", &rep_leg)] {
        assert_eq!(
            rep.entries_filled, 0,
            "{label} SequentialBounded must enforce single-shot IOC"
        );
        assert_eq!(rep.cancel_in_flight_toxic_fills, 0, "{label}");
        assert_eq!(rep.single_leg_orphans, 0, "{label}");
    }

    // 2. Mixed execution_mode portfolio manifests (SequentialBounded + Simultaneous) must be
    //    rejected cleanly on the default CLI entry rather than silently degrading to Simultaneous.
    let dir = std::env::temp_dir().join(format!(
        "aleph_mixed_mode_manifest_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let mut sim_cfg = seq_cfg.clone();
    sim_cfg.execution_latency.execution_mode = ReplayExecutionMode::Simultaneous;
    std::fs::write(
        dir.join("seq.json"),
        serde_json::to_string(&seq_cfg).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("sim.json"),
        serde_json::to_string(&sim_cfg).unwrap(),
    )
    .unwrap();
    let tape_line = serde_json::json!({
        "now_ms": 2_000,
        "reference": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": "io:AAPL",
                    "timestamp_ms": 2_000,
                    "tradable": true,
                    "bids": [{ "price": "99.98", "contracts": "5" }],
                    "asks": [{ "price": "100.00", "contracts": "5" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" }
            },
            {
                "book": {
                    "market": "AAPL",
                    "timestamp_ms": 2_000,
                    "tradable": true,
                    "bids": [{ "price": "100.20", "contracts": "5" }],
                    "asks": [{ "price": "100.22", "contracts": "5" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": 2_000, "mode": "live_external" }
            }
        ]
    });
    std::fs::write(dir.join("tape.ndjson"), format!("{tape_line}\n")).unwrap();
    let mixed_manifest = serde_json::json!({
        "portfolio_max_gross_notional_usd": 500.0,
        "min_m_cum_trials": 1112,
        "entries": [
            {
                "symbol": "AAPL",
                "venue_pair": "entropy_x_lighter",
                "config_path": "seq.json",
                "tape_path": "tape.ndjson"
            },
            {
                "symbol": "META",
                "venue_pair": "entropy_x_lighter",
                "config_path": "sim.json",
                "tape_path": "tape.ndjson"
            }
        ]
    });
    let m_path = dir.join("mixed.json");
    std::fs::write(&m_path, serde_json::to_string(&mixed_manifest).unwrap()).unwrap();

    let err = run_portfolio_basis_manifest_file(&m_path)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("mixed execution_mode portfolio manifests"),
        "default entry must reject mixed modes cleanly: {err}"
    );
    let leg_rep = run_portfolio_basis_manifest_file_legacy(&m_path)
        .expect("--legacy-replay explicit opt-in must still run");
    assert_eq!(leg_rep.symbol_count, 2);
    let _ = std::fs::remove_dir_all(&dir);
}
