//! Milestone 29 regression tests:
//! - Pillar 29A: Multi-window non-overlapping causal walk-forward calibration & OOS dual-kernel
//!   ablation (`WarmupSelf` and `PriorWindow`), stitched close-to-close max drawdown, t-stat,
//!   aggregate `BE(bp)`, Markdown/JSON artifacts, and CLI `basis-portfolio-walkforward`.
//! - Pillar 29B: `RiskCapBindingSummary` tightening telemetry and fail-closed governance
//!   (overlapping windows, cross-window look-ahead, symbol mismatch, sealed holdouts & symlinks).

use super::m25::seq_cfg;
use super::*;
use crate::strategy::basis_replay::ablation::ParityTolerance;
use crate::strategy::basis_replay::risk_calibrator::BasisPortfolioRiskCalibrationConfig;
use crate::strategy::basis_replay::walkforward::{
    WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec, WalkForwardWindowSpec,
    run_portfolio_walkforward_cli_args, run_walkforward_from_spec_file,
};

fn mk_tape_line(now_ms: u64, basis_bps: f64, sym: &str) -> String {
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
}

struct WindowFixtureSpec<'a> {
    tag: &'a str,
    warmup_start_ms: u64,
    eval_start_ms: u64,
    eval_end_ms: u64,
    drain_end_ms: u64,
    mu_warmup_bps: &'a [f64],
    nvda_warmup_bps: &'a [f64],
    eval_bps: &'a [(u64, f64, f64)],
    drain_bps: (f64, f64),
}

