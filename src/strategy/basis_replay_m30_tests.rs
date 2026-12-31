//! Milestone 30 regression tests:
//! - Pillar 30A: Standard normal CDF / Acklam inverse CDF accuracy, Bailey & López de Prado
//!   expected max Sharpe null monotonicity (including huge `N = u64::MAX` zero-cancellation),
//!   Deflated Sharpe Ratio (DSR), deterministic paired circular block bootstrap, and three-tier
//!   `RETAIN` / `HOLD` / `ELIMINATE` promotion verdicts.
//! - Pillar 30B: End-to-end `WalkForwardSpec::promotion_policy` & CLI `--evaluate-promotion`
//!   integration, `ALEPH_MCUM_TRIALS` propagation into DSR `effective_trials_count`, Markdown
//!   audit table rendering, and serde backward compatibility.

use super::m25::seq_cfg;
use super::*;
use crate::strategy::basis_replay::ablation::{
    AblationArmReport, AblationBaselineDeltas, AblationKernelMetrics, DualKernelParityCheck,
    ParityTolerance, PortfolioAblationMatrixReport,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionAudit, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion, expected_max_sharpe_null, norm_cdf, norm_inv_cdf,
};
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, BasisPortfolioRiskCalibrationReport,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec, WalkForwardWindowReport,
    WalkForwardWindowSpec, aggregate_arms_across_windows, run_portfolio_walkforward_cli_args,
    run_walkforward_from_spec_file_with_options,
};
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapPlan, BasisPortfolioCapRequest, CorrMatrixDiagnostics,
};
use crate::strategy::portfolio_risk_apply::RiskCapBindingSummary;

