//! Milestone 32A offline regression tests:
//! - Unified cryptographically-hashed offline promotion dossier (`basis_replay_dossier.rs` + CLI
//!   `cross_venue basis-portfolio-dossier`), uniting baseline DSR/Bootstrap/PBO promotion gating
//!   with Attack-5 cost/latency stress survival and tamper-evident SHA-256 input provenance.
//! - End-to-end Rust schema alignment with `aleph_sealed_eval_gateway.py` (`evaluator_sha256`,
//!   `min_m_cum_trials`, `manifest_sha256`, `calibration_manifest_sha256`, `config_sha256`,
//!   `tape_sha256`) and active on-disk SHA-256 mismatch rejection.

use super::m25::seq_cfg;
use super::*;
use crate::strategy::basis_replay::ablation::ParityTolerance;
use crate::strategy::basis_replay::dossier::{
    PROMOTION_DOSSIER_SCHEMA_VERSION, WalkForwardPromotionDossier,
    compute_canonical_dossier_sha256, compute_file_sha256, run_portfolio_dossier_cli_args,
    run_promotion_dossier_from_stress_spec_file, verify_dossier_digest,
};
use crate::strategy::basis_replay::promotion::{
    ArmPromotionAudit, PromotionVerdict, WalkForwardPromotionAudit, WalkForwardPromotionOverrides,
    WalkForwardPromotionPolicy,
};
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, calibrate_basis_portfolio_risk_from_manifest_file,
};
use crate::strategy::basis_replay::stress::{
    WalkForwardStressScenario, WalkForwardStressSpec, select_default_target_arm,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardArmAggregate, WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec,
    WalkForwardWindowSpec, run_walkforward_from_spec_file,
};

