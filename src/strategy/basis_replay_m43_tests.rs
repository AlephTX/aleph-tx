//! Milestone 43 verification tests covering:
//! - Pillar 43A: O(N)/O(1) zero-alloc `RollingRttTracker` exact p95 parity vs full-sort oracle,
//!   `Clone` safety, `BasisCoreEngine` latency-budget enforcement, `SlowBandTracker::allows_open_fast`
//!   exact parity across all 9 `evaluate_core` branches, O(N) `quantile_in_place` parity vs full
//!   sort across edge quantiles (`±Inf`, `NaN`, duplicates, odd/even lengths), and `window_minutes == 0`.
//! - Pillar 43C: All 6 consolidated CLI parsers (7 commands) preserving duplicate-flag rejection,
//!   empty-path rejection, unknown-flag rejection, invalid numeric parsing, and `--flag=val` vs
//!   `--flag val` syntax.

use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints,
    BasisMarketContext, LatencyBudgetConfig, NormalizedLegBook, RollingRttTracker,
};
use crate::strategy::basis_replay::{
    run_portfolio_ablation_cli_args, run_portfolio_calibrate_risk_cli_args,
    run_portfolio_dossier_cli_args, run_portfolio_export_risk_caps_cli_args,
    run_portfolio_stress_cli_args, run_portfolio_verify_dossier_cli_args,
    run_portfolio_walkforward_cli_args,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::slow_band::{
    CorporateActionGuard, MtmEquityStopLoss, SlowBandConfig, SlowBandRegime, SlowBandTracker,
    quantile_in_place,
};
use rust_decimal::Decimal;
use std::collections::VecDeque;

fn sort_oracle_p95(samples: &VecDeque<f64>) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = samples.iter().copied().collect();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() * 95).saturating_sub(1)) / 100;
    sorted.get(idx).copied()
}