fn mk_dummy_window_report(
    label: &str,
    arm_specs: &[(&str, f64, f64, f64, u64, bool)],
) -> WalkForwardWindowReport {
    // arm_specs: (name, equity_usd, traded_notional_usd, drawdown_usd, orphans, parity_ok)
    let mut arms = Vec::with_capacity(arm_specs.len());
    for &(name, eq, notional, dd, orphans, parity_ok) in arm_specs {
        let be = (notional > 0.0).then(|| (eq / notional) * 10_000.0);
        let sk = AblationKernelMetrics {
            total_entries_filled: 2,
            total_exits_filled: 2,
            portfolio_realized_pnl_usd: eq,
            portfolio_fees_usd: 0.05,
            portfolio_net_cash_usd: eq,
            portfolio_net_cash_with_realized_funding_usd: eq,
            portfolio_terminal_net_equity_delta_usd: eq,
            portfolio_traded_notional_usd: notional,
            portfolio_breakeven_extra_bps: be,
            peak_portfolio_gross_notional_usd: 200.0,
            max_portfolio_drawdown_usd: dd,
            total_delayed_order_misses: 0,
            total_single_leg_orphans: orphans,
            total_orphan_unwind_fills: 0,
            venue_cap_blocked_entries: 0,
            total_portfolio_downsized_entries: 0,
            total_imminent_funding_exits_emitted: 0,
            total_cap_rotation_exits_emitted: 0,
            rotation_attribution: None,
            applied_risk_cap_plan: None,
            symbol_equity_deltas: Vec::new(),
        };
        let parity = DualKernelParityCheck {
            entries_filled_match: parity_ok,
            exits_filled_match: parity_ok,
            imminent_exits_match: true,
            cap_rotation_exits_match: true,
            realized_pnl_abs_diff_usd: 0.0,
            fees_abs_diff_usd: 0.0,
            net_cash_abs_diff_usd: 0.0,
            net_cash_with_realized_funding_abs_diff_usd: 0.0,
            terminal_equity_abs_diff_usd: 0.0,
            traded_notional_abs_diff_usd: 0.0,
            breakeven_extra_bps_match: parity_ok,
            peak_gross_abs_diff_usd: 0.0,
            max_drawdown_abs_diff_usd: 0.0,
            delayed_order_misses_match: true,
            single_leg_orphans_match: true,
            orphan_unwind_fills_match: true,
            venue_cap_blocked_entries_match: true,
            downsized_entries_match: true,
            rotation_conservation_ok: parity_ok,
            rotation_attribution_parity_ok: parity_ok,
            applied_risk_cap_plan_match: true,
            symbol_equity_deltas_match: parity_ok,
            parity_passed: parity_ok,
        };
        arms.push(AblationArmReport {
            name: name.to_owned(),
            legacy: sk.clone(),
            same_kernel: sk,
            deltas_vs_baseline: AblationBaselineDeltas {
                delta_entries_filled: 0,
                delta_exits_filled: 0,
                delta_net_cash_usd: 0.0,
                delta_net_cash_with_funding_usd: 0.0,
                delta_terminal_equity_usd: 0.0,
                delta_max_drawdown_usd: 0.0,
            },
            parity,
        });
    }
    let all_parity = arms.iter().all(|a| a.parity.parity_passed);
    let all_cons = arms.iter().all(|a| a.parity.rotation_conservation_ok);
    WalkForwardWindowReport {
        window_label: label.to_owned(),
        eval_start_ms: 1_000,
        eval_end_ms: 2_000,
        drain_end_ms: 3_000,
        calibration: BasisPortfolioRiskCalibrationReport {
            cohort_label: label.to_owned(),
            symbol_count: 1,
            calibration_start_ms: 0,
            calibration_end_ms: 1_000,
            effective_bucket_cutoff_ms: 1_000,
            bucket_ms: 1_000,
            min_samples: 2,
            min_sigma_bps: 0.1,
            per_symbol_stats: Vec::new(),
            raw_corr_is_psd: true,
            raw_corr_min_eigenvalue: 1.0,
            fallback_pairs_count: 0,
            psd_shrinkage_alpha: 0.0,
            corr_diagnostics: CorrMatrixDiagnostics {
                dimension: 1,
                min_eigenvalue: 1.0,
                max_eigenvalue: 1.0,
                is_psd: true,
                condition_number: Some(1.0),
                pc1_variance_share: 1.0,
                eigenvalues: vec![1.0],
            },
            request: BasisPortfolioCapRequest::default(),
            plan: BasisPortfolioCapPlan {
                total_cap_usd: 100.0,
                allocated_total_usd: 100.0,
                stress_rho_floor: 0.7,
                base_portfolio_vol_bps: 1.0,
                stressed_portfolio_vol_bps: 1.0,
                vol_stress_multiplier: 1.0,
                max_stressed_risk_contribution: 1.0,
                stressed_corr: vec![vec![1.0]],
                allocations: Vec::new(),
            },
        },
        risk_cap_binding: RiskCapBindingSummary {
            total_symbols: 1,
            tightened_notional_symbols: 0,
            tightened_clip_symbols: 0,
            static_sum_max_notional_usd: 100.0,
            effective_sum_max_notional_usd: 100.0,
            max_single_symbol_tightening_ratio: 0.0,
        },
        ablation: PortfolioAblationMatrixReport {
            cohort_label: label.to_owned(),
            symbol_count: 1,
            all_parity_passed: all_parity,
            all_conservation_passed: all_cons,
            arms,
        },
    }
}

fn build_synthetic_wf(windows: Vec<WalkForwardWindowReport>) -> WalkForwardReport {
    let arms = aggregate_arms_across_windows(&windows).unwrap();
    let all_parity = windows.iter().all(|w| w.ablation.all_parity_passed);
    let all_cons = windows.iter().all(|w| w.ablation.all_conservation_passed);
    WalkForwardReport {
        cohort_label: "W34-W40_m30_synth".into(),
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        window_count: windows.len(),
        all_parity_passed: all_parity,
        all_conservation_passed: all_cons,
        promotion_audit: None,
        arms,
        windows,
    }
}

