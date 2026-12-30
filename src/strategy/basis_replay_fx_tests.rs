//! Milestone 16 Pillar 16A tests: cross-stablecoin sided-FX tape plumbing, decision
//! normalization, native limit unscaling, settlement-FX accounting, outage fail-closed gating,
//! and multi-symbol portfolio allocator FX ranking across both replay kernels.

use super::*;
use crate::strategy::pair_basis::FxQuote;
use crate::strategy::track02_allocator::EdgePerQuotaConfig;
use std::time::{SystemTime, UNIX_EPOCH};

fn d(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn l1(now_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(now_ms, now_ms, d(bid), d("20"), d(ask), d("20")).unwrap()
}

fn fx_frame(
    now_ms: u64,
    pb: &str,
    pa: &str,
    hb: &str,
    ha: &str,
    fx_quote: Option<FxQuote>,
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: l1(now_ms, pb, pa),
        hedge: l1(now_ms, hb, ha),
        reference_oracle_px: None,
        regime: SessionRegime::UsRth,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote,
    }
}

fn fx_q(observed_at_ms: u64, bid: f64, ask: f64) -> FxQuote {
    FxQuote::new(0.5 * (bid + ask), 1.0, observed_at_ms).with_sided_bbo(bid, ask, 1.0, 1.0)
}

fn fx_base_cfg(start_ms: u64, end_ms: u64, max_hold_ms: u64) -> BasisReplayConfig {
    let mut cfg = parity_base_config(start_ms, end_ms);
    cfg.window.drain_end_ms = end_ms + 1_000;
    cfg.core.entry_bp = 8.0;
    cfg.core.max_entry_bp = 100.0;
    cfg.core.persist_ms = 0;
    cfg.core.post_trade_refresh_lock = false;
    cfg.core.clip_usd = 100.0;
    cfg.core.max_notional_usd = 100.0;
    cfg.core.max_order_usd = 100.0;
    cfg.core.max_total_notional_usd = 100.0;
    cfg.core.max_hold_ms = max_hold_ms;
    cfg.core.max_venue_clock_skew_ms = 500;
    cfg.core.max_oracle_divergence_bps = 100.0;
    cfg.core.primary_entry_fee_bps = 0.0;
    cfg.core.primary_exit_fee_bps = 0.0;
    cfg.initial_capital_usd = 1_000.0;
    cfg.daily_loss_limit_pct = 0.10;
    cfg.primary_taker_fee_bps = 0.0;
    cfg.tape_session_regime = SessionRegime::UsRth;
    cfg.use_dynamic_session_regime = false;
    cfg.execution_latency.enforce_roundtrip_fee_gate = false;
    cfg.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 1_000,
        max_depeg_bps: 15.0,
    });
    cfg
}

