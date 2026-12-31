//! Milestone 31 offline regression tests:
//! - Pillar 31A: Combinatorial Purged Cross-Validation / Probability of Backtest Overfitting
//!   (`CSCV / PBO`), `PriorWindow` symmetric boundary embargo purging, sampled large-`K`
//!   determinism, and `WalkForwardPromotionPolicy::max_pbo` + `WalkForwardPromotionOverrides`.
//! - Pillar 31B: In-memory zero-disk-mutation Attack-5 cost & latency stress-envelope runner and
//!   `cross_venue basis-portfolio-stress` CLI end-to-end verification.

use super::m25::seq_cfg;
use super::*;
use crate::strategy::basis_replay::ablation::{
    AblationArmReport, AblationBaselineDeltas, AblationKernelMetrics, DualKernelParityCheck,
    ParityTolerance, PortfolioAblationMatrixReport,
};
use crate::strategy::basis_replay::pbo::{
    PboObjective, WalkForwardPboConfig, evaluate_walkforward_cscv_pbo,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, BasisPortfolioRiskCalibrationReport,
};
use crate::strategy::basis_replay::stress::{
    WalkForwardStressReport, WalkForwardStressScenario, WalkForwardStressSpec,
    default_attack5_scenarios, run_portfolio_stress_cli_args,
    run_walkforward_stress_from_spec_file_with_options,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec, WalkForwardWindowReport,
    WalkForwardWindowSpec, aggregate_arms_across_windows,
};
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapPlan, BasisPortfolioCapRequest, CorrMatrixDiagnostics,
};
use crate::strategy::portfolio_risk_apply::RiskCapBindingSummary;