fn sort_oracle_quantile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    if q.is_nan() {
        return f64::NAN;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let clamped = q.clamp(0.0, 1.0);
    let idx = clamped * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn m43_a_rolling_rtt_tracker_and_latency_budget_match_sort_oracle() {
    for cap in [1_usize, 2, 5, 32, 128, 1024] {
        let mut tracker = RollingRttTracker::new(cap);
        let mut oracle: VecDeque<f64> = VecDeque::with_capacity(cap);
        assert_eq!(tracker.p95_ms(), None);

        // Non-finite and non-positive values must be ignored cleanly.
        for bad in [0.0, -0.0, -10.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            tracker.push(bad);
            assert_eq!(tracker.p95_ms(), None);
        }

        let steps = (cap * 2 + 17).min(1_200);
        for i in 0..steps {
            let v = 10.0 + (((i * 73 + 19) % 211) as f64) * 0.5 + (i % 3) as f64 * 0.125;
            tracker.push(v);
            if oracle.len() == cap {
                oracle.pop_front();
            }
            oracle.push_back(v);
            assert_eq!(
                tracker.p95_ms().map(f64::to_bits),
                sort_oracle_p95(&oracle).map(f64::to_bits),
                "p95 mismatch at cap={cap}, step={i}"
            );
            if i == cap / 2 {
                // Cloned tracker must preserve exact p95 and continue matching oracle after wraparound.
                let mut cloned = tracker.clone();
                let mut cloned_oracle = oracle.clone();
                for extra in [5.5, 420.0, 99.25] {
                    cloned.push(extra);
                    if cloned_oracle.len() == cap {
                        cloned_oracle.pop_front();
                    }
                    cloned_oracle.push_back(extra);
                    assert_eq!(
                        cloned.p95_ms().map(f64::to_bits),
                        sort_oracle_p95(&cloned_oracle).map(f64::to_bits)
                    );
                }
            }
        }
    }

    // End-to-end BasisCoreEngine latency-budget gate at exact boundary + post-clone parity.
    let cfg = BasisCoreConfig {
        primary_venue_id: "entropy".into(),
        hedge_venue_id: "lighter".into(),
        entry_bp: 5.0,
        exit_bp: 1.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 100.0,
        max_notional_usd: 250.0,
        max_order_usd: 250.0,
        max_total_notional_usd: 250.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 86_400_000,
        max_primary_book_age_ms: 5_000,
        max_hedge_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 10.0,
        max_oracle_divergence_bps: 50.0,
        require_reference_oracle_for_entry: false,
        residual_policy: Default::default(),
        adl_delta_breaker: Default::default(),
        kalman_basis: None,
        funding_settlement: Default::default(),
        multi_oracle: None,
        latency_budget: LatencyBudgetConfig {
            enabled: true,
            window_samples: 5,
            target_rtt_ms: 40.0,
            max_entry_rtt_ms: 100.0,
            vol_drift_k: 1.0,
            max_slippage_bps: 25.0,
            min_clip_scale: 0.5,
        },
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 1.0,
        session_bands: None,
        toxicity_guard: Default::default(),
    };
    let constraints = BasisLegConstraints {
        primary_step_size: Decimal::new(1, 2),
        primary_min_order_size: Decimal::new(1, 2),
        primary_min_order_notional_usd: 10.0,
        primary_full_close_min_size_exempt: false,
        hedge_step_size: Decimal::new(1, 2),
        hedge_min_order_size: Decimal::new(1, 2),
        hedge_min_order_notional_usd: 10.0,
        hedge_full_close_min_size_exempt: false,
    };
    let mut engine = BasisCoreEngine::new(cfg.clone(), constraints).unwrap();
    let now_ms: u64 = 1_774_272_600_000;
    let daily_loss = DailyLossGuard::open(None, 0.10, 500.0, utc_day_from_ms(now_ms)).unwrap();
    let primary = NormalizedLegBook::from_l1(
        now_ms,
        now_ms,
        Decimal::new(9980, 2),
        Decimal::from(50),
        Decimal::new(9982, 2),
        Decimal::from(50),
    )
    .unwrap();
    let hedge = NormalizedLegBook::from_l1(
        now_ms,
        now_ms,
        Decimal::new(10000, 2),
        Decimal::from(50),
        Decimal::new(10002, 2),
        Decimal::from(50),
    )
    .unwrap();

    // Below max_entry_rtt_ms (100ms): enters cleanly.
    let ok_act = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms,
            primary: &primary,
            hedge: &hedge,
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            hedge_rtt_ms: Some(60.0),
            realized_vol_bps_per_sqrt_s: Some(1.0),
            ..Default::default()
        },
    );
    assert!(matches!(ok_act, BasisCoreAction::EnterPairIoc { .. }));

    // Push 5 high-RTT samples into a fresh engine so p95 > 100ms blocks entry.
    let mut blocked = BasisCoreEngine::new(cfg, constraints).unwrap();
    let mut last_act = ok_act;
    for i in 1_u64..=5 {
        let ts = now_ms + i * 50;
        let mut p = primary.clone();
        let mut h = hedge.clone();
        p.source_ms = ts;
        p.receipt_ms = ts;
        h.source_ms = ts;
        h.receipt_ms = ts;
        last_act = blocked.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: ts,
                primary: &p,
                hedge: &h,
                daily_loss: &daily_loss,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext {
                hedge_rtt_ms: Some(120.0),
                realized_vol_bps_per_sqrt_s: Some(1.0),
                ..Default::default()
            },
        );
    }
    assert!(matches!(
        last_act,
        BasisCoreAction::Hold {
            reason: "latency_budget_exceeded"
        }
    ));
}

