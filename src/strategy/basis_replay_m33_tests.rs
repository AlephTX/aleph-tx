//! Milestone 33 offline regression tests:
//! - Pillar 33A: Pure-Rust Attack-2 (Single-Symbol / LOSO) and Attack-3 (Single-Window / LOWO)
//!   concentration & leave-one-out gates, per-symbol dual-kernel parity, sum-conservation &
//!   partial-breakdown fail-closed guards.
//! - Pillar 33B: Standalone cryptographic dossier verifier CLI (`cross_venue basis-portfolio-verify-dossier`)
//!   with `--expected-dossier-sha256`, `--expected-inputs-sha256`, `--verify-spec-inputs`,
//!   `--require-retain`, forged concentration detection, on-disk tape tamper detection, symlink
//!   rejection, and sealed-holdout guard.

use super::m25::seq_cfg;
use super::m31::mk_pbo_window_report;
use super::*;
use crate::strategy::basis_replay::ablation::{
    ParityTolerance, SymbolEquitySummary, evaluate_dual_kernel_parity,
};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, compute_canonical_dossier_sha256, compute_file_sha256,
    run_portfolio_dossier_cli_args, run_portfolio_verify_dossier_cli_args, verify_dossier_digest,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec, WalkForwardWindowReport,
    WalkForwardWindowSpec, aggregate_arms_across_windows,
};

pub(super) type SymEquitySpec<'a> = (&'a str, &'a str, f64, f64);