#[test]
fn m30_a_normal_math_dsr_monotonicity_and_three_tier_promotion_gates() {
    // (1) Standard normal CDF & Acklam inverse CDF accuracy across body and deep tails.
    assert!((norm_cdf(0.0) - 0.5).abs() < 1e-7);
    assert!((norm_cdf(1.959_963_984_540_054) - 0.975).abs() < 1e-6);
    assert!((norm_cdf(-1.959_963_984_540_054) - 0.025).abs() < 1e-6);
    for &p in &[
        1e-12,
        1e-6,
        0.001,
        0.025,
        0.1,
        0.5,
        0.9,
        0.975,
        0.999,
        1.0 - 1e-6,
    ] {
        let z = norm_inv_cdf(p).expect("valid p must invert cleanly");
        assert!(
            (norm_cdf(z) - p).abs() < 1e-6,
            "roundtrip failed at p={p}, z={z}, cdf={}",
            norm_cdf(z)
        );
    }
    assert!(norm_inv_cdf(0.0).is_none());
    assert!(norm_inv_cdf(1.0).is_none());
    assert!(norm_inv_cdf(f64::NAN).is_none());
    assert!(norm_cdf(f64::NAN).is_nan());
    assert_eq!(norm_cdf(f64::INFINITY), 1.0);
    assert_eq!(norm_cdf(f64::NEG_INFINITY), 0.0);

    // (2) Expected max Sharpe null is strictly monotone in N_trials and survives u64::MAX!
    let sr1 = expected_max_sharpe_null(1, 0.5).unwrap();
    let sr10 = expected_max_sharpe_null(10, 0.5).unwrap();
    let sr1000 = expected_max_sharpe_null(1_000, 0.5).unwrap();
    let sr_huge = expected_max_sharpe_null(u64::MAX, 0.5).unwrap();
    assert_eq!(sr1, 0.0);
    assert!(sr1 < sr10 && sr10 < sr1000 && sr1000 < sr_huge && sr_huge.is_finite());

    // (3) 7-window synthetic study exercising ALL 3 verdicts simultaneously:
    // - baseline_fifo: moderate positive equity (+1.0..+2.0) -> RETAIN (or HOLD under high trials)
    // - strong_candidate: strictly beats baseline on every window (+4.5..+5.5, BE > 4 bp) -> RETAIN
    // - noisy_hold: positive equity & BE >= 0.25bp, but barely beats baseline -> HOLD
    // - parity_broken: great equity, parity_passed=false -> ELIMINATE
    // - orphan_breach: great equity, 1 orphan (>0) -> ELIMINATE
    // - negative_eq: losing equity -> ELIMINATE
    let base_eqs = [1.0, 1.5, 0.8, 1.4, 1.2, 1.6, 1.1];
    let strong_eqs = [4.8, 5.4, 4.5, 5.2, 5.0, 5.6, 4.9];
    let noisy_eqs = [0.6, 1.9, 0.4, 1.8, 0.7, 2.0, 0.5];
    let windows: Vec<WalkForwardWindowReport> = (0..7)
        .map(|i| {
            mk_dummy_window_report(
                &format!("W{}", 34 + i),
                &[
                    ("baseline_fifo", base_eqs[i], 10_000.0, 0.5, 0, true),
                    ("strong_candidate", strong_eqs[i], 10_000.0, 0.4, 0, true),
                    ("noisy_hold", noisy_eqs[i], 10_000.0, 0.5, 0, true),
                    ("parity_broken", strong_eqs[i], 10_000.0, 0.3, 0, i != 3),
                    (
                        "orphan_breach",
                        strong_eqs[i],
                        10_000.0,
                        0.3,
                        u64::from(i == 2),
                        true,
                    ),
                    ("negative_eq", -1.5, 10_000.0, 2.0, 0, true),
                ],
            )
        })
        .collect();
    let report = build_synthetic_wf(windows);
    let policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_stitched_drawdown_usd: 20.0,
        max_window_drawdown_usd: 10.0,
        max_total_orphans: 0,
        min_dsr_prob: 0.95,
        min_prob_beat_baseline: 0.90,
        bootstrap_samples: 1_000,
        bootstrap_block_len: 2,
        bootstrap_seed: 42,
        historical_trial_sr_std: None,
        ..WalkForwardPromotionPolicy::default()
    };

    let audit_low_trials = evaluate_walkforward_promotion(&report, Some(10), &policy).unwrap();
    let audit_repeat = evaluate_walkforward_promotion(&report, Some(10), &policy).unwrap();
    assert_eq!(
        audit_low_trials, audit_repeat,
        "paired bootstrap & DSR audit must be bit-for-bit deterministic"
    );
    assert_eq!(
        audit_low_trials.recommended_overall_verdict,
        PromotionVerdict::Retain
    );
    assert_eq!(
        audit_low_trials.best_retained_arm.as_deref(),
        Some("strong_candidate")
    );
    assert_eq!(audit_low_trials.arms[0].prob_beat_baseline, None);
    assert_eq!(audit_low_trials.arms[1].verdict, PromotionVerdict::Retain);
    assert!(audit_low_trials.arms[1].prob_beat_baseline.unwrap() >= 0.99);
    assert!(audit_low_trials.arms[1].delta_eq_ci90_low_usd > 0.0);
    assert_eq!(audit_low_trials.arms[2].verdict, PromotionVerdict::Hold);
    assert_eq!(
        audit_low_trials.arms[3].verdict,
        PromotionVerdict::Eliminate
    );
    assert!(
        audit_low_trials.arms[3]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("parity"))
    );
    assert_eq!(
        audit_low_trials.arms[4].verdict,
        PromotionVerdict::Eliminate
    );
    assert!(
        audit_low_trials.arms[4]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("orphan"))
    );
    assert_eq!(
        audit_low_trials.arms[5].verdict,
        PromotionVerdict::Eliminate
    );

    // Increasing m_cum_trials strictly lowers DSR probability!
    let audit_high_trials =
        evaluate_walkforward_promotion(&report, Some(100_000), &policy).unwrap();
    assert!(
        audit_high_trials.arms[0].dsr_prob.unwrap() < audit_low_trials.arms[0].dsr_prob.unwrap(),
        "higher m_cum_trials must strictly tighten DSR probability"
    );

    // Insufficient windows (< min_windows) downgrades strong_candidate from RETAIN to HOLD!
    let mut strict_win_policy = policy;
    strict_win_policy.min_windows = 10;
    let audit_few = evaluate_walkforward_promotion(&report, Some(10), &strict_win_policy).unwrap();
    assert_eq!(audit_few.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        audit_few.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("insufficient_windows"))
    );
    assert_eq!(
        audit_few.recommended_overall_verdict,
        PromotionVerdict::Hold
    );
    assert_eq!(audit_few.best_retained_arm, None);

    // Invalid policy bounds & m_cum_trials=Some(0) fail closed.
    assert!(evaluate_walkforward_promotion(&report, Some(0), &policy).is_err());
    let mut bad_policy = policy;
    bad_policy.bootstrap_samples = 10;
    assert!(bad_policy.validate().is_err());
    bad_policy.bootstrap_samples = 1_000;
    bad_policy.min_dsr_prob = 1.0;
    assert!(bad_policy.validate().is_err());
    bad_policy.min_dsr_prob = 0.95;
    bad_policy.historical_trial_sr_std = Some(-0.1);
    assert!(bad_policy.validate().is_err());

    // Two-arm study (near-zero baseline vs strong winner) MUST retain the strong winner without
    // treatment-effect contamination, while explicit historical_trial_sr_std tightens SR0.
    let two_arm_windows: Vec<WalkForwardWindowReport> = (0..7)
        .map(|i| {
            let base_i = if i % 2 == 0 { 0.2 } else { -0.15 };
            mk_dummy_window_report(
                &format!("W{}", 34 + i),
                &[
                    ("baseline", base_i, 10_000.0, 0.5, 0, true),
                    ("strong_winner", strong_eqs[i], 10_000.0, 0.4, 0, true),
                ],
            )
        })
        .collect();
    let two_arm_report = build_synthetic_wf(two_arm_windows);
    let two_arm_audit = evaluate_walkforward_promotion(&two_arm_report, Some(25), &policy).unwrap();
    assert_eq!(two_arm_audit.arms[1].verdict, PromotionVerdict::Retain);
    let mut hist_policy = policy;
    hist_policy.historical_trial_sr_std = Some(1.5);
    let hist_audit =
        evaluate_walkforward_promotion(&two_arm_report, Some(25), &hist_policy).unwrap();
    assert!(
        hist_audit.arms[1].sr0_null_threshold.unwrap()
            > two_arm_audit.arms[1].sr0_null_threshold.unwrap(),
        "explicit historical_trial_sr_std must raise SR0 threshold"
    );

    // Broken baseline parity MUST force non-baseline arms to HOLD (never RETAIN vs corrupted baseline).
    let broken_base_windows: Vec<WalkForwardWindowReport> = (0..7)
        .map(|i| {
            mk_dummy_window_report(
                &format!("W{}", 34 + i),
                &[
                    ("baseline", base_eqs[i], 10_000.0, 0.5, 0, i != 1),
                    ("strong_winner", strong_eqs[i], 10_000.0, 0.4, 0, true),
                ],
            )
        })
        .collect();
    let broken_base_report = build_synthetic_wf(broken_base_windows);
    let broken_base_audit =
        evaluate_walkforward_promotion(&broken_base_report, Some(10), &policy).unwrap();
    assert_eq!(
        broken_base_audit.arms[0].verdict,
        PromotionVerdict::Eliminate
    );
    assert_eq!(broken_base_audit.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        broken_base_audit.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("baseline_parity"))
    );
}