#[test]
fn fx_config_validation_and_ndjson_json_tape_plumbing() {
    assert!(ReplayCrossStablecoinFxConfig::default().validate().is_ok());
    assert!(
        ReplayCrossStablecoinFxConfig {
            enabled: true,
            max_fx_age_ms: 0,
            max_depeg_bps: 15.0,
        }
        .validate()
        .is_err()
    );
    assert!(
        ReplayCrossStablecoinFxConfig {
            enabled: true,
            max_fx_age_ms: 1_000,
            max_depeg_bps: -1.0,
        }
        .validate()
        .is_err()
    );
    assert!(
        ReplayCrossStablecoinFxConfig {
            enabled: true,
            max_fx_age_ms: 1_000,
            max_depeg_bps: 5_001.0,
        }
        .validate()
        .is_err()
    );

    let scenario: crate::strategy::relative_value::PaperScenario =
        serde_json::from_str(include_str!("../../examples/crypto_funding_paper.json")).unwrap();
    let sample_frame = &scenario.frames[0];
    let mut val = serde_json::to_value(sample_frame).unwrap();
    let expected_fx = fx_q(sample_frame.now_ms, 0.9990, 0.9992);
    val.as_object_mut().unwrap().insert(
        "fx_quote".to_owned(),
        serde_json::to_value(expected_fx).unwrap(),
    );
    let (parsed, q) = replay_fx::parse_ndjson_perp_line(&val.to_string()).unwrap();
    assert_eq!(parsed.now_ms, sample_frame.now_ms);
    assert_eq!(q, Some(expected_fx));

    // Omitted or null fx_quote parses cleanly as None.
    let plain = serde_json::to_string(sample_frame).unwrap();
    assert_eq!(replay_fx::parse_ndjson_perp_line(&plain).unwrap().1, None);
    let mut null_val = serde_json::to_value(sample_frame).unwrap();
    null_val
        .as_object_mut()
        .unwrap()
        .insert("fx_quote".to_owned(), serde_json::Value::Null);
    assert_eq!(
        replay_fx::parse_ndjson_perp_line(&null_val.to_string())
            .unwrap()
            .1,
        None
    );

    // Malformed fx_quote and unknown top-level keys still fail closed.
    let mut bad_fx = serde_json::to_value(sample_frame).unwrap();
    bad_fx.as_object_mut().unwrap().insert(
        "fx_quote".to_owned(),
        serde_json::json!({"primary_usd": "not_a_num"}),
    );
    assert!(replay_fx::parse_ndjson_perp_line(&bad_fx.to_string()).is_err());
    let mut unknown = serde_json::to_value(sample_frame).unwrap();
    unknown
        .as_object_mut()
        .unwrap()
        .insert("unexpected_key".to_owned(), serde_json::json!(42));
    assert!(replay_fx::parse_ndjson_perp_line(&unknown.to_string()).is_err());

    // JSON scenario loader preserves per-frame fx_quote.
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tmp = std::env::temp_dir().join(format!("alephtx_m16_fx_tape_{nonce}.json"));
    let doc = serde_json::json!({ "frames": [val] });
    fs::write(&tmp, doc.to_string()).unwrap();
    let loaded = replay_fx::load_json_perp_frames_with_fx(&tmp).unwrap();
    let _ = fs::remove_file(&tmp);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].1, Some(expected_fx));

    // NDJSON tape loader skips pair metadata header and preserves per-frame fx_quote.
    let tmp_nd = std::env::temp_dir().join(format!("alephtx_m16_fx_tape_{nonce}.ndjson"));
    let nd_doc = format!("{{\"pair\": {{\"legs\": []}}}}\n{}\n", val);
    fs::write(&tmp_nd, nd_doc).unwrap();
    let loaded_nd = replay_fx::load_json_perp_frames_with_fx(&tmp_nd).unwrap();
    let _ = fs::remove_file(&tmp_nd);
    assert_eq!(loaded_nd.len(), 1);
    assert_eq!(loaded_nd[0].1, Some(expected_fx));
}

