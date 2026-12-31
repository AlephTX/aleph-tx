//! Milestone 37 Round 2 adversarial regression tests locking all Orbit Carbon R3 findings:
//! - `[P1-1]` `compare_verified_dossiers` rejects watered-down stress shock/survival parameters
//!   behind the same scenario label AND fails closed on dropped/unaligned evaluation windows across
//!   `--require-challenger-retain`, `--forbid-orphan-regression`, `--min-equity-delta-usd`, and
//!   `--max-drawdown-regression-usd`.
//! - `[P1-2]` `verify_dossier_comparison_digest` rejects re-signed contradictory `RETAIN` /
//!   `stress_survived_all` vs failed/empty/duplicate `scenario_diffs`, negative equity, and
//!   contradictory paired-bootstrap `challenger_win_windows == 0` / `== paired_window_count`.
//! - `[P1-3]` `compute_arm_tail_risk_audit` avoids 1-ULP IEEE-754 phantom drawdown lock-in on full
//!   recovery (`[+3.0, -1.1, -1.1, -1.1, +3.3, 0, 0, 0]` -> `max_dd_dur = 3`, `end_dd_dur = 0`)
//!   and clamps subnormal `safe_rms` (`5e-324` across `K >= 5`) above `0.0`.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::dossier::run_portfolio_dossier_cli_args;
use crate::strategy::basis_replay::dossier_diff::{
    DOSSIER_COMPARISON_SCHEMA_VERSION, DossierComparisonPolicy, DossierComparisonReport,
    ScenarioComparisonDiff, compute_canonical_comparison_sha256,
    run_portfolio_compare_dossiers_cli_args, verify_dossier_comparison_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::tail::{
    compute_arm_tail_risk_audit, validate_tail_audit_invariants,
};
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

fn mk_valid_cmp() -> DossierComparisonReport {
    resign_cmp(DossierComparisonReport {
        schema_version: DOSSIER_COMPARISON_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        policy: DossierComparisonPolicy {
            require_challenger_retain: true,
            ..DossierComparisonPolicy::default()
        },
        all_gates_passed: true,
        identical_inputs_bundle: true,
        champion_cohort_label: "W34-W38_champ".to_owned(),
        challenger_cohort_label: "W34-W38_chal".to_owned(),
        champion_target_arm: "m27a_risk_cap_plan_only".to_owned(),
        challenger_target_arm: "baseline_fifo".to_owned(),
        champion_dossier_sha256: "a".repeat(64),
        challenger_dossier_sha256: "b".repeat(64),
        champion_inputs_bundle_sha256: "c".repeat(64),
        challenger_inputs_bundle_sha256: "c".repeat(64),
        champion_joint_verdict: PromotionVerdict::Retain,
        challenger_joint_verdict: PromotionVerdict::Retain,
        champion_stress_survived_all: true,
        challenger_stress_survived_all: true,
        champion_effective_trials: 10,
        challenger_effective_trials: 10,
        champion_baseline_cum_equity_usd: 10.0,
        challenger_baseline_cum_equity_usd: 15.0,
        delta_baseline_cum_equity_usd: 5.0,
        champion_baseline_stitched_drawdown_usd: 1.0,
        challenger_baseline_stitched_drawdown_usd: 1.0,
        delta_baseline_stitched_drawdown_usd: 0.0,
        champion_baseline_orphans: 0,
        challenger_baseline_orphans: 0,
        delta_baseline_orphans: 0,
        champion_baseline_breakeven_bps: Some(1.0),
        challenger_baseline_breakeven_bps: Some(1.5),
        champion_dsr_prob: Some(0.95),
        challenger_dsr_prob: Some(0.98),
        champion_ulcer_index_usd: Some(0.5),
        challenger_ulcer_index_usd: Some(0.4),
        champion_window_count: 5,
        challenger_window_count: 5,
        paired_window_count: 5,
        challenger_win_windows: 5,
        prob_challenger_beats_champion: Some(1.0),
        paired_delta_ci90_low_usd: Some(1.0),
        paired_delta_ci90_high_usd: Some(8.0),
        unmatched_champion_scenarios: 0,
        scenario_diffs: vec![ScenarioComparisonDiff {
            label: "baseline_0bp".to_owned(),
            champion_survived: true,
            challenger_survived: true,
            survival_regressed: false,
            champion_cum_equity_usd: 10.0,
            challenger_cum_equity_usd: 15.0,
            delta_cum_equity_usd: 5.0,
            champion_stitched_drawdown_usd: 1.0,
            challenger_stitched_drawdown_usd: 1.0,
            delta_stitched_drawdown_usd: 0.0,
            champion_orphans: 0,
            challenger_orphans: 0,
            delta_orphans: 0,
        }],
        regression_reasons: Vec::new(),
        comparison_sha256: String::new(),
    })
}

#[test]
fn m37_r2_p1_3_phantom_1ulp_drawdown_recovery_and_subnormal_safe_rms() {
    // Carbon exact counterexample #1: 3.0 - 1.1 - 1.1 - 1.1 + 3.3 == 2.9999999999999996 (1 ULP
    // below 3.0). Must recover cleanly at W4 with max_dd_dur = 3 and ending_dd_dur = 0!
    let eqs = [3.0, -1.1, -1.1, -1.1, 3.3, 0.0, 0.0, 0.0];
    let wins: Vec<_> = eqs
        .iter()
        .enumerate()
        .map(|(i, &e)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[("rec", vec![("NVDA", "el", e, 10_000.0)])],
            )
        })
        .collect();
    let wf = build_wf(wins);
    let tail = compute_arm_tail_risk_audit(&wf.windows, 0, &wf.arms[0]).unwrap();
    assert_eq!(tail.max_drawdown_duration_windows, 3);
    assert_eq!(tail.ending_drawdown_duration_windows, 0);
    validate_tail_audit_invariants(&tail, 8).unwrap();

    // Gate with max_drawdown_duration_windows = Some(3) MUST pass cleanly (no phantom lock-in)!
    let promo = evaluate_walkforward_promotion(
        &wf,
        Some(5),
        &WalkForwardPromotionPolicy {
            min_windows: 5,
            min_breakeven_extra_bps: 0.0,
            min_dsr_prob: 0.50,
            bootstrap_samples: 100,
            max_drawdown_duration_windows: Some(3),
            ..WalkForwardPromotionPolicy::default()
        },
    )
    .unwrap();
    assert!(
        !promo.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.contains("max_drawdown_duration")),
        "1-ULP recovered arm must not fail max_drawdown_duration_windows=3: {:?}",
        promo.arms[0].hold_reasons
    );

    // Carbon exact counterexample #2: subnormal 5e-324 loss across 6 windows must NOT underflow
    // downside_deviation_usd / ulcer_index_usd to 0.0!
    let sub = f64::from_bits(1);
    let sub_wins: Vec<_> = [sub, -sub, sub, sub, sub, sub]
        .iter()
        .enumerate()
        .map(|(i, &e)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[("sub", vec![("NVDA", "el", e, 1.0)])],
            )
        })
        .collect();
    let wf_sub = build_wf(sub_wins);
    let tail_sub = compute_arm_tail_risk_audit(&wf_sub.windows, 0, &wf_sub.arms[0]).unwrap();
    assert!(tail_sub.downside_deviation_usd > 0.0);
    assert!(tail_sub.ulcer_index_usd > 0.0);
    validate_tail_audit_invariants(&tail_sub, 6).unwrap();
}

