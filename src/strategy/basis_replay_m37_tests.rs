//! Milestone 37 tests:
//! - Pillar 37A: Pure-Rust window tail-risk, exact integer `div_ceil(20)` empirical VaR/CVaR(95%),
//!   scale-safe RMS downside deviation / Ulcer Index (no overflow at `1e200`), Sortino, Ulcer
//!   Performance Index (Martin ratio), drawdown-duration gates, CLI override parsing, and
//!   tamper-evident verification inside `verify_dossier_digest`.
//! - Pillar 37B: Cryptographic Champion-vs-Challenger dossier comparator CLI
//!   (`cross_venue basis-portfolio-compare-dossiers`) with identical-inputs binding, paired
//!   circular block bootstrap `P(challenger > champion)`, stress-survival & orphan anti-regression
//!   gates, `#[serde(deny_unknown_fields)]`, re-signed forgery detection, and symlink/sealed guards.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args,
};
use crate::strategy::basis_replay::dossier_diff::{
    DOSSIER_COMPARISON_SCHEMA_VERSION, DossierComparisonPolicy, DossierComparisonReport,
    compare_verified_dossiers, compute_canonical_comparison_sha256,
    run_portfolio_compare_dossiers_cli_args, verify_dossier_comparison_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::tail::compute_arm_tail_risk_audit;
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::PathBuf;

fn resign_cmp(mut rep: DossierComparisonReport) -> DossierComparisonReport {
    rep.comparison_sha256.clear();
    let mut stabilized: DossierComparisonReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.comparison_sha256 = compute_canonical_comparison_sha256(&stabilized).unwrap();
    stabilized
}

#[test]
fn m37_a_tail_risk_cvar95_ulcer_duration_sortino_and_extreme_scale_safety() {
    // 20 windows -> tail_sample_count = 20.div_ceil(20) == 1; 60 windows -> 60.div_ceil(20) == 3
    // (NOT 4 from float 60.0 * 0.05 = 3.0000000000000004!).
    // Compare 3 arms over 6 windows:
    // - smooth_zero_dd: all positive [10, 12, 11, 13, 12, 14] -> CVaR=0, Ulcer=0, Dur=0
    // - fat_tail_loss:  [20, -15, 18, 16, 17, 15] -> CVaR=15, MaxDDDur=1, EndDDDur=0
    // - prolonged_dd:   [10, -4, -3, -2, +1, +2] -> stays underwater for 5 consecutive windows!
    let smooth = [10.0, 12.0, 11.0, 13.0, 12.0, 14.0];
    let fat_tail = [20.0, -15.0, 18.0, 16.0, 17.0, 15.0];
    let prolonged = [10.0, -4.0, -3.0, -2.0, 1.0, 2.0];
    let wins: Vec<_> = (0..6)
        .map(|i| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[
                    ("smooth_zero_dd", vec![("NVDA", "el", smooth[i], 10_000.0)]),
                    ("fat_tail_loss", vec![("NVDA", "el", fat_tail[i], 10_000.0)]),
                    ("prolonged_dd", vec![("NVDA", "el", prolonged[i], 10_000.0)]),
                ],
            )
        })
        .collect();
    let wf = build_wf(wins);

    let t_smooth = compute_arm_tail_risk_audit(&wf.windows, 0, &wf.arms[0]).unwrap();
    let t_fat = compute_arm_tail_risk_audit(&wf.windows, 1, &wf.arms[1]).unwrap();
    let t_prol = compute_arm_tail_risk_audit(&wf.windows, 2, &wf.arms[2]).unwrap();

    assert_eq!(t_smooth.tail_sample_count, 1);
    assert_eq!(t_smooth.worst_window_loss_usd, 0.0);
    assert_eq!(t_smooth.window_cvar95_loss_usd, 0.0);
    assert_eq!(t_smooth.downside_deviation_usd, 0.0);
    assert_eq!(t_smooth.window_sortino_ratio, None);
    assert_eq!(t_smooth.ulcer_index_usd, 0.0);
    assert_eq!(t_smooth.ulcer_performance_index, None);
    assert_eq!(t_smooth.max_drawdown_duration_windows, 0);
    assert_eq!(t_smooth.ending_drawdown_duration_windows, 0);

    // fat_tail: stitched = [20, 5, 23, 39, 56, 71], underwater = [0, 15, 0, 0, 0, 0]
    assert!((t_fat.worst_window_loss_usd - 15.0).abs() < 1e-9);
    assert!((t_fat.window_cvar95_loss_usd - 15.0).abs() < 1e-9);
    assert!((t_fat.ulcer_index_usd - (15.0 / 6.0_f64.sqrt())).abs() < 1e-9);
    assert_eq!(t_fat.max_drawdown_duration_windows, 1);
    assert_eq!(t_fat.ending_drawdown_duration_windows, 0);
    assert!(t_fat.window_sortino_ratio.unwrap() > 1.0);
    assert!(t_fat.ulcer_performance_index.unwrap() > 10.0);

    // prolonged: stitched = [10, 6, 3, 1, 2, 4], underwater = [0, 4, 7, 9, 8, 6]
    let exp_ulcer = ((16.0 + 49.0 + 81.0 + 64.0 + 36.0) / 6.0_f64).sqrt();
    assert!((t_prol.ulcer_index_usd - exp_ulcer).abs() < 1e-9);
    assert_eq!(t_prol.max_drawdown_duration_windows, 5);
    assert_eq!(t_prol.ending_drawdown_duration_windows, 5);

    // Exact 60-window check: 60.div_ceil(20) == 3 (NOT 4!).
    let wins60: Vec<_> = (0..60)
        .map(|i| {
            let eq = match i {
                0 => -30.0,
                1 => -20.0,
                2 => -10.0,
                3 => -1.0,
                _ => 5.0,
            };
            mk_symbol_window(
                &format!("W{}", 100 + i),
                &[("s60", vec![("NVDA", "el", eq, 10_000.0)])],
            )
        })
        .collect();
    let wf60 = build_wf(wins60);
    let t60 = compute_arm_tail_risk_audit(&wf60.windows, 0, &wf60.arms[0]).unwrap();
    assert_eq!(t60.tail_sample_count, 3);
    assert!((t60.window_var95_loss_usd - 10.0).abs() < 1e-9);
    assert!((t60.window_cvar95_loss_usd - 20.0).abs() < 1e-9); // (30 + 20 + 10) / 3 == 20!

    // Scale-safe RMS check at 1e200 (naive x*x would overflow to +inf!).
    let huge_wins: Vec<_> = [1e200, -1e200, 1e200, 1e200]
        .iter()
        .enumerate()
        .map(|(i, &eq)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[("huge", vec![("NVDA", "el", eq, 1e202)])],
            )
        })
        .collect();
    let wf_huge = build_wf(huge_wins);
    let t_huge = compute_arm_tail_risk_audit(&wf_huge.windows, 0, &wf_huge.arms[0]).unwrap();
    assert!(t_huge.downside_deviation_usd.is_finite() && t_huge.downside_deviation_usd > 0.0);
    assert!(t_huge.ulcer_index_usd.is_finite() && t_huge.ulcer_index_usd > 0.0);

    // Promotion gate enforcement across all 3 M37A gates.
    let policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 100,
        max_window_cvar95_loss_usd: Some(10.0),
        max_ulcer_index_usd: Some(5.0),
        max_drawdown_duration_windows: Some(2),
        ..WalkForwardPromotionPolicy::default()
    };
    let promo = evaluate_walkforward_promotion(&wf, Some(5), &policy).unwrap();
    assert_eq!(promo.arms[0].verdict, PromotionVerdict::Retain);
    assert!(
        promo.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("window_cvar95_loss_above_cap")),
        "expected CVaR95 hold on fat_tail_loss, got {:?}",
        promo.arms[1].hold_reasons
    );
    assert!(
        promo.arms[2]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("ulcer_index_above_cap"))
            && promo.arms[2]
                .hold_reasons
                .iter()
                .any(|r| r.starts_with("max_drawdown_duration_exceeded")),
        "expected Ulcer + duration holds on prolonged_dd, got {:?}",
        promo.arms[2].hold_reasons
    );
    let md = promo.summary_markdown();
    assert!(md.contains("## Window Tail-Risk & Drawdown-Persistence Audit"));

    // Shared WalkForwardPromotionOverrides CLI parser wires all 3 new M37A flags cleanly.
    let cli_flags: Vec<String> = vec![
        "--max-window-cvar95-loss-usd=8.5".into(),
        "--max-ulcer-index-usd".into(),
        "4.25".into(),
        "--max-drawdown-duration-windows=2".into(),
    ];
    let mut ov = WalkForwardPromotionOverrides::default();
    let mut idx = 0;
    while idx < cli_flags.len() {
        assert!(ov.try_parse_cli_arg(&cli_flags, &mut idx, "usage").unwrap());
    }
    let resolved = ov.resolve(None).unwrap().unwrap();
    assert_eq!(resolved.max_window_cvar95_loss_usd, Some(8.5));
    assert_eq!(resolved.max_ulcer_index_usd, Some(4.25));
    assert_eq!(resolved.max_drawdown_duration_windows, Some(2));
}

