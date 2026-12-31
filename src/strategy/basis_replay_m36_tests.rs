//! Milestone 36 tests:
//! - Pillar 36A: Pure-Rust execution efficiency, fee-drag, rebate-illusion guard, profit factor,
//!   Calmar ratio, delayed order miss rate, CLI override parsing, and dossier verification.
//! - Pillar 36B: Atomic offline promotion bundle auditor (`cross_venue basis-portfolio-audit-bundle`)
//!   unifying dossier + risk-cap patch + spec inputs + trial floor + read-only dry-run preview +
//!   tamper-evident `bundle_audit_sha256` and symlink/sealed-holdout guards.

use super::m25::seq_cfg;
use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::bundle_audit::{
    OfflinePromotionBundleAuditReport, PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION,
    run_portfolio_audit_bundle_cli_args, verify_bundle_audit_digest,
};
use crate::strategy::basis_replay::dossier::{
    WalkForwardPromotionDossier, run_portfolio_dossier_cli_args,
};
use crate::strategy::basis_replay::efficiency::compute_arm_efficiency_audit;
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::risk_export::{
    VerifiedRiskCapPatch, run_portfolio_export_risk_caps_cli_args,
};
use crate::strategy::basis_replay::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardSpec, WalkForwardWindowSpec,
};
use crate::strategy::basis_replay::{PortfolioReplayManifest, PortfolioSymbolSpec};
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use std::fs;
use std::path::PathBuf;

struct EffArmSpec<'a> {
    name: &'a str,
    net_eq: f64,
    fees: f64,
    notional: f64,
    peak_gross: f64,
    entries: u64,
    exits: u64,
    misses: u64,
    cap_blocked: u64,
}