pub(super) fn mk_symbol_window(
    label: &str,
    arms_spec: &[(&str, Vec<SymEquitySpec<'_>>)],
) -> WalkForwardWindowReport {
    let base_specs: Vec<(&str, f64, bool)> = arms_spec
        .iter()
        .map(|(name, syms)| (*name, syms.iter().map(|s| s.2).sum(), true))
        .collect();
    let mut win = mk_pbo_window_report(label, &base_specs);
    for (arm, (_, syms)) in win.ablation.arms.iter_mut().zip(arms_spec.iter()) {
        let eq: f64 = syms.iter().map(|s| s.2).sum();
        let notional: f64 = syms.iter().map(|s| s.3).sum();
        let be = (notional > 0.0).then(|| (eq / notional) * 10_000.0);
        let mut sym_deltas: Vec<SymbolEquitySummary> = syms
            .iter()
            .map(|&(sym, vp, s_eq, s_not)| SymbolEquitySummary {
                symbol: sym.to_owned(),
                venue_pair: vp.to_owned(),
                terminal_net_equity_delta_usd: s_eq,
                traded_notional_usd: s_not,
            })
            .collect();
        sym_deltas.sort_by(|a, b| {
            a.symbol
                .cmp(&b.symbol)
                .then_with(|| a.venue_pair.cmp(&b.venue_pair))
        });
        for m in [&mut arm.legacy, &mut arm.same_kernel] {
            m.portfolio_realized_pnl_usd = eq + 0.1;
            m.portfolio_net_cash_usd = eq;
            m.portfolio_net_cash_with_realized_funding_usd = eq;
            m.portfolio_terminal_net_equity_delta_usd = eq;
            m.portfolio_traded_notional_usd = notional;
            m.portfolio_breakeven_extra_bps = be;
            m.symbol_equity_deltas = sym_deltas.clone();
        }
        arm.parity =
            evaluate_dual_kernel_parity(&arm.legacy, &arm.same_kernel, ParityTolerance::default());
    }
    win
}

pub(super) fn build_wf(windows: Vec<WalkForwardWindowReport>) -> WalkForwardReport {
    let arms = aggregate_arms_across_windows(&windows).unwrap();
    WalkForwardReport {
        cohort_label: "W34-W38_m33_conc".to_owned(),
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        window_count: windows.len(),
        all_parity_passed: true,
        all_conservation_passed: true,
        promotion_audit: None,
        arms,
        windows,
    }
}

#[test]
fn m33_a_attack2_and_attack3_concentration_lowo_loso_gates_and_conservation() {
    let pol = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.25,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 33,
        max_top_window_share: Some(0.55),
        min_ex_best_window_equity_usd: Some(0.0),
        max_top_symbol_share: Some(0.65),
        min_ex_best_symbol_equity_usd: Some(0.0),
        ..WalkForwardPromotionPolicy::default()
    };

    // (1) Balanced 5-window, 3-symbol study passes both Attack-2 (LOSO) and Attack-3 (LOWO)!
    let balanced_windows: Vec<WalkForwardWindowReport> = (0..5)
        .map(|i| {
            let bump = (i as f64) * 0.2;
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![
                        ("MU", "entropy_lighter", 2.0 + bump, 10_000.0),
                        ("io:NVDA", "entropy_lighter", 2.5 + bump, 10_000.0),
                        ("AAPL", "entropy_lighter", 1.8 + bump, 10_000.0),
                    ],
                )],
            )
        })
        .collect();
    let wf_bal = build_wf(balanced_windows);
    let audit_bal = evaluate_walkforward_promotion(&wf_bal, Some(5), &pol).unwrap();
    assert_eq!(audit_bal.arms[0].verdict, PromotionVerdict::Retain);
    let conc = audit_bal.arms[0].concentration.as_ref().unwrap();
    assert_eq!(conc.window_count, 5);
    assert_eq!(conc.symbol_count, 3);
    assert_eq!(conc.best_symbol.as_deref(), Some("NVDA"));
    assert!(conc.top_window_positive_share.unwrap() < 0.30);
    assert!(conc.top_symbol_positive_share.unwrap() < 0.50);
    assert!(conc.ex_best_window_equity_usd > 20.0);
    assert!(conc.ex_best_symbol_equity_usd.unwrap() > 15.0);
    assert!(conc.window_positive_hhi.unwrap() < 0.25);
    assert!(conc.symbol_positive_hhi.unwrap() < 0.40);
    assert!(
        audit_bal
            .summary_markdown()
            .contains("Attack-2 / Attack-3 Concentration Audit (LOWO & LOSO)")
    );

    // (2) Attack-3 single-window dominance ([+100, -10, +2, +2, +2]) => ELIMINATE on BOTH
    // ex_best_window_equity <= 0 and top_window_share > 0.55!
    let win_dom_eqs = [100.0, -10.0, 2.0, 2.0, 2.0];
    let win_dom_windows: Vec<WalkForwardWindowReport> = win_dom_eqs
        .iter()
        .enumerate()
        .map(|(i, &e)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![
                        ("MU", "entropy_lighter", e * 0.5, 10_000.0),
                        ("NVDA", "entropy_lighter", e * 0.5, 10_000.0),
                    ],
                )],
            )
        })
        .collect();
    let audit_wdom =
        evaluate_walkforward_promotion(&build_wf(win_dom_windows), Some(5), &pol).unwrap();
    assert_eq!(audit_wdom.arms[0].verdict, PromotionVerdict::Eliminate);
    assert!(
        audit_wdom.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack3_ex_best_window_equity_below_floor"))
    );
    assert!(
        audit_wdom.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack3_top_window_share_exceeded(W34:"))
    );

    // (3) Attack-2 single-symbol dominance (NVDA 98% across canonical `io:NVDA` + `NVDA`, MU -1/win
    // or +0.4/win) => ELIMINATE!
    let sym_dom_windows: Vec<WalkForwardWindowReport> = (0..5)
        .map(|i| {
            let nv_label = if i % 2 == 0 { "io:NVDA" } else { "NVDA" };
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![
                        (
                            nv_label,
                            "entropy_lighter",
                            20.0 + (i as f64) * 0.1,
                            10_000.0,
                        ),
                        ("MU", "entropy_lighter", -1.0, 10_000.0),
                    ],
                )],
            )
        })
        .collect();
    let audit_sdom =
        evaluate_walkforward_promotion(&build_wf(sym_dom_windows), Some(5), &pol).unwrap();
    assert_eq!(audit_sdom.arms[0].verdict, PromotionVerdict::Eliminate);
    assert!(
        audit_sdom.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack2_ex_best_symbol_equity_below_floor"))
    );
    assert!(
        audit_sdom.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack2_top_symbol_share_exceeded(NVDA:1.000>0.650)"))
    );

    // (4) Insufficient windows (<2) or symbols (<2) under concentration gates => HOLD (fail closed).
    let one_sym_windows: Vec<WalkForwardWindowReport> = (0..5)
        .map(|i| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![("MU", "entropy_lighter", 3.0 + (i as f64) * 0.2, 10_000.0)],
                )],
            )
        })
        .collect();
    let audit_one_sym =
        evaluate_walkforward_promotion(&build_wf(one_sym_windows), Some(5), &pol).unwrap();
    assert_eq!(audit_one_sym.arms[0].verdict, PromotionVerdict::Hold);
    assert!(
        audit_one_sym.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r == "attack2_loso_requires_at_least_2_symbols")
    );

    let one_win = mk_symbol_window(
        "W34",
        &[(
            "base",
            vec![
                ("MU", "entropy_lighter", 5.0, 10_000.0),
                ("NVDA", "entropy_lighter", 5.0, 10_000.0),
            ],
        )],
    );
    let audit_one_win = evaluate_walkforward_promotion(
        &build_wf(vec![one_win]),
        Some(5),
        &WalkForwardPromotionPolicy {
            min_windows: 1,
            ..pol
        },
    )
    .unwrap();
    assert_eq!(audit_one_win.arms[0].verdict, PromotionVerdict::Hold);
    assert!(
        audit_one_win.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r == "attack3_lowo_requires_at_least_2_windows")
    );

    // (5) Conservation & parity fail-closed checks:
    // (a) Partial symbol attribution across windows MUST fail closed.
    let mut partial_wf = wf_bal.clone();
    partial_wf.windows[1].ablation.arms[0]
        .same_kernel
        .symbol_equity_deltas
        .clear();
    assert!(evaluate_walkforward_promotion(&partial_wf, Some(5), &pol).is_err());

    // (b) Forged symbol sum contradicting window portfolio equity MUST fail closed.
    let mut forged_sym_wf = wf_bal.clone();
    forged_sym_wf.windows[0].ablation.arms[0]
        .same_kernel
        .symbol_equity_deltas[0]
        .terminal_net_equity_delta_usd += 5.0;
    assert!(evaluate_walkforward_promotion(&forged_sym_wf, Some(5), &pol).is_err());

    // (c) Dual-kernel per-symbol equity mismatch fails `symbol_equity_deltas_match` & `parity_passed`.
    let leg_m = wf_bal.windows[0].ablation.arms[0].legacy.clone();
    let mut sk_m = wf_bal.windows[0].ablation.arms[0].same_kernel.clone();
    sk_m.symbol_equity_deltas[0].terminal_net_equity_delta_usd += 0.5;
    sk_m.symbol_equity_deltas[1].terminal_net_equity_delta_usd -= 0.5;
    let parity_chk = evaluate_dual_kernel_parity(&leg_m, &sk_m, ParityTolerance::default());
    assert!(!parity_chk.symbol_equity_deltas_match);
    assert!(!parity_chk.parity_passed);

    // (d) Policy validation rejects out-of-range shares and non-finite floors.
    let mut bad_pol = pol;
    bad_pol.max_top_window_share = Some(1.0);
    assert!(bad_pol.validate().is_err());
    bad_pol.max_top_window_share = None;
    bad_pol.max_top_symbol_share = Some(0.0);
    assert!(bad_pol.validate().is_err());
    bad_pol.max_top_symbol_share = None;
    bad_pol.min_ex_best_symbol_equity_usd = Some(f64::NAN);
    assert!(bad_pol.validate().is_err());
}