#[test]
fn favorable_sided_fx_roundtrip_accounting_conservation_in_both_kernels() {
    // Raw edge = (100.02 / 100.00 - 1) = +2 bp < 8 bp entry gate; exit frame raw = +7 bp < 8 bp.
    // With FX ask=0.9992, scaled primary ask = 99.92 => +10.0 bp >= 8 bp -> opens 1.00 unit!
    // Exit: primary bid 100.08 * 0.9994 = 100.019952 vs hedge ask 100.01 => +1 bp >= 0 -> closes!
    let cfg = fx_base_cfg(2_000, 5_000, 60_000);
    let frames = vec![
        fx_frame(
            2_000,
            "99.99",
            "100.00",
            "100.02",
            "100.03",
            Some(fx_q(2_000, 0.9990, 0.9992)),
        ),
        fx_frame(
            3_000,
            "100.08",
            "100.09",
            "100.00",
            "100.01",
            Some(fx_q(3_000, 0.9994, 0.9996)),
        ),
    ];

    // Disabled FX sees only +2 bp (frame 0) and +7 bp (frame 1), both < 8 bp -> MUST NOT open.
    let mut no_fx_cfg = cfg.clone();
    no_fx_cfg.cross_stablecoin_fx = None;
    assert_eq!(
        run_same_kernel_basis_replay(&no_fx_cfg, &frames)
            .unwrap()
            .entries_filled,
        0
    );
    assert_eq!(
        run_continuous_basis_replay(&no_fx_cfg, &frames)
            .unwrap()
            .entries_filled,
        0
    );

    // Enabled FX opens and closes 0.99 units (floor(100 / 100.02) = 0.99) with exact settlement-FX PnL.
    let expected_pnl = 0.99 * ((100.08 * 0.9994 - 100.00 * 0.9992) + (100.02 - 100.01));
    let sk = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    let leg = run_continuous_basis_replay(&cfg, &frames).unwrap();
    for (label, rep) in [("same_kernel", &sk), ("legacy", &leg)] {
        assert_eq!(rep.entries_filled, 1, "{label}: entries");
        assert_eq!(rep.exits_filled, 1, "{label}: exits");
        assert_eq!(rep.fx_blocked_entries, 0, "{label}: fx_blocked_entries");
        assert!(rep.terminal_inv_primary.abs() <= 1e-9, "{label}: flat p");
        assert!(rep.terminal_inv_hedge.abs() <= 1e-9, "{label}: flat h");
        assert!(
            (rep.realized_pnl_usd - expected_pnl).abs() <= 1e-6,
            "{label}: realized {} != expected {expected_pnl}",
            rep.realized_pnl_usd
        );
        assert!(
            (rep.terminal_net_equity_delta_usd - rep.net_cash_usd).abs() <= 1e-9,
            "{label}: conservation"
        );
    }
    assert!((sk.realized_pnl_usd - leg.realized_pnl_usd).abs() <= 1e-9);
}

#[test]
fn adverse_fx_and_missing_stale_future_depeg_block_entries_in_both_kernels() {
    let cfg = fx_base_cfg(2_000, 5_000, 60_000);
    // Raw +12 bp edge (> 8 bp) opens when FX is parity.
    let parity = vec![fx_frame(
        2_000,
        "99.90",
        "99.92",
        "100.04",
        "100.06",
        Some(fx_q(2_000, 1.0000, 1.0000)),
    )];
    assert_eq!(
        run_same_kernel_basis_replay(&cfg, &parity)
            .unwrap()
            .entries_filled,
        1
    );
    assert_eq!(
        run_continuous_basis_replay(&cfg, &parity)
            .unwrap()
            .entries_filled,
        1
    );

    // Adverse FX (+10 bp premium on USDT) shrinks net edge to ~+2 bp -> no fill, no FX block.
    let adverse = vec![fx_frame(
        2_000,
        "99.90",
        "99.92",
        "100.04",
        "100.06",
        Some(fx_q(2_000, 1.0008, 1.0010)),
    )];
    for rep in [
        run_same_kernel_basis_replay(&cfg, &adverse).unwrap(),
        run_continuous_basis_replay(&cfg, &adverse).unwrap(),
    ] {
        assert_eq!(rep.entries_filled, 0);
        assert_eq!(rep.fx_blocked_entries, 0);
    }

    // Missing, stale (>1000ms), future (>500ms skew), and depegged (>15bp) FX MUST block entries.
    let blocked_cases = [
        ("missing", None),
        ("stale", Some(fx_q(500, 1.0000, 1.0000))),
        ("future", Some(fx_q(3_000, 1.0000, 1.0000))),
        ("depeg", Some(fx_q(2_000, 0.9970, 0.9975))),
    ];
    for (name, quote) in blocked_cases {
        let frames = vec![fx_frame(2_000, "99.90", "99.92", "100.04", "100.06", quote)];
        for (kernel, rep) in [
            (
                "same_kernel",
                run_same_kernel_basis_replay(&cfg, &frames).unwrap(),
            ),
            (
                "legacy",
                run_continuous_basis_replay(&cfg, &frames).unwrap(),
            ),
        ] {
            assert_eq!(rep.entries_filled, 0, "{kernel}/{name}: must block entry");
            assert!(
                rep.fx_blocked_entries >= 1,
                "{kernel}/{name}: fx_blocked_entries must increment"
            );
        }
    }
}