pub(super) fn mk_pbo_window_report(
    label: &str,
    arm_specs: &[(&str, f64, bool)],
) -> WalkForwardWindowReport {
    let mut arms = Vec::with_capacity(arm_specs.len());
    let base_eq = arm_specs[0].1;
    for &(name, eq, parity_ok) in arm_specs {
        let traded = 10_000.0;
        let be = Some((eq / traded) * 10_000.0);
        let m = AblationKernelMetrics {
            total_entries_filled: 4,
            total_exits_filled: 4,
            portfolio_realized_pnl_usd: eq + 0.1,
            portfolio_fees_usd: 0.1,
            portfolio_net_cash_usd: eq,
            portfolio_net_cash_with_realized_funding_usd: eq,
            portfolio_terminal_net_equity_delta_usd: eq,
            portfolio_traded_notional_usd: traded,
            portfolio_breakeven_extra_bps: be,
            peak_portfolio_gross_notional_usd: 100.0,
            max_portfolio_drawdown_usd: 0.3,
            total_delayed_order_misses: 0,
            total_single_leg_orphans: 0,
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
            imminent_exits_match: parity_ok,
            cap_rotation_exits_match: parity_ok,
            realized_pnl_abs_diff_usd: 0.0,
            fees_abs_diff_usd: 0.0,
            net_cash_abs_diff_usd: 0.0,
            net_cash_with_realized_funding_abs_diff_usd: 0.0,
            terminal_equity_abs_diff_usd: 0.0,
            traded_notional_abs_diff_usd: 0.0,
            breakeven_extra_bps_match: parity_ok,
            peak_gross_abs_diff_usd: 0.0,
            max_drawdown_abs_diff_usd: 0.0,
            delayed_order_misses_match: parity_ok,
            single_leg_orphans_match: parity_ok,
            orphan_unwind_fills_match: parity_ok,
            venue_cap_blocked_entries_match: parity_ok,
            downsized_entries_match: parity_ok,
            rotation_conservation_ok: parity_ok,
            rotation_attribution_parity_ok: parity_ok,
            applied_risk_cap_plan_match: parity_ok,
            symbol_equity_deltas_match: parity_ok,
            parity_passed: parity_ok,
        };
        arms.push(AblationArmReport {
            name: name.to_owned(),
            legacy: m.clone(),
            same_kernel: m,
            deltas_vs_baseline: AblationBaselineDeltas {
                delta_entries_filled: 0,
                delta_exits_filled: 0,
                delta_net_cash_usd: eq - base_eq,
                delta_net_cash_with_funding_usd: eq - base_eq,
                delta_terminal_equity_usd: eq - base_eq,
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
            bucket_ms: 10_000,
            min_samples: 5,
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

pub(super) fn build_wf(
    mode: WalkForwardCalibrationMode,
    windows: Vec<WalkForwardWindowReport>,
) -> WalkForwardReport {
    let arms = aggregate_arms_across_windows(&windows).unwrap();
    let all_parity = windows.iter().all(|w| w.ablation.all_parity_passed);
    let all_cons = windows.iter().all(|w| w.ablation.all_conservation_passed);
    WalkForwardReport {
        cohort_label: "W30-W37_m31_pbo".into(),
        calibration_mode: mode,
        window_count: windows.len(),
        all_parity_passed: all_parity,
        all_conservation_passed: all_cons,
        promotion_audit: None,
        arms,
        windows,
    }
}

#[test]
fn m31_a_cscv_pbo_overfit_vs_robust_prior_window_embargo_and_promotion_gate() {
    // (1) Robust 8-window study: strong_arm dominates every window -> PBO == 0.0, exact C(8,4)=70.
    // Include a broken-parity arm with huge fake equity to confirm it is excluded from PBO.
    let base_8 = [1.0, 1.4, 0.9, 1.3, 1.1, 1.5, 1.0, 1.2];
    let strong_8 = [5.1, 5.5, 4.9, 5.3, 5.0, 5.6, 5.2, 5.4];
    let weak_8 = [0.2, 0.6, 0.1, 0.5, 0.3, 0.7, 0.2, 0.4];
    let robust_windows: Vec<WalkForwardWindowReport> = (0..8)
        .map(|i| {
            mk_pbo_window_report(
                &format!("W{}", 30 + i),
                &[
                    ("baseline", base_8[i], true),
                    ("strong_arm", strong_8[i], true),
                    ("weak_arm", weak_8[i], true),
                    ("broken_parity", 999.0 + (i as f64), i != 2),
                ],
            )
        })
        .collect();
    let robust_wf = build_wf(WalkForwardCalibrationMode::WarmupSelf, robust_windows);

    let pbo_cfg = WalkForwardPboConfig::default();
    let robust_pbo = evaluate_walkforward_cscv_pbo(&robust_wf, &pbo_cfg)
        .unwrap()
        .expect("8-window 3-eligible-arm study must produce PBO audit");
    assert!(robust_pbo.exhaustive);
    assert_eq!(robust_pbo.total_splits_evaluated, 70); // C(8, 4)
    assert_eq!(robust_pbo.eligible_arm_count, 3); // broken_parity excluded!
    assert_eq!(robust_pbo.effective_embargo_windows, 0);
    assert_eq!(robust_pbo.pbo, 0.0);
    assert_eq!(robust_pbo.prob_oos_loss, 0.0);
    assert!(robust_pbo.mean_logit > 0.5);
    assert_eq!(robust_pbo.arm_selection_stats[1].name, "strong_arm");
    assert_eq!(robust_pbo.arm_selection_stats[1].is_win_count, 70);
    assert!(
        robust_pbo
            .arm_selection_stats
            .iter()
            .all(|s| s.name != "broken_parity")
    );

    // (2) Overfit 8-window study: 4 "specialist" arms each spike ONLY on 2 disjoint windows and
    // lose on the other 6 windows. Whichever wins IS flips to bottom-half OOS -> high PBO > 0.65!
    let overfit_windows: Vec<WalkForwardWindowReport> = (0..8)
        .map(|i| {
            let s = |k: usize| {
                if i / 2 == k {
                    8.0 + 0.1 * (i as f64)
                } else {
                    -1.2 - 0.05 * ((i + k) as f64)
                }
            };
            mk_pbo_window_report(
                &format!("W{}", 30 + i),
                &[
                    ("spec_0", s(0), true),
                    ("spec_1", s(1), true),
                    ("spec_2", s(2), true),
                    ("spec_3", s(3), true),
                ],
            )
        })
        .collect();
    let overfit_wf = build_wf(WalkForwardCalibrationMode::WarmupSelf, overfit_windows);
    let overfit_pbo = evaluate_walkforward_cscv_pbo(
        &overfit_wf,
        &WalkForwardPboConfig {
            objective: PboObjective::MeanWindowEquity,
            ..WalkForwardPboConfig::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(
        overfit_pbo.pbo >= 0.65,
        "rotating overfit specialists must yield high PBO, got {}",
        overfit_pbo.pbo
    );
    assert!(overfit_pbo.mean_logit < 0.0);
    assert!(overfit_pbo.prob_oos_loss > 0.5);

    // (3) PriorWindow calibration mode: explicit embargo=0 MUST FAIL CLOSED; default None auto-
    // enforces embargo=1, purges boundary OOS windows, and skips splits with <2 surviving OOS!
    let mut prior_wf = robust_wf.clone();
    prior_wf.calibration_mode = WalkForwardCalibrationMode::PriorWindow;
    assert!(
        evaluate_walkforward_cscv_pbo(
            &prior_wf,
            &WalkForwardPboConfig {
                embargo_windows: Some(0),
                ..WalkForwardPboConfig::default()
            }
        )
        .is_err(),
        "PriorWindow CSCV with embargo_windows=Some(0) must fail closed"
    );
    let prior_pbo = evaluate_walkforward_cscv_pbo(&prior_wf, &WalkForwardPboConfig::default())
        .unwrap()
        .expect("8-window PriorWindow with embargo=1 still has valid contiguous splits");
    assert_eq!(prior_pbo.effective_embargo_windows, 1);
    assert!(prior_pbo.skipped_splits_due_to_purge > 0);
    assert!(prior_pbo.total_splits_evaluated > 0 && prior_pbo.total_splits_evaluated < 70);
    assert_eq!(prior_pbo.pbo, 0.0);

    // (4) Large-K (> 16) deterministic sampling via SplitMix64 (exhaustive == false).
    let windows_18: Vec<WalkForwardWindowReport> = (0..18)
        .map(|i| {
            let jitter = ((i % 3) as f64) * 0.15;
            mk_pbo_window_report(
                &format!("W{}", 10 + i),
                &[
                    ("baseline", 1.0 + jitter, true),
                    ("strong_arm", 4.5 + jitter, true),
                ],
            )
        })
        .collect();
    let wf_18 = build_wf(WalkForwardCalibrationMode::WarmupSelf, windows_18);
    let sample_cfg = WalkForwardPboConfig {
        max_combinations: 250,
        ..WalkForwardPboConfig::default()
    };
    let pbo_18_a = evaluate_walkforward_cscv_pbo(&wf_18, &sample_cfg)
        .unwrap()
        .unwrap();
    let pbo_18_b = evaluate_walkforward_cscv_pbo(&wf_18, &sample_cfg)
        .unwrap()
        .unwrap();
    assert!(!pbo_18_a.exhaustive);
    assert_eq!(pbo_18_a.total_splits_evaluated, 250);
    assert_eq!(pbo_18_a, pbo_18_b);
    assert_eq!(pbo_18_a.pbo, 0.0);

    // (5) WalkForwardPromotionPolicy::max_pbo gate integration:
    // - Robust study with max_pbo=Some(0.50) -> RETAIN + pbo_audit rendered in Markdown!
    // - Overfit study (or 3-window study where PBO is unavailable) -> HOLD!
    let promo_policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_stitched_drawdown_usd: 20.0,
        max_window_drawdown_usd: 10.0,
        max_total_orphans: 0,
        min_dsr_prob: 0.95,
        min_prob_beat_baseline: 0.90,
        bootstrap_samples: 500,
        bootstrap_block_len: 2,
        bootstrap_seed: 42,
        historical_trial_sr_std: None,
        max_pbo: Some(0.50),
        pbo_embargo_windows: None,
        pbo_objective: PboObjective::WindowSharpe,
        ..WalkForwardPromotionPolicy::default()
    };
    let robust_promo = evaluate_walkforward_promotion(&robust_wf, Some(10), &promo_policy).unwrap();
    assert_eq!(
        robust_promo.recommended_overall_verdict,
        PromotionVerdict::Retain
    );
    assert_eq!(
        robust_promo.best_retained_arm.as_deref(),
        Some("strong_arm")
    );
    assert!(robust_promo.pbo_audit.is_some());
    let md = robust_promo.summary_markdown();
    assert!(md.contains("## Combinatorial Purged CV / PBO Audit"));
    assert!(md.contains("| 8 | 3 | 0.000 |"));

    // 3-window study with max_pbo=Some(0.50) -> pbo_unavailable -> HOLD even with min_windows=3!
    let wf_3 = build_wf(
        WalkForwardCalibrationMode::WarmupSelf,
        robust_wf.windows[..3].to_vec(),
    );
    let mut small_pol = promo_policy;
    small_pol.min_windows = 3;
    let promo_3 = evaluate_walkforward_promotion(&wf_3, Some(5), &small_pol).unwrap();
    assert!(promo_3.pbo_audit.is_none());
    assert_eq!(promo_3.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        promo_3.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r == "pbo_unavailable")
    );

    // (6) WalkForwardPromotionOverrides preserves custom spec fields while merging --max-pbo.
    let custom_spec_pol = WalkForwardPromotionPolicy {
        min_windows: 9,
        min_dsr_prob: 0.99,
        ..WalkForwardPromotionPolicy::default()
    };
    let merged = WalkForwardPromotionOverrides {
        evaluate_promotion: true,
        max_pbo: Some(0.45),
        pbo_embargo_windows: Some(1),
        ..WalkForwardPromotionOverrides::default()
    }
    .resolve(Some(custom_spec_pol))
    .unwrap()
    .unwrap();
    assert_eq!(merged.min_windows, 9);
    assert_eq!(merged.min_dsr_prob, 0.99);
    assert_eq!(merged.max_pbo, Some(0.45));
    assert_eq!(merged.pbo_embargo_windows, Some(1));
}

#[test]
fn m31_b_attack5_walkforward_stress_cli_in_memory_survival_and_fail_closed_guards() {
    assert_eq!(default_attack5_scenarios().len(), 5);
    let dir = std::env::temp_dir().join(format!("alephtx_m31_stress_{}", std::process::id()));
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
    let mut orig_cfg_bytes = Vec::new();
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
        let cfg_str = serde_json::to_string_pretty(&cfg).unwrap();
        std::fs::write(&c_mu, &cfg_str).unwrap();
        std::fs::write(&c_nv, &cfg_str).unwrap();
        orig_cfg_bytes.push((c_mu.clone(), cfg_str.clone()));
        orig_cfg_bytes.push((c_nv.clone(), cfg_str));

        let t_mu = dir.join(format!("w{w_idx}_mu.ndjson"));
        let t_nv = dir.join(format!("w{w_idx}_nv.ndjson"));
        let mu_w = [0.0, 1.0, -1.0, 1.2, -0.8, 1.0, -0.6];
        let nv_w = [0.0, 18.0, -16.0, 20.0, -14.0, 22.0, -18.0];
        let eval_shift = if w_idx == 0 { -22.0 } else { -26.0 };
        for (p, sym, w_bps) in [(&t_mu, "MU", &mu_w), (&t_nv, "NVDA", &nv_w)] {
            let mut lines: Vec<String> = w_bps
                .iter()
                .enumerate()
                .map(|(b, &bp)| mk_line(base_t + 500 + (b as u64) * 10_000, bp, sym))
                .collect();
            lines.push(mk_line(base_t + 72_000, eval_shift, sym));
            lines.push(mk_line(base_t + 72_200, eval_shift, sym));
            lines.push(mk_line(base_t + 82_000, 0.0, sym));
            lines.push(mk_line(base_t + 82_200, 0.0, sym));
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

    let base_wf_spec = WalkForwardSpec {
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

    // (1) Passing stress suite (0bp/0ms, +0.25bp/leg, +100ms hedge delay) via CLI.
    let pass_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: base_wf_spec.clone(),
        target_arm: None,
        scenarios: vec![
            WalkForwardStressScenario::default(),
            WalkForwardStressScenario {
                label: "fee_plus_025bp".into(),
                extra_fee_bps_per_leg: 0.25,
                ..Default::default()
            },
            WalkForwardStressScenario {
                label: "hedge_delay_100ms".into(),
                add_hedge_order_delay_ms: 100,
                ..Default::default()
            },
        ],
    };
    let pass_spec_p = dir.join("stress_pass.json");
    std::fs::write(
        &pass_spec_p,
        serde_json::to_string_pretty(&pass_spec).unwrap(),
    )
    .unwrap();

    let md_out = dir.join("stress_pass.md");
    let json_out = dir.join("stress_pass.json.out");
    let args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m31_stress",
        "--strict-parity",
        "--require-survival",
        "--evaluate-promotion",
        "--max-pbo",
        "0.50",
        "--markdown-out",
        md_out.to_str().unwrap(),
        "--json-out",
        json_out.to_str().unwrap(),
        pass_spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let val = run_portfolio_stress_cli_args(&args)
        .expect("passing Attack-5 stress CLI with --strict-parity --require-survival must succeed");
    assert_eq!(val["m_cum_trials_applied"], serde_json::json!(250));
    let report: WalkForwardStressReport = serde_json::from_value(val).unwrap();
    assert_eq!(report.scenario_count, 3);
    assert!(report.all_scenarios_parity_passed);
    assert!(report.all_scenarios_conservation_passed);
    assert!(report.survived_all_scenarios);
    // Consistent target arm audited across all scenarios, and +0.25bp/leg strictly lowers equity.
    assert!(
        report.scenarios[1].target_cum_equity_usd < report.scenarios[0].target_cum_equity_usd,
        "additive fee stress must strictly reduce target equity ({} vs {})",
        report.scenarios[1].target_cum_equity_usd,
        report.scenarios[0].target_cum_equity_usd
    );
    for sc in &report.scenarios {
        assert_eq!(sc.target_arm_name, report.evaluated_target_arm);
        assert!(sc.walkforward.promotion_audit.is_some());
    }
    // Zero disk mutation of original window config files!
    for (cfg_path, orig) in &orig_cfg_bytes {
        assert_eq!(&std::fs::read_to_string(cfg_path).unwrap(), orig);
    }
    let md = std::fs::read_to_string(&md_out).unwrap();
    assert!(md.contains("## Attack-5 Stress Envelope Scorecard"));
    assert!(md.contains("SURVIVED"));
    assert!(md.contains("`fee_plus_025bp`"));

    // (2) Extreme fee stress (+25bp/leg) kills survival -> --require-survival fails closed!
    let kill_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: base_wf_spec.clone(),
        target_arm: Some(report.evaluated_target_arm.clone()),
        scenarios: vec![
            WalkForwardStressScenario::default(),
            WalkForwardStressScenario {
                label: "fee_plus_25bp_kill".into(),
                extra_fee_bps_per_leg: 25.0,
                ..Default::default()
            },
        ],
    };
    let kill_spec_p = dir.join("stress_kill.json");
    std::fs::write(
        &kill_spec_p,
        serde_json::to_string_pretty(&kill_spec).unwrap(),
    )
    .unwrap();
    let (kill_rep, _) = run_walkforward_stress_from_spec_file_with_options(
        "W34-W35_kill",
        &kill_spec_p,
        false,
        WalkForwardPromotionOverrides::default(),
        None,
        ParityTolerance::default(),
    )
    .unwrap();
    assert!(!kill_rep.survived_all_scenarios);
    assert!(!kill_rep.scenarios[1].scenario_survived);
    assert_eq!(kill_rep.worst_scenario_label, "fee_plus_25bp_kill");
    assert!(kill_rep.summary_markdown().contains("BREAKER_KILLED"));

    let kill_cli_args: Vec<String> = vec![
        "--cohort",
        "W34-W35_kill",
        "--require-survival",
        kill_spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert!(
        run_portfolio_stress_cli_args(&kill_cli_args).is_err(),
        "--require-survival must fail closed when any stress scenario fails"
    );

    // (3) Fail-closed guards: sealed holdout cohort W41, duplicate labels, negative fee, unknown arm.
    let sealed_args: Vec<String> = vec!["--cohort", "W41_sealed", pass_spec_p.to_str().unwrap()]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(run_portfolio_stress_cli_args(&sealed_args).is_err());

    let mut dup_spec = pass_spec.clone();
    dup_spec.scenarios[1].label = "BASELINE_0BP_0MS".into();
    assert!(dup_spec.validate().is_err());

    let mut neg_fee_spec = pass_spec;
    neg_fee_spec.scenarios[1].extra_fee_bps_per_leg = -0.1;
    assert!(neg_fee_spec.validate().is_err());

    let missing_arm_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: base_wf_spec,
        target_arm: Some("nonexistent_arm".into()),
        scenarios: vec![WalkForwardStressScenario::default()],
    };
    let missing_p = dir.join("stress_missing_arm.json");
    std::fs::write(
        &missing_p,
        serde_json::to_string_pretty(&missing_arm_spec).unwrap(),
    )
    .unwrap();
    assert!(
        run_walkforward_stress_from_spec_file_with_options(
            "W34-W35_missing_arm",
            &missing_p,
            false,
            WalkForwardPromotionOverrides::default(),
            None,
            ParityTolerance::default(),
        )
        .is_err()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