#[test]
fn m37_r2_p1_1_and_p1_2_watered_stress_dropped_windows_and_forged_resigned_invariants() {
    // Part A: [P1-2] Re-signed forged DossierComparisonReport payloads MUST fail closed!
    let base = mk_valid_cmp();
    verify_dossier_comparison_digest(&base).unwrap();

    // (1) Contradictory RETAIN + stress_survived_all=true with failed scenario_diff & negative eq
    let mut bad_retain = base.clone();
    bad_retain.challenger_baseline_cum_equity_usd = -500.0;
    bad_retain.delta_baseline_cum_equity_usd = -510.0;
    bad_retain.scenario_diffs[0].challenger_survived = false;
    bad_retain.scenario_diffs[0].champion_survived = false;
    bad_retain.scenario_diffs[0].survival_regressed = false;
    assert!(verify_dossier_comparison_digest(&resign_cmp(bad_retain)).is_err());

    // (2) Empty scenario_diffs with unmatched_champion_scenarios == 0
    let mut empty_sc = base.clone();
    empty_sc.scenario_diffs.clear();
    assert!(verify_dossier_comparison_digest(&resign_cmp(empty_sc)).is_err());

    // (3) Duplicate scenario_diffs label
    let mut dup_sc = base.clone();
    let first = dup_sc.scenario_diffs[0].clone();
    dup_sc.scenario_diffs.push(first);
    assert!(verify_dossier_comparison_digest(&resign_cmp(dup_sc)).is_err());

    // (4) Contradictory paired bootstrap: challenger_win_windows = 0 with delta = +5, p = 0.99
    let mut bad_boot0 = base.clone();
    bad_boot0.challenger_win_windows = 0;
    bad_boot0.prob_challenger_beats_champion = Some(0.99);
    assert!(verify_dossier_comparison_digest(&resign_cmp(bad_boot0)).is_err());

    // (5) Contradictory paired bootstrap: challenger_win_windows = 5/5 with p = 0.10
    let mut bad_boot_all = base.clone();
    bad_boot_all.prob_challenger_beats_champion = Some(0.10);
    assert!(verify_dossier_comparison_digest(&resign_cmp(bad_boot_all)).is_err());

    // (6) Same champion & challenger dossier_sha256 claiming identical_inputs_bundle = false
    let mut bad_same_sha = base;
    bad_same_sha.challenger_dossier_sha256 = bad_same_sha.champion_dossier_sha256.clone();
    bad_same_sha.identical_inputs_bundle = false;
    assert!(verify_dossier_comparison_digest(&resign_cmp(bad_same_sha)).is_err());

    // Part B: [P1-1] Real dossiers proving watered-down stress params behind the SAME label AND
    // dropped evaluation windows fail closed!
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m37_r2_{}_{}",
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

    let mut wf_windows = Vec::new();
    for w_idx in 0..6_u64 {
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

    let mk_spec = |win_count: usize, harsh_fee_bps: f64| WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(5),
        elasticity_policy: None,
        target_arm: Some("baseline_fifo".to_owned()),
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(5),
            calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
            calibration: BasisPortfolioRiskCalibrationConfig {
                total_cap_usd: 220.0,
                min_symbol_cap_usd: 50.0,
                max_symbol_cap_usd: 160.0,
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
                bootstrap_samples: 100,
                bootstrap_block_len: 1,
                bootstrap_seed: 37,
                ..WalkForwardPromotionPolicy::default()
            }),
            windows: wf_windows[..win_count].to_vec(),
        },
        scenarios: vec![
            WalkForwardStressScenario {
                label: "baseline_0bp".to_owned(),
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
                ..WalkForwardStressScenario::default()
            },
            WalkForwardStressScenario {
                label: "attack5_harsh".to_owned(),
                extra_fee_bps_per_leg: harsh_fee_bps,
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
                ..WalkForwardStressScenario::default()
            },
        ],
    };

    let s_champ = dir.join("champ.json");
    let s_watered = dir.join("watered.json");
    let s_dropped_win = dir.join("dropped_win.json");
    fs::write(
        &s_champ,
        serde_json::to_string_pretty(&mk_spec(6, 0.50)).unwrap(),
    )
    .unwrap();
    fs::write(
        &s_watered,
        serde_json::to_string_pretty(&mk_spec(6, 0.05)).unwrap(),
    )
    .unwrap();
    fs::write(
        &s_dropped_win,
        serde_json::to_string_pretty(&mk_spec(5, 0.50)).unwrap(),
    )
    .unwrap();

    let d_champ = dir.join("d_champ.json");
    let d_watered = dir.join("d_watered.json");
    let d_dropped_win = dir.join("d_dropped_win.json");
    for (cohort, spec, out) in [
        ("W34-W39_champ", &s_champ, &d_champ),
        ("W34-W39_watered", &s_watered, &d_watered),
        ("W34-W38_drop", &s_dropped_win, &d_dropped_win),
    ] {
        let _ = run_portfolio_dossier_cli_args(&[
            "--cohort".into(),
            cohort.into(),
            "--json-out".into(),
            out.to_string_lossy().into_owned(),
            spec.to_string_lossy().into_owned(),
        ])
        .unwrap();
    }

    // Watered-down stress parameters behind the SAME "attack5_harsh" label MUST fail closed!
    let err_watered = run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        d_champ.to_string_lossy().into_owned(),
        "--challenger".into(),
        d_watered.to_string_lossy().into_owned(),
        "--require-challenger-retain".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_watered.contains("missing_champion_stress_scenarios"),
        "watered-down stress shock behind same label must fail closed, got: {err_watered}"
    );

    // Dropping window W39 (5 vs 6 windows) MUST fail closed on comparative gates!
    let err_win = run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        d_champ.to_string_lossy().into_owned(),
        "--challenger".into(),
        d_dropped_win.to_string_lossy().into_owned(),
        "--require-challenger-retain".into(),
        "--forbid-orphan-regression".into(),
        "--max-drawdown-regression-usd=0.0".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_win.contains("unaligned_baseline_windows"),
        "dropped evaluation window must fail closed, got: {err_win}"
    );

    let _ = fs::remove_dir_all(&dir);
}
