//! Milestone 27A regression tests for Live↔Dual-Kernel-Replay `risk_cap_plan` parity,
//! fail-closed bijection / duplicate / ambiguous-collision guards, tighten-only clamping,
//! and `--ablate-risk-cap-plan` ablation matrix integration.

use super::m25::{mk_spec, seq_cfg};
use super::*;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::ablation::{
    AblationRiskCapMode, ParityTolerance, append_risk_cap_plan_ablation_arms,
    default_m19_m25_ablation_arms, run_ablation_matrix_from_frames,
    run_portfolio_ablation_cli_args,
};
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::portfolio_risk::{BasisPortfolioCapRequest, BasisSymbolInput};

fn two_sym_risk_plan(
    sym_a: &str,
    sigma_a: f64,
    sym_b: &str,
    sigma_b: f64,
    total_cap_usd: f64,
) -> BasisPortfolioCapRequest {
    BasisPortfolioCapRequest {
        total_cap_usd,
        min_symbol_cap_usd: 25.0,
        max_symbol_cap_usd: 180.0,
        clip_fraction: 0.5,
        stress_rho_floor: 0.70,
        symbols: vec![
            BasisSymbolInput {
                symbol: sym_a.into(),
                sigma_bps: sigma_a,
            },
            BasisSymbolInput {
                symbol: sym_b.into(),
                sigma_bps: sigma_b,
            },
        ],
        corr: vec![vec![1.0, 0.40], vec![0.40, 1.0]],
    }
}

#[test]
fn m27_a_replay_risk_cap_plan_fail_closed_validation_and_tighten_only_parity() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 30_000,
        drain_end_ms: 35_000,
    };
    let base_manifest = PortfolioReplayManifest {
        entries: vec![mk_spec("xyz:MU-USD"), mk_spec("xyz:NVDA-USD")],
        ..Default::default()
    };

    // (1) Valid canonical base-ticker match ("MU", "NVDA") resolves cleanly & tightens high-vol NVDA.
    let mut valid_m = base_manifest.clone();
    valid_m.risk_cap_plan = Some(two_sym_risk_plan("MU", 10.0, "NVDA", 40.0, 200.0));
    valid_m.validate().expect("valid bijection must pass");

    let cfg_mu = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    let cfg_nvda = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    let (clamped, plan_opt) =
        apply_manifest_risk_cap_plan(&valid_m, &[cfg_mu.clone(), cfg_nvda.clone()])
            .expect("apply_manifest_risk_cap_plan must succeed");
    let plan = plan_opt.expect("plan must be returned");
    let mu_alloc = plan.allocations.iter().find(|a| a.symbol == "MU").unwrap();
    let nvda_alloc = plan
        .allocations
        .iter()
        .find(|a| a.symbol == "NVDA")
        .unwrap();
    assert!(
        nvda_alloc.max_notional_usd < mu_alloc.max_notional_usd,
        "higher-vol NVDA must receive tighter cap than lower-vol MU"
    );
    assert!((clamped[1].core.max_notional_usd - nvda_alloc.max_notional_usd).abs() < 1e-9);
    assert!((clamped[1].core.max_total_notional_usd - nvda_alloc.max_notional_usd).abs() < 1e-9);
    assert!((clamped[1].core.clip_usd - nvda_alloc.clip_usd).abs() < 1e-9);
    assert!(clamped[1].core.max_order_usd <= clamped[1].core.clip_usd + 1e-9);

    // (2) Tighten-only invariant: a stricter per-entry max_notional/clip is NEVER relaxed upward.
    let mut strict_mu = cfg_mu.clone();
    strict_mu.core.clip_usd = 12.0;
    strict_mu.core.max_notional_usd = 20.0;
    strict_mu.core.max_total_notional_usd = 20.0;
    strict_mu.core.max_order_usd = 15.0;
    let (clamped_strict, _) =
        apply_manifest_risk_cap_plan(&valid_m, &[strict_mu, cfg_nvda.clone()]).unwrap();
    assert_eq!(clamped_strict[0].core.max_notional_usd, 20.0);
    assert_eq!(clamped_strict[0].core.clip_usd, 12.0);
    assert_eq!(clamped_strict[0].core.max_order_usd, 12.0);

    // (3) Fail closed on typo symbol ("NVIDA"), uncovered entry, negative sigma,
    // case-insensitive duplicate, and ambiguous multi-entry base-ticker collision.
    let mut typo_m = base_manifest.clone();
    typo_m.risk_cap_plan = Some(two_sym_risk_plan("MU", 10.0, "NVIDA", 40.0, 200.0));
    assert!(typo_m.validate().is_err(), "typo NVIDA must fail closed");

    let mut uncovered_m = PortfolioReplayManifest {
        entries: vec![mk_spec("MU"), mk_spec("NVDA"), mk_spec("AAPL")],
        risk_cap_plan: Some(two_sym_risk_plan("MU", 10.0, "NVDA", 40.0, 200.0)),
        ..Default::default()
    };
    assert!(
        uncovered_m.validate().is_err(),
        "uncovered entry AAPL must fail closed"
    );
    uncovered_m.entries.pop();

    let mut neg_vol_m = base_manifest.clone();
    neg_vol_m.risk_cap_plan = Some(two_sym_risk_plan("MU", -5.0, "NVDA", 40.0, 200.0));
    assert!(
        neg_vol_m.validate().is_err(),
        "negative sigma must fail closed"
    );

    let mut dup_case_m = base_manifest.clone();
    dup_case_m.risk_cap_plan = Some(two_sym_risk_plan("mu", 10.0, "MU", 20.0, 200.0));
    assert!(
        dup_case_m.validate().is_err(),
        "case-insensitive duplicate symbols must fail closed"
    );

    let mut ambig_m = PortfolioReplayManifest {
        entries: vec![mk_spec("xyz:MU-USD"), mk_spec("arcus:MU-PERP")],
        risk_cap_plan: Some(two_sym_risk_plan("MU", 10.0, "NVDA", 40.0, 200.0)),
        ..Default::default()
    };
    assert!(
        ambig_m.validate().is_err(),
        "two slots matching single base ticker MU must fail closed"
    );

    // Exact per-entry keys disambiguate cleanly.
    ambig_m.risk_cap_plan = Some(two_sym_risk_plan(
        "xyz:MU-USD",
        10.0,
        "arcus:MU-PERP",
        30.0,
        200.0,
    ));
    ambig_m
        .validate()
        .expect("exact per-entry keys must disambiguate cleanly");
}