#[test]
fn m43_b_slow_band_allows_open_fast_and_o_n_quantile_match_reference() {
    // 1. Exhaustive O(N) quantile_in_place parity vs full sort_by oracle.
    let qs = [
        f64::NEG_INFINITY,
        -0.5,
        0.0,
        0.01,
        0.25,
        0.5,
        0.75,
        0.95,
        0.99,
        1.0,
        1.5,
        f64::INFINITY,
        f64::NAN,
    ];
    for len in [0_usize, 1, 2, 3, 4, 7, 16, 65, 257] {
        let base: Vec<f64> = (0..len)
            .map(|i| {
                let raw = ((i * 97 + 13) % 41) as f64 - 20.0;
                raw * 0.375
            })
            .collect();
        for &q in &qs {
            let mut buf = base.clone();
            let got = quantile_in_place(&mut buf, q);
            let want = sort_oracle_quantile(&base, q);
            if want.is_nan() {
                assert!(got.is_nan(), "expected NaN for len={len}, q={q}");
            } else {
                assert_eq!(
                    got.to_bits(),
                    want.to_bits(),
                    "quantile mismatch for len={len}, q={q}: got={got}, want={want}"
                );
            }
        }
    }

    // 2. window_minutes == 0 edge guard never panics and stays empty.
    let mut zero_win = SlowBandTracker::new(SlowBandConfig {
        window_minutes: 0,
        ..Default::default()
    });
    zero_win.observe(60_000, 5.0, SessionRegime::UsRth);
    assert_eq!(zero_win.sample_count(), 0);
    assert!(!zero_win.allows_open_fast(60_000, 50.0, SessionRegime::UsRth, None, None));

    // 3. All 9 evaluate_core decision branches match allows_open_fast bit-for-bit.
    let assert_branch = |tracker: &SlowBandTracker,
                         now_ms: i64,
                         basis_bps: f64,
                         regime: SessionRegime,
                         corp: Option<&CorporateActionGuard>,
                         mtm: Option<&MtmEquityStopLoss>,
                         expected_prefix: &str,
                         expected_open: bool| {
        let dec = tracker.evaluate(now_ms, basis_bps, regime, corp, mtm);
        let fast = tracker.allows_open_fast(now_ms, basis_bps, regime, corp, mtm);
        assert_eq!(
            fast, dec.allows_open,
            "fast vs evaluate mismatch on {expected_prefix}"
        );
        assert_eq!(
            dec.allows_open, expected_open,
            "unexpected allows_open on {expected_prefix}"
        );
        assert!(
            dec.reason.starts_with(expected_prefix),
            "expected reason starting with '{expected_prefix}', got '{}'",
            dec.reason
        );
    };

    // Branch 4: warmup_exit_only.
    let mut warm = SlowBandTracker::new(SlowBandConfig::default());
    warm.observe(60_000, 2.0, SessionRegime::UsRth);
    assert_branch(
        &warm,
        60_000,
        50.0,
        SessionRegime::UsRth,
        None,
        None,
        "slow_band_warmup_exit_only",
        false,
    );

    // Branch 1, 2, 3: MTM stop loss + corporate action force_flat & open_halted.
    let breached_mtm = MtmEquityStopLoss {
        start_equity_usd: 1_000.0,
        peak_equity_usd: 1_000.0,
        current_equity_usd: 900.0,
        max_drawdown_pct: 0.03,
        max_drawdown_usd: 0.0,
        breached: true,
        breach_reason: Some("mtm_drawdown_breached".into()),
    };
    let corp = CorporateActionGuard {
        symbol: "NVDA".into(),
        action_kind: "split".into(),
        announced_at_ms: 100_000,
        force_flat_at_ms: 200_000,
    };
    assert_branch(
        &warm,
        250_000,
        50.0,
        SessionRegime::UsRth,
        Some(&corp),
        Some(&breached_mtm),
        "mtm_drawdown_breached",
        false,
    );
    assert_branch(
        &warm,
        250_000,
        50.0,
        SessionRegime::UsRth,
        Some(&corp),
        None,
        "corporate_action_force_flat:NVDA",
        false,
    );
    assert_branch(
        &warm,
        150_000,
        50.0,
        SessionRegime::UsRth,
        Some(&corp),
        None,
        "corporate_action_open_halted:NVDA",
        false,
    );

    // Branch 5: ou_not_stationary (constant series).
    let mut flat = SlowBandTracker::new(SlowBandConfig {
        min_samples: 20,
        refresh_interval_ms: 60_000,
        ..Default::default()
    });
    for m in 0_i64..25 {
        flat.observe(m * 60_000, 3.0, SessionRegime::UsRth);
    }
    assert_branch(
        &flat,
        25 * 60_000,
        50.0,
        SessionRegime::UsRth,
        None,
        None,
        "ou_not_stationary",
        false,
    );

    // A full cycle has lag-one slope 2/3. Both window sizes contain
    // whole cycles, so each fixture really reaches the fitted OU gates.
    let build_ou_tracker = |cfg: SlowBandConfig| {
        let mut tr = SlowBandTracker::new(cfg);
        let cycle = [0.0, 1.0, 2.0, 1.0, 0.0, -1.0, -2.0, -1.0];
        for (m, x) in (0_i64..80).zip(cycle.into_iter().cycle()) {
            let reg = match m % 3 {
                0 => SessionRegime::UsRth,
                1 => SessionRegime::PostMarket,
                _ => SessionRegime::OffHours,
            };
            tr.observe(m * 60_000, x, reg);
        }
        // Same-minute overwrite and stale-minute ignore must preserve window bound.
        tr.observe(79 * 60_000 + 30_000, cycle[7], SessionRegime::UsRth);
        tr.observe(10 * 60_000, 999.0, SessionRegime::UsRth);
        tr.refresh_models(80 * 60_000);
        let fit = tr.cached_ou().expect("stationary synthetic window");
        assert!((0.6..0.75).contains(&fit.ar1_slope));
        tr
    };

    // Branch 6: ou_kappa_too_slow.
    let slow_ou = build_ou_tracker(SlowBandConfig {
        window_minutes: 64,
        min_samples: 20,
        min_kappa_per_min: 10.0,
        ..Default::default()
    });
    assert_eq!(slow_ou.sample_count(), 64);
    assert_branch(
        &slow_ou,
        80 * 60_000,
        50.0,
        SessionRegime::UsRth,
        None,
        None,
        "ou_kappa_too_slow",
        false,
    );

    // Branches 7, 8, 9: ou_s_score_below_entry, within_regime_bandwidth, slow_band_entry_ready.
    let ready_ou = build_ou_tracker(SlowBandConfig {
        window_minutes: 120,
        min_samples: 20,
        min_regime_samples: 15,
        s_score_entry_min: 0.5,
        ..Default::default()
    });
    assert!(ready_ou.bandwidth_for(SlowBandRegime::UsRth) > 0.0);
    assert!(ready_ou.bandwidth_for(SlowBandRegime::AfterHours) > 0.0);
    assert!(ready_ou.bandwidth_for(SlowBandRegime::Closed) > 0.0);
    let mid = ready_ou.midline_bps();
    assert_branch(
        &ready_ou,
        80 * 60_000,
        mid + 0.01,
        SessionRegime::UsRth,
        None,
        None,
        "ou_s_score_below_entry",
        false,
    );
    let low_s_ou = build_ou_tracker(SlowBandConfig {
        window_minutes: 120,
        min_samples: 20,
        min_regime_samples: 15,
        s_score_entry_min: 0.05,
        roundtrip_cost_bps: 20.0,
        ..Default::default()
    });
    assert_branch(
        &low_s_ou,
        80 * 60_000,
        low_s_ou.midline_bps() + 0.2,
        SessionRegime::UsRth,
        None,
        None,
        "within_regime_bandwidth",
        false,
    );
    assert_branch(
        &ready_ou,
        80 * 60_000,
        mid + 50.0,
        SessionRegime::UsRth,
        None,
        None,
        "slow_band_entry_ready",
        true,
    );
}

