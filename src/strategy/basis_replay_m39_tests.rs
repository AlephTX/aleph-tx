//! Milestone 39 end-to-end & adversarial tests:
//! - Pillar 39A: Pure-Rust Attack-5 stress-sensitivity elasticity, fee/latency slopes, implied
//!   fee cliff, equity retention ratio, drawdown amplification (including 0 -> positive unbounded
//!   fail-closed), non-monotone fee-cliff detection, CLI override non-loosening, and dossier
//!   digest/spec-binding verification.
//! - Pillar 39B: Unified offline release-packet verifier CLI
//!   (`cross_venue basis-portfolio-verify-packet`), end-to-end cross-binding across real
//!   `bundle + comparison + ledger`, mix-and-match spoofing rejection, forged re-signed packet
//!   rejection, unknown JSON field smuggling rejection, and canonical symlink sealed-dir guard.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::bundle_audit::{
    OfflinePromotionBundleAuditReport, run_portfolio_audit_bundle_cli_args,
};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args,
    run_portfolio_verify_dossier_cli_args, verify_dossier_digest,
};
use crate::strategy::basis_replay::dossier_diff::{
    DossierComparisonReport, run_portfolio_compare_dossiers_cli_args,
};
use crate::strategy::basis_replay::elasticity::{
    StressElasticityPolicy, StressSensitivityAudit, compute_stress_sensitivity_audit,
};
use crate::strategy::basis_replay::ledger::{
    PromotionLedgerReport, run_portfolio_audit_ledger_cli_args,
};
use crate::strategy::basis_replay::packet::{
    OfflineReleasePacketAuditReport, RELEASE_PACKET_AUDIT_SCHEMA_VERSION,
    compute_canonical_packet_audit_sha256, run_portfolio_verify_packet_cli_args,
    verify_release_packet_audit_digest,
};
use crate::strategy::basis_replay::promotion::{PromotionVerdict, WalkForwardPromotionPolicy};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::risk_export::run_portfolio_export_risk_caps_cli_args;
use crate::strategy::basis_replay::stress::{
    WalkForwardStressScenario, WalkForwardStressScenarioReport, WalkForwardStressSpec,
};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::PathBuf;

fn resign_packet(mut rep: OfflineReleasePacketAuditReport) -> OfflineReleasePacketAuditReport {
    rep.packet_audit_sha256.clear();
    let mut stabilized: OfflineReleasePacketAuditReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.packet_audit_sha256 = compute_canonical_packet_audit_sha256(&stabilized).unwrap();
    stabilized
}

fn mk_scenario_report(
    scenario: WalkForwardStressScenario,
    eq: f64,
    dd: f64,
    orphans: u64,
    survived: bool,
) -> WalkForwardStressScenarioReport {
    let wf = build_wf(vec![mk_symbol_window(
        "W34",
        &[("arm", vec![("NVDA", "el", eq, 10_000.0)])],
    )]);
    WalkForwardStressScenarioReport {
        scenario,
        target_arm_name: "arm".to_owned(),
        target_cum_equity_usd: eq,
        target_stitched_drawdown_usd: dd,
        target_worst_window_drawdown_usd: dd,
        target_aggregate_breakeven_extra_bps: Some(1.0),
        target_total_orphans: orphans,
        target_parity_passed: true,
        target_conservation_passed: true,
        best_arm_name: "arm".to_owned(),
        best_arm_cum_equity_usd: eq,
        scenario_survived: survived,
        survival_failure_reasons: if survived {
            Vec::new()
        } else {
            vec!["failed".to_owned()]
        },
        walkforward: wf,
    }
}