#[test]
fn m30_b_cli_evaluate_promotion_markdown_mcum_propagation_and_backcompat() {
    let dir = std::env::temp_dir().join(format!("alephtx_m30_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mk_line = |now_ms: u64, basis_bps: f64, sym: &str| {
        let p_mid = 100.0 * (1.0 + basis_bps / 10_000.0);
        let pb = format!("{:.6}", p_mid - 0.005);
        let pa = format!("{:.6}", p_mid + 0.005);
        serde_json::json!({
            "now_ms": now_ms,
            "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
            "equity_session": null,
            "legs": [
                {
                    "book": {
                        "market": format!("io:{sym}"),
                        "timestamp_ms": now_ms,
                        "tradable": true,
                        "bids": [{ "price": pb, "contracts": "20" }],
                        "asks": [{ "price": pa, "contracts": "20" }],
                        "available_notional": "2000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                },
                {
                    "book": {
                        "market": sym,
                        "timestamp_ms": now_ms,
                        "tradable": true,
                        "bids": [{ "price": "99.995", "contracts": "20" }],
                        "asks": [{ "price": "100.005", "contracts": "20" }],
                        "available_notional": "2000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                }
            ]
        })
        .to_string()
    };

    let mut windows = Vec::new();
    for w_idx in 0_u64..2 {
        let base_t = 1_000 + w_idx * 120_000;
        let win = ReplayWindowSpec {
            warmup_start_ms: base_t,
            eval_start_ms: base_t + 70_000,
            eval_end_ms: base_t + 95_000,
            drain_end_ms: base_t + 100_000,
        };
        let cfg = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
        let c_mu = dir.join(format!("w{w_idx}_mu_cfg.json"));
        let c_nv = dir.join(format!("w{w_idx}_nv_cfg.json"));
        std::fs::write(&c_mu, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
        std::fs::write(&c_nv, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        let t_mu = dir.join(format!("w{w_idx}_mu.ndjson"));
        let t_nv = dir.join(format!("w{w_idx}_nv.ndjson"));
        let mu_w = [0.0, 1.0, -1.0, 1.2, -0.8, 1.0, -0.6];
        let nv_w = [0.0, 18.0, -16.0, 20.0, -14.0, 22.0, -18.0];
        let eval_shift = if w_idx == 0 { -18.0 } else { -24.0 };
        for (p, sym, w_bps) in [(&t_mu, "MU", &mu_w), (&t_nv, "NVDA", &nv_w)] {
            let mut lines: Vec<String> = w_bps
                .iter()
                .enumerate()
                .map(|(b, &bp)| mk_line(base_t + 500 + (b as u64) * 10_000, bp, sym))
                .collect();
            lines.push(mk_line(base_t + 72_000, eval_shift, sym));
            lines.push(mk_line(base_t + 82_000, 0.0, sym));
            lines.push(mk_line(base_t + 96_000, 0.0, sym));
            std::fs::write(p, lines.join("\n") + "\n").unwrap();
        }
        let manifest = PortfolioReplayManifest {
            min_m_cum_trials: Some(250),
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "MU".into(),
                    venue_pair: "entropy_lighter".into(),
                    config_path: c_mu,
                    tape_path: t_mu,
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "NVDA".into(),
                    venue_pair: "entropy_lighter".into(),
                    config_path: c_nv,
                    tape_path: t_nv,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mp = dir.join(format!("w{w_idx}_manifest.json"));
        std::fs::write(&mp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        windows.push(WalkForwardWindowSpec {
            window_label: format!("W{}", 34 + w_idx),
            manifest_path: mp,
            calibration_manifest_path: None,
            ..Default::default()
        });
    }

    let spec = WalkForwardSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        calibration: BasisPortfolioRiskCalibrationConfig {
            total_cap_usd: 200.0,
            min_symbol_cap_usd: 25.0,
            max_symbol_cap_usd: 180.0,
            clip_fraction: 0.5,
            stress_rho_floor: 0.70,
            bucket_ms: 10_000,
            min_samples: 5,
            min_sigma_bps: 0.10,
            calibration_end_ms: None,
        },
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        promotion_policy: None,
        windows,
    };
    let spec_p = dir.join("wf_spec.json");
    std::fs::write(&spec_p, serde_json::to_string_pretty(&spec).unwrap()).unwrap();

    // Without --evaluate-promotion (and promotion_policy=None): omitted from JSON!
    let (plain_rep, _) = run_walkforward_from_spec_file_with_options(
        "W34-W35_plain",
        &spec_p,
        false,
        false,
        None,
        ParityTolerance::default(),
    )
    .unwrap();
    assert!(plain_rep.promotion_audit.is_none());
    assert!(
        !serde_json::to_string(&plain_rep)
            .unwrap()
            .contains("promotion_audit")
    );

    // With CLI `--evaluate-promotion`: computes DSR using manifest's min_m_cum_trials (250)
    // and appends the promotion audit Markdown table cleanly!
    let md_out = dir.join("wf_promo.md");
    let args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m30_promo",
        "--strict-parity",
        "--evaluate-promotion",
        "--markdown-out",
        md_out.to_str().unwrap(),
        spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let val = run_portfolio_walkforward_cli_args(&args)
        .expect("CLI walkforward --evaluate-promotion must pass");
    assert_eq!(val["m_cum_trials_applied"], serde_json::json!(250));
    let promo: WalkForwardPromotionAudit =
        serde_json::from_value(val["promotion_audit"].clone()).unwrap();
    assert_eq!(promo.effective_trials_count, 250);
    assert_eq!(promo.window_count, 2);
    // Default min_windows=5 > 2 => overall verdict MUST be HOLD (fail-closed on small window count!)
    assert_eq!(promo.recommended_overall_verdict, PromotionVerdict::Hold);
    assert_eq!(promo.best_retained_arm, None);

    let md = std::fs::read_to_string(&md_out).unwrap();
    assert!(md.contains("## Statistical Promotion Gate Audit"));
    assert!(md.contains("N_trials=250"));
    assert!(md.contains("| Arm | Verdict | SR | DSR | P(>Base) | dEq CI90(\\$) | Gate Notes |"));
    assert!(md.contains("| HOLD |"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m30_r2_tampered_aggregates_negative_uplift_overflow_and_policy_floors() {
    let policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_stitched_drawdown_usd: 20.0,
        max_window_drawdown_usd: 10.0,
        max_total_orphans: 0,
        min_dsr_prob: 0.95,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 1_000,
        bootstrap_block_len: 1,
        bootstrap_seed: 42,
        historical_trial_sr_std: None,
        ..WalkForwardPromotionPolicy::default()
    };

    // [P1-2] Policy probability thresholds < 0.50 must fail closed.
    let mut sub_half = policy;
    sub_half.min_dsr_prob = 0.49;
    assert!(sub_half.validate().is_err());
    sub_half.min_dsr_prob = 0.95;
    sub_half.min_prob_beat_baseline = 0.49;
    assert!(sub_half.validate().is_err());

    // [P1-1] Forged report.arms or top-level parity/conservation summaries MUST fail closed.
    let base_eqs = [1.0, 1.5, 0.8, 1.4, 1.2, 1.6, 1.1];
    let strong_eqs = [4.8, 5.4, 4.5, 5.2, 5.0, 5.6, 4.9];
    let windows: Vec<WalkForwardWindowReport> = (0..7)
        .map(|i| {
            mk_dummy_window_report(
                &format!("W{}", 34 + i),
                &[
                    ("baseline", base_eqs[i], 10_000.0, 0.5, 0, true),
                    ("candidate", strong_eqs[i], 10_000.0, 0.4, 0, true),
                ],
            )
        })
        .collect();
    let clean = build_synthetic_wf(windows);
    assert!(evaluate_walkforward_promotion(&clean, Some(10), &policy).is_ok());

    // Tamper 1: window[2] has 2 orphans & 100 USD drawdown while report.arms[1] hides them.
    let mut forged_risk = clean.clone();
    forged_risk.windows[2].ablation.arms[1]
        .same_kernel
        .total_single_leg_orphans = 2;
    forged_risk.windows[2].ablation.arms[1]
        .same_kernel
        .max_portfolio_drawdown_usd = 100.0;
    assert!(
        evaluate_walkforward_promotion(&forged_risk, Some(10), &policy).is_err(),
        "stale/forged report.arms hiding window orphans & drawdown must fail closed"
    );

    // Tamper 2: negative window equities masked by forged positive cumulative equity in report.arms.
    let mut forged_eq = clean.clone();
    for w in &mut forged_eq.windows {
        w.ablation.arms[1]
            .same_kernel
            .portfolio_terminal_net_equity_delta_usd = -5.0;
    }
    assert!(
        evaluate_walkforward_promotion(&forged_eq, Some(10), &policy).is_err(),
        "forged positive report.arms equity contradicting negative windows must fail closed"
    );

    // Tamper 3: top-level report.all_parity_passed disagrees with arms.
    let mut forged_top = clean;
    forged_top.all_parity_passed = false;
    assert!(
        evaluate_walkforward_promotion(&forged_top, Some(10), &policy).is_err(),
        "inconsistent top-level all_parity_passed must fail closed"
    );

    // [P1-2] Non-baseline arm with high DSR & P(>Base) >= 0.50 on a left-skewed delta series
    // (realized cumulative uplift -0.10 < 0, bootstrap P(>Base) = 0.540 >= 0.50) MUST NOT achieve
    // RETAIN and must fail closed to HOLD solely via `non_positive_uplift_vs_baseline`!
    let deltas = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.5, -0.5, -7.1]; // sum = -0.10
    let cand_trailing = [4.0, 4.2, 3.8, 4.1, 3.9, 4.3, 3.7, 4.0, 3.9, 4.1]; // sum = +40.00
    let skew_windows: Vec<WalkForwardWindowReport> = (0..10)
        .map(|i| {
            let base_i = cand_trailing[i] - deltas[i]; // sum = +40.10
            mk_dummy_window_report(
                &format!("W{}", 30 + i),
                &[
                    ("baseline", base_i, 10_000.0, 0.4, 0, true),
                    ("candidate", cand_trailing[i], 10_000.0, 0.4, 0, true),
                ],
            )
        })
        .collect();
    let skew_report = build_synthetic_wf(skew_windows);
    let skew_audit = evaluate_walkforward_promotion(&skew_report, Some(10), &policy).unwrap();
    assert!(
        skew_audit.arms[1].prob_beat_baseline.unwrap() >= 0.50,
        "left-skewed fixture should have P(>Base) >= 0.50, got {:?}",
        skew_audit.arms[1].prob_beat_baseline
    );
    assert!(skew_audit.arms[1].dsr_prob.unwrap() >= policy.min_dsr_prob);
    assert_eq!(skew_audit.arms[1].verdict, PromotionVerdict::Hold);
    assert_eq!(
        skew_audit.arms[1].hold_reasons,
        vec!["non_positive_uplift_vs_baseline".to_owned()],
        "candidate trailing baseline on realized cumulative equity must HOLD via uplift gate"
    );

    // [P1-2] Finite window sum (5e307 + 4.0 < f64::MAX) that overflows to +inf/NaN under bootstrap
    // resampling (picking 5e307 >= 4 times) MUST fail closed inside the bootstrap loop!
    let huge_windows: Vec<WalkForwardWindowReport> = (0..5)
        .map(|i| {
            let eq = if i == 0 { 5e307 } else { 1.0 };
            mk_dummy_window_report(
                &format!("W{}", 34 + i),
                &[
                    ("baseline", eq, 10_000.0, 0.1, 0, true),
                    ("candidate", eq, 10_000.0, 0.1, 0, true),
                ],
            )
        })
        .collect();
    let huge_report = build_synthetic_wf(huge_windows);
    assert!(
        huge_report.arms[0]
            .cumulative_terminal_equity_usd
            .is_finite()
    );
    let overflow_err = evaluate_walkforward_promotion(&huge_report, Some(10), &policy)
        .expect_err("bootstrap sum overflow to +inf/NaN must fail closed");
    assert!(
        overflow_err.to_string().contains("non-finite bootstrap"),
        "expected bootstrap overflow error, got: {overflow_err}"
    );
}