fn write_two_sym_window_manifest(dir: &Path, spec: &WindowFixtureSpec<'_>) -> PathBuf {
    let win = ReplayWindowSpec {
        warmup_start_ms: spec.warmup_start_ms,
        eval_start_ms: spec.eval_start_ms,
        eval_end_ms: spec.eval_end_ms,
        drain_end_ms: spec.drain_end_ms,
    };
    let mut cfg_mu = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    cfg_mu.primary_taker_fee_bps = 0.5;
    cfg_mu.hedge_taker_fee_bps = 0.25;
    let cfg_nv = cfg_mu.clone();

    let c_mu_p = dir.join(format!("{}_mu_cfg.json", spec.tag));
    let c_nv_p = dir.join(format!("{}_nvda_cfg.json", spec.tag));
    std::fs::write(&c_mu_p, serde_json::to_string_pretty(&cfg_mu).unwrap()).unwrap();
    std::fs::write(&c_nv_p, serde_json::to_string_pretty(&cfg_nv).unwrap()).unwrap();

    let t_mu_p = dir.join(format!("{}_mu.ndjson", spec.tag));
    let t_nv_p = dir.join(format!("{}_nvda.ndjson", spec.tag));
    let mut mu_lines: Vec<String> = spec
        .mu_warmup_bps
        .iter()
        .enumerate()
        .map(|(b, &bp)| mk_tape_line(spec.warmup_start_ms + 500 + (b as u64) * 10_000, bp, "MU"))
        .collect();
    let mut nv_lines: Vec<String> = spec
        .nvda_warmup_bps
        .iter()
        .enumerate()
        .map(|(b, &bp)| mk_tape_line(spec.warmup_start_ms + 500 + (b as u64) * 10_000, bp, "NVDA"))
        .collect();
    for &(dt, mu_bp, nv_bp) in spec.eval_bps {
        let t = spec.eval_start_ms + dt;
        mu_lines.push(mk_tape_line(t, mu_bp, "MU"));
        nv_lines.push(mk_tape_line(t, nv_bp, "NVDA"));
    }
    mu_lines.push(mk_tape_line(
        spec.eval_end_ms + 1_000,
        spec.drain_bps.0,
        "MU",
    ));
    nv_lines.push(mk_tape_line(
        spec.eval_end_ms + 1_000,
        spec.drain_bps.1,
        "NVDA",
    ));
    std::fs::write(&t_mu_p, mu_lines.join("\n") + "\n").unwrap();
    std::fs::write(&t_nv_p, nv_lines.join("\n") + "\n").unwrap();

    let manifest = PortfolioReplayManifest {
        min_m_cum_trials: Some(7),
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "MU".into(),
                venue_pair: "entropy_lighter".into(),
                config_path: c_mu_p,
                tape_path: t_mu_p,
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "NVDA".into(),
                venue_pair: "entropy_lighter".into(),
                config_path: c_nv_p,
                tape_path: t_nv_p,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let manifest_p = dir.join(format!("{}_manifest.json", spec.tag));
    std::fs::write(
        &manifest_p,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    manifest_p
}

fn default_wf_calib() -> BasisPortfolioRiskCalibrationConfig {
    BasisPortfolioRiskCalibrationConfig {
        total_cap_usd: 200.0,
        min_symbol_cap_usd: 25.0,
        max_symbol_cap_usd: 180.0,
        clip_fraction: 0.5,
        stress_rho_floor: 0.70,
        bucket_ms: 10_000,
        min_samples: 5,
        min_sigma_bps: 0.10,
        calibration_end_ms: None,
    }
}

#[test]
fn m29_a_warmup_self_multi_window_walkforward_cli_binding_and_stitched_drawdown() {
    let dir = std::env::temp_dir().join(format!("alephtx_m29_wf_self_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 3 strictly non-overlapping chronological windows with shifting volatility regimes:
    // W34: NVDA volatile, MU calm -> profit (+eq)
    // W35: MU volatile, NVDA calm -> adverse stop/loss (-eq, testing stitched close-to-close DD!)
    // W36: Both moderate -> profit (+eq)
    let m34 = write_two_sym_window_manifest(
        &dir,
        &WindowFixtureSpec {
            tag: "w34",
            warmup_start_ms: 1_000,
            eval_start_ms: 71_000,
            eval_end_ms: 95_000,
            drain_end_ms: 100_000,
            mu_warmup_bps: &[0.0, 1.0, -1.0, 1.2, -0.8, 1.0, -0.5],
            nvda_warmup_bps: &[0.0, 22.0, -18.0, 26.0, -14.0, 24.0, -20.0],
            eval_bps: &[(1_000, -20.0, -20.0), (10_000, 0.0, 0.0)],
            drain_bps: (0.0, 0.0),
        },
    );
    let m35 = write_two_sym_window_manifest(
        &dir,
        &WindowFixtureSpec {
            tag: "w35",
            warmup_start_ms: 100_000,
            eval_start_ms: 170_000,
            eval_end_ms: 195_000,
            drain_end_ms: 200_000,
            mu_warmup_bps: &[0.0, 25.0, -22.0, 28.0, -18.0, 24.0, -21.0],
            nvda_warmup_bps: &[0.0, 1.0, -0.5, 1.2, -0.8, 0.9, -0.6],
            // Dislocation widens further (-20 -> -45) through terminal MTM => negative window equity!
            eval_bps: &[(1_000, -20.0, -20.0), (10_000, -45.0, -45.0)],
            drain_bps: (-45.0, -45.0),
        },
    );
    let m36 = write_two_sym_window_manifest(
        &dir,
        &WindowFixtureSpec {
            tag: "w36",
            warmup_start_ms: 200_000,
            eval_start_ms: 270_000,
            eval_end_ms: 295_000,
            drain_end_ms: 300_000,
            mu_warmup_bps: &[0.0, 5.0, -4.0, 6.0, -5.0, 5.5, -4.5],
            nvda_warmup_bps: &[0.0, 6.0, -5.0, 7.0, -6.0, 6.5, -5.5],
            eval_bps: &[(1_000, -22.0, -22.0), (10_000, 0.0, 0.0)],
            drain_bps: (0.0, 0.0),
        },
    );

    let wf_spec = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        windows: vec![
            WalkForwardWindowSpec {
                window_label: "W34".into(),
                manifest_path: m34,
                calibration_manifest_path: None,
            },
            WalkForwardWindowSpec {
                window_label: "W35".into(),
                manifest_path: m35,
                calibration_manifest_path: None,
            },
            WalkForwardWindowSpec {
                window_label: "W36".into(),
                manifest_path: m36,
                calibration_manifest_path: None,
            },
        ],
    };
    let spec_p = dir.join("wf_spec.json");
    std::fs::write(&spec_p, serde_json::to_string_pretty(&wf_spec).unwrap()).unwrap();

    let json_out = dir.join("wf_report.json");
    let md_out = dir.join("wf_report.md");
    let args: Vec<String> = vec![
        "--cohort",
        "W34-W36_m29_self",
        "--strict-parity",
        "--json-out",
        json_out.to_str().unwrap(),
        "--markdown-out",
        md_out.to_str().unwrap(),
        spec_p.to_str().unwrap(),
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let val = run_portfolio_walkforward_cli_args(&args)
        .expect("3-window WarmupSelf walk-forward CLI must pass strict parity");
    assert_eq!(val["all_parity_passed"], serde_json::json!(true));
    assert_eq!(val["all_conservation_passed"], serde_json::json!(true));
    assert_eq!(val["m_cum_trials_applied"], serde_json::json!(7));

    let mut report_val = val.clone();
    report_val
        .as_object_mut()
        .unwrap()
        .remove("m_cum_trials_applied");
    let rep: WalkForwardReport = serde_json::from_value(report_val).unwrap();
    assert_eq!(rep.window_count, 3);
    assert_eq!(rep.arms.len(), 11);

    // W34 caps NVDA tighter than MU; W35 flips and caps MU tighter than NVDA!
    let w34_alloc = &rep.windows[0].calibration.plan.allocations;
    assert!(w34_alloc[1].max_notional_usd < w34_alloc[0].max_notional_usd);
    let w35_alloc = &rep.windows[1].calibration.plan.allocations;
    assert!(w35_alloc[0].max_notional_usd < w35_alloc[1].max_notional_usd);

    // Pillar 29B binding telemetry: static sum = $400 ($200 + $200), effective sum = $200 (50% cut!).
    for w in &rep.windows {
        assert_eq!(w.risk_cap_binding.total_symbols, 2);
        assert_eq!(w.risk_cap_binding.tightened_notional_symbols, 2);
        assert!((w.risk_cap_binding.static_sum_max_notional_usd - 400.0).abs() < 1e-6);
        assert!((w.risk_cap_binding.effective_sum_max_notional_usd - 200.0).abs() < 1e-6);
        assert!(w.risk_cap_binding.max_single_symbol_tightening_ratio > 0.5);
    }

    // Check cross-window stitched drawdown, positive window count, t-stat & aggregate BE(bp).
    let base = &rep.arms[0];
    assert_eq!(base.name, "baseline_fifo");
    assert_eq!(base.positive_equity_windows, 2);
    assert!(base.worst_window_equity_usd < 0.0);
    assert!(base.best_window_equity_usd > 0.0);
    assert!(
        base.stitched_close_max_drawdown_usd > 0.0,
        "lossy middle window W35 must produce positive stitched close-to-close drawdown"
    );
    assert!(base.std_window_equity_usd.is_some());
    assert!(base.t_stat_window_equity.is_some());
    assert!(base.aggregate_breakeven_extra_bps.is_some());
    assert!(base.all_windows_parity_passed);

    // Risk-capped arm cuts adverse W35 loss & peak gross sharply relative to baseline!
    let risk_arm = rep
        .arms
        .iter()
        .find(|a| a.name == "m27a_risk_cap_plan_only")
        .unwrap();
    assert!(
        risk_arm.peak_portfolio_gross_notional_usd < base.peak_portfolio_gross_notional_usd,
        "risk-capped walk-forward arm must tighten peak gross exposure"
    );
    assert!(
        risk_arm.stitched_close_max_drawdown_usd < base.stitched_close_max_drawdown_usd,
        "risk-capped arm must reduce stitched drawdown during W35 adverse window"
    );

    assert!(json_out.is_file());
    let md = std::fs::read_to_string(&md_out).unwrap();
    assert!(md.contains("## Per-Window Causal Calibration Audit"));
    assert!(md.contains("## Cross-Window Walk-Forward Arm Scorecard"));
    assert!(md.contains("| `W34` |"));
    assert!(md.contains("| `W35` |"));
    assert!(md.contains("| `W36` |"));
    assert!(md.contains("| `m27a_risk_cap_plan_only` |"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m29_a_prior_window_mode_strict_oos_causality_and_fail_closed_guards() {
    let dir = std::env::temp_dir().join(format!("alephtx_m29_wf_prior_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Prior historical window W34 ends drain at 100_000 (has 7 full 10s buckets in [1k..71k) + eval).
    let m34 = write_two_sym_window_manifest(
        &dir,
        &WindowFixtureSpec {
            tag: "w34",
            warmup_start_ms: 1_000,
            eval_start_ms: 71_000,
            eval_end_ms: 91_000,
            drain_end_ms: 100_000,
            mu_warmup_bps: &[0.0, 1.0, -1.0, 1.2, -0.8, 1.0, -0.5],
            nvda_warmup_bps: &[0.0, 22.0, -18.0, 26.0, -14.0, 24.0, -20.0],
            eval_bps: &[(5_000, 1.0, 18.0), (15_000, -1.0, -16.0)],
            drain_bps: (0.0, 0.0),
        },
    );
    // OOS eval window W35 starts eval at 120_000 >= W34 drain_end (100_000).
    // Even with a tiny 1-frame warmup, PriorWindow calibrates strictly from W34!
    let m35 = write_two_sym_window_manifest(
        &dir,
        &WindowFixtureSpec {
            tag: "w35",
            warmup_start_ms: 110_000,
            eval_start_ms: 120_000,
            eval_end_ms: 145_000,
            drain_end_ms: 150_000,
            mu_warmup_bps: &[0.0],
            nvda_warmup_bps: &[0.0],
            eval_bps: &[(1_000, -20.0, -20.0), (10_000, 0.0, 0.0)],
            drain_bps: (0.0, 0.0),
        },
    );

    let wf_prior = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::PriorWindow,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: false,
        include_pair_rotation: true,
        windows: vec![WalkForwardWindowSpec {
            window_label: "W35".into(),
            manifest_path: m35.clone(),
            calibration_manifest_path: Some(m34.clone()),
        }],
    };
    let spec_p = dir.join("wf_prior.json");
    std::fs::write(&spec_p, serde_json::to_string_pretty(&wf_prior).unwrap()).unwrap();

    let (rep, _) =
        run_walkforward_from_spec_file("W35_prior_oos", &spec_p, false, ParityTolerance::default())
            .expect("PriorWindow non-overlapping walk-forward must succeed");
    assert!(rep.all_parity_passed);
    assert!(rep.all_conservation_passed);
    assert_eq!(
        rep.arms.len(),
        10,
        "M26 pair-rotation matrix with ablate_risk_cap_plan=false"
    );
    assert_eq!(rep.windows[0].calibration.calibration_end_ms, 91_000);
    // Calibration came from W34 (NVDA high vol -> tighter cap than MU).
    let allocs = &rep.windows[0].calibration.plan.allocations;
    assert!(allocs[1].max_notional_usd < allocs[0].max_notional_usd);

    // (1) Fail closed if calibration_manifest_path overlaps/post-dates eval_start_ms (W35 calibrating W34!).
    let bad_lookahead = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::PriorWindow,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        windows: vec![WalkForwardWindowSpec {
            window_label: "W34".into(),
            manifest_path: m34.clone(),
            calibration_manifest_path: Some(m35.clone()),
        }],
    };
    let bad_la_p = dir.join("bad_lookahead.json");
    std::fs::write(
        &bad_la_p,
        serde_json::to_string_pretty(&bad_lookahead).unwrap(),
    )
    .unwrap();
    assert!(
        run_walkforward_from_spec_file("W34_bad_la", &bad_la_p, false, ParityTolerance::default())
            .is_err(),
        "future prior calibration manifest must fail closed"
    );

    // (2) Fail closed on overlapping / reversed chronological evaluation windows (W35 then W34).
    let bad_overlap = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        windows: vec![
            WalkForwardWindowSpec {
                window_label: "W35".into(),
                manifest_path: m35.clone(),
                calibration_manifest_path: None,
            },
            WalkForwardWindowSpec {
                window_label: "W34".into(),
                manifest_path: m34.clone(),
                calibration_manifest_path: None,
            },
        ],
    };
    let bad_ov_p = dir.join("bad_overlap.json");
    std::fs::write(
        &bad_ov_p,
        serde_json::to_string_pretty(&bad_overlap).unwrap(),
    )
    .unwrap();
    assert!(
        run_walkforward_from_spec_file("W35_W34_rev", &bad_ov_p, false, ParityTolerance::default())
            .is_err(),
        "reversed/overlapping evaluation windows must fail closed"
    );

    // (3) Fail closed on duplicate window_label, unexpected calibration_manifest_path in WarmupSelf,
    // missing calibration_manifest_path in PriorWindow, and sealed holdout window W41 / symlink W42.
    let mut dup_label = wf_prior.clone();
    dup_label.windows.push(dup_label.windows[0].clone());
    assert!(dup_label.validate().is_err());

    let unexpected_cp = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::WarmupSelf,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        windows: vec![WalkForwardWindowSpec {
            window_label: "W35".into(),
            manifest_path: m35.clone(),
            calibration_manifest_path: Some(m34.clone()),
        }],
    };
    assert!(unexpected_cp.validate().is_err());

    let missing_cp = WalkForwardSpec {
        calibration_mode: WalkForwardCalibrationMode::PriorWindow,
        calibration: default_wf_calib(),
        ablate_risk_cap_plan: true,
        include_pair_rotation: false,
        windows: vec![WalkForwardWindowSpec {
            window_label: "W35".into(),
            manifest_path: m35,
            calibration_manifest_path: None,
        }],
    };
    assert!(missing_cp.validate().is_err());

    // Sealed window label (`W41`) rejected upfront before touching tapes.
    let mut sealed_w = wf_prior;
    sealed_w.windows[0].window_label = "W41".into();
    let sealed_p = dir.join("sealed_wf.json");
    std::fs::write(&sealed_p, serde_json::to_string_pretty(&sealed_w).unwrap()).unwrap();
    assert!(
        run_walkforward_from_spec_file("W34-W40", &sealed_p, false, ParityTolerance::default())
            .is_err(),
        "sealed window_label W41 must fail closed"
    );

    #[cfg(unix)]
    {
        let link_md = dir.join("dangling_wf.md");
        std::os::unix::fs::symlink(dir.join("W42/sealed_wf.md"), &link_md).unwrap();
        let sym_args: Vec<String> = vec![
            "--cohort",
            "W34-W40_sym",
            "--markdown-out",
            link_md.to_str().unwrap(),
            spec_p.to_str().unwrap(),
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(
            run_portfolio_walkforward_cli_args(&sym_args).is_err(),
            "dangling symlink into sealed W42 must fail closed"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