#[test]
fn m39_a_stress_elasticity_slopes_cliff_retention_dd_amplification_and_non_monotone_guards() {
    let scs = vec![
        mk_scenario_report(WalkForwardStressScenario::default(), 100.0, 10.0, 0, true),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "fee_025".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                ..Default::default()
            },
            75.0,
            15.0,
            0,
            true,
        ),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "fee_050".to_owned(),
                extra_fee_bps_per_leg: 0.50,
                ..Default::default()
            },
            50.0,
            20.0,
            1,
            true,
        ),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "lat_200ms".to_owned(),
                add_hedge_order_delay_ms: 200,
                ..Default::default()
            },
            80.0,
            12.0,
            0,
            true,
        ),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "combined".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                add_hedge_order_delay_ms: 200,
                ..Default::default()
            },
            40.0,
            25.0,
            2,
            true,
        ),
    ];

    // 1. Exact elasticity metrics:
    //    - worst_stressed_eq = 40.0 -> retention = 0.40
    //    - fee slope = (75-100)/0.25 = -100 USD/bp -> implied cliff = 100/100 = 1.0 bp
    //    - latency slope = (80-100)/2.0 = -10 USD/100ms
    //    - max dd amp = 25/10 = 2.5x; worst orphan delta = +2; non_monotone = 0
    let ok_pol = StressElasticityPolicy {
        min_stress_equity_retention: Some(0.40),
        max_stress_drawdown_amplification: Some(2.50),
    };
    let audit = compute_stress_sensitivity_audit(&scs, ok_pol).unwrap();
    assert!(audit.baseline_is_zero_stress);
    assert_eq!(audit.stressed_scenario_count, 4);
    assert_eq!(audit.fee_only_scenario_count, 2);
    assert_eq!(audit.latency_only_scenario_count, 1);
    assert_eq!(audit.combined_scenario_count, 1);
    assert!((audit.min_equity_retention_ratio.unwrap() - 0.40).abs() < 1e-12);
    assert!((audit.worst_fee_slope_usd_per_bp.unwrap() + 100.0).abs() < 1e-12);
    assert!((audit.implied_fee_cliff_bps.unwrap() - 1.0).abs() < 1e-12);
    assert!((audit.worst_latency_slope_usd_per_100ms.unwrap() + 10.0).abs() < 1e-12);
    assert!((audit.max_survived_extra_fee_bps - 0.50).abs() < 1e-12);
    assert_eq!(audit.max_survived_delay_ms, 200);
    assert!((audit.max_drawdown_amplification_ratio.unwrap() - 2.5).abs() < 1e-12);
    assert_eq!(audit.worst_stressed_orphan_delta, 2);
    assert_eq!(audit.non_monotone_fee_cliff_count, 0);
    assert!(audit.elasticity_gate_failures.is_empty());

    // 2. Tighter retention / amplification caps MUST fail closed!
    let strict_pol = StressElasticityPolicy {
        min_stress_equity_retention: Some(0.50),
        max_stress_drawdown_amplification: Some(2.0),
    };
    let fail_audit = compute_stress_sensitivity_audit(&scs, strict_pol).unwrap();
    assert!(
        fail_audit
            .elasticity_gate_failures
            .iter()
            .any(|r| r.contains("stress_equity_retention_below_floor"))
    );
    assert!(
        fail_audit
            .elasticity_gate_failures
            .iter()
            .any(|r| r.contains("stress_drawdown_amplification_above_cap"))
    );

    // 3. Baseline DD = 0.0 -> Stressed DD = +5.0 MUST fail closed as unbounded!
    let dd_blowup = vec![
        mk_scenario_report(WalkForwardStressScenario::default(), 100.0, 0.0, 0, true),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "fee_025".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                ..Default::default()
            },
            90.0,
            5.0,
            0,
            true,
        ),
    ];
    let blow_audit = compute_stress_sensitivity_audit(
        &dd_blowup,
        StressElasticityPolicy {
            min_stress_equity_retention: None,
            max_stress_drawdown_amplification: Some(5.0),
        },
    )
    .unwrap();
    assert!(blow_audit.baseline_dd_zero_stressed_dd_positive);
    assert!(blow_audit.max_drawdown_amplification_ratio.is_none());
    assert!(
        blow_audit
            .elasticity_gate_failures
            .iter()
            .any(|r| r == "stress_drawdown_amplification_unbounded")
    );

    // 4. Baseline-only (no stressed scenarios) MUST fail closed when elasticity gates are active!
    let base_only = compute_stress_sensitivity_audit(&scs[..1], ok_pol).unwrap();
    assert!(
        base_only
            .elasticity_gate_failures
            .iter()
            .any(|r| r == "no_stressed_scenarios_for_elasticity_gate")
    );

    // 5. Non-monotone fee cliff (+0.50bp > +0.25bp equity) is detected & counted!
    let non_mono = vec![
        mk_scenario_report(WalkForwardStressScenario::default(), 100.0, 5.0, 0, true),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "fee_025".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                ..Default::default()
            },
            70.0,
            5.0,
            0,
            true,
        ),
        mk_scenario_report(
            WalkForwardStressScenario {
                label: "fee_050".to_owned(),
                extra_fee_bps_per_leg: 0.50,
                ..Default::default()
            },
            85.0,
            5.0,
            0,
            true,
        ),
    ];
    let nm_audit =
        compute_stress_sensitivity_audit(&non_mono, StressElasticityPolicy::default()).unwrap();
    assert_eq!(nm_audit.non_monotone_fee_cliff_count, 1);

    // 6. CLI override cannot loosen preregistered spec bounds; deny_unknown_fields holds!
    let spec_pol = Some(StressElasticityPolicy {
        min_stress_equity_retention: Some(0.60),
        max_stress_drawdown_amplification: Some(2.0),
    });
    assert!(
        StressElasticityPolicy {
            min_stress_equity_retention: Some(0.40),
            max_stress_drawdown_amplification: None,
        }
        .resolve(spec_pol)
        .is_err()
    );
    assert!(
        StressElasticityPolicy {
            min_stress_equity_retention: None,
            max_stress_drawdown_amplification: Some(3.0),
        }
        .resolve(spec_pol)
        .is_err()
    );
    let mut smuggled = serde_json::to_value(&audit).unwrap();
    smuggled["extra"] = serde_json::json!(1);
    assert!(serde_json::from_value::<StressSensitivityAudit>(smuggled).is_err());
}