#[test]
fn m37_b_compare_dossiers_cli_paired_bootstrap_identical_inputs_and_forgery_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m37_b_{}_{}",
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

    // Build shared 5-window manifest + tapes so champion and challenger share identical inputs!
    let mut wf_windows = Vec::new();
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
            let cfg = seq_cfg(win, 125.0, 250.0, 10.0, 0, 0);
            let cfg_name = format!("{w_label}_{sym}_cfg.json");
            let tape_name = format!("{w_label}_{sym}_tape.ndjson");
            fs::write(
                dir.join(&cfg_name),
                serde_json::to_string_pretty(&cfg).unwrap(),
            )
            .unwrap();
            let vol_scale = 1.0 + (w_idx as f64) * 0.4 + (s_idx as f64) * 2.5;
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
            portfolio_max_gross_notional_usd: Some(500.0),
            entries,
            ..Default::default()
        };
        fs::write(
            dir.join(&manifest_name),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        wf_windows.push(WalkForwardWindowSpec {
            window_label: w_label,
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    // Champion spec targets calibrated risk-cap arm (lower cap -> smaller equity);
    // Challenger spec targets baseline_no_cap (larger equity) on the EXACT same underlying data,
    // and we also test identical spec file for exact inputs_bundle_sha256 match!
    let mk_spec = |target_arm: Option<&str>, include_stress: bool| {
        let mut scenarios = vec![WalkForwardStressScenario {
            label: "baseline_0bp".to_owned(),
            min_survival_equity_usd: 0.0,
            max_survival_orphans: 0,
            ..WalkForwardStressScenario::default()
        }];
        if include_stress {
            scenarios.push(WalkForwardStressScenario {
                label: "fee_plus_0.25bp".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
                ..WalkForwardStressScenario::default()
            });
        }
        WalkForwardStressSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(5),
            elasticity_policy: None,
            target_arm: target_arm.map(str::to_owned),
            walkforward: WalkForwardSpec {
                evaluator_sha256: None,
                min_m_cum_trials: Some(5),
                calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
                calibration: BasisPortfolioRiskCalibrationConfig {
                    total_cap_usd: 160.0,
                    min_symbol_cap_usd: 50.0,
                    max_symbol_cap_usd: 110.0,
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
                    bootstrap_seed: 37,
                    max_window_cvar95_loss_usd: Some(5.0),
                    max_ulcer_index_usd: Some(5.0),
                    max_drawdown_duration_windows: Some(1),
                    ..WalkForwardPromotionPolicy::default()
                }),
                windows: wf_windows.clone(),
            },
            scenarios,
        }
    };

    let spec_champ = dir.join("spec_champ.json");
    let spec_chal = dir.join("spec_chal.json");
    let spec_dropped = dir.join("spec_dropped.json");
    fs::write(
        &spec_champ,
        serde_json::to_string_pretty(&mk_spec(Some("m27a_risk_cap_plan_only"), true)).unwrap(),
    )
    .unwrap();
    fs::write(
        &spec_chal,
        serde_json::to_string_pretty(&mk_spec(Some("baseline_fifo"), true)).unwrap(),
    )
    .unwrap();
    fs::write(
        &spec_dropped,
        serde_json::to_string_pretty(&mk_spec(Some("baseline_fifo"), false)).unwrap(),
    )
    .unwrap();

    let d_champ_path = dir.join("dossier_champ.json");
    let d_chal_path = dir.join("dossier_chal.json");
    let d_dropped_path = dir.join("dossier_dropped.json");

    let d_champ: WalkForwardPromotionDossier = serde_json::from_value(
        run_portfolio_dossier_cli_args(&[
            "--cohort".into(),
            "W34-W38_champ".into(),
            "--json-out".into(),
            d_champ_path.to_string_lossy().into_owned(),
            spec_champ.to_string_lossy().into_owned(),
        ])
        .unwrap(),
    )
    .unwrap();
    let d_chal: WalkForwardPromotionDossier = serde_json::from_value(
        run_portfolio_dossier_cli_args(&[
            "--cohort".into(),
            "W34-W38_chal".into(),
            "--json-out".into(),
            d_chal_path.to_string_lossy().into_owned(),
            spec_chal.to_string_lossy().into_owned(),
        ])
        .unwrap(),
    )
    .unwrap();
    let _ = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_dropped".into(),
        "--json-out".into(),
        d_dropped_path.to_string_lossy().into_owned(),
        spec_dropped.to_string_lossy().into_owned(),
    ])
    .unwrap();

    // 1. Self-comparison on exact same dossier -> identical_inputs_bundle == true,
    //    --require-identical-inputs passes, and JSON + Markdown round-trip cleanly!
    let cmp_json = dir.join("cmp_self.json");
    let cmp_md = dir.join("cmp_self.md");
    let self_val = run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        d_chal_path.to_string_lossy().into_owned(),
        "--challenger".into(),
        d_chal_path.to_string_lossy().into_owned(),
        "--expected-champion-sha256".into(),
        d_chal.dossier_sha256.clone(),
        "--expected-challenger-sha256".into(),
        d_chal.dossier_sha256.clone(),
        "--require-identical-inputs".into(),
        "--require-challenger-retain".into(),
        "--forbid-orphan-regression".into(),
        "--max-drawdown-regression-usd=0.0".into(),
        "--bootstrap-samples=200".into(),
        "--bootstrap-block-len=1".into(),
        "--json-out".into(),
        cmp_json.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        cmp_md.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let self_rep: DossierComparisonReport = serde_json::from_value(self_val).unwrap();
    assert_eq!(self_rep.schema_version, DOSSIER_COMPARISON_SCHEMA_VERSION);
    assert!(!self_rep.live_authorized);
    assert!(self_rep.identical_inputs_bundle);
    assert!(self_rep.all_gates_passed);
    assert_eq!(self_rep.paired_window_count, 5);
    assert_eq!(self_rep.scenario_diffs.len(), 2);
    let reloaded: DossierComparisonReport =
        serde_json::from_str(&fs::read_to_string(&cmp_json).unwrap()).unwrap();
    verify_dossier_comparison_digest(&reloaded).unwrap();
    assert_eq!(
        fs::read_to_string(&cmp_md).unwrap(),
        self_rep.summary_markdown()
    );

    // 2. Champion (tighter cap) vs Challenger (wider cap, higher equity on all 5 windows):
    //    paired bootstrap P(challenger > champion) == 1.0 passes --min-prob-beat-champion=0.90!
    let beat_rep: DossierComparisonReport = serde_json::from_value(
        run_portfolio_compare_dossiers_cli_args(&[
            "--champion".into(),
            d_champ_path.to_string_lossy().into_owned(),
            "--challenger".into(),
            d_chal_path.to_string_lossy().into_owned(),
            "--require-challenger-retain".into(),
            "--forbid-orphan-regression".into(),
            "--min-equity-delta-usd=0.01".into(),
            "--min-prob-beat-champion=0.90".into(),
            "--bootstrap-samples=200".into(),
            "--bootstrap-block-len=1".into(),
        ])
        .unwrap(),
    )
    .unwrap();
    assert!(beat_rep.delta_baseline_cum_equity_usd > 0.0);
    assert_eq!(beat_rep.challenger_win_windows, 5);
    assert!((beat_rep.prob_challenger_beats_champion.unwrap() - 1.0).abs() < 1e-9);
    assert!(beat_rep.all_gates_passed);

    // 3. Adversarial checks:
    // (a) Different spec files fail --require-identical-inputs!
    assert!(
        run_portfolio_compare_dossiers_cli_args(&[
            "--champion".into(),
            d_champ_path.to_string_lossy().into_owned(),
            "--challenger".into(),
            d_chal_path.to_string_lossy().into_owned(),
            "--require-identical-inputs".into(),
        ])
        .is_err()
    );

    // (b) Challenger dropping a champion stress scenario fails --require-challenger-retain!
    let dropped_err = run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        d_champ_path.to_string_lossy().into_owned(),
        "--challenger".into(),
        d_dropped_path.to_string_lossy().into_owned(),
        "--require-challenger-retain".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        dropped_err.contains("missing_champion_stress_scenarios"),
        "expected missing_champion_stress_scenarios, got: {dropped_err}"
    );

    // (c) Reversed comparison (lower-equity challenger) fails --min-prob-beat-champion=0.90!
    let rev = compare_verified_dossiers(
        &d_chal,
        &d_champ,
        &DossierComparisonPolicy {
            min_prob_beat_champion: Some(0.90),
            bootstrap_samples: 200,
            bootstrap_block_len: 1,
            ..DossierComparisonPolicy::default()
        },
    )
    .unwrap();
    assert!(!rev.all_gates_passed);
    assert!(
        rev.regression_reasons
            .iter()
            .any(|r| r == "non_positive_baseline_equity_delta")
    );

    // (d) Unknown nested JSON field smuggling & re-signed forged all_gates_passed=true MUST fail!
    let mut smuggled = serde_json::to_value(&reloaded).unwrap();
    smuggled["scenario_diffs"][0]["extra_field"] = serde_json::json!(true);
    assert!(serde_json::from_value::<DossierComparisonReport>(smuggled).is_err());

    let mut forged_pass = rev;
    forged_pass.regression_reasons.clear();
    forged_pass.all_gates_passed = true;
    assert!(verify_dossier_comparison_digest(&resign_cmp(forged_pass)).is_err());

    // (e) Symlinked ancestor directory into sealed W42 fails on --champion and --json-out!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_sealed");
        fs::create_dir_all(&sealed_dir).unwrap();
        let link_dir = dir.join("safe_link");
        std::os::unix::fs::symlink(&sealed_dir, &link_dir).unwrap();
        assert!(
            run_portfolio_compare_dossiers_cli_args(&[
                "--champion".into(),
                d_champ_path.to_string_lossy().into_owned(),
                "--challenger".into(),
                d_chal_path.to_string_lossy().into_owned(),
                "--json-out".into(),
                link_dir.join("out.json").to_string_lossy().into_owned(),
            ])
            .is_err()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
