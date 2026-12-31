//! Milestone 34 Round 2 adversarial regression tests locking all Orbit Carbon High R8 findings:
//! - `[P1-1]` Hard-eliminated (e.g., 100x-notional drawdown-breaching) arms MUST NOT subsidize
//!   step-up BH/BY ranks of surviving candidate arms (`HOLD` cannot flip to `RETAIN`).
//! - `[P1-2]` `export_verified_risk_cap_patch` rejects untested (`applied_risk_cap_plan = None`),
//!   eliminated, or stress-failed calibrated risk-cap plans as `"RETAIN_VERIFIED"`, enforces
//!   non-overlapping `prev.drain_end_ms <= w.eval_start_ms`, and enforces
//!   `calibration_start_ms < effective_bucket_cutoff_ms <= calibration_end_ms <= eval_start_ms`.
//! - `[P2-1]` `verify_risk_cap_patch_digest` rejects blank labels, sealed `evaluated_target_arm` /
//!   `verified_calibrated_arm`, and `effective_trials_count == 0`.

use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, compute_canonical_dossier_sha256, run_portfolio_dossier_cli_args,
    verify_dossier_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::risk_export::{
    compute_canonical_patch_sha256, export_verified_risk_cap_patch, verify_risk_cap_patch_digest,
};
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::PathBuf;

#[test]
fn m34_r2_p1_1_eliminated_drawdown_arms_cannot_subsidize_clean_arm_by_fdr_rank() {
    // Clean 6-window walk-forward with baseline (noisy) + candidate (moderate SR -> raw_p ~ 0.002-0.004)
    // calibrated so candidate sits just ABOVE max_by_fdr_q under M_eff = 20 at rank 1 (HOLD).
    let base_eqs = [1.0, 0.2, 1.5, -0.3, 0.8, 0.6];
    let cand_eqs = [3.5, 4.9, 2.8, 5.2, 3.1, 4.6];

    let mk_clean_wins = |include_eliminated_subsidizers: bool| {
        (0..6)
            .map(|i| {
                let mut arms = vec![
                    (
                        "baseline",
                        vec![
                            ("NVDA", "el", base_eqs[i] * 0.5, 10_000.0),
                            ("MU", "el", base_eqs[i] * 0.5, 10_000.0),
                        ],
                    ),
                    (
                        "clean_candidate",
                        vec![
                            ("NVDA", "el", cand_eqs[i] * 0.5, 10_000.0),
                            ("MU", "el", cand_eqs[i] * 0.5, 10_000.0),
                        ],
                    ),
                ];
                if include_eliminated_subsidizers {
                    // Two parity-clean 100x-notional arms with even higher SR (smaller raw_p)
                    // that breach max_window_drawdown_usd (ELIMINATE!).
                    arms.push((
                        "overlevered_dd_1",
                        vec![
                            ("NVDA", "el", cand_eqs[i] * 50.0, 1_000_000.0),
                            ("MU", "el", cand_eqs[i] * 50.0, 1_000_000.0),
                        ],
                    ));
                    arms.push((
                        "overlevered_dd_2",
                        vec![
                            ("NVDA", "el", cand_eqs[i] * 48.0, 1_000_000.0),
                            ("MU", "el", cand_eqs[i] * 52.0, 1_000_000.0),
                        ],
                    ));
                }
                let mut w = mk_symbol_window(&format!("W{}", 34 + i), &arms);
                if include_eliminated_subsidizers {
                    for idx in [2, 3] {
                        w.ablation.arms[idx].legacy.max_portfolio_drawdown_usd = 500.0;
                        w.ablation.arms[idx].same_kernel.max_portfolio_drawdown_usd = 500.0;
                    }
                }
                w
            })
            .collect::<Vec<_>>()
    };

    let wf_clean = build_wf(mk_clean_wins(false));
    let wf_with_elim = build_wf(mk_clean_wins(true));

    // Pick a threshold strictly below candidate's rank-1 BY-FDR q-value, yet above q / 3 so
    // any rank-3 subsidy from the 2 eliminated arms would have flipped HOLD -> RETAIN!
    let probe_pol = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        max_window_drawdown_usd: 25.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 34,
        ..WalkForwardPromotionPolicy::default()
    };
    let probe = evaluate_walkforward_promotion(&wf_clean, Some(20), &probe_pol).unwrap();
    let cand_q_rank1 = probe.arms[1].fdr.as_ref().unwrap().by_fdr_q.unwrap();
    assert!(cand_q_rank1 > 0.0 && cand_q_rank1 < 1.0);

    let strict_pol = WalkForwardPromotionPolicy {
        max_by_fdr_q: Some(cand_q_rank1 * 0.70),
        ..probe_pol
    };
    let clean_audit = evaluate_walkforward_promotion(&wf_clean, Some(20), &strict_pol).unwrap();
    let elim_audit = evaluate_walkforward_promotion(&wf_with_elim, Some(20), &strict_pol).unwrap();

    assert_eq!(clean_audit.arms[1].verdict, PromotionVerdict::Hold);
    assert_eq!(elim_audit.arms[2].verdict, PromotionVerdict::Eliminate);
    assert_eq!(elim_audit.arms[3].verdict, PromotionVerdict::Eliminate);
    // Eliminated arms MUST be masked out of family ranking and leave clean_candidate's BY-FDR
    // q-value bit-identical and still HOLD!
    assert!(
        elim_audit.arms[2]
            .fdr
            .as_ref()
            .unwrap()
            .raw_one_sided_p
            .is_none()
    );
    assert!(
        elim_audit.arms[3]
            .fdr
            .as_ref()
            .unwrap()
            .raw_one_sided_p
            .is_none()
    );
    assert_eq!(elim_audit.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        (elim_audit.arms[1].fdr.as_ref().unwrap().by_fdr_q.unwrap() - cand_q_rank1).abs() < 1e-12
    );
}