#[test]
fn fx_outage_blocks_voluntary_exit_while_timeout_and_moderate_depeg_exit_still_execute() {
    let cfg = fx_base_cfg(2_000, 70_000, 60_000);
    let open = fx_frame(
        2_000,
        "99.90",
        "99.92",
        "100.04",
        "100.06",
        Some(fx_q(2_000, 0.9994, 0.9996)),
    );
    // Profitable voluntary exit spread at t=3_000, but missing FX => parity_fallback blocks voluntary exit.
    let outage_voluntary = fx_frame(3_000, "100.12", "100.14", "99.98", "100.00", None);
    // Timeout at t=65_000 (>= 2_000 + 60_000) STILL exits even with missing FX (and native limit uncorrupted)!
    let outage_timeout = fx_frame(65_000, "100.12", "100.14", "99.98", "100.00", None);

    for (label, before_timeout, after_timeout) in [
        (
            "same_kernel",
            run_same_kernel_basis_replay(&cfg, &[open.clone(), outage_voluntary.clone()]).unwrap(),
            run_same_kernel_basis_replay(
                &cfg,
                &[
                    open.clone(),
                    outage_voluntary.clone(),
                    outage_timeout.clone(),
                ],
            )
            .unwrap(),
        ),
        (
            "legacy",
            run_continuous_basis_replay(&cfg, &[open.clone(), outage_voluntary.clone()]).unwrap(),
            run_continuous_basis_replay(&cfg, &[open.clone(), outage_voluntary, outage_timeout])
                .unwrap(),
        ),
    ] {
        assert_eq!(before_timeout.entries_filled, 1, "{label}: opened");
        assert_eq!(
            before_timeout.exits_filled, 0,
            "{label}: parity_fallback must block voluntary exit"
        );
        assert!(before_timeout.terminal_inv_primary.abs() > 0.5);
        assert_eq!(
            after_timeout.exits_filled, 1,
            "{label}: timeout exit must bypass parity_fallback"
        );
        assert!(after_timeout.terminal_inv_primary.abs() <= 1e-9);
        assert!(after_timeout.terminal_inv_hedge.abs() <= 1e-9);
    }

    // Moderate depeg (25 bp > max_depeg_bps=15 bp) blocks entry, NOT voluntary exit with real FX!
    let moderate_depeg_exit = fx_frame(
        3_000,
        "100.40",
        "100.42",
        "99.98",
        "100.00",
        Some(fx_q(3_000, 0.9974, 0.9976)),
    );
    for (label, rep) in [
        (
            "same_kernel",
            run_same_kernel_basis_replay(&cfg, &[open.clone(), moderate_depeg_exit.clone()])
                .unwrap(),
        ),
        (
            "legacy",
            run_continuous_basis_replay(&cfg, &[open, moderate_depeg_exit]).unwrap(),
        ),
    ] {
        assert_eq!(rep.entries_filled, 1, "{label}: opened");
        assert_eq!(
            rep.exits_filled, 1,
            "{label}: moderate depeg must still allow voluntary exit with real sided FX"
        );
    }
}