#[test]
fn m33_b_standalone_verify_dossier_cli_provenance_tamper_and_symlink_guards() {
    let dir = std::env::temp_dir().join(format!("alephtx_m33_verify_{}", std::process::id()));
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
    let mut first_tape_path = PathBuf::new();
    let mut first_tape_orig = String::new();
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
        let (c_mu_sha, _) = compute_file_sha256(&c_mu).unwrap();
        let (c_nv_sha, _) = compute_file_sha256(&c_nv).unwrap();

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
            lines.push(mk_line(base_t + 82_000, 0.0, sym));
            lines.push(mk_line(base_t + 96_000, 0.0, sym));
            let content = lines.join("\n") + "\n";
            std::fs::write(p, &content).unwrap();
            if w_idx == 0 && sym == "MU" {
                first_tape_path = p.clone();
                first_tape_orig = content;
            }
        }
        let (t_mu_sha, _) = compute_file_sha256(&t_mu).unwrap();
        let (t_nv_sha, _) = compute_file_sha256(&t_nv).unwrap();

        let manifest = PortfolioReplayManifest {
            entries: vec![
                PortfolioSymbolSpec {
                    symbol: "MU".into(),
                    venue_pair: "entropy_lighter".into(),
                    config_path: c_mu,
                    tape_path: t_mu,
                    config_sha256: Some(c_mu_sha),
                    tape_sha256: Some(t_mu_sha),
                    ..Default::default()
                },
                PortfolioSymbolSpec {
                    symbol: "NVDA".into(),
                    venue_pair: "entropy_lighter".into(),
                    config_path: c_nv,
                    tape_path: t_nv,
                    config_sha256: Some(c_nv_sha),
                    tape_sha256: Some(t_nv_sha),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mp = dir.join(format!("w{w_idx}_manifest.json"));
        std::fs::write(&mp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        let (m_sha, _) = compute_file_sha256(&mp).unwrap();
        windows.push(WalkForwardWindowSpec {
            window_label: format!("W{}", 34 + w_idx),
            manifest_path: mp,
            manifest_sha256: Some(m_sha),
            calibration_manifest_path: None,
            calibration_manifest_sha256: None,
        });
    }

    let retain_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(10),
        elasticity_policy: None,
        walkforward: WalkForwardSpec {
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
            promotion_policy: Some(WalkForwardPromotionPolicy {
                min_windows: 2,
                min_breakeven_extra_bps: 0.0,
                min_dsr_prob: 0.50,
                min_prob_beat_baseline: 0.50,
                bootstrap_samples: 200,
                bootstrap_block_len: 1,
                bootstrap_seed: 7,
                min_ex_best_window_equity_usd: Some(0.0),
                min_ex_best_symbol_equity_usd: Some(0.0),
                ..WalkForwardPromotionPolicy::default()
            }),
            windows,
        },
        target_arm: Some("baseline_fifo".into()),
        scenarios: vec![
            WalkForwardStressScenario::default(),
            WalkForwardStressScenario {
                label: "fee_plus_010bp".into(),
                extra_fee_bps_per_leg: 0.10,
                ..Default::default()
            },
        ],
    };
    let spec_p = dir.join("m33_retain_spec.json");
    std::fs::write(&spec_p, serde_json::to_string_pretty(&retain_spec).unwrap()).unwrap();
    let dossier_json_p = dir.join("m33_retain_dossier.json");

    let run_args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m33_retain",
        "--strict-parity",
        "--require-retain",
        "--max-top-window-share",
        "0.85",
        "--max-top-symbol-share",
        "0.85",
        "--json-out",
        dossier_json_p.to_str().unwrap(),
        spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let out = run_portfolio_dossier_cli_args(&run_args)
        .expect("dossier CLI with Attack-2/3 concentration flags must pass RETAIN");
    let dossier_sha = out["dossier_sha256"].as_str().unwrap().to_owned();
    let inputs_sha = out["inputs_bundle_sha256"].as_str().unwrap().to_owned();

    // (1) Standalone verifier CLI passes with full digest checks, live spec re-hashing, and
    // --require-retain!
    let verify_args: Vec<String> = vec![
        "--expected-dossier-sha256",
        &dossier_sha,
        "--expected-inputs-sha256",
        &inputs_sha,
        "--verify-spec-inputs",
        spec_p.to_str().unwrap(),
        "--require-retain",
        dossier_json_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let verified = run_portfolio_verify_dossier_cli_args(&verify_args)
        .expect("standalone basis-portfolio-verify-dossier must succeed on valid dossier");
    assert_eq!(verified["verified"], serde_json::json!(true));
    assert_eq!(verified["joint_verdict"], serde_json::json!("RETAIN"));
    assert_eq!(verified["input_files_verified"], serde_json::json!(11));
    assert_eq!(verified["spec_inputs_reverified"], serde_json::json!(true));

    // (2) Wrong expected digest fails closed.
    let bad_exp_args: Vec<String> = vec![
        "--expected-dossier-sha256",
        &"0".repeat(64),
        dossier_json_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert!(run_portfolio_verify_dossier_cli_args(&bad_exp_args).is_err());

    // (3) Re-signed dossier with forged concentration metric fails closed!
    let mut forged: WalkForwardPromotionDossier =
        serde_json::from_str(&std::fs::read_to_string(&dossier_json_p).unwrap()).unwrap();
    forged.stress_report.scenarios[0]
        .walkforward
        .promotion_audit
        .as_mut()
        .unwrap()
        .arms[0]
        .concentration
        .as_mut()
        .unwrap()
        .top_symbol_positive_share = Some(0.11);
    forged.dossier_sha256 = compute_canonical_dossier_sha256(&forged).unwrap();
    let forged_p = dir.join("m33_forged_conc.json");
    std::fs::write(&forged_p, serde_json::to_string_pretty(&forged).unwrap()).unwrap();
    assert!(
        run_portfolio_verify_dossier_cli_args(&[forged_p.to_str().unwrap().to_owned()]).is_err()
    );

    // (4) Symlinked dossier file and sealed-holdout path fail closed!
    #[cfg(unix)]
    {
        let link_p = dir.join("m33_link_dossier.json");
        std::os::unix::fs::symlink(&dossier_json_p, &link_p).unwrap();
        assert!(
            run_portfolio_verify_dossier_cli_args(&[link_p.to_str().unwrap().to_owned()]).is_err()
        );
    }
    let sealed_p = dir.join("W41_sealed_dossier.json");
    assert!(
        run_portfolio_verify_dossier_cli_args(&[sealed_p.to_str().unwrap().to_owned()]).is_err()
    );

    // (5) Post-dossier on-disk tape mutation causes `--verify-spec-inputs` to fail closed!
    // First test [P1-1] spec-binding attacks while on-disk tapes are still intact:
    // (a) Re-signed dossier dropping scenarios[1] while keeping exact spec input_digests MUST fail!
    let base_dossier: WalkForwardPromotionDossier =
        serde_json::from_str(&std::fs::read_to_string(&dossier_json_p).unwrap()).unwrap();
    let mut dropped_sc = base_dossier.clone();
    dropped_sc.stress_report.scenarios.truncate(1);
    dropped_sc.stress_report.scenario_count = 1;
    let sc0 = &dropped_sc.stress_report.scenarios[0];
    dropped_sc.stress_report.worst_scenario_label = sc0.scenario.label.clone();
    dropped_sc.stress_report.worst_target_cum_equity_usd = sc0.target_cum_equity_usd;
    dropped_sc.stress_report.worst_target_stitched_drawdown_usd = sc0.target_stitched_drawdown_usd;
    dropped_sc.stress_report.sensitivity_audit = Some(
        crate::strategy::basis_replay::elasticity::compute_stress_sensitivity_audit(
            &dropped_sc.stress_report.scenarios,
            Default::default(),
        )
        .unwrap(),
    );
    dropped_sc.dossier_sha256 = compute_canonical_dossier_sha256(&dropped_sc).unwrap();
    verify_dossier_digest(&dropped_sc)
        .expect("self-consistent 1-scenario dossier verifies standalone");
    let dropped_sc_p = dir.join("m33_dropped_sc.json");
    std::fs::write(
        &dropped_sc_p,
        serde_json::to_string_pretty(&dropped_sc).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_dossier_cli_args(&[
            "--verify-spec-inputs".into(),
            spec_p.to_str().unwrap().into(),
            dropped_sc_p.to_str().unwrap().into(),
        ])
        .is_err(),
        "[P1-1] --verify-spec-inputs must reject forged dossier that dropped stress scenarios"
    );

    // (b) Re-signed dossier lowering effective_trials below spec min_m_cum_trials MUST fail!
    let mut low_trials = base_dossier.clone();
    low_trials.m_cum_trials_applied = Some(2);
    for sc in &mut low_trials.stress_report.scenarios {
        let pol = sc.walkforward.promotion_audit.as_ref().unwrap().policy;
        sc.walkforward.promotion_audit =
            Some(evaluate_walkforward_promotion(&sc.walkforward, Some(2), &pol).unwrap());
    }
    low_trials.effective_trials_count = low_trials.stress_report.scenarios[0]
        .walkforward
        .promotion_audit
        .as_ref()
        .unwrap()
        .effective_trials_count;
    low_trials.dossier_sha256 = compute_canonical_dossier_sha256(&low_trials).unwrap();
    verify_dossier_digest(&low_trials)
        .expect("self-consistent low-trial dossier verifies standalone");
    let low_trials_p = dir.join("m33_low_trials.json");
    std::fs::write(
        &low_trials_p,
        serde_json::to_string_pretty(&low_trials).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_dossier_cli_args(&[
            "--verify-spec-inputs".into(),
            spec_p.to_str().unwrap().into(),
            low_trials_p.to_str().unwrap().into(),
        ])
        .is_err(),
        "[P1-1] --verify-spec-inputs must reject dossier below spec min_m_cum_trials"
    );

    // (c) [P1-1a] When spec.target_arm is None, hindsight switching evaluated_target_arm to a
    // different arm and re-signing MUST fail `--verify-spec-inputs`!
    let mut none_target_spec = retain_spec.clone();
    none_target_spec.target_arm = None;
    let nt_spec_p = dir.join("m33_none_target_spec.json");
    std::fs::write(
        &nt_spec_p,
        serde_json::to_string_pretty(&none_target_spec).unwrap(),
    )
    .unwrap();
    let nt_dossier_p = dir.join("m33_none_target_dossier.json");
    let _ = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W35_m33_nt".into(),
        "--json-out".into(),
        nt_dossier_p.to_str().unwrap().into(),
        nt_spec_p.to_str().unwrap().into(),
    ])
    .unwrap();
    let mut switched: WalkForwardPromotionDossier =
        serde_json::from_str(&std::fs::read_to_string(&nt_dossier_p).unwrap()).unwrap();
    let alt_arm = switched.stress_report.scenarios[0]
        .walkforward
        .arms
        .iter()
        .find(|a| a.name != switched.evaluated_target_arm)
        .unwrap()
        .name
        .clone();
    switched.evaluated_target_arm = alt_arm.clone();
    switched.stress_report.evaluated_target_arm = alt_arm.clone();
    for sc in &mut switched.stress_report.scenarios {
        let a = sc
            .walkforward
            .arms
            .iter()
            .find(|x| x.name == alt_arm)
            .unwrap();
        sc.target_arm_name = alt_arm.clone();
        sc.target_cum_equity_usd = a.cumulative_terminal_equity_usd;
        sc.target_stitched_drawdown_usd = a.stitched_close_max_drawdown_usd;
        sc.target_worst_window_drawdown_usd = a.worst_window_drawdown_usd;
        sc.target_aggregate_breakeven_extra_bps = a.aggregate_breakeven_extra_bps;
        sc.target_total_orphans = a.total_single_leg_orphans;
    }
    let alt_promo = switched.stress_report.scenarios[0]
        .walkforward
        .promotion_audit
        .as_ref()
        .unwrap()
        .arms
        .iter()
        .find(|a| a.name == alt_arm)
        .unwrap();
    switched.baseline_verdict = alt_promo.verdict;
    switched.joint_verdict = alt_promo.verdict;
    switched.blocking_reasons = alt_promo
        .elimination_reasons
        .iter()
        .map(|r| format!("baseline_elim:{r}"))
        .chain(
            alt_promo
                .hold_reasons
                .iter()
                .map(|r| format!("baseline_hold:{r}")),
        )
        .collect();
    let sc_worst = switched
        .stress_report
        .scenarios
        .iter()
        .min_by(|x, y| x.target_cum_equity_usd.total_cmp(&y.target_cum_equity_usd))
        .unwrap();
    switched.stress_report.worst_scenario_label = sc_worst.scenario.label.clone();
    switched.stress_report.worst_target_cum_equity_usd = sc_worst.target_cum_equity_usd;
    switched.stress_report.worst_target_stitched_drawdown_usd = switched
        .stress_report
        .scenarios
        .iter()
        .map(|s| s.target_stitched_drawdown_usd)
        .fold(0.0_f64, f64::max);
    switched.dossier_sha256 = compute_canonical_dossier_sha256(&switched).unwrap();
    verify_dossier_digest(&switched).expect("hindsight-switched dossier is self-consistent");
    let switched_p = dir.join("m33_switched_arm.json");
    std::fs::write(
        &switched_p,
        serde_json::to_string_pretty(&switched).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_dossier_cli_args(&[
            "--verify-spec-inputs".into(),
            nt_spec_p.to_str().unwrap().into(),
            switched_p.to_str().unwrap().into(),
        ])
        .is_err(),
        "[P1-1a] --verify-spec-inputs must reject hindsight target-arm switch when spec.target_arm is None"
    );

    // (d) [P1-3] Nested sealed holdout label ("W41") inside benign-cohort dossier MUST fail BOTH
    // verify_dossier_digest and CLI verifier!
    let mut nested_sealed = base_dossier.clone();
    nested_sealed.cohort_label = "candidate_release_v1".into();
    nested_sealed.stress_report.cohort_label = "candidate_release_v1".into();
    nested_sealed.stress_report.scenarios[0].walkforward.windows[0].window_label = "W41".into();
    for sc in &mut nested_sealed.stress_report.scenarios {
        let pol = sc.walkforward.promotion_audit.as_ref().unwrap().policy;
        sc.walkforward.promotion_audit = Some(
            evaluate_walkforward_promotion(
                &sc.walkforward,
                nested_sealed.m_cum_trials_applied,
                &pol,
            )
            .unwrap(),
        );
    }
    nested_sealed.dossier_sha256 = compute_canonical_dossier_sha256(&nested_sealed).unwrap();
    assert!(
        verify_dossier_digest(&nested_sealed).is_err(),
        "[P1-3] verify_dossier_digest must reject nested sealed window_label W41"
    );
    let nested_sealed_p = dir.join("candidate_release_v1.json");
    std::fs::write(
        &nested_sealed_p,
        serde_json::to_string_pretty(&nested_sealed).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_verify_dossier_cli_args(&[nested_sealed_p.to_str().unwrap().into()]).is_err()
    );

    // (e) On-disk tape mutation causes `--verify-spec-inputs` to fail closed!
    std::fs::write(&first_tape_path, format!("{first_tape_orig}\n")).unwrap();
    assert!(run_portfolio_verify_dossier_cli_args(&verify_args).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