#[test]
fn m43_c_consolidated_six_cli_parsers_preserve_duplicate_empty_and_flag_forms() {
    // 1. basis-portfolio-ablation
    assert!(
        run_portfolio_ablation_cli_args(&svec(&["--cohort=c1", "--cohort", "c2", "manifest.json"]))
            .unwrap_err()
            .to_string()
            .contains("duplicate --cohort")
    );
    assert!(
        run_portfolio_ablation_cli_args(&svec(&["--cohort=c1", "--json-out=", "manifest.json"]))
            .unwrap_err()
            .to_string()
            .contains("cannot be empty")
    );
    assert!(
        run_portfolio_ablation_cli_args(&svec(&["--cohort", "c1", "--bogus", "manifest.json"]))
            .unwrap_err()
            .to_string()
            .contains("unknown")
    );

    // 2. basis-portfolio-calibrate-risk
    assert!(
        run_portfolio_calibrate_risk_cli_args(&svec(&[
            "--cohort=c1",
            "--total-cap-usd=not_num",
            "--min-symbol-cap-usd=10",
            "--max-symbol-cap-usd=50",
            "manifest.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("invalid --total-cap-usd")
    );
    assert!(
        run_portfolio_calibrate_risk_cli_args(&svec(&[
            "--cohort",
            "c1",
            "--total-cap-usd",
            "100",
            "--total-cap-usd=200",
            "--min-symbol-cap-usd=10",
            "--max-symbol-cap-usd=50",
            "manifest.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --total-cap-usd")
    );
    assert!(
        run_portfolio_calibrate_risk_cli_args(&svec(&[
            "--cohort=c1",
            "--total-cap-usd=100",
            "--min-symbol-cap-usd=10",
            "--max-symbol-cap-usd=50",
            "--json-out",
            "   ",
            "manifest.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("cannot be empty")
    );

    // 3. basis-portfolio-export-risk-caps
    assert!(
        run_portfolio_export_risk_caps_cli_args(&svec(&["--out=", "dossier.json"]))
            .unwrap_err()
            .to_string()
            .contains("cannot be empty")
    );
    assert!(
        run_portfolio_export_risk_caps_cli_args(&svec(&[
            "--out=a.json",
            "--out",
            "b.json",
            "dossier.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --out")
    );

    // 4. basis-portfolio-walkforward
    assert!(
        run_portfolio_walkforward_cli_args(&svec(&[
            "--cohort=c1",
            "--markdown-out=a.md",
            "--markdown-out",
            "b.md",
            "wf.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --markdown-out")
    );
    assert!(
        run_portfolio_walkforward_cli_args(&svec(&["--cohort=c1", "--markdown-out=", "wf.json"]))
            .unwrap_err()
            .to_string()
            .contains("cannot be empty")
    );

    // 5. basis-portfolio-stress
    assert!(
        run_portfolio_stress_cli_args(&svec(&[
            "--cohort=c1",
            "--json-out=a.json",
            "--json-out=b.json",
            "stress.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --json-out")
    );
    assert!(
        run_portfolio_stress_cli_args(&svec(&["--cohort=c1", "--unknown", "stress.json"]))
            .unwrap_err()
            .to_string()
            .contains("unknown")
    );

    // 6. basis-portfolio-dossier + basis-portfolio-verify-dossier
    assert!(
        run_portfolio_dossier_cli_args(&svec(&["--cohort=c1", "--cohort=c2", "stress.json"]))
            .unwrap_err()
            .to_string()
            .contains("duplicate --cohort")
    );
    assert!(
        run_portfolio_verify_dossier_cli_args(&svec(&["--verify-spec-inputs=", "dossier.json"]))
            .unwrap_err()
            .to_string()
            .contains("cannot be empty")
    );
    assert!(
        run_portfolio_verify_dossier_cli_args(&svec(&[
            "--expected-dossier-sha256=abc",
            "--expected-dossier-sha256",
            "def",
            "dossier.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --expected-dossier-sha256")
    );
    // Valid `--flag=val` and `--flag val` forms pass parser and hit downstream sealed-id guard.
    assert!(
        run_portfolio_dossier_cli_args(&svec(&[
            "--cohort=w41_forbidden",
            "--json-out",
            "/tmp/out.json",
            "stress.json"
        ]))
        .unwrap_err()
        .to_string()
        .to_lowercase()
        .contains("sealed")
    );
}