#[test]
fn portfolio_allocator_fx_gating_and_sided_ranking_in_both_kernels() {
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(250.0),
        shared_hedge_budget: None,
        quota_priority: None,
        synthetic_rate_limit_bursts: Vec::new(),
        track02_allocator: Some(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.0,
            max_single_symbol_quota_share: 1.0,
        }),
        evaluator_sha256: None,
        min_m_cum_trials: None,
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYM_A".into(),
                venue_pair: "entropy_x_lighter".into(),
                tape_path: "a.ndjson".into(),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYM_B".into(),
                venue_pair: "entropy_x_lighter".into(),
                tape_path: "b.ndjson".into(),
                base_imr_fraction: Some(0.20),
                ..Default::default()
            },
        ],
    };

    // Part 1: SYM_B has huge +30 bp raw edge but missing FX -> MUST NOT starve healthy SYM_A (+12 bp).
    let mut cfg_a = fx_base_cfg(2_000, 4_000, 60_000);
    cfg_a.cross_stablecoin_fx = None;
    let cfg_b = fx_base_cfg(2_000, 4_000, 60_000);
    let streams_part1 = vec![
        vec![fx_frame(2_050, "99.90", "99.92", "100.04", "100.06", None)],
        vec![
            fx_frame(2_000, "99.70", "99.72", "100.02", "100.04", None),
            fx_frame(2_100, "99.70", "99.72", "100.02", "100.04", None),
        ],
    ];
    for (label, rep) in [
        (
            "same_kernel",
            run_same_kernel_portfolio_basis_replay(
                &manifest,
                &[cfg_a.clone(), cfg_b.clone()],
                streams_part1.clone(),
            )
            .unwrap(),
        ),
        (
            "legacy",
            run_portfolio_basis_replay(&manifest, &[cfg_a.clone(), cfg_b.clone()], streams_part1)
                .unwrap(),
        ),
    ] {
        assert_eq!(
            rep.symbols[0].report.entries_filled, 1,
            "{label}: healthy SYM_A must not be starved by FX-blocked SYM_B"
        );
        assert_eq!(
            rep.symbols[1].report.entries_filled, 0,
            "{label}: SYM_B blocked"
        );
        assert!(rep.symbols[1].report.fx_blocked_entries >= 1);
    }

    // Part 2: SYM_B has +5 bp raw + +12 bp favorable FX = +17 bp net > SYM_A (+10 bp).
    // Both warm up at t=1_900 (so SYM_B's book & FX are observed while flat); SYM_A evaluates FIRST
    // at t=2_000 and yields to SYM_B inside EdgePerQuotaAllocator (only 1 of 2 fits in $25 margin)!
    let mut cfg_a2 = cfg_a;
    cfg_a2.window.warmup_start_ms = 1_800;
    let mut cfg_b2 = cfg_b;
    cfg_b2.window.warmup_start_ms = 1_800;
    let streams_part2 = vec![
        vec![
            fx_frame(1_900, "99.91", "99.93", "100.03", "100.05", None),
            fx_frame(2_000, "99.91", "99.93", "100.03", "100.05", None),
        ],
        vec![
            fx_frame(
                1_900,
                "99.99",
                "100.00",
                "100.05",
                "100.06",
                Some(fx_q(1_900, 0.9986, 0.9988)),
            ),
            fx_frame(
                2_050,
                "99.99",
                "100.00",
                "100.05",
                "100.06",
                Some(fx_q(2_050, 0.9986, 0.9988)),
            ),
        ],
    ];
    for (label, rep) in [
        (
            "same_kernel",
            run_same_kernel_portfolio_basis_replay(
                &manifest,
                &[cfg_a2.clone(), cfg_b2.clone()],
                streams_part2.clone(),
            )
            .unwrap(),
        ),
        (
            "legacy",
            run_portfolio_basis_replay(&manifest, &[cfg_a2, cfg_b2], streams_part2).unwrap(),
        ),
    ] {
        assert_eq!(
            rep.symbols[0].report.entries_filled, 0,
            "{label}: SYM_A yields to SYM_B"
        );
        assert_eq!(
            rep.symbols[1].report.entries_filled, 1,
            "{label}: SYM_B wins on FX edge"
        );
        assert!(rep.track02_allocator_blocked_entries >= 1);
    }
}