#[test]
fn m32_a_promotion_dossier_sha256_provenance_tamper_detection_and_joint_verdicts() {
    let dir = std::env::temp_dir().join(format!("alephtx_m32_dossier_{}", std::process::id()));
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
        let eval_shift = if w_idx == 0 { -22.0 } else { -28.0 };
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
            min_m_cum_trials: Some(120),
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

    let base_wf = WalkForwardSpec {
        evaluator_sha256: Some("a".repeat(64)),
        min_m_cum_trials: Some(300),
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

    // (1) Default min_windows=5 > 2 windows => baseline HOLD + Attack-5 SURVIVED => joint HOLD.
    let hold_spec = WalkForwardStressSpec {
        evaluator_sha256: Some("b".repeat(64)),
        min_m_cum_trials: Some(500),
        elasticity_policy: None,
        walkforward: base_wf.clone(),
        target_arm: None,
        scenarios: vec![
            WalkForwardStressScenario::default(),
            WalkForwardStressScenario {
                label: "fee_plus_025bp".into(),
                extra_fee_bps_per_leg: 0.25,
                ..Default::default()
            },
        ],
    };
    let hold_spec_p = dir.join("dossier_hold.json");
    std::fs::write(
        &hold_spec_p,
        serde_json::to_string_pretty(&hold_spec).unwrap(),
    )
    .unwrap();

    let md_out = dir.join("dossier_hold.md");
    let json_out = dir.join("dossier_hold.json.out");
    let cli_args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m32_dossier",
        "--strict-parity",
        "--markdown-out",
        md_out.to_str().unwrap(),
        "--json-out",
        json_out.to_str().unwrap(),
        hold_spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let val = run_portfolio_dossier_cli_args(&cli_args)
        .expect("dossier CLI with full pinned SHA-256 digests must succeed");
    assert_eq!(val["m_cum_trials_applied"], serde_json::json!(500));

    // Embedded `m_cum_trials_applied` inside WalkForwardPromotionDossier means BOTH CLI JSON
    // output and `--json-out` deserialize directly and pass `verify_dossier_digest` unmodified!
    let dossier: WalkForwardPromotionDossier = serde_json::from_value(val).unwrap();
    let on_disk_dossier: WalkForwardPromotionDossier =
        serde_json::from_str(&std::fs::read_to_string(&json_out).unwrap()).unwrap();
    assert_eq!(dossier, on_disk_dossier);
    assert_eq!(dossier.m_cum_trials_applied, Some(500));
    assert_eq!(dossier.schema_version, PROMOTION_DOSSIER_SCHEMA_VERSION);
    assert_eq!(dossier.joint_verdict, PromotionVerdict::Hold);
    assert_eq!(dossier.baseline_verdict, PromotionVerdict::Hold);
    assert!(dossier.stress_survived_all);
    assert!(dossier.all_scenarios_parity_passed);
    assert_eq!(dossier.effective_trials_count, 500);
    // 1 stress_spec + 2 * (1 window manifest + 2 configs + 2 tapes) = 11 hashed inputs!
    assert_eq!(dossier.input_digests.len(), 11);
    assert!(
        dossier
            .input_digests
            .iter()
            .any(|d| d.logical_ref == "window[W34].entry[0:MU].tape")
    );
    assert!(
        dossier
            .input_digests
            .iter()
            .all(|d| !d.logical_ref.contains('/') && !d.logical_ref.contains('\\')),
        "logical_ref must stay portable and never leak host paths"
    );
    verify_dossier_digest(&dossier).expect("unmodified dossier digest must verify cleanly");
    verify_dossier_digest(&on_disk_dossier).expect("on-disk --json-out dossier must verify");

    let md = std::fs::read_to_string(&md_out).unwrap();
    assert!(md.contains("## Executive Promotion Verdict"));
    assert!(md.contains("## Input File SHA-256 Provenance"));
    assert!(md.contains("## Attack-5 Stress Envelope Scorecard"));
    assert!(md.contains(&dossier.dossier_sha256));

    // --require-retain MUST fail closed when joint_verdict == HOLD.
    let require_retain_args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m32_hold_req",
        "--require-retain",
        hold_spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert!(run_portfolio_dossier_cli_args(&require_retain_args).is_err());

    // (2) Tamper detection: mutating fields OR forging a self-contradictory re-signed dossier
    // MUST fail closed!
    let mut tamper_verdict = dossier.clone();
    tamper_verdict.joint_verdict = PromotionVerdict::Retain;
    assert!(verify_dossier_digest(&tamper_verdict).is_err());

    let mut tamper_input = dossier.clone();
    tamper_input.input_digests[0].byte_len += 1;
    assert!(verify_dossier_digest(&tamper_input).is_err());

    // Re-signed dossier with forged arm aggregate contradicting `windows` MUST fail closed!
    let mut forged_agg = dossier.clone();
    forged_agg.stress_report.scenarios[0].walkforward.arms[0].cumulative_terminal_equity_usd +=
        50.0;
    forged_agg.dossier_sha256 = compute_canonical_dossier_sha256(&forged_agg).unwrap();
    assert!(
        verify_dossier_digest(&forged_agg).is_err(),
        "re-signed dossier with forged walkforward arm aggregate must fail verification"
    );

    // Re-signed dossier with forged baseline promotion verdict contradicting `evaluate_walkforward_promotion`
    // MUST fail closed!
    let mut forged_promo = dossier.clone();
    if let Some(promo) = forged_promo.stress_report.scenarios[0]
        .walkforward
        .promotion_audit
        .as_mut()
    {
        for arm in &mut promo.arms {
            if arm.name == forged_promo.evaluated_target_arm {
                arm.verdict = PromotionVerdict::Retain;
                arm.hold_reasons.clear();
            }
        }
        promo.recommended_overall_verdict = PromotionVerdict::Retain;
        promo.best_retained_arm = Some(forged_promo.evaluated_target_arm.clone());
    }
    forged_promo.joint_verdict = PromotionVerdict::Retain;
    forged_promo.baseline_verdict = PromotionVerdict::Retain;
    forged_promo.blocking_reasons.clear();
    forged_promo.dossier_sha256 = compute_canonical_dossier_sha256(&forged_promo).unwrap();
    assert!(
        verify_dossier_digest(&forged_promo).is_err(),
        "re-signed dossier with forged promotion_audit verdict must fail verification"
    );

    // (3) Extreme Attack-5 stress (+25bp/leg) => BREAKER_KILLED => joint_verdict == ELIMINATE!
    let elim_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: Some(10),
        elasticity_policy: None,
        walkforward: base_wf.clone(),
        target_arm: Some(dossier.evaluated_target_arm.clone()),
        scenarios: vec![
            WalkForwardStressScenario::default(),
            WalkForwardStressScenario {
                label: "fee_plus_25bp_kill".into(),
                extra_fee_bps_per_leg: 25.0,
                ..Default::default()
            },
        ],
    };
    let elim_spec_p = dir.join("dossier_elim.json");
    std::fs::write(
        &elim_spec_p,
        serde_json::to_string_pretty(&elim_spec).unwrap(),
    )
    .unwrap();
    let (elim_dossier, _) = run_promotion_dossier_from_stress_spec_file(
        "W34-W35_m32_elim",
        &elim_spec_p,
        false,
        WalkForwardPromotionOverrides::default(),
        None,
        ParityTolerance::default(),
    )
    .unwrap();
    assert_eq!(elim_dossier.joint_verdict, PromotionVerdict::Eliminate);
    assert!(!elim_dossier.stress_survived_all);
    assert!(
        elim_dossier
            .blocking_reasons
            .iter()
            .any(|r| r.contains("attack5_stress_survival_failed(fee_plus_25bp_kill)"))
    );
    verify_dossier_digest(&elim_dossier).unwrap();

    // Re-signed dossier forging `scenario_survived=true` on a BREAKER_KILLED scenario MUST fail!
    let mut forged_surv = elim_dossier.clone();
    forged_surv.stress_report.scenarios[1].scenario_survived = true;
    forged_surv.stress_report.scenarios[1]
        .survival_failure_reasons
        .clear();
    forged_surv.stress_report.survived_all_scenarios = true;
    forged_surv.stress_survived_all = true;
    forged_surv.dossier_sha256 = compute_canonical_dossier_sha256(&forged_surv).unwrap();
    assert!(
        verify_dossier_digest(&forged_surv).is_err(),
        "re-signed dossier forging scenario_survived=true must fail verification"
    );

    // (4) Qualifying RETAIN case (min_windows=2, baseline_fifo target, low trials=10) passes
    // --require-retain!
    let mut retain_wf = base_wf.clone();
    retain_wf.min_m_cum_trials = None;
    retain_wf.promotion_policy = Some(WalkForwardPromotionPolicy {
        min_windows: 2,
        min_breakeven_extra_bps: 0.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 7,
        ..WalkForwardPromotionPolicy::default()
    });
    let retain_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: retain_wf,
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
    let retain_spec_p = dir.join("dossier_retain.json");
    std::fs::write(
        &retain_spec_p,
        serde_json::to_string_pretty(&retain_spec).unwrap(),
    )
    .unwrap();
    let retain_args: Vec<String> = vec![
        "--cohort",
        "W34-W35_m32_retain",
        "--strict-parity",
        "--require-retain",
        retain_spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let retain_val = run_portfolio_dossier_cli_args(&retain_args)
        .expect("qualifying dossier must pass --require-retain");
    assert_eq!(retain_val["joint_verdict"], serde_json::json!("RETAIN"));

    // (5) Fail-closed guards:
    // (a) Stressed scenarios[0] rejected by dossier EVEN when target_arm is Some!
    let stressed_base_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        min_m_cum_trials: None,
        elasticity_policy: None,
        walkforward: base_wf.clone(),
        target_arm: Some("baseline_fifo".into()),
        scenarios: vec![WalkForwardStressScenario {
            label: "fee_plus_025bp".into(),
            extra_fee_bps_per_leg: 0.25,
            ..Default::default()
        }],
    };
    let sb_p = dir.join("dossier_stressed_base.json");
    std::fs::write(
        &sb_p,
        serde_json::to_string_pretty(&stressed_base_spec).unwrap(),
    )
    .unwrap();
    assert!(
        run_promotion_dossier_from_stress_spec_file(
            "W34-W35_stressed_base",
            &sb_p,
            false,
            WalkForwardPromotionOverrides::default(),
            None,
            ParityTolerance::default(),
        )
        .is_err()
    );

    // (b) Malformed SHA-256 hex or calibration_manifest_sha256 without calibration_manifest_path.
    let mut bad_hex = base_wf.clone();
    bad_hex.windows[0].manifest_sha256 = Some("not-a-sha256".into());
    assert!(bad_hex.validate().is_err());

    let mut stray_cal_sha = base_wf.clone();
    stray_cal_sha.windows[0].calibration_manifest_sha256 = Some("a".repeat(64));
    assert!(stray_cal_sha.validate().is_err());

    // (c) Active on-disk SHA-256 tamper rejection in dossier, walkforward, standalone replay,
    // AND standalone risk calibrator!
    std::fs::write(&first_tape_path, format!("{first_tape_orig}\n")).unwrap();
    let tamper_err = run_promotion_dossier_from_stress_spec_file(
        "W34-W35_tamper",
        &hold_spec_p,
        false,
        WalkForwardPromotionOverrides::default(),
        None,
        ParityTolerance::default(),
    )
    .expect_err("tampered on-disk tape contradicting tape_sha256 must fail closed");
    assert!(tamper_err.to_string().contains("SHA-256 mismatch"));

    let wf_p = dir.join("wf_tamper.json");
    std::fs::write(&wf_p, serde_json::to_string_pretty(&base_wf).unwrap()).unwrap();
    let wf_tamper_err = run_walkforward_from_spec_file(
        "W34-W35_wf_tamper",
        &wf_p,
        false,
        ParityTolerance::default(),
    )
    .expect_err("walkforward must also reject tampered tape_sha256");
    assert!(wf_tamper_err.to_string().contains("SHA-256 mismatch"));

    let w0_manifest_path = &base_wf.windows[0].manifest_path;
    let replay_tamper_err = run_portfolio_basis_manifest_file(w0_manifest_path)
        .expect_err("standalone basis-portfolio-replay must reject tampered tape_sha256");
    assert!(replay_tamper_err.to_string().contains("SHA-256 mismatch"));

    let calib_tamper_err = calibrate_basis_portfolio_risk_from_manifest_file(
        "W34_cal_tamper",
        w0_manifest_path,
        &base_wf.calibration,
    )
    .expect_err("standalone basis-portfolio-calibrate-risk must reject tampered tape_sha256");
    assert!(calib_tamper_err.to_string().contains("SHA-256 mismatch"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m32_b_default_target_arm_prefers_retained_and_hold_over_eliminated_high_equity_arm() {
    let mk_agg = |name: &str, eq: f64, dd: f64| WalkForwardArmAggregate {
        name: name.to_owned(),
        window_count: 5,
        positive_equity_windows: 5,
        cumulative_realized_pnl_usd: eq,
        cumulative_fees_usd: 0.0,
        cumulative_net_cash_usd: eq,
        cumulative_net_cash_with_funding_usd: eq,
        cumulative_terminal_equity_usd: eq,
        delta_cumulative_equity_vs_baseline_usd: 0.0,
        cumulative_traded_notional_usd: 100_000.0,
        aggregate_breakeven_extra_bps: Some(1.0),
        peak_portfolio_gross_notional_usd: 500.0,
        worst_window_drawdown_usd: dd,
        stitched_close_max_drawdown_usd: dd,
        mean_window_equity_usd: eq / 5.0,
        std_window_equity_usd: Some(0.5),
        t_stat_window_equity: Some(4.0),
        worst_window_equity_usd: 1.0,
        best_window_equity_usd: 5.0,
        total_entries_filled: 10,
        total_exits_filled: 10,
        total_delayed_order_misses: 0,
        total_single_leg_orphans: 0,
        total_orphan_unwind_fills: 0,
        total_venue_cap_blocked_entries: 0,
        total_portfolio_downsized_entries: 0,
        total_rotations: 0,
        total_challengers_filled: 0,
        total_priority_windows_expired: 0,
        all_windows_parity_passed: true,
        all_windows_conservation_passed: true,
    };
    let mk_arm_audit = |name: &str, verdict: PromotionVerdict| ArmPromotionAudit {
        name: name.to_owned(),
        verdict,
        observed_window_sharpe: Some(2.0),
        sr0_null_threshold: Some(0.5),
        dsr_prob: Some(0.99),
        prob_beat_baseline: Some(0.95),
        cum_eq_ci90_low_usd: 5.0,
        cum_eq_ci90_high_usd: 20.0,
        delta_eq_ci90_low_usd: 0.0,
        delta_eq_ci90_high_usd: 0.0,
        concentration: None,
        fdr: None,
        stability: None,
        efficiency: None,
        tail_risk: None,
        regime: None,
        elimination_reasons: Vec::new(),
        hold_reasons: Vec::new(),
    };

    // Case 1: Higher-equity arm is ELIMINATE (e.g. drawdown breach), lower-equity arm is RETAIN
    // => MUST select best_retained_arm!
    let wf_retain = WalkForwardReport {
        cohort_label: "W34-W38_select_retain".to_owned(),
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        window_count: 5,
        all_parity_passed: true,
        all_conservation_passed: true,
        promotion_audit: Some(WalkForwardPromotionAudit {
            policy: WalkForwardPromotionPolicy::default(),
            effective_trials_count: 10,
            window_count: 5,
            effective_block_len: 2,
            recommended_overall_verdict: PromotionVerdict::Retain,
            best_retained_arm: Some("risk_cap_safe".to_owned()),
            pbo_audit: None,
            arms: vec![
                mk_arm_audit("risk_cap_safe", PromotionVerdict::Retain),
                mk_arm_audit("unbounded_high_dd", PromotionVerdict::Eliminate),
            ],
        }),
        arms: vec![
            mk_agg("risk_cap_safe", 12.0, 4.0),
            mk_agg("unbounded_high_dd", 40.0, 90.0),
        ],
        windows: Vec::new(),
    };
    assert_eq!(select_default_target_arm(&wf_retain), "risk_cap_safe");

    // Case 2: No RETAIN arm; HOLD arm MUST be preferred over higher-equity ELIMINATE arm!
    let wf_hold = WalkForwardReport {
        promotion_audit: Some(WalkForwardPromotionAudit {
            policy: WalkForwardPromotionPolicy::default(),
            effective_trials_count: 10,
            window_count: 5,
            effective_block_len: 2,
            recommended_overall_verdict: PromotionVerdict::Hold,
            best_retained_arm: None,
            pbo_audit: None,
            arms: vec![
                mk_arm_audit("risk_cap_hold", PromotionVerdict::Hold),
                mk_arm_audit("unbounded_high_dd", PromotionVerdict::Eliminate),
            ],
        }),
        arms: vec![
            mk_agg("risk_cap_hold", 10.0, 3.0),
            mk_agg("unbounded_high_dd", 40.0, 90.0),
        ],
        ..wf_retain.clone()
    };
    assert_eq!(select_default_target_arm(&wf_hold), "risk_cap_hold");

    // Case 3: No promotion_audit (plain stress CLI) falls back to highest parity-clean equity arm.
    let wf_plain = WalkForwardReport {
        promotion_audit: None,
        arms: vec![mk_agg("arm_low", 10.0, 3.0), mk_agg("arm_high", 40.0, 5.0)],
        ..wf_retain
    };
    assert_eq!(select_default_target_arm(&wf_plain), "arm_high");
}