fn mk_efficiency_window(
    label: &str,
    arms: &[EffArmSpec<'_>],
) -> crate::strategy::basis_replay::walkforward::WalkForwardWindowReport {
    let base_syms: Vec<_> = arms
        .iter()
        .map(|a| (a.name, vec![("NVDA", "el", a.net_eq, a.notional)]))
        .collect();
    let mut win = mk_symbol_window(label, &base_syms);
    for (idx, a) in arms.iter().enumerate() {
        let sk = &mut win.ablation.arms[idx].same_kernel;
        sk.portfolio_fees_usd = a.fees;
        sk.peak_portfolio_gross_notional_usd = a.peak_gross;
        sk.total_entries_filled = a.entries;
        sk.total_exits_filled = a.exits;
        sk.total_delayed_order_misses = a.misses;
        sk.venue_cap_blocked_entries = a.cap_blocked;
        let lg = &mut win.ablation.arms[idx].legacy;
        lg.portfolio_fees_usd = a.fees;
        lg.peak_portfolio_gross_notional_usd = a.peak_gross;
        lg.total_entries_filled = a.entries;
        lg.total_exits_filled = a.exits;
        lg.total_delayed_order_misses = a.misses;
        lg.venue_cap_blocked_entries = a.cap_blocked;
    }
    win
}

#[test]
fn m36_a_execution_efficiency_fee_drag_profit_factor_calmar_and_rebate_guards() {
    // 6 windows across 5 distinct execution profiles:
    // - clean_alpha: low fee drag (10%), 10 bps net, all winning windows (infinite PF), 2% misses
    // - high_fee_drag: 90% fees / gross edge, thin 0.2 bps net
    // - rebate_illusion: net +$2 ONLY from -$5 rebates (gross before fees = -$3 <= 0!)
    // - rebate_with_alpha: net +$10 with -$1 rebates (gross before fees = +$9 > 0 -> 0% fee drag)
    // - low_pf_high_miss: PF = 1.25 (wins $15, losses $12), 50% delayed order miss rate
    let clean_eqs = [18.0, 19.0, 17.0, 20.0, 18.5, 19.5];
    let high_fee_eqs = [2.0, 2.2, 1.8, 2.1, 1.9, 2.0];
    let rebate_ill_eqs = [2.0, 2.1, 1.9, 2.0, 2.2, 1.8];
    let rebate_ok_eqs = [10.0, 11.0, 9.5, 10.5, 10.0, 11.0];
    let low_pf_eqs = [5.0, -4.0, 5.0, -4.0, 5.0, -4.0];

    let windows: Vec<_> = (0..6)
        .map(|i| {
            mk_efficiency_window(
                &format!("W{}", 34 + i),
                &[
                    EffArmSpec {
                        name: "clean_alpha",
                        net_eq: clean_eqs[i],
                        fees: 2.0,
                        notional: 18_000.0,
                        peak_gross: 1_000.0,
                        entries: 25,
                        exits: 24,
                        misses: 1,
                        cap_blocked: 2,
                    },
                    EffArmSpec {
                        name: "high_fee_drag",
                        net_eq: high_fee_eqs[i],
                        fees: 18.0,
                        notional: 100_000.0,
                        peak_gross: 2_000.0,
                        entries: 40,
                        exits: 40,
                        misses: 0,
                        cap_blocked: 0,
                    },
                    EffArmSpec {
                        name: "rebate_illusion",
                        net_eq: rebate_ill_eqs[i],
                        fees: -5.0,
                        notional: 20_000.0,
                        peak_gross: 1_000.0,
                        entries: 20,
                        exits: 20,
                        misses: 0,
                        cap_blocked: 0,
                    },
                    EffArmSpec {
                        name: "rebate_with_alpha",
                        net_eq: rebate_ok_eqs[i],
                        fees: -1.0,
                        notional: 10_000.0,
                        peak_gross: 1_000.0,
                        entries: 20,
                        exits: 20,
                        misses: 0,
                        cap_blocked: 0,
                    },
                    EffArmSpec {
                        name: "low_pf_high_miss",
                        net_eq: low_pf_eqs[i],
                        fees: 0.5,
                        notional: 5_000.0,
                        peak_gross: 500.0,
                        entries: 10,
                        exits: 10,
                        misses: 20,
                        cap_blocked: 1,
                    },
                ],
            )
        })
        .collect();

    let wf = build_wf(windows);
    let eff_clean = compute_arm_efficiency_audit(&wf.windows, 0, &wf.arms[0]).unwrap();
    let eff_fee = compute_arm_efficiency_audit(&wf.windows, 1, &wf.arms[1]).unwrap();
    let eff_reb_ill = compute_arm_efficiency_audit(&wf.windows, 2, &wf.arms[2]).unwrap();
    let eff_reb_ok = compute_arm_efficiency_audit(&wf.windows, 3, &wf.arms[3]).unwrap();
    let eff_low_pf = compute_arm_efficiency_audit(&wf.windows, 4, &wf.arms[4]).unwrap();

    // Clean arm exact identities
    assert!((eff_clean.gross_edge_before_fees_usd - 124.0).abs() < 1e-9);
    assert!((eff_clean.fee_to_gross_edge_ratio.unwrap() - (12.0 / 124.0)).abs() < 1e-9);
    assert!(eff_clean.net_edge_bps.unwrap() > 10.0);
    assert!((eff_clean.capital_turnover_multiple.unwrap() - 108.0).abs() < 1e-9);
    assert_eq!(eff_clean.window_profit_factor, None); // zero losing windows -> infinite PF
    assert!((eff_clean.positive_window_rate - 1.0).abs() < 1e-9);
    assert!((eff_clean.delayed_miss_rate.unwrap() - 0.02).abs() < 1e-9);
    assert_eq!(eff_clean.total_capacity_constrained_entries, 12);

    // High fee drag arm: fees = 108, net = 12 => gross = 120, fee/gross = 0.90, net = 0.2 bps
    assert!((eff_fee.fee_to_gross_edge_ratio.unwrap() - 0.90).abs() < 1e-9);
    assert!((eff_fee.net_edge_bps.unwrap() - 0.20).abs() < 1e-9);

    // Rebate illusion: net = +12, fees = -30 => gross_before_fees = -18 <= 0 => None!
    assert!(eff_reb_ill.gross_edge_before_fees_usd < 0.0);
    assert_eq!(eff_reb_ill.fee_to_gross_edge_ratio, None);

    // Genuine alpha + maker rebate: net = +62, fees = -6 => gross = +56 > 0 => 0.0% fee ratio
    assert!((eff_reb_ok.gross_edge_before_fees_usd - 56.0).abs() < 1e-9);
    assert_eq!(eff_reb_ok.fee_to_gross_edge_ratio, Some(0.0));

    // Low PF + high miss rate: wins = 15, losses = 12 => PF = 1.25, miss_rate = 120 / 240 = 0.50
    assert!((eff_low_pf.window_profit_factor.unwrap() - 1.25).abs() < 1e-9);
    assert!((eff_low_pf.win_loss_payoff_ratio.unwrap() - 1.25).abs() < 1e-9);
    assert!((eff_low_pf.delayed_miss_rate.unwrap() - 0.50).abs() < 1e-9);
    assert!(eff_low_pf.stitched_calmar_ratio.unwrap() > 0.0);

    // Evaluate promotion with all 4 M36A efficiency gates enabled!
    let policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.1,
        min_dsr_prob: 0.55,
        min_prob_beat_baseline: 0.55,
        bootstrap_samples: 200,
        max_fee_to_gross_edge_ratio: Some(0.75),
        min_net_edge_bps: Some(0.50),
        min_window_profit_factor: Some(1.50),
        max_delayed_miss_rate: Some(0.20),
        ..WalkForwardPromotionPolicy::default()
    };
    let audit = evaluate_walkforward_promotion(&wf, Some(10), &policy).unwrap();
    assert_eq!(audit.arms[0].verdict, PromotionVerdict::Retain);
    assert!(audit.arms[0].hold_reasons.is_empty());

    assert_eq!(audit.arms[1].verdict, PromotionVerdict::Hold);
    assert!(
        audit.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("fee_to_gross_edge_above_cap")),
        "expected fee_to_gross_edge_above_cap, got {:?}",
        audit.arms[1].hold_reasons
    );
    assert!(
        audit.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("net_edge_bps_below_floor")),
        "expected net_edge_bps_below_floor, got {:?}",
        audit.arms[1].hold_reasons
    );

    assert_eq!(audit.arms[2].verdict, PromotionVerdict::Hold);
    assert!(
        audit.arms[2]
            .hold_reasons
            .iter()
            .any(|r| r == "fee_to_gross_edge_unavailable_or_non_positive_gross"),
        "rebate-only illusion must fail closed, got {:?}",
        audit.arms[2].hold_reasons
    );

    // rebate_with_alpha passes fee_to_gross_edge_ratio (0.0 <= 0.75) & net_edge_bps & PF!
    assert!(
        !audit.arms[3]
            .hold_reasons
            .iter()
            .any(|r| r.contains("fee_to_gross")
                || r.contains("net_edge_bps")
                || r.contains("profit_factor")
                || r.contains("delayed_miss"))
    );

    assert_eq!(audit.arms[4].verdict, PromotionVerdict::Hold);
    assert!(
        audit.arms[4]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("window_profit_factor_below_floor")),
        "expected window_profit_factor_below_floor, got {:?}",
        audit.arms[4].hold_reasons
    );
    assert!(
        audit.arms[4]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("delayed_miss_rate_above_cap")),
        "expected delayed_miss_rate_above_cap, got {:?}",
        audit.arms[4].hold_reasons
    );

    // Markdown rendering contains Execution Efficiency table and "inf" for zero-loss arm.
    let md = audit.summary_markdown();
    assert!(md.contains("## Execution Efficiency & Fee-Drag Audit"));
    assert!(md.contains("| inf |"));

    // Invalid policy bounds must fail closed.
    for bad in [
        WalkForwardPromotionPolicy {
            max_fee_to_gross_edge_ratio: Some(1.0),
            ..Default::default()
        },
        WalkForwardPromotionPolicy {
            max_fee_to_gross_edge_ratio: Some(0.0),
            ..Default::default()
        },
        WalkForwardPromotionPolicy {
            min_net_edge_bps: Some(-0.1),
            ..Default::default()
        },
        WalkForwardPromotionPolicy {
            min_window_profit_factor: Some(1.0),
            ..Default::default()
        },
        WalkForwardPromotionPolicy {
            max_delayed_miss_rate: Some(1.0),
            ..Default::default()
        },
    ] {
        assert!(bad.validate().is_err());
    }

    // Shared WalkForwardPromotionOverrides CLI parser handles all 4 new M36A flags cleanly.
    let cli_flags: Vec<String> = vec![
        "--max-fee-to-gross-edge-ratio=0.70".into(),
        "--min-net-edge-bps".into(),
        "0.60".into(),
        "--min-window-profit-factor=1.60".into(),
        "--max-delayed-miss-rate".into(),
        "0.15".into(),
    ];
    let mut ov = WalkForwardPromotionOverrides::default();
    let mut idx = 0;
    while idx < cli_flags.len() {
        assert!(ov.try_parse_cli_arg(&cli_flags, &mut idx, "usage").unwrap());
    }
    let resolved = ov.resolve(None).unwrap().unwrap();
    assert_eq!(resolved.max_fee_to_gross_edge_ratio, Some(0.70));
    assert_eq!(resolved.min_net_edge_bps, Some(0.60));
    assert_eq!(resolved.min_window_profit_factor, Some(1.60));
    assert_eq!(resolved.max_delayed_miss_rate, Some(0.15));
}