#[test]
fn passive_leg1_fx_cancels_on_outage_and_settles_maker_fill_in_usd() {
    let mut cfg = fx_base_cfg(2_000, 5_000, 60_000);
    cfg.primary_taker_fee_bps = 0.90;
    cfg.primary_maker_fee_bps = Some(0.30);
    cfg.track02_extensions = Some(Track02ExtensionsConfig {
        leg1_passive_wait_ms: 500,
        leg1_passive_cancel_edge_floor_bps: Some(1.0),
        ..Track02ExtensionsConfig::default()
    });

    // FX outage while passive ALO rests cancels entry cleanly with HedgeUnavailable.
    let cancel_frames = vec![
        fx_frame(
            2_000,
            "99.99",
            "100.00",
            "100.02",
            "100.03",
            Some(fx_q(2_000, 0.9990, 0.9992)),
        ),
        fx_frame(2_100, "99.99", "100.00", "100.02", "100.03", None),
        fx_frame(2_200, "99.99", "100.00", "100.02", "100.03", None),
    ];
    let rep_cancel = run_same_kernel_basis_replay(&cfg, &cancel_frames).unwrap();
    let p_cancel = rep_cancel.passive_leg1.as_ref().expect("passive stats");
    assert_eq!(rep_cancel.entries_filled, 0);
    assert!(p_cancel.unavailable_hedge_cancels >= 1);

    // Healthy FX trade-through fills at native bid 99.99 settled at ask FX 0.9992 = 99.910008 USD.
    let fill_frames = vec![
        fx_frame(
            2_000,
            "99.99",
            "100.00",
            "100.02",
            "100.03",
            Some(fx_q(2_000, 0.9990, 0.9992)),
        ),
        fx_frame(
            2_050,
            "99.97",
            "99.98",
            "100.02",
            "100.03",
            Some(fx_q(2_050, 0.9990, 0.9992)),
        ),
    ];
    let rep_fill = run_same_kernel_basis_replay(&cfg, &fill_frames).unwrap();
    let p_fill = rep_fill.passive_leg1.as_ref().expect("passive stats");
    assert_eq!(rep_fill.entries_filled, 1);
    assert!((rep_fill.terminal_inv_primary + rep_fill.terminal_inv_hedge).abs() <= 1e-9);
    assert!(
        (p_fill.maker_filled_notional_usd - 0.99 * 99.99 * 0.9992).abs() <= 1e-4,
        "expected USD-settled maker notional ~{}, got {}",
        0.99 * 99.99 * 0.9992,
        p_fill.maker_filled_notional_usd
    );
}

