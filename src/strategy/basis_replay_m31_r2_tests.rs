//! Milestone 31 R2 regression tests closing all five Orbit Carbon High R1 findings:
//! - `[P1-1]` Zero OOS-to-IS lookahead filtering: inactive zero-trade (`[0,0,0]`) or constant-loss
//!   (`[-c,-c,-c]`) OOS winners are never silently dropped before IS selection (exact `PBO = 1.000`).
//! - `[P1-2]` Timestamp-based calibration-overlap purging for non-adjacent `PriorWindow` manifests
//!   and wide-warmup `WarmupSelf` windows.
//! - `[P1-3]` Reject stressed `scenarios[0]` when `WalkForwardStressSpec::target_arm` is `None`.
//! - `[P1-4]` Reject `pbo_embargo_windows` / non-default `pbo_objective` without `max_pbo` (both
//!   spec JSON and CLI `--pbo-embargo` without `--max-pbo`).
//! - `[P2-1]` Worst-scenario ranking prioritizes failed scenarios over surviving ones & non-finite
//!   over finite, trims labels in Markdown, and rejects Markdown control characters (`|`, `` ` ``).

use super::m31::{build_wf, mk_pbo_window_report};
use crate::strategy::basis_replay::pbo::{
    PboObjective, WalkForwardPboConfig, evaluate_walkforward_cscv_pbo,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{
    WalkForwardStressScenario, WalkForwardStressSpec, is_worse_scenario_outcome,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowReport, WalkForwardWindowSpec,
};
use std::path::PathBuf;

fn set_window_times(
    w: &mut WalkForwardWindowReport,
    calib_start: u64,
    calib_end: u64,
    eval_start: u64,
    eval_end: u64,
    drain_end: u64,
) {
    w.calibration.calibration_start_ms = calib_start;
    w.calibration.calibration_end_ms = calib_end;
    w.calibration.effective_bucket_cutoff_ms = calib_end;
    w.eval_start_ms = eval_start;
    w.eval_end_ms = eval_end;
    w.drain_end_ms = drain_end;
}

#[test]
fn m31_r2_p1_1_zero_oos_lookahead_flat_and_constant_loss_winners_yield_pbo_one() {
    // Exact Carbon High [P1-1] counterexample: K = 6 (C(6,3) = 20 splits) with base, cand, and 20
    // selective overfit specialists (one per 3-window subset S) earning 10.0 + 0.01*i on i in S
    // and 0.0 (zero trades) on i not in S. True PBO MUST be 20/20 = 1.000 (HOLD, never RETAIN)!
    let base = [0.50, 0.55, 0.62, 0.71, 0.83, 0.98];
    let cand = [0.80, 0.85, 0.92, 1.01, 1.13, 1.28];
    let mut subsets: Vec<[usize; 3]> = Vec::new();
    for a in 0..6 {
        for b in (a + 1)..6 {
            for c in (b + 1)..6 {
                subsets.push([a, b, c]);
            }
        }
    }
    assert_eq!(subsets.len(), 20);

    let build_selective_study = |off_subset_eq: f64| {
        let windows: Vec<WalkForwardWindowReport> = (0..6)
            .map(|i| {
                let mut specs: Vec<(String, f64, bool)> = Vec::with_capacity(22);
                specs.push(("base".into(), base[i], true));
                specs.push(("cand".into(), cand[i], true));
                for (s_idx, sub) in subsets.iter().enumerate() {
                    let eq = if sub.contains(&i) {
                        10.0 + 0.01 * (i as f64)
                    } else {
                        off_subset_eq
                    };
                    specs.push((format!("overfit_{s_idx}"), eq, true));
                }
                let refs: Vec<(&str, f64, bool)> =
                    specs.iter().map(|(n, e, p)| (n.as_str(), *e, *p)).collect();
                let mut w = mk_pbo_window_report(&format!("W{}", 30 + i), &refs);
                let t = (i as u64) * 10_000;
                set_window_times(&mut w, t, t + 1_000, t + 1_000, t + 3_000, t + 4_000);
                w
            })
            .collect();
        build_wf(WalkForwardCalibrationMode::WarmupSelf, windows)
    };

    // (a) Flat zero-trade OOS (off_subset_eq == 0.0): PBO MUST be 1.000 & promotion MUST HOLD!
    let wf_zero = build_selective_study(0.0);
    let pbo_zero = evaluate_walkforward_cscv_pbo(&wf_zero, &WalkForwardPboConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(pbo_zero.total_splits_evaluated, 20);
    assert_eq!(pbo_zero.pbo, 1.0);
    assert_eq!(pbo_zero.prob_oos_loss, 1.0);
    assert!(pbo_zero.mean_logit < -2.0);
    // Neither base nor cand ever wins IS; each of the 20 specialists wins exactly 1 split!
    assert_eq!(pbo_zero.arm_selection_stats[0].is_win_count, 0);
    assert_eq!(pbo_zero.arm_selection_stats[1].is_win_count, 0);

    let pol = WalkForwardPromotionPolicy {
        min_windows: 5,
        max_pbo: Some(0.50),
        bootstrap_samples: 500,
        bootstrap_seed: 42,
        ..WalkForwardPromotionPolicy::default()
    };
    let promo_zero = evaluate_walkforward_promotion(&wf_zero, Some(22), &pol).unwrap();
    assert_eq!(
        promo_zero.recommended_overall_verdict,
        PromotionVerdict::Hold
    );
    assert_eq!(promo_zero.best_retained_arm, None);
    assert!(
        promo_zero.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("pbo_above_threshold"))
    );

    // (b) Constant negative fee-loss OOS (off_subset_eq == -0.50): MUST ALSO yield PBO == 1.000!
    let wf_neg = build_selective_study(-0.50);
    let pbo_neg = evaluate_walkforward_cscv_pbo(&wf_neg, &WalkForwardPboConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(pbo_neg.total_splits_evaluated, 20);
    assert_eq!(pbo_neg.pbo, 1.0);
    assert_eq!(pbo_neg.prob_oos_loss, 1.0);
}

#[test]
fn m31_r2_p1_2_timestamp_calibration_overlap_purging_prior_window_and_wide_warmup() {
    let base_8 = [1.0, 1.4, 0.9, 1.3, 1.1, 1.5, 1.0, 1.2];
    let strong_8 = [5.1, 5.5, 4.9, 5.3, 5.0, 5.6, 5.2, 5.4];

    // Baseline disjoint 8-window PriorWindow with index embargo=1.
    let mk_disjoint_windows = || -> Vec<WalkForwardWindowReport> {
        (0..8)
            .map(|i| {
                let mut w = mk_pbo_window_report(
                    &format!("W{}", 30 + i),
                    &[("base", base_8[i], true), ("strong", strong_8[i], true)],
                );
                let t = 100_000 + (i as u64) * 10_000;
                // Strictly disjoint warmup [t, t+1_000) and eval/drain [t+1_000, t+4_000).
                set_window_times(&mut w, t, t + 1_000, t + 1_000, t + 3_000, t + 4_000);
                w
            })
            .collect()
    };

    let disjoint_prior = build_wf(
        WalkForwardCalibrationMode::PriorWindow,
        mk_disjoint_windows(),
    );
    let disjoint_pbo =
        evaluate_walkforward_cscv_pbo(&disjoint_prior, &WalkForwardPboConfig::default())
            .unwrap()
            .unwrap();

    // (a) Non-adjacent PriorWindow leak: W2 calibrates on W0's eval tape ([101_000, 104_000))
    // even though |2 - 0| = 2 > default embargo=1. Timestamp overlap purging MUST skip more splits!
    let mut non_adj_windows = mk_disjoint_windows();
    let w0_eval = non_adj_windows[0].eval_start_ms;
    let w0_drain = non_adj_windows[0].drain_end_ms;
    non_adj_windows[2].calibration.calibration_start_ms = w0_eval;
    non_adj_windows[2].calibration.calibration_end_ms = w0_drain;
    non_adj_windows[2].calibration.effective_bucket_cutoff_ms = w0_drain;
    let non_adj_wf = build_wf(WalkForwardCalibrationMode::PriorWindow, non_adj_windows);
    let non_adj_pbo = evaluate_walkforward_cscv_pbo(&non_adj_wf, &WalkForwardPboConfig::default())
        .unwrap()
        .unwrap();
    assert!(
        non_adj_pbo.skipped_splits_due_to_purge > disjoint_pbo.skipped_splits_due_to_purge,
        "non-adjacent PriorWindow calibration overlap (W2->W0) must purge additional splits ({} vs {})",
        non_adj_pbo.skipped_splits_due_to_purge,
        disjoint_pbo.skipped_splits_due_to_purge
    );

    // (b) WarmupSelf with wide 48h warmup overlapping the prior window's eval/drain tape: even with
    // default WarmupSelf embargo=0, timestamp overlap MUST purge overlapping splits!
    let mut wide_warmup_windows = mk_disjoint_windows();
    for i in 1..8 {
        let prev_eval = wide_warmup_windows[i - 1].eval_start_ms;
        wide_warmup_windows[i].calibration.calibration_start_ms = prev_eval;
    }
    let wide_wf = build_wf(WalkForwardCalibrationMode::WarmupSelf, wide_warmup_windows);
    let wide_pbo = evaluate_walkforward_cscv_pbo(&wide_wf, &WalkForwardPboConfig::default())
        .unwrap()
        .unwrap();
    assert_eq!(wide_pbo.effective_embargo_windows, 0);
    assert!(
        wide_pbo.skipped_splits_due_to_purge > 0,
        "wide WarmupSelf overlapping prior eval must purge boundary splits even when embargo=0"
    );
    assert!(wide_pbo.total_splits_evaluated < 70);
}

#[test]
fn m31_r2_p1_3_p1_4_and_p2_1_stress_baseline_pbo_override_and_worst_scenario_guards() {
    // [P1-3] Stress spec with target_arm=None and stressed scenarios[0] MUST fail closed!
    let wf_spec = WalkForwardSpec {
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
        windows: vec![WalkForwardWindowSpec {
            window_label: "W34".into(),
            manifest_path: PathBuf::from("w34.json"),
            calibration_manifest_path: None,
            ..Default::default()
        }],
    };
    let stressed_first_no_target = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: wf_spec.clone(),
        target_arm: None,
        scenarios: vec![WalkForwardStressScenario {
            label: "fee_plus_050bp".into(),
            extra_fee_bps_per_leg: 0.50,
            ..Default::default()
        }],
    };
    assert!(
        stressed_first_no_target.validate().is_err(),
        "target_arm=None with stressed scenarios[0] must fail closed to prevent hindsight arm selection"
    );
    // Explicit target_arm allows running standalone stressed scenarios cleanly.
    let stressed_first_explicit = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: wf_spec,
        target_arm: Some("baseline_fifo".into()),
        scenarios: vec![WalkForwardStressScenario {
            label: "fee_plus_050bp".into(),
            extra_fee_bps_per_leg: 0.50,
            ..Default::default()
        }],
    };
    assert!(stressed_first_explicit.validate().is_ok());

    // [P1-4] pbo_embargo_windows or non-default pbo_objective without max_pbo MUST fail closed!
    let bad_emb = WalkForwardPromotionPolicy {
        pbo_embargo_windows: Some(1),
        ..WalkForwardPromotionPolicy::default()
    };
    assert!(bad_emb.validate().is_err());

    let bad_obj = WalkForwardPromotionPolicy {
        pbo_objective: PboObjective::MeanWindowEquity,
        ..WalkForwardPromotionPolicy::default()
    };
    assert!(bad_obj.validate().is_err());

    assert!(
        WalkForwardPromotionOverrides {
            evaluate_promotion: false,
            max_pbo: None,
            pbo_embargo_windows: Some(0),
            ..WalkForwardPromotionOverrides::default()
        }
        .resolve(None)
        .is_err(),
        "--pbo-embargo without --max-pbo (and no spec max_pbo) must fail closed"
    );

    // [P2-1] Worst-scenario ranking puts failed scenarios ahead of surviving ones even with higher
    // equity (e.g., orphan breach with +0.55 vs surviving baseline +0.50), and NaN ahead of finite!
    assert!(is_worse_scenario_outcome(false, 0.55, true, 0.50));
    assert!(!is_worse_scenario_outcome(true, 0.50, false, 0.55));
    assert!(is_worse_scenario_outcome(false, f64::NAN, false, -10.0));
    assert!(!is_worse_scenario_outcome(false, -10.0, false, f64::NAN));
    assert!(is_worse_scenario_outcome(true, 0.25, true, 0.50));

    // [P2-1] Markdown control characters in scenario labels must fail closed.
    for bad_label in ["fee|pipe", "fee`tick", "fee\nnewline", "fee\rcr"] {
        let sc = WalkForwardStressScenario {
            label: bad_label.into(),
            ..Default::default()
        };
        assert!(
            sc.validate().is_err(),
            "label '{bad_label}' with Markdown control character must fail closed"
        );
    }
}