#[test]
fn m39_b_unified_release_packet_cli_end_to_end_cross_binding_spoofing_and_forgery_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m39_b_{}_{}",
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

    let labels = [
        "W34", "W35", "W36", "W37", "W38", "W47", "W48", "W49", "W50", "W51",
    ];
    let mut all_windows = Vec::new();
    for (w_idx, &w_label) in labels.iter().enumerate() {
        let base_t = ((w_idx as u64) + 1) * 2_000_000;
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
            lines.push(mk_line(eval_start + 10_000, -22.0 - (w_idx as f64), sym));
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
        all_windows.push(WalkForwardWindowSpec {
            window_label: w_label.to_owned(),
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let mk_dossier = |cohort: &str,
                      range: std::ops::Range<usize>,
                      trials: u64,
                      total_cap_usd: f64,
                      elast: Option<StressElasticityPolicy>,
                      name: &str| {
        let spec = WalkForwardStressSpec {
            evaluator_sha256: None,
            min_m_cum_trials: Some(trials),
            elasticity_policy: elast,
            target_arm: Some("baseline_fifo".to_owned()),
            walkforward: WalkForwardSpec {
                evaluator_sha256: None,
                min_m_cum_trials: Some(trials),
                calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
                calibration: BasisPortfolioRiskCalibrationConfig {
                    total_cap_usd,
                    min_symbol_cap_usd: 50.0,
                    max_symbol_cap_usd: 160.0,
                    clip_fraction: 0.5,
                    stress_rho_floor: 0.70,
                    bucket_ms: 60_000,
                    min_samples: 4,
                    min_sigma_bps: 0.10,
                    calibration_end_ms: None,
                },
                ablate_risk_cap_plan: false,
                include_pair_rotation: false,
                promotion_policy: Some(WalkForwardPromotionPolicy {
                    min_windows: 5,
                    min_breakeven_extra_bps: 0.25,
                    min_dsr_prob: 0.50,
                    min_prob_beat_baseline: 0.50,
                    bootstrap_samples: 100,
                    bootstrap_block_len: 1,
                    bootstrap_seed: 39,
                    ..WalkForwardPromotionPolicy::default()
                }),
                windows: all_windows[range].to_vec(),
            },
            scenarios: vec![
                WalkForwardStressScenario {
                    label: "baseline_0bp".to_owned(),
                    min_survival_equity_usd: 0.0,
                    max_survival_orphans: 0,
                    ..WalkForwardStressScenario::default()
                },
                WalkForwardStressScenario {
                    label: "cost_0.25bp".to_owned(),
                    extra_fee_bps_per_leg: 0.25,
                    min_survival_equity_usd: 0.0,
                    max_survival_orphans: 0,
                    ..WalkForwardStressScenario::default()
                },
            ],
        };
        let sp = dir.join(format!("{name}_spec.json"));
        let dp = dir.join(format!("{name}_dossier.json"));
        fs::write(&sp, serde_json::to_string_pretty(&spec).unwrap()).unwrap();
        let val = run_portfolio_dossier_cli_args(&[
            "--cohort".into(),
            cohort.into(),
            "--json-out".into(),
            dp.to_string_lossy().into_owned(),
            sp.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let dossier: WalkForwardPromotionDossier = serde_json::from_value(val).unwrap();
        verify_dossier_digest(&dossier).unwrap();
        (sp, dp, dossier)
    };

    // Cohort A (earlier, W34..W38, trials=10), Cohort B Champion (W47..W51, tighter cap=180),
    // and Cohort B Challenger HEAD (W47..W51, cap=240, trials=20) with active Pillar 39A gate!
    let elast_ok = Some(StressElasticityPolicy {
        min_stress_equity_retention: Some(0.10),
        max_stress_drawdown_amplification: Some(5.0),
    });
    let (_sp_a, dp_a, d_a) = mk_dossier("cohort_A", 0..5, 10, 220.0, elast_ok, "a");
    let (_sp_b_champ, dp_b_champ, _d_b_champ) =
        mk_dossier("cohort_B_champ", 5..10, 20, 180.0, elast_ok, "b_champ");
    let (sp_b, dp_b, d_b) = mk_dossier("cohort_B", 5..10, 20, 240.0, elast_ok, "b");
    assert!(d_b.stress_report.sensitivity_audit.is_some());
    assert!(
        d_b.summary_markdown()
            .contains("Attack-5 Stress Elasticity")
    );
    // Verify --verify-spec-inputs passes with matching elasticity_policy!
    run_portfolio_verify_dossier_cli_args(&[
        "--verify-spec-inputs".into(),
        sp_b.to_string_lossy().into_owned(),
        dp_b.to_string_lossy().into_owned(),
    ])
    .unwrap();
    // Impossible retention floor 0.9999 via CLI override MUST kill stress survival!
    let err_ret = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "cohort_B_strict".into(),
        "--min-stress-equity-retention=0.9999".into(),
        "--require-retain".into(),
        sp_b.to_string_lossy().into_owned(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        err_ret.contains("attack5_elasticity:stress_equity_retention_below_floor"),
        "expected elasticity failure in blocking_reasons, got: {err_ret}"
    );

    // Export risk-cap patch + bundle audit for Cohort B (HEAD) AND Cohort A (spoofing test)
    let patch_a = dir.join("patch_a.json");
    let patch_b = dir.join("patch_b.json");
    let bundle_a_path = dir.join("bundle_a.json");
    let bundle_b_path = dir.join("bundle_b.json");
    for (dp, pp, bp, trials) in [
        (&dp_a, &patch_a, &bundle_a_path, "10"),
        (&dp_b, &patch_b, &bundle_b_path, "20"),
    ] {
        run_portfolio_export_risk_caps_cli_args(&[
            "--allow-non-retain".into(),
            "--out".into(),
            pp.to_string_lossy().into_owned(),
            dp.to_string_lossy().into_owned(),
        ])
        .unwrap();
        run_portfolio_audit_bundle_cli_args(&[
            "--dossier".into(),
            dp.to_string_lossy().into_owned(),
            "--risk-patch".into(),
            pp.to_string_lossy().into_owned(),
            "--min-trials".into(),
            trials.into(),
            "--json-out".into(),
            bp.to_string_lossy().into_owned(),
        ])
        .unwrap();
    }
    let bundle_b: OfflinePromotionBundleAuditReport =
        serde_json::from_str(&fs::read_to_string(&bundle_b_path).unwrap()).unwrap();

    // Distinct window-aligned Champion(B_champ) vs Challenger(B) comparison & Ledger(A -> B)
    let cmp_path = dir.join("cmp_b.json");
    let cmp_val = run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        dp_b_champ.to_string_lossy().into_owned(),
        "--challenger".into(),
        dp_b.to_string_lossy().into_owned(),
        "--require-challenger-retain".into(),
        "--forbid-orphan-regression".into(),
        "--bootstrap-samples=100".into(),
        "--bootstrap-block-len=1".into(),
        "--json-out".into(),
        cmp_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let cmp_b: DossierComparisonReport = serde_json::from_value(cmp_val).unwrap();

    let ledger_path = dir.join("ledger_ab.json");
    let led_val = run_portfolio_audit_ledger_cli_args(&[
        "--min-cohorts=2".into(),
        "--forbid-overlapping-windows".into(),
        "--require-non-decreasing-trials".into(),
        "--require-all-stress-survived".into(),
        "--json-out".into(),
        ledger_path.to_string_lossy().into_owned(),
        dp_a.to_string_lossy().into_owned(),
        dp_b.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let ledger_ab: PromotionLedgerReport = serde_json::from_value(led_val).unwrap();

    // 1. Clean cross-bound 3-artifact release packet passes --require-all-three --require-ready!
    let pkt_json = dir.join("packet.json");
    let pkt_md = dir.join("packet.md");
    let pkt_val = run_portfolio_verify_packet_cli_args(&[
        "--bundle".into(),
        bundle_b_path.to_string_lossy().into_owned(),
        "--comparison".into(),
        cmp_path.to_string_lossy().into_owned(),
        "--ledger".into(),
        ledger_path.to_string_lossy().into_owned(),
        "--expected-bundle-sha256".into(),
        bundle_b.bundle_audit_sha256.clone(),
        "--expected-comparison-sha256".into(),
        cmp_b.comparison_sha256.clone(),
        "--expected-ledger-sha256".into(),
        ledger_ab.ledger_sha256.clone(),
        "--require-all-three".into(),
        "--require-ready".into(),
        "--json-out".into(),
        pkt_json.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        pkt_md.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let pkt: OfflineReleasePacketAuditReport = serde_json::from_value(pkt_val).unwrap();
    assert_eq!(pkt.schema_version, RELEASE_PACKET_AUDIT_SCHEMA_VERSION);
    assert!(!pkt.live_authorized);
    assert!(pkt.all_cross_bindings_ok);
    assert!(pkt.packet_ready_for_human_signoff);
    assert_eq!(pkt.champion_tracked_in_ledger, Some(false));
    assert_eq!(
        pkt.bundle.as_ref().unwrap().dossier_sha256,
        d_b.dossier_sha256
    );
    assert_ne!(d_a.dossier_sha256, d_b.dossier_sha256);
    let reloaded: OfflineReleasePacketAuditReport =
        serde_json::from_str(&fs::read_to_string(&pkt_json).unwrap()).unwrap();
    verify_release_packet_audit_digest(&reloaded).unwrap();
    assert_eq!(fs::read_to_string(&pkt_md).unwrap(), pkt.summary_markdown());

    // 1b. [P1-1] Degenerate self-comparison (B vs B) and unaligned comparison (A vs B) MUST fail
    //     --require-ready!
    let self_cmp_path = dir.join("cmp_self.json");
    run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        dp_b.to_string_lossy().into_owned(),
        "--challenger".into(),
        dp_b.to_string_lossy().into_owned(),
        "--bootstrap-samples=100".into(),
        "--bootstrap-block-len=1".into(),
        "--json-out".into(),
        self_cmp_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let self_err = run_portfolio_verify_packet_cli_args(&[
        "--bundle".into(),
        bundle_b_path.to_string_lossy().into_owned(),
        "--comparison".into(),
        self_cmp_path.to_string_lossy().into_owned(),
        "--ledger".into(),
        ledger_path.to_string_lossy().into_owned(),
        "--require-all-three".into(),
        "--require-ready".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        self_err.contains("comparison_self_comparison_degenerate"),
        "self-comparison must fail --require-ready, got: {self_err}"
    );

    let unaligned_cmp_path = dir.join("cmp_unaligned.json");
    run_portfolio_compare_dossiers_cli_args(&[
        "--champion".into(),
        dp_a.to_string_lossy().into_owned(),
        "--challenger".into(),
        dp_b.to_string_lossy().into_owned(),
        "--bootstrap-samples=100".into(),
        "--bootstrap-block-len=1".into(),
        "--json-out".into(),
        unaligned_cmp_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let unaligned_err = run_portfolio_verify_packet_cli_args(&[
        "--bundle".into(),
        bundle_b_path.to_string_lossy().into_owned(),
        "--comparison".into(),
        unaligned_cmp_path.to_string_lossy().into_owned(),
        "--ledger".into(),
        ledger_path.to_string_lossy().into_owned(),
        "--require-all-three".into(),
        "--require-ready".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        unaligned_err.contains("comparison_unaligned_windows"),
        "unaligned comparison must fail --require-ready, got: {unaligned_err}"
    );

    // 2. Mix-and-match spoofing: Bundle(A) paired with Comparison(B) & Ledger(A->B) MUST fail!
    let spoof_err = run_portfolio_verify_packet_cli_args(&[
        "--bundle".into(),
        bundle_a_path.to_string_lossy().into_owned(),
        "--comparison".into(),
        cmp_path.to_string_lossy().into_owned(),
        "--ledger".into(),
        ledger_path.to_string_lossy().into_owned(),
    ])
    .unwrap_err()
    .to_string();
    assert!(
        spoof_err.contains("bundle_comparison_challenger_dossier_sha256_mismatch")
            && spoof_err.contains("bundle_ledger_head_dossier_sha256_mismatch"),
        "expected cross-binding mismatch on spoofed bundle A, got: {spoof_err}"
    );

    // 3. --require-all-three with only 2 artifacts MUST fail closed!
    assert!(
        run_portfolio_verify_packet_cli_args(&[
            "--bundle".into(),
            bundle_b_path.to_string_lossy().into_owned(),
            "--ledger".into(),
            ledger_path.to_string_lossy().into_owned(),
            "--require-all-three".into(),
        ])
        .is_err()
    );

    // 4. Forged re-signed packet & unknown JSON field smuggling MUST fail!
    let mut smuggled = serde_json::to_value(&reloaded).unwrap();
    smuggled["ledger"]["extra_field"] = serde_json::json!(1);
    assert!(serde_json::from_value::<OfflineReleasePacketAuditReport>(smuggled).is_err());

    let mut forged_ready = reloaded.clone();
    forged_ready
        .bundle
        .as_mut()
        .unwrap()
        .ready_for_human_signoff = true;
    forged_ready.bundle.as_mut().unwrap().joint_verdict = PromotionVerdict::Hold;
    assert!(verify_release_packet_audit_digest(&resign_packet(forged_ready)).is_err());

    let mut forged_champ = reloaded;
    forged_champ.champion_tracked_in_ledger = Some(true);
    assert!(verify_release_packet_audit_digest(&resign_packet(forged_champ)).is_err());

    // 5. Symlinked ancestor directory into sealed W42 fails on --json-out!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_sealed");
        fs::create_dir_all(&sealed_dir).unwrap();
        let link_dir = dir.join("safe_link");
        std::os::unix::fs::symlink(&sealed_dir, &link_dir).unwrap();
        assert!(
            run_portfolio_verify_packet_cli_args(&[
                "--ledger".into(),
                ledger_path.to_string_lossy().into_owned(),
                "--json-out".into(),
                link_dir.join("pkt.json").to_string_lossy().into_owned(),
            ])
            .is_err()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