#[test]
fn p1_1_orphan_unwind_during_fx_outage_avoids_phantom_abort_and_unscales_primary_limit() {
    // Case A (`orphan_leg == Entropy`): Leg 1 buys Primary at 100.00 * 1.0040 = 100.40 USD;
    // Leg 2 sell limit ~100.47 misses at t=2_025 when Hedge bid dips to 100.42 (still >= 100.40
    // so OneLegRecovery waits unwind_delay_ms=100ms instead of aborting). At t=2_150, fx_quote is
    // None while native primary is flat (99.98 / 100.00) and hedge is 100.45 / 100.47.
    // Retained last_valid_fx_scales keeps eval_p at 100.36/100.40 USD (-4bp < 8bp abort) so it
    // places a bounded hedge instead of phantom-aborting (-41.8bp) and dumping Leg 1!
    let mut cfg_a = fx_base_cfg(2_000, 5_000, 60_000);
    cfg_a.core.entry_bp = 5.0;
    cfg_a.core.slippage_bps = 8.0;
    cfg_a.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 1_000,
        max_depeg_bps: 50.0,
    });
    cfg_a.execution_latency.hedge_order_delay_ms = 25;
    cfg_a.execution_latency.orphan_unwind = OrphanUnwindConfig {
        enabled: true,
        unwind_delay_ms: 100,
        protective_limit_bps: 8.0,
        max_retries: 3,
        retry_interval_ms: 100,
        max_hold_ms: 1_000,
    };
    let frames_a = vec![
        fx_frame(
            2_000,
            "99.98",
            "100.00",
            "100.55",
            "100.57",
            Some(fx_q(2_000, 1.0038, 1.0040)),
        ),
        fx_frame(
            2_025,
            "99.98",
            "100.00",
            "100.42",
            "100.44",
            Some(fx_q(2_025, 1.0038, 1.0040)),
        ),
        // FX outage on orphan recovery tick with flat primary + healthy hedge -> bounded hedge!
        fx_frame(2_150, "99.98", "100.00", "100.45", "100.47", None),
        fx_frame(2_200, "99.98", "100.00", "100.45", "100.47", None),
    ];
    let rep_a = run_same_kernel_basis_replay(&cfg_a, &frames_a).unwrap();
    assert_eq!(rep_a.single_leg_orphans, 1);
    assert!(rep_a.orphan_unwind_fills >= 1);
    assert!(
        rep_a.terminal_inv_primary > 0.5
            && (rep_a.terminal_inv_primary + rep_a.terminal_inv_hedge).abs() <= 1e-9,
        "must recover via bounded hedge on flat primary rather than phantom-abort dumping Leg 1: p={}, h={}",
        rep_a.terminal_inv_primary,
        rep_a.terminal_inv_hedge
    );

    // Case B (`orphan_leg == Lighter`, `sequential_first_leg == Hedge`): Leg 1 sells Hedge at 100.55
    // (fx=1.0040); Leg 2 Primary (limit 100.08) misses at t=2_025 when native ask ticks to 100.12
    // (100.12 * 1.0040 = 100.5205 <= 100.55, so recovery stays profitable and waits 100ms).
    // At t=2_150, fx_quote is None while native ask is 100.12 -> PlaceBoundedHedge emits USD limit
    // ~100.58, which MUST unscale by retained 1.0040 to native ~100.18 (NOT raw 100.58!).
    // When Leg 2 arrives at t=2_175 with native ask 100.35 (> 100.18, < 100.58), it MUST NOT fill!
    let mut cfg_b = cfg_a.clone();
    cfg_b.execution_latency.sequential_first_leg = PairedLeg::Hedge;
    cfg_b.execution_latency.hedge_order_delay_ms = 0;
    cfg_b.execution_latency.primary_order_delay_ms = 25;
    let frames_b = vec![
        fx_frame(
            2_000,
            "99.98",
            "100.00",
            "100.55",
            "100.57",
            Some(fx_q(2_000, 1.0038, 1.0040)),
        ),
        fx_frame(
            2_025,
            "100.10",
            "100.12",
            "100.55",
            "100.57",
            Some(fx_q(2_025, 1.0038, 1.0040)),
        ),
        fx_frame(2_150, "100.10", "100.12", "100.55", "100.57", None),
        fx_frame(2_175, "100.33", "100.35", "100.55", "100.57", None),
    ];
    let rep_b = run_same_kernel_basis_replay(&cfg_b, &frames_b).unwrap();
    assert_eq!(rep_b.single_leg_orphans, 1);
    assert!(
        rep_b.terminal_inv_primary.abs() <= 1e-9,
        "must not dispatch unscaled USD limit onto native primary book at 100.35: p={}",
        rep_b.terminal_inv_primary
    );
}