#[test]
fn m27_a_dual_kernel_replay_risk_cap_plan_tightens_high_vol_exposure_and_matches_legacy() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 20_000,
        drain_end_ms: 25_000,
    };
    let cfg_mu = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);
    let cfg_nvda = seq_cfg(win, 100.0, 200.0, 10.0, 0, 0);

    let f_open = |t| {
        mk_frame(
            t,
            ("99.78", "20"),
            ("99.80", "20"),
            ("99.98", "20"),
            ("100.00", "20"),
        )
    };
    let f_flat = |t| {
        mk_frame(
            t,
            ("99.99", "20"),
            ("100.01", "20"),
            ("99.99", "20"),
            ("100.01", "20"),
        )
    };
    let frames_mu = vec![f_open(2_000), f_flat(10_000), f_flat(21_000)];
    let frames_nvda = vec![f_open(2_000), f_flat(10_000), f_flat(21_000)];

    // Without risk_cap_plan: both symbols enter $100 one-side ($200 gross each), and
    // `applied_risk_cap_plan` is omitted from serialized JSON.
    let manifest_static = PortfolioReplayManifest {
        entries: vec![mk_spec("MU"), mk_spec("NVDA")],
        ..Default::default()
    };
    let static_sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
        &manifest_static,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        vec![frames_mu.clone(), frames_nvda.clone()],
    )
    .unwrap();
    assert!(static_sk.applied_risk_cap_plan.is_none());
    let static_json = serde_json::to_string(&static_sk).unwrap();
    assert!(!static_json.contains("applied_risk_cap_plan"));
    assert!(
        static_sk.symbols[1].report.peak_gross_notional_usd > 180.0,
        "unclamped NVDA enters full ~$200 gross"
    );

    // With risk_cap_plan (`total=$200`, MU vol=10 vs NVDA vol=40): NVDA gets $40 max / $20 clip,
    // tightening NVDA's peak gross notional well below $100 identically across Legacy & SameKernel!
    let risk_req = two_sym_risk_plan("MU", 10.0, "NVDA", 40.0, 200.0);
    let manifest_risk = PortfolioReplayManifest {
        risk_cap_plan: Some(risk_req.clone()),
        entries: vec![mk_spec("MU"), mk_spec("NVDA")],
        ..Default::default()
    };
    let leg = run_portfolio_basis_replay(
        &manifest_risk,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        vec![frames_mu.clone(), frames_nvda.clone()],
    )
    .unwrap();
    let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
        &manifest_risk,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        vec![frames_mu.clone(), frames_nvda.clone()],
    )
    .unwrap();
    assert_eq!(leg.applied_risk_cap_plan, sk.applied_risk_cap_plan);
    let applied = sk
        .applied_risk_cap_plan
        .as_ref()
        .expect("applied_risk_cap_plan must be populated");
    assert!((applied.allocated_total_usd - 200.0).abs() < 1e-6);
    assert!(applied.vol_stress_multiplier >= 1.0);
    assert!(
        sk.symbols[1].report.peak_gross_notional_usd < 90.0,
        "risk-clamped high-vol NVDA peak gross must drop sharply: {}",
        sk.symbols[1].report.peak_gross_notional_usd
    );
    assert!(
        (leg.symbols[1].report.peak_gross_notional_usd
            - sk.symbols[1].report.peak_gross_notional_usd)
            .abs()
            < 1e-6
    );
    assert!(
        (leg.portfolio_net_cash_usd - sk.portfolio_net_cash_usd).abs() < 1e-6,
        "Legacy vs SameKernel net cash parity under risk_cap_plan"
    );

    // Ablation matrix with `append_risk_cap_plan_ablation_arms`: pins historical controls to
    // Disable (`applied_risk_cap_plan == None`) and enables `risk_cap_plan` on M27 arms only.
    let mut arms = default_m19_m25_ablation_arms(
        FundingCarryRankingConfig::default(),
        ImminentFundingExitConfig::default(),
        CapRotationConfig::default(),
    );
    append_risk_cap_plan_ablation_arms(&mut arms, &risk_req);
    assert_eq!(arms.len(), 11);
    assert!(
        arms[..9]
            .iter()
            .all(|a| matches!(a.risk_cap_mode, AblationRiskCapMode::Disable))
    );
    let mat = run_ablation_matrix_from_frames(
        "W34-W40_m27_risk_ablation",
        &manifest_risk,
        &[cfg_mu.clone(), cfg_nvda.clone()],
        &[frames_mu.clone(), frames_nvda.clone()],
        &arms,
        ParityTolerance::default(),
    )
    .unwrap();
    assert!(mat.all_parity_passed);
    assert!(mat.all_conservation_passed);
    for arm in &mat.arms[..9] {
        assert!(arm.same_kernel.applied_risk_cap_plan.is_none());
        assert!(arm.parity.applied_risk_cap_plan_match);
    }
    for arm in &mat.arms[9..] {
        assert!(arm.same_kernel.applied_risk_cap_plan.is_some());
        assert!(arm.parity.applied_risk_cap_plan_match);
        assert!(
            arm.same_kernel.peak_portfolio_gross_notional_usd
                < mat.arms[0].same_kernel.peak_portfolio_gross_notional_usd
        );
    }

    // CLI `--ablate-risk-cap-plan` end-to-end + fail-closed when manifest lacks `risk_cap_plan`.
    let dir = std::env::temp_dir().join(format!("alephtx_m27_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mk_tape_line = |now_ms: u64, pb: &str, pa: &str, hb: &str, ha: &str, sym: &str| {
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
                        "bids": [{ "price": hb, "contracts": "20" }],
                        "asks": [{ "price": ha, "contracts": "20" }],
                        "available_notional": "2000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                }
            ]
        })
        .to_string()
    };
    let c_mu_p = dir.join("mu_cfg.json");
    let c_nv_p = dir.join("nvda_cfg.json");
    std::fs::write(&c_mu_p, serde_json::to_string_pretty(&cfg_mu).unwrap()).unwrap();
    std::fs::write(&c_nv_p, serde_json::to_string_pretty(&cfg_nvda).unwrap()).unwrap();
    let t_mu_p = dir.join("mu.ndjson");
    let t_nv_p = dir.join("nvda.ndjson");
    for (p, sym) in [(&t_mu_p, "MU"), (&t_nv_p, "NVDA")] {
        let content = [
            mk_tape_line(2_000, "99.78", "99.80", "99.98", "100.00", sym),
            mk_tape_line(10_000, "99.99", "100.01", "99.99", "100.01", sym),
            mk_tape_line(21_000, "99.99", "100.01", "99.99", "100.01", sym),
        ]
        .join("\n")
            + "\n";
        std::fs::write(p, content).unwrap();
    }

    let mut disk_manifest = PortfolioReplayManifest {
        risk_cap_plan: Some(risk_req),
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
    let m_risk_path = dir.join("manifest_risk.json");
    std::fs::write(
        &m_risk_path,
        serde_json::to_string_pretty(&disk_manifest).unwrap(),
    )
    .unwrap();

    let out = run_portfolio_ablation_cli_args(&[
        "--cohort".into(),
        "W34-W40_m27_cli".into(),
        "--strict-parity".into(),
        "--include-pair-rotation".into(),
        "--ablate-risk-cap-plan".into(),
        m_risk_path.to_string_lossy().into_owned(),
    ])
    .expect("CLI --ablate-risk-cap-plan must pass strict parity");
    assert_eq!(out["all_parity_passed"], true);
    assert_eq!(out["arms"].as_array().unwrap().len(), 12);
    assert!(
        out["arms"][0]["same_kernel"]
            .get("applied_risk_cap_plan")
            .is_none()
    );
    assert!(out["arms"][10]["same_kernel"]["applied_risk_cap_plan"].is_object());
    assert!(out["arms"][11]["same_kernel"]["applied_risk_cap_plan"].is_object());

    // Without risk_cap_plan on manifest, `--ablate-risk-cap-plan` MUST fail closed!
    disk_manifest.risk_cap_plan = None;
    let m_no_risk_path = dir.join("manifest_no_risk.json");
    std::fs::write(
        &m_no_risk_path,
        serde_json::to_string_pretty(&disk_manifest).unwrap(),
    )
    .unwrap();
    assert!(
        run_portfolio_ablation_cli_args(&[
            "--cohort".into(),
            "W34-W40_m27_cli".into(),
            "--ablate-risk-cap-plan".into(),
            m_no_risk_path.to_string_lossy().into_owned(),
        ])
        .is_err(),
        "--ablate-risk-cap-plan without manifest.risk_cap_plan must fail closed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m27_window_controls_stay_independent_of_pair_enabled_manifests() {
    let request = two_sym_risk_plan("MU", 10.0, "NVDA", 40.0, 200.0);
    for count in [1, 2] {
        let manifest = PortfolioReplayManifest {
            cap_rotation: CapRotationConfig {
                max_incumbents_per_rotation: count,
                ..Default::default()
            },
            ..Default::default()
        };
        for include_pair in [false, true] {
            let arms = crate::strategy::basis_replay::walkforward::build_window_ablation_arms(
                &manifest,
                &[],
                &request,
                include_pair,
                true,
            );
            assert_eq!(arms.len(), if include_pair { 12 } else { 11 });
            for arm in arms {
                let pair = include_pair
                    && matches!(
                        arm.name.as_str(),
                        "m26a_cap_rotation_pair"
                            | "m19_m26_joint_full_stack"
                            | "m19_m27_joint_risk_capped"
                    );
                assert_eq!(
                    arm.cap_rotation.max_incumbents_per_rotation,
                    if pair { 2 } else { 1 },
                    "{}",
                    arm.name
                );
            }
        }
    }
}
