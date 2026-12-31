//! Milestone 28B & end-to-end CLI regression tests:
//! - End-to-end `basis-portfolio-calibrate-risk` CLI -> OOS `basis-portfolio-ablation
//!   --ablate-risk-cap-plan --strict-parity` + sealed holdout & dangling symlink guards.
//! - Pillar 28B execution-quality & stress-tail telemetry in `AblationKernelMetrics`,
//!   `DualKernelParityCheck`, Markdown rendering (`BE(bp)`, `Orph`, `RiskCap($)`), and
//!   backward-compatible JSON deserialization.

use super::super::m25::{mk_spec, seq_cfg};
use super::super::*;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::ablation::{
    AblationArmSpec, AblationKernelMetrics, DualKernelParityCheck, ParityTolerance,
    default_m19_m25_ablation_arms, evaluate_dual_kernel_parity, run_ablation_matrix_from_frames,
    run_portfolio_ablation_cli_args,
};
use crate::strategy::basis_replay::risk_calibrator::{
    BasisPortfolioRiskCalibrationReport, run_portfolio_calibrate_risk_cli_args,
};
use crate::strategy::basis_rotation::CapRotationConfig;
use std::collections::BTreeMap;

#[test]
fn m28_a_cli_calibrate_then_oos_ablation_and_holdout_guards() {
    let dir = std::env::temp_dir().join(format!("alephtx_m28_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 71_000,
        eval_end_ms: 95_000,
        drain_end_ms: 100_000,
    };
    let cfg_mu = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let cfg_nvda = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let c_mu_p = dir.join("mu_cfg.json");
    let c_nv_p = dir.join("nvda_cfg.json");
    std::fs::write(&c_mu_p, serde_json::to_string_pretty(&cfg_mu).unwrap()).unwrap();
    std::fs::write(&c_nv_p, serde_json::to_string_pretty(&cfg_nvda).unwrap()).unwrap();

    let mk_tape_line = |now_ms: u64, basis_bps: f64, sym: &str| {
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

    let t_mu_p = dir.join("mu.ndjson");
    let t_nv_p = dir.join("nvda.ndjson");
    let mu_warmup = [0.0, 1.0, -1.0, 1.5, -0.5, 1.2, -0.8];
    let nv_warmup = [0.0, 20.0, -18.0, 25.0, -15.0, 22.0, -20.0];
    for (p, sym, w_bps) in [(&t_mu_p, "MU", &mu_warmup), (&t_nv_p, "NVDA", &nv_warmup)] {
        let mut lines: Vec<String> = w_bps
            .iter()
            .enumerate()
            .map(|(b, &bp)| mk_tape_line(1_500 + (b as u64) * 10_000, bp, sym))
            .collect();
        // OOS eval entry dislocation (-20 bps) then mean-reversion (0 bps) + drain.
        lines.push(mk_tape_line(72_000, -20.0, sym));
        lines.push(mk_tape_line(82_000, 0.0, sym));
        lines.push(mk_tape_line(96_000, 0.0, sym));
        std::fs::write(p, lines.join("\n") + "\n").unwrap();
    }

    let base_manifest = PortfolioReplayManifest {
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "MU".into(),
                venue_pair: "entropy_lighter".into(),
                config_path: c_mu_p.clone(),
                tape_path: t_mu_p.clone(),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "NVDA".into(),
                venue_pair: "entropy_lighter".into(),
                config_path: c_nv_p.clone(),
                tape_path: t_nv_p.clone(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let manifest_p = dir.join("manifest.json");
    std::fs::write(
        &manifest_p,
        serde_json::to_string_pretty(&base_manifest).unwrap(),
    )
    .unwrap();

    let calib_out = dir.join("calibrated_risk.json");
    let args: Vec<String> = vec![
        "--cohort",
        "W34-W40_m28_calib",
        "--total-cap-usd",
        "200",
        "--min-symbol-cap-usd",
        "25",
        "--max-symbol-cap-usd",
        "180",
        "--bucket-ms",
        "10000",
        "--min-samples",
        "5",
        "--json-out",
        calib_out.to_str().unwrap(),
        manifest_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let val = run_portfolio_calibrate_risk_cli_args(&args)
        .expect("CLI basis-portfolio-calibrate-risk must succeed");
    let decoded: BasisPortfolioRiskCalibrationReport =
        serde_json::from_value(val).expect("calibration JSON must roundtrip cleanly");
    assert!(calib_out.is_file());
    let disk_decoded: BasisPortfolioRiskCalibrationReport =
        serde_json::from_str(&std::fs::read_to_string(&calib_out).unwrap()).unwrap();
    assert_eq!(disk_decoded.cohort_label, decoded.cohort_label);
    assert_eq!(disk_decoded.per_symbol_stats, decoded.per_symbol_stats);
    assert_eq!(disk_decoded.calibration_end_ms, decoded.calibration_end_ms);
    assert!(
        (disk_decoded.plan.allocated_total_usd - decoded.plan.allocated_total_usd).abs() < 1e-12
    );
    assert!((disk_decoded.request.corr[0][1] - decoded.request.corr[0][1]).abs() < 1e-12);
    assert!(
        decoded.plan.allocations[1].max_notional_usd < decoded.plan.allocations[0].max_notional_usd
    );

    // Plug calibrated `request` directly into manifest.risk_cap_plan and run OOS ablation!
    let mut oos_manifest = base_manifest;
    oos_manifest.risk_cap_plan = Some(decoded.request);
    let oos_manifest_p = dir.join("manifest_oos_risk.json");
    std::fs::write(
        &oos_manifest_p,
        serde_json::to_string_pretty(&oos_manifest).unwrap(),
    )
    .unwrap();
    let md_out = dir.join("ablation.md");
    let abl_args: Vec<String> = vec![
        "--cohort",
        "W34-W40_m28_oos",
        "--ablate-risk-cap-plan",
        "--strict-parity",
        "--markdown-out",
        md_out.to_str().unwrap(),
        oos_manifest_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let abl_val = run_portfolio_ablation_cli_args(&abl_args)
        .expect("OOS ablation with calibrated risk_cap_plan must pass strict parity");
    assert_eq!(abl_val["all_parity_passed"], serde_json::json!(true));
    assert_eq!(abl_val["all_conservation_passed"], serde_json::json!(true));
    let md = std::fs::read_to_string(&md_out).unwrap();
    assert!(md.contains(r"| BE(bp) | Orph | RiskCap(\$) |"));
    assert!(
        md.contains("| 200 |"),
        "markdown must display active risk cap total"
    );
    assert!(
        md.contains("| - |"),
        "markdown must display '-' for static controls"
    );

    // Sealed holdout cohort rejection (`W41-W43`).
    let mut sealed_args = args.clone();
    sealed_args[1] = "W41-W43".into();
    assert!(run_portfolio_calibrate_risk_cli_args(&sealed_args).is_err());

    // Look-ahead `--calibration-end-ms` exceeding eval_start_ms rejected.
    let mut lookahead_args = args.clone();
    lookahead_args.insert(10, "--calibration-end-ms=72000".into());
    assert!(run_portfolio_calibrate_risk_cli_args(&lookahead_args).is_err());

    // Dangling leaf symlink pointing into sealed W42 path rejected.
    #[cfg(unix)]
    {
        let link_out = dir.join("dangling_out.json");
        std::os::unix::fs::symlink(dir.join("W42/sealed_calib.json"), &link_out).unwrap();
        let mut sym_args = args;
        sym_args[13] = link_out.to_str().unwrap().to_owned();
        assert!(
            run_portfolio_calibrate_risk_cli_args(&sym_args).is_err(),
            "dangling symlink into sealed W42 must fail closed"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m28_b_execution_quality_telemetry_parity_markdown_and_serde_backcompat() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_a.core.max_entry_bp = 50.0;
    cfg_a.execution_latency.primary_order_delay_ms = 0;
    cfg_a.execution_latency.hedge_order_delay_ms = 50;
    cfg_a.execution_latency.cancel_delay_ms = 0;
    cfg_a.primary_taker_fee_bps = 1.0;
    cfg_a.hedge_taker_fee_bps = 0.5;
    cfg_a.execution_latency.orphan_unwind.enabled = true;
    cfg_a.execution_latency.orphan_unwind.unwind_delay_ms = 10;
    cfg_a.execution_latency.orphan_unwind.protective_limit_bps = 20.0;
    let mut cfg_b = cfg_a.clone();
    cfg_b.core.clip_usd = 100.0;

    let mut venues = BTreeMap::new();
    venues.insert(
        "entropy".to_owned(),
        ReplayVenueRiskCap {
            equity_usd: 150.0,
            max_leverage: 1.0,
            max_margin_util: 1.0,
            default_imr_fraction: Some(1.0),
            off_hours_imr_multiplier: Some(1.0),
        },
    );
    let manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(500.0),
        allow_remaining_headroom_downsizing: true,
        venue_risk_caps: Some(ReplayPortfolioVenueCapsConfig {
            venues,
            fail_closed_unknown_venue: false,
            dynamic_venue_equity: false,
        }),
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B")],
        ..Default::default()
    };

    // Phase 1 (2_000..2_060): SYM_A Leg 1 fills at 2_000, Leg 2 misses at 2_050 (+68bp > max_entry_bp),
    // and orphan unwind flattens cleanly at 99.78 identically in Legacy & SameKernel without re-entry.
    // Phase 2 (3_000..10_050): Both SYM_A & SYM_B enter under $150 entropy cap, exercising
    // venue_cap_blocked_entries (baseline_fifo) and total_portfolio_downsized_entries (downsize arm).
    let frames_a = vec![
        mk_frame(
            2_000,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            2_050,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.10", "20"),
            ("99.12", "20"),
        ),
        mk_frame(
            2_060,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.10", "20"),
            ("99.12", "20"),
        ),
        mk_frame(
            3_000,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            3_050,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            10_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            10_050,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            21_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
    ];
    let frames_b = vec![
        mk_frame(
            2_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            2_050,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            2_100,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            3_000,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            3_050,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        ),
        mk_frame(
            10_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            10_050,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            21_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
    ];

    let mut arms = default_m19_m25_ablation_arms(
        FundingCarryRankingConfig::default(),
        ImminentFundingExitConfig::default(),
        CapRotationConfig::default(),
    );
    arms.push(AblationArmSpec {
        name: "m28_downsize_arm".into(),
        allow_remaining_headroom_downsizing: true,
        ..Default::default()
    });
    let mat = run_ablation_matrix_from_frames(
        "W34-W40_m28_telemetry",
        &manifest,
        &[cfg_a, cfg_b],
        &[frames_a, frames_b],
        &arms,
        ParityTolerance::default(),
    )
    .expect("ablation matrix must run cleanly");

    for arm in &mat.arms {
        assert!(
            arm.parity.parity_passed,
            "arm {} parity failed:\nparity={:#?}\nlegacy={:#?}\nsame_kernel={:#?}",
            arm.name, arm.parity, arm.legacy, arm.same_kernel
        );
    }
    assert!(mat.all_parity_passed);
    assert!(mat.all_conservation_passed);
    let base_arm = &mat.arms[0];
    assert!(
        base_arm.same_kernel.venue_cap_blocked_entries >= 1,
        "baseline_fifo must record venue-cap blocked entries on SYM_B"
    );
    let active_arm = mat
        .arms
        .iter()
        .find(|a| a.name == "m28_downsize_arm")
        .unwrap();
    assert!(active_arm.same_kernel.portfolio_fees_usd > 0.0);
    assert!(active_arm.same_kernel.portfolio_traded_notional_usd > 0.0);
    assert!(
        active_arm
            .same_kernel
            .portfolio_breakeven_extra_bps
            .is_some()
    );
    assert_eq!(active_arm.same_kernel.total_delayed_order_misses, 1);
    assert_eq!(active_arm.same_kernel.total_single_leg_orphans, 1);
    assert_eq!(active_arm.same_kernel.total_orphan_unwind_fills, 1);
    assert!(
        active_arm.same_kernel.total_portfolio_downsized_entries >= 1,
        "downsize arm must record downsized entry on SYM_B"
    );
    assert!(active_arm.parity.breakeven_extra_bps_match);
    assert!(active_arm.parity.delayed_order_misses_match);
    assert!(active_arm.parity.single_leg_orphans_match);
    assert!(active_arm.parity.orphan_unwind_fills_match);
    assert!(active_arm.parity.venue_cap_blocked_entries_match);
    assert!(active_arm.parity.downsized_entries_match);
    assert!(active_arm.parity.fees_abs_diff_usd <= 1e-4);
    assert!(active_arm.parity.traded_notional_abs_diff_usd <= 1e-3);

    // Markdown table includes new columns cleanly (and zero-trade arm renders '-' in BE(bp)).
    let md = mat.summary_markdown();
    assert!(md.contains(r"| BE(bp) | Orph | RiskCap(\$) |"));
    assert!(md.contains("m28_downsize_arm"));

    let zero_trade_frames = vec![
        mk_frame(
            2_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
        mk_frame(
            21_000,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        ),
    ];
    let z_mat = run_ablation_matrix_from_frames(
        "W34-W40_m28_zero_trade",
        &manifest,
        &[
            seq_cfg(win, 100.0, 200.0, 10.0, 0, 0),
            seq_cfg(win, 100.0, 200.0, 10.0, 0, 0),
        ],
        &[zero_trade_frames.clone(), zero_trade_frames],
        &[AblationArmSpec {
            name: "zero_trade_arm".into(),
            ..Default::default()
        }],
        ParityTolerance::default(),
    )
    .unwrap();
    assert_eq!(
        z_mat.arms[0].same_kernel.portfolio_breakeven_extra_bps,
        None
    );
    assert!(z_mat.summary_markdown().contains("| - | 0 | - |"));

    // Serde backward compatibility: legacy M25/M26 JSON omitting all M28B fields deserializes cleanly!
    let legacy_metrics_json = serde_json::json!({
        "total_entries_filled": 2,
        "total_exits_filled": 2,
        "portfolio_realized_pnl_usd": 1.25,
        "portfolio_net_cash_usd": 1.20,
        "portfolio_net_cash_with_realized_funding_usd": 1.20,
        "portfolio_terminal_net_equity_delta_usd": 1.20,
        "peak_portfolio_gross_notional_usd": 200.0,
        "max_portfolio_drawdown_usd": 0.10,
        "total_imminent_funding_exits_emitted": 0,
        "total_cap_rotation_exits_emitted": 0
    });
    let m: AblationKernelMetrics = serde_json::from_value(legacy_metrics_json)
        .expect("legacy AblationKernelMetrics JSON must deserialize");
    assert_eq!(m.portfolio_fees_usd, 0.0);
    assert_eq!(m.portfolio_traded_notional_usd, 0.0);
    assert_eq!(m.portfolio_breakeven_extra_bps, None);
    assert_eq!(m.total_single_leg_orphans, 0);
    assert_eq!(m.total_portfolio_downsized_entries, 0);

    let legacy_parity_json = serde_json::json!({
        "entries_filled_match": true,
        "exits_filled_match": true,
        "imminent_exits_match": true,
        "cap_rotation_exits_match": true,
        "net_cash_abs_diff_usd": 0.0,
        "terminal_equity_abs_diff_usd": 0.0,
        "peak_gross_abs_diff_usd": 0.0,
        "rotation_conservation_ok": true,
        "rotation_attribution_parity_ok": true,
        "parity_passed": true
    });
    let p: DualKernelParityCheck = serde_json::from_value(legacy_parity_json)
        .expect("legacy DualKernelParityCheck JSON must deserialize");
    assert!(p.breakeven_extra_bps_match);
    assert!(p.delayed_order_misses_match);
    assert!(p.single_leg_orphans_match);
    assert!(p.orphan_unwind_fills_match);
    assert!(p.venue_cap_blocked_entries_match);
    assert!(p.downsized_entries_match);
    assert!(p.applied_risk_cap_plan_match);
    assert_eq!(p.fees_abs_diff_usd, 0.0);
    assert_eq!(p.traded_notional_abs_diff_usd, 0.0);

    // R7 [P1-2] counterexamples: BE(bp) mismatch (None vs Some, >tol, or NaN) MUST fail parity!
    let tol = ParityTolerance::default();
    let mut lg_be = m.clone();
    lg_be.portfolio_breakeven_extra_bps = None;
    let mut sk_be = m.clone();
    sk_be.portfolio_breakeven_extra_bps = Some(20.0);
    let p_none_vs_some = evaluate_dual_kernel_parity(&lg_be, &sk_be, tol);
    assert!(!p_none_vs_some.breakeven_extra_bps_match);
    assert!(!p_none_vs_some.parity_passed);

    lg_be.portfolio_breakeven_extra_bps = Some(0.0);
    sk_be.portfolio_breakeven_extra_bps = Some(20.0);
    let p_div = evaluate_dual_kernel_parity(&lg_be, &sk_be, tol);
    assert!(!p_div.breakeven_extra_bps_match);
    assert!(!p_div.parity_passed);

    sk_be.portfolio_breakeven_extra_bps = Some(f64::NAN);
    let p_nan = evaluate_dual_kernel_parity(&lg_be, &sk_be, tol);
    assert!(!p_nan.breakeven_extra_bps_match);
    assert!(!p_nan.parity_passed);
}