#[test]
fn p1_2_delayed_hedge_leg1_rebases_primary_leg2_limit_across_fx_outage_and_drift() {
    let mut cfg = fx_base_cfg(2_000, 5_000, 60_000);
    cfg.core.entry_bp = 5.0;
    cfg.core.slippage_bps = 8.0;
    cfg.cross_stablecoin_fx = Some(ReplayCrossStablecoinFxConfig {
        enabled: true,
        max_fx_age_ms: 1_000,
        max_depeg_bps: 50.0,
    });
    cfg.execution_latency.sequential_first_leg = PairedLeg::Hedge;
    cfg.execution_latency.hedge_order_delay_ms = 25;
    cfg.execution_latency.primary_order_delay_ms = 10;

    // t0=2_000: native primary ask=100.00, fx=1.0040 => t0 native protective limit = 100.08.
    // t1=2_025: Hedge Leg 1 fills while native primary ask is still 100.00 (under FX outage None
    //   OR FX drift 0.9970) and dispatches Primary Leg 2 with 10ms order delay.
    // t2=2_035: Primary Leg 2 arrives when native primary ask jumped to 100.25 (> 100.08 native
    //   limit, < 100.48 unscaled outage / 100.78 un-rebased drift limit).
    // Both SameKernelSession and legacy ReplayRunner MUST stay capped at 100.08 and miss 100.25!
    let f0 = fx_frame(
        2_000,
        "99.98",
        "100.00",
        "100.55",
        "100.57",
        Some(fx_q(2_000, 1.0038, 1.0040)),
    );
    for (label, fx_t1) in [
        ("outage_none", None),
        ("drift_0_9970", Some(fx_q(2_025, 0.9968, 0.9970))),
    ] {
        let f1 = fx_frame(2_025, "99.98", "100.00", "100.55", "100.57", fx_t1);
        let frames_miss = vec![
            f0.clone(),
            f1.clone(),
            fx_frame(2_035, "100.23", "100.25", "100.55", "100.57", fx_t1),
        ];
        let sk_miss = run_same_kernel_basis_replay(&cfg, &frames_miss).unwrap();
        let leg_miss = run_continuous_basis_replay(&cfg, &frames_miss).unwrap();
        assert_eq!(
            sk_miss.entries_filled, 0,
            "{label}: sk must not overpay at 100.25"
        );
        assert_eq!(
            leg_miss.entries_filled, 0,
            "{label}: legacy must not overpay at 100.25"
        );
        assert_eq!(sk_miss.single_leg_orphans, 1, "{label}: sk orphan recorded");
        assert_eq!(
            leg_miss.single_leg_orphans, 1,
            "{label}: legacy orphan recorded"
        );

        // When native primary ask at t2=2_035 is 100.05 (<= 100.08), BOTH kernels fill in lockstep.
        let frames_hit = vec![
            f0.clone(),
            f1,
            fx_frame(2_035, "100.03", "100.05", "100.55", "100.57", fx_t1),
        ];
        let sk_hit = run_same_kernel_basis_replay(&cfg, &frames_hit).unwrap();
        let leg_hit = run_continuous_basis_replay(&cfg, &frames_hit).unwrap();
        assert_eq!(sk_hit.entries_filled, 1, "{label}: sk fills within 100.08");
        assert_eq!(
            leg_hit.entries_filled, 1,
            "{label}: legacy fills within 100.08"
        );
        assert!((sk_hit.terminal_inv_primary - leg_hit.terminal_inv_primary).abs() <= 1e-9);
    }
}

#[test]
fn p2_2_fx_unscale_rejection_drives_terminal_transition_without_wedging_engine() {
    use crate::strategy::sequential_basis::{SequentialLeg, SequentialState};
    let cfg = fx_base_cfg(2_000, 5_000, 60_000);
    let mut sess = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
    let f = fx_frame(
        2_000,
        "99.99",
        "100.00",
        "100.02",
        "100.03",
        Some(fx_q(2_000, 0.9990, 0.9992)),
    );
    // Drive engine into Leg1InFlight via normal evaluation, then force unscale rejection (limit <= 0).
    let mut fx_res = sess.observe_frame_fx(&f);
    let act = sess.evaluate_books_with_fx(
        &f,
        &f.primary,
        &f.hedge,
        None,
        None,
        &mut fx_res,
        crate::strategy::sequential_basis::SequentialEntryGate {
            external_budget_ok: true,
            portfolio_entry_allow: None,
        },
    );
    let crate::strategy::sequential_basis::SequentialAction::DispatchLeg1 {
        client_id,
        is_buy,
        qty,
        ..
    } = act
    else {
        panic!("expected DispatchLeg1, got {act:?}");
    };
    assert!(matches!(
        sess.engine.state(),
        SequentialState::Leg1InFlight(_)
    ));
    let req = SameKernelSubmitReq {
        kind: SameKernelOrderKind::Leg1 { is_entry: true },
        leg: SequentialLeg::Entropy,
        client_id,
        is_buy,
        qty,
        limit_price: Decimal::ZERO, // triggers unscale_submit_req_if_primary == false
        time_in_force: aleph_exec::OmsTimeInForce::Ioc,
        reduce_only: false,
    };
    let next = sess.submit_and_dispatch(req, &f).unwrap();
    assert!(next.is_some());
    assert_eq!(
        *sess.engine.state(),
        SequentialState::Idle,
        "rejected Leg 1 unscale must transition engine back to Idle instead of wedging"
    );
}