#[test]
fn m36_b_atomic_promotion_bundle_audit_cli_trials_floor_preview_and_adversarial_guards() {
    let dir = std::env::temp_dir().join(format!(
        "alephtx_m36_b_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

    // Build 5-window real RETAIN replay fixture (NVDA + MU) -> dossier -> RETAIN_VERIFIED patch ->
    // atomic bundle audit!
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
    let mut preview_manifest_path = PathBuf::new();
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
            portfolio_max_gross_notional_usd: Some(180.0),
            min_m_cum_trials: Some(25),
            entries,
            ..Default::default()
        };
        let mp = dir.join(&manifest_name);
        fs::write(&mp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        if w_idx == 4 {
            preview_manifest_path = mp;
        }
        wf_windows.push(WalkForwardWindowSpec {
            window_label: w_label,
            manifest_path: PathBuf::from(&manifest_name),
            ..Default::default()
        });
    }

    let stress_spec = WalkForwardStressSpec {
        evaluator_sha256: None,
        target_arm: None,
        min_m_cum_trials: Some(25),
        elasticity_policy: None,
        walkforward: WalkForwardSpec {
            evaluator_sha256: None,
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
            min_m_cum_trials: Some(25),
            promotion_policy: Some(WalkForwardPromotionPolicy {
                min_windows: 5,
                min_breakeven_extra_bps: 0.25,
                min_dsr_prob: 0.50,
                min_prob_beat_baseline: 0.50,
                bootstrap_samples: 200,
                bootstrap_block_len: 1,
                bootstrap_seed: 36,
                max_fee_to_gross_edge_ratio: Some(0.90),
                min_net_edge_bps: Some(0.10),
                min_window_profit_factor: Some(1.50),
                max_delayed_miss_rate: Some(0.25),
                ..WalkForwardPromotionPolicy::default()
            }),
            windows: wf_windows,
        },
        scenarios: vec![
            WalkForwardStressScenario {
                label: "baseline_0bp".to_owned(),
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
                ..WalkForwardStressScenario::default()
            },
            WalkForwardStressScenario {
                label: "fee_plus_0.25bp".to_owned(),
                extra_fee_bps_per_leg: 0.25,
                min_survival_equity_usd: 0.0,
                max_survival_orphans: 0,
                ..WalkForwardStressScenario::default()
            },
        ],
    };
    let spec_path = dir.join("stress_spec.json");
    fs::write(
        &spec_path,
        serde_json::to_string_pretty(&stress_spec).unwrap(),
    )
    .unwrap();

    // 1. Generate RETAIN verified dossier with M36A efficiency flags wired via CLI.
    let dossier_path = dir.join("dossier.json");
    let dossier_val = run_portfolio_dossier_cli_args(&[
        "--cohort".into(),
        "W34-W38_m36".into(),
        "--require-retain".into(),
        "--max-fee-to-gross-edge-ratio=0.85".into(),
        "--min-net-edge-bps".into(),
        "0.25".into(),
        "--min-window-profit-factor=2.0".into(),
        "--max-delayed-miss-rate=0.10".into(),
        "--json-out".into(),
        dossier_path.to_string_lossy().into_owned(),
        spec_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let dossier: WalkForwardPromotionDossier = serde_json::from_value(dossier_val).unwrap();
    assert_eq!(dossier.joint_verdict, PromotionVerdict::Retain);
    assert!(
        dossier.stress_report.scenarios[0]
            .walkforward
            .promotion_audit
            .as_ref()
            .unwrap()
            .arms
            .iter()
            .all(|a| a.efficiency.is_some())
    );

    // 2. Export RETAIN_VERIFIED risk-cap patch (with --verify-spec-inputs, no --allow-non-retain!).
    let patch_path = dir.join("patch.json");
    let patch_val = run_portfolio_export_risk_caps_cli_args(&[
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--out".into(),
        patch_path.to_string_lossy().into_owned(),
        dossier_path.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let patch: VerifiedRiskCapPatch = serde_json::from_value(patch_val).unwrap();
    assert_eq!(patch.promotion_status, "RETAIN_VERIFIED");

    // 3. Run atomic basis-portfolio-audit-bundle with --require-retain, full spec-input
    //    verification, trial floor, preview, and JSON + Markdown artifacts.
    let bundle_json = dir.join("bundle_audit.json");
    let bundle_md = dir.join("bundle_audit.md");
    let bundle_val = run_portfolio_audit_bundle_cli_args(&[
        "--dossier".into(),
        dossier_path.to_string_lossy().into_owned(),
        "--risk-patch".into(),
        patch_path.to_string_lossy().into_owned(),
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--preview-manifest".into(),
        preview_manifest_path.to_string_lossy().into_owned(),
        "--use-conservative-envelope".into(),
        "--expected-dossier-sha256".into(),
        dossier.dossier_sha256.clone(),
        "--expected-inputs-sha256".into(),
        dossier.inputs_bundle_sha256.clone(),
        "--expected-patch-sha256".into(),
        patch.patch_sha256.clone(),
        "--min-trials".into(),
        "25".into(),
        "--require-retain".into(),
        "--json-out".into(),
        bundle_json.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        bundle_md.to_string_lossy().into_owned(),
    ])
    .unwrap();
    let report: OfflinePromotionBundleAuditReport = serde_json::from_value(bundle_val).unwrap();
    assert_eq!(report.schema_version, PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION);
    assert!(!report.live_authorized);
    assert!(report.requires_explicit_operator_review);
    assert!(report.ready_for_human_signoff);
    assert!(report.spec_inputs_reverified);
    assert!(report.trials_floor_satisfied);
    assert_eq!(report.min_trials_required, Some(25));
    assert!(report.effective_trials_count >= 25);
    assert!(report.target_arm_stability.is_some());
    assert!(report.target_arm_efficiency.is_some());
    let prev = report.dry_run_preview.as_ref().unwrap();
    assert!(!prev.live_applied);
    // Manifest cap is $180 < patch $220 => tighten-only keeps $180!
    assert!((prev.portfolio_cap_usd - 180.0).abs() < 1e-9);

    // Reload from --json-out and verify tamper-evident digest round-trips deterministically!
    let reloaded: OfflinePromotionBundleAuditReport =
        serde_json::from_str(&fs::read_to_string(&bundle_json).unwrap()).unwrap();
    verify_bundle_audit_digest(&reloaded).unwrap();
    let md = fs::read_to_string(&bundle_md).unwrap();
    assert_eq!(md, report.summary_markdown());
    assert!(md.contains("| Live Authorized | `false` (offline review only) |"));

    // 4. Adversarial checks:
    // (a) Higher --min-trials than dossier applied count MUST fail closed.
    let err_trials = run_portfolio_audit_bundle_cli_args(&[
        "--dossier".into(),
        dossier_path.to_string_lossy().into_owned(),
        "--risk-patch".into(),
        patch_path.to_string_lossy().into_owned(),
        "--verify-spec-inputs".into(),
        spec_path.to_string_lossy().into_owned(),
        "--min-trials".into(),
        "999".into(),
    ])
    .unwrap_err()
    .to_string();
    assert!(err_trials.contains("trial floor violation"), "{err_trials}");

    // (b) Patch claiming spec_inputs_reverified=true audited WITHOUT --verify-spec-inputs MUST fail!
    assert!(
        run_portfolio_audit_bundle_cli_args(&[
            "--dossier".into(),
            dossier_path.to_string_lossy().into_owned(),
            "--risk-patch".into(),
            patch_path.to_string_lossy().into_owned(),
        ])
        .is_err()
    );

    // (c) --expected-patch-sha256 mismatch MUST fail closed.
    assert!(
        run_portfolio_audit_bundle_cli_args(&[
            "--dossier".into(),
            dossier_path.to_string_lossy().into_owned(),
            "--risk-patch".into(),
            patch_path.to_string_lossy().into_owned(),
            "--verify-spec-inputs".into(),
            spec_path.to_string_lossy().into_owned(),
            "--expected-patch-sha256".into(),
            "0".repeat(64),
        ])
        .is_err()
    );

    // (d) Forged live_authorized=true or tampered bundle_audit_sha256 MUST fail closed.
    let mut forged = reloaded.clone();
    forged.live_authorized = true;
    assert!(verify_bundle_audit_digest(&forged).is_err());

    let mut bad_win = reloaded;
    bad_win.target_arm_efficiency.as_mut().unwrap().window_count = 99;
    assert!(verify_bundle_audit_digest(&bad_win).is_err());

    // (e) Symlinked ancestor directory resolving into sealed W42 MUST fail on --dossier & --json-out!
    #[cfg(unix)]
    {
        let sealed_dir = dir.join("W42_sealed");
        fs::create_dir_all(&sealed_dir).unwrap();
        let sealed_dossier = sealed_dir.join("d.json");
        fs::copy(&dossier_path, &sealed_dossier).unwrap();
        let link_dir = dir.join("innocent_dir");
        std::os::unix::fs::symlink(&sealed_dir, &link_dir).unwrap();

        let err_in = run_portfolio_audit_bundle_cli_args(&[
            "--dossier".into(),
            link_dir.join("d.json").to_string_lossy().into_owned(),
            "--risk-patch".into(),
            patch_path.to_string_lossy().into_owned(),
            "--verify-spec-inputs".into(),
            spec_path.to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            err_in.contains("sealed") || err_in.contains("W42"),
            "expected sealed holdout rejection on symlinked dossier parent, got: {err_in}"
        );

        let err_out = run_portfolio_audit_bundle_cli_args(&[
            "--dossier".into(),
            dossier_path.to_string_lossy().into_owned(),
            "--risk-patch".into(),
            patch_path.to_string_lossy().into_owned(),
            "--verify-spec-inputs".into(),
            spec_path.to_string_lossy().into_owned(),
            "--json-out".into(),
            link_dir.join("out.json").to_string_lossy().into_owned(),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            err_out.contains("sealed") || err_out.contains("W42"),
            "expected sealed holdout rejection on symlinked json_out parent, got: {err_out}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