#[test]
fn m34_r2_p1_2_and_p2_1_untested_risk_cap_drain_overlap_and_patch_identifier_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m34_r2_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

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
    for w_idx in 0..5_u64 {
        let w_label = format!("W{}", 34 + w_idx);
        let base_t = (w_idx + 1) * 2_000_000;
        let eval_start = base_t + 600_000;
        let eval_end = base_t + 750_000;
        let drain_end = base_t + 780_000;
        let mut entries = Vec::new();
        for (s_idx, sym) in ["NVDA", "MU"].iter().enumerate() {
            let win = ReplayWindowSpec {
                warmup_start_ms: base_t,
                eval_start_ms: eval_start,
                eval_end_ms: eval_end,
                drain_end_ms: drain_end,
            };
            let cfg = super::m25::seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
            let cfg_name = format!("{w_label}_{sym}_cfg.json");
            let tape_name = format!("{w_label}_{sym}_tape.ndjson");
            fs::write(
                dir.join(&cfg_name),
                serde_json::to_string_pretty(&cfg).unwrap(),
            )
            .unwrap();
            let vol_scale = 1.0 + (w_idx as f64) * 0.35 + (s_idx as f64) * 3.0;
            let base_bps = [0.0, 2.0, -2.0, 2.5, -1.8, 2.2, -1.5, 2.4, -2.1];
            let mut lines: Vec<String> = base_bps
                .iter()
                .enumerate()
                .map(|(step, &bp)| {
                    mk_line(base_t + 500 + (step as u64) * 60_000, bp * vol_scale, sym)
                })
                .collect();
            lines.push(mk_line(
                eval_start + 10_000,
                -22.0 - (w_idx as f64) * 1.5,
                sym,
            ));
            lines.push(mk_line(eval_start + 50_000, 0.0, sym));
            lines.push(mk_line(eval_end + 1_000, 0.0, sym));
            fs::write(dir.join(&tape_name), lines.join("\n") + "\n").unwrap();
            entries.push(PortfolioSymbolSpec {
                symbol: (*sym).to_owned(),
                venue_pair: "entropy_lighter".to_owned(),
                config_path: PathBuf::from(&cfg_name),
                tape_path: PathBuf::from(&tape_name),
                ..Default::default()
            });
        }
        let manifest_name = format!("{w_label}_manifest.json");
        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(400.0),
            entries,
            ..Default::default()
        };
        fs::write(
            dir.join(&manifest_name),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        windows.push(WalkForwardWindowSpec {
            window_label: w_label,
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(2),
        elasticity_policy: None,
        target_arm: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(2),
            calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 300.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 220.0,
                clip_fraction: 0.5,
                stress_rho_floor: 0.70,
                bucket_ms: 60_000,
                min_samples: 4,
                min_sigma_bps: 0.10,
                calibration_end_ms: None,
            },
            ablate_risk_cap_plan: true,
            include_pair_rotation: false,
            promotion_policy: Some(WalkForwardPromotionPolicy {
                min_windows: 5,
                min_breakeven_extra_bps: 0.25,
                min_dsr_prob: 0.50,
                min_prob_beat_baseline: 0.50,
                bootstrap_samples: 200,
                bootstrap_block_len: 1,
                bootstrap_seed: 34,
                ..WalkForwardPromotionPolicy::default()
            }),
            windows,
        },
        scenarios: vec![WalkForwardStressScenario {
            label: "baseline_0bp".to_owned(),
            extra_fee_bps_per_leg: 0.0,
            add_primary_order_delay_ms: 0,
            add_hedge_order_delay_ms: 0,
            add_primary_feed_delay_ms: 0,
            add_hedge_feed_delay_ms: 0,
            min_survival_equity_usd: 0.0,
            max_survival_orphans: 0,
        }],
    };
    let spec_path = dir.join("spec.json");
    fs::write(&spec_path, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
    let dossier_path = dir.join("dossier.json");
    let _ = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_m34_r2".into(),
        "--require-retain".into(),
        "--json-out".into(),
        dossier_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let base_dossier: WalkForwardPromotionDossier =
        serde_json::from_str(&fs::read_to_string(&dossier_path).unwrap()).unwrap();

    // Baseline RETAIN dossier exports cleanly with a verified calibrated arm!
    let ok_patch = export_verified_risk_cap_patch(&base_dossier, false, false).unwrap();
    assert_eq!(ok_patch.promotion_status, "RETAIN_VERIFIED");
    assert!(ok_patch.verified_calibrated_arm.is_some());

    // [P1-2a] Strip applied_risk_cap_plan from every arm (re-signing dossier): MUST fail closed
    // when allow_non_retain == false, and stamp DIAGNOSTIC_NON_RETAIN when allow_non_retain == true!
    let mut untested = base_dossier.clone();
    for sc in &mut untested.stress_report.scenarios {
        for w in &mut sc.walkforward.windows {
            for arm in &mut w.ablation.arms {
                arm.legacy.applied_risk_cap_plan = None;
                arm.same_kernel.applied_risk_cap_plan = None;
            }
        }
    }
    untested.dossier_sha256 = compute_canonical_dossier_sha256(&untested).unwrap();
    verify_dossier_digest(&untested).unwrap();
    let err = export_verified_risk_cap_patch(&untested, false, false).unwrap_err();
    assert!(
        err.to_string()
            .contains("no ablation arm applied every window's calibration.plan")
    );
    let diag = export_verified_risk_cap_patch(&untested, false, true).unwrap();
    assert_eq!(diag.promotion_status, "DIAGNOSTIC_NON_RETAIN");
    assert!(diag.verified_calibrated_arm.is_none());

    // [P1-2b] Drain overlap (W0.drain_end_ms > W1.eval_start_ms) MUST fail closed!
    let mut overlap = base_dossier.clone();
    let w1_start = overlap.stress_report.scenarios[0].walkforward.windows[1].eval_start_ms;
    overlap.stress_report.scenarios[0].walkforward.windows[0].drain_end_ms = w1_start + 5_000;
    overlap.dossier_sha256 = compute_canonical_dossier_sha256(&overlap).unwrap();
    let ov_err = export_verified_risk_cap_patch(&overlap, false, false).unwrap_err();
    assert!(ov_err.to_string().contains("overlap previous drain_end_ms"));

    // [P1-2c] effective_bucket_cutoff_ms > calibration_end_ms MUST fail closed!
    let mut bad_cut = base_dossier;
    bad_cut.stress_report.scenarios[0].walkforward.windows[0]
        .calibration
        .effective_bucket_cutoff_ms = bad_cut.stress_report.scenarios[0].walkforward.windows[0]
        .calibration
        .calibration_end_ms
        + 1;
    bad_cut.dossier_sha256 = compute_canonical_dossier_sha256(&bad_cut).unwrap();
    let cut_err = export_verified_risk_cap_patch(&bad_cut, false, false).unwrap_err();
    assert!(
        cut_err
            .to_string()
            .contains("calibration cutoff violates causality")
    );

    // [P2-1] Blank labels, sealed evaluated_target_arm, and effective_trials_count == 0 MUST fail!
    let mut blank_cohort = ok_patch.clone();
    blank_cohort.source_cohort_label = "   ".to_owned();
    blank_cohort.patch_sha256 = compute_canonical_patch_sha256(&blank_cohort).unwrap();
    assert!(verify_risk_cap_patch_digest(&blank_cohort).is_err());

    let mut sealed_arm = ok_patch.clone();
    sealed_arm.evaluated_target_arm = "W41_arm".to_owned();
    sealed_arm.patch_sha256 = compute_canonical_patch_sha256(&sealed_arm).unwrap();
    assert!(verify_risk_cap_patch_digest(&sealed_arm).is_err());

    let mut zero_trials = ok_patch;
    zero_trials.effective_trials_count = 0;
    zero_trials.patch_sha256 = compute_canonical_patch_sha256(&zero_trials).unwrap();
    assert!(verify_risk_cap_patch_digest(&zero_trials).is_err());

    let _ = fs::remove_dir_all(&dir);
}
