//! Milestone 26 dual-kernel (`Legacy` + `SameKernel`) regression tests covering:
//! - Pillar 26A: Two-incumbent split-release rotation at `0ms` and `50ms` order delay with exact
//!   dual-kernel parity, pro-rata captured notional (zero double-counting), and 1-of-2 delayed
//!   incumbent miss expiration conservation.
//! - Pillar 26B: Extended `DualKernelParityCheck` (realized PnL, funding-inclusive net cash,
//!   max drawdown diffs), 10-arm `default_m19_m26_ablation_arms`, and end-to-end
//!   `run_portfolio_ablation_cli_args` temp-file JSON/Markdown artifacts, `--strict-parity`,
//!   `m_cum_trials_applied`, and fail-closed sealed cohort/output rejection.

use super::m25::{mk_spec, seq_cfg};
use super::*;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_replay::ablation::{
    ParityTolerance, default_m19_m26_ablation_arms, run_ablation_matrix_from_frames,
    run_portfolio_ablation_cli_args,
};
use crate::strategy::basis_rotation::CapRotationConfig;

#[test]
fn m26_a_dual_kernel_two_incumbent_split_release_zero_and_delayed_and_partial_miss() {
    for order_delay_ms in [0_u64, 50_u64] {
        let win = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 30_000,
            drain_end_ms: 35_000,
        };
        let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, order_delay_ms, 0);
        cfg_a.core.exit_bp = 4.0;
        let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, order_delay_ms, 0);
        cfg_b.core.exit_bp = 4.0;
        let mut cfg_c = seq_cfg(win, 150.0, 200.0, 140.0, order_delay_ms, 0);
        cfg_c.core.exit_bp = 2.0;
        cfg_c.constraints.primary_step_size = dec("0.1");
        cfg_c.constraints.hedge_step_size = dec("0.1");
        cfg_c.constraints.primary_min_order_size = dec("1.5");
        cfg_c.constraints.hedge_min_order_size = dec("1.5");
        cfg_c.constraints.primary_min_order_notional_usd = 140.0;
        cfg_c.constraints.hedge_min_order_notional_usd = 140.0;
        let cfgs = [cfg_a, cfg_b, cfg_c];

        // Cap $410 gross (= $205 one-side): A ($200 gross) + B ($200 gross) fill cap.
        // C requires $150 one-side ($300 gross) -> neither single incumbent suffices!
        let manifest_pair = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(410.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 10_000,
                force_ioc: true,
                max_incumbents_per_rotation: 2,
                ..Default::default()
            },
            entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
            ..Default::default()
        };

        let mut fa = vec![mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        )];
        let mut fb = vec![mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        )];
        let mut fc = vec![mk_frame(
            1_000,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        )];
        if order_delay_ms > 0 {
            for &t in &[1_050_u64, 1_100] {
                fa.push(mk_frame(
                    t,
                    ("99.78", "5.0"),
                    ("99.80", "5.0"),
                    ("99.98", "5.0"),
                    ("100.00", "5.0"),
                ));
                fb.push(mk_frame(
                    t,
                    ("99.78", "5.0"),
                    ("99.80", "5.0"),
                    ("99.98", "5.0"),
                    ("100.00", "5.0"),
                ));
                fc.push(mk_frame(
                    t,
                    ("99.99", "5.0"),
                    ("100.01", "5.0"),
                    ("99.99", "5.0"),
                    ("100.01", "5.0"),
                ));
            }
        }
        // T=8_000 (+50/+100/+150/+200 for delayed legs): A & B unwind at 0bp, C enters at +24bp ($150).
        let rot_times: &[u64] = if order_delay_ms > 0 {
            &[8_000, 8_050, 8_100, 8_150, 8_200]
        } else {
            &[8_000]
        };
        for &t in rot_times {
            fa.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fc.push(mk_frame(
                t,
                ("99.74", "5.0"),
                ("99.76", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }
        for v in [&mut fa, &mut fb, &mut fc] {
            v.push(mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }

        // Control: max_incumbents_per_rotation = 1 MUST NOT rotate.
        let mut manifest_single = manifest_pair.clone();
        manifest_single.cap_rotation.max_incumbents_per_rotation = 1;
        let single_sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest_single,
            &cfgs,
            vec![fa.clone(), fb.clone(), fc.clone()],
        )
        .unwrap();
        assert_eq!(single_sk.total_cap_rotation_exits_emitted, 0);
        assert_eq!(single_sk.symbols[2].report.entries_filled, 0);

        // Pair mode: BOTH Legacy and SameKernel MUST rotate A & B and convert C with exact parity!
        let leg = run_portfolio_basis_replay(
            &manifest_pair,
            &cfgs,
            vec![fa.clone(), fb.clone(), fc.clone()],
        )
        .unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest_pair,
            &cfgs,
            vec![fa, fb, fc],
        )
        .unwrap();

        for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(
                rep.total_cap_rotation_exits_emitted, 2,
                "{label} delay={order_delay_ms}"
            );
            assert_eq!(
                rep.symbols[2].report.entries_filled, 1,
                "{label} delay={order_delay_ms}: C must convert"
            );
            let attr = rep
                .rotation_attribution
                .as_ref()
                .expect("rotation attribution present");
            assert!(
                attr.conservation_invariants_hold(),
                "{label} delay={order_delay_ms} conservation"
            );
            assert_eq!(attr.total_rotations, 2);
            assert_eq!(attr.total_challengers_filled, 2);
            assert_eq!(attr.total_priority_windows_expired, 0);
            assert_eq!(attr.pairs.len(), 2);
            assert!(
                (attr.total_captured_challenger_notional_usd - 150.0).abs() < 2.0,
                "{label} delay={order_delay_ms}: pro-rata captured must be ~$150, got {}",
                attr.total_captured_challenger_notional_usd
            );
            assert!(
                (attr.realized_net_rotation_gain_bps - attr.expected_net_gain_bps).abs() < 0.25,
                "{label} delay={order_delay_ms}: zero-slippage realized ({}) ~= expected ({})",
                attr.realized_net_rotation_gain_bps,
                attr.expected_net_gain_bps
            );
        }
        assert_eq!(leg.rotation_attribution, sk.rotation_attribution);
    }

    // Delayed 1-of-2 incumbent miss (`order_delay_ms = 50`):
    // At T=8_000 both A & B dispatch delayed rotation exits; at T=8_050 B's book blows out so
    // B's Leg 1 IOC misses (0 fill) while A fills -> headroom is only $105 < $150 so C stays
    // blocked -> exact conservation: A has 1 rotation / 0 filled / 1 expired, B has 0 rotations!
    {
        let win = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 1_000,
            eval_end_ms: 30_000,
            drain_end_ms: 35_000,
        };
        let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, 50, 0);
        cfg_a.core.exit_bp = 4.0;
        let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, 50, 0);
        cfg_b.core.exit_bp = 4.0;
        let mut cfg_c = seq_cfg(win, 150.0, 200.0, 140.0, 50, 0);
        cfg_c.core.exit_bp = 2.0;
        cfg_c.constraints.primary_step_size = dec("0.1");
        cfg_c.constraints.hedge_step_size = dec("0.1");
        cfg_c.constraints.primary_min_order_size = dec("1.5");
        cfg_c.constraints.hedge_min_order_size = dec("1.5");
        cfg_c.constraints.primary_min_order_notional_usd = 140.0;
        cfg_c.constraints.hedge_min_order_notional_usd = 140.0;
        let cfgs = [cfg_a, cfg_b, cfg_c];

        let manifest = PortfolioReplayManifest {
            portfolio_max_gross_notional_usd: Some(410.0),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 10_000,
                force_ioc: true,
                max_incumbents_per_rotation: 2,
                ..Default::default()
            },
            entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
            ..Default::default()
        };

        let mut fa = Vec::new();
        let mut fb = Vec::new();
        let mut fc = Vec::new();
        for &t in &[1_000_u64, 1_050, 1_100] {
            fa.push(mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("99.78", "5.0"),
                ("99.80", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fc.push(mk_frame(
                t,
                ("99.99", "5.0"),
                ("100.01", "5.0"),
                ("99.99", "5.0"),
                ("100.01", "5.0"),
            ));
        }
        // T=8_000: both A & B trigger delayed rotation exits.
        fa.push(mk_frame(
            8_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ));
        fb.push(mk_frame(
            8_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ));
        fc.push(mk_frame(
            8_000,
            ("99.74", "5.0"),
            ("99.76", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ));
        // T=8_050 & 8_100: A fills normally; B's primary bid collapses to 99.00 -> IOC misses!
        for &t in &[8_050_u64, 8_100] {
            fa.push(mk_frame(
                t,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fb.push(mk_frame(
                t,
                ("99.00", "5.0"),
                ("99.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
            fc.push(mk_frame(
                t,
                ("99.74", "5.0"),
                ("99.76", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }
        for v in [&mut fa, &mut fb, &mut fc] {
            v.push(mk_frame(
                31_000,
                ("100.00", "5.0"),
                ("100.02", "5.0"),
                ("99.98", "5.0"),
                ("100.00", "5.0"),
            ));
        }

        let leg =
            run_portfolio_basis_replay(&manifest, &cfgs, vec![fa.clone(), fb.clone(), fc.clone()])
                .unwrap();
        let sk = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest,
            &cfgs,
            vec![fa, fb, fc],
        )
        .unwrap();
        for (label, rep) in [("legacy", &leg), ("same_kernel", &sk)] {
            assert_eq!(rep.symbols[2].report.entries_filled, 0, "{label}");
            let attr = rep
                .rotation_attribution
                .as_ref()
                .expect("A's filled exit must emit attribution");
            assert!(attr.conservation_invariants_hold(), "{label}");
            assert_eq!(attr.total_rotations, 1, "{label}: only A filled");
            assert_eq!(attr.total_challengers_filled, 0, "{label}");
            assert_eq!(attr.total_priority_windows_expired, 1, "{label}");
            assert_eq!(attr.pairs.len(), 1, "{label}");
            assert_eq!(attr.pairs[0].incumbent_symbol, "SYM_A");
            assert!(attr.realized_net_rotation_gain_bps < 0.0, "{label}");
        }
        assert_eq!(leg.rotation_attribution, sk.rotation_attribution);
    }
}

#[test]
fn m26_b_ten_arm_ablation_extended_parity_and_cli_runner_artifacts_and_sealed_guard() {
    let win = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 1_000,
        eval_end_ms: 30_000,
        drain_end_ms: 35_000,
    };
    let mut cfg_a = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    cfg_a.core.exit_bp = 4.0;
    let mut cfg_b = seq_cfg(win, 100.0, 150.0, 10.0, 0, 0);
    cfg_b.core.exit_bp = 4.0;
    let mut cfg_c = seq_cfg(win, 150.0, 200.0, 140.0, 0, 0);
    cfg_c.core.exit_bp = 2.0;
    cfg_c.constraints.primary_step_size = dec("0.1");
    cfg_c.constraints.hedge_step_size = dec("0.1");
    cfg_c.constraints.primary_min_order_size = dec("1.5");
    cfg_c.constraints.hedge_min_order_size = dec("1.5");
    cfg_c.constraints.primary_min_order_notional_usd = 140.0;
    cfg_c.constraints.hedge_min_order_notional_usd = 140.0;

    // Part 1: 10-arm M19–M26 ablation matrix + extended DualKernelParityCheck assertions.
    let base_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(410.0),
        entries: vec![mk_spec("SYM_A"), mk_spec("SYM_B"), mk_spec("SYM_C")],
        ..Default::default()
    };
    let fa = vec![
        mk_frame(
            1_000,
            ("99.78", "5.0"),
            ("99.80", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            8_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            31_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];
    let fb = fa.clone();
    let fc = vec![
        mk_frame(
            1_000,
            ("99.99", "5.0"),
            ("100.01", "5.0"),
            ("99.99", "5.0"),
            ("100.01", "5.0"),
        ),
        mk_frame(
            8_000,
            ("99.74", "5.0"),
            ("99.76", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
        mk_frame(
            31_000,
            ("100.00", "5.0"),
            ("100.02", "5.0"),
            ("99.98", "5.0"),
            ("100.00", "5.0"),
        ),
    ];

    let arms = default_m19_m26_ablation_arms(
        FundingCarryRankingConfig::default(),
        ImminentFundingExitConfig::default(),
        CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 10_000,
            force_ioc: true,
            ..Default::default()
        },
    );
    assert_eq!(arms.len(), 10);
    let rep = run_ablation_matrix_from_frames(
        "W34-W40_synthetic_m26",
        &base_manifest,
        &[cfg_a.clone(), cfg_b.clone(), cfg_c.clone()],
        &[fa, fb, fc],
        &arms,
        ParityTolerance::default(),
    )
    .expect("10-arm M19-M26 ablation matrix must succeed");
    assert!(rep.all_parity_passed);
    assert!(rep.all_conservation_passed);
    for arm in &rep.arms {
        assert!(arm.parity.realized_pnl_abs_diff_usd <= 1e-4);
        assert!(arm.parity.net_cash_with_realized_funding_abs_diff_usd <= 1e-4);
        assert!(arm.parity.max_drawdown_abs_diff_usd <= 1e-4);
    }
    let pair_arm = rep
        .arms
        .iter()
        .find(|a| a.name == "m26a_cap_rotation_pair")
        .expect("m26a_cap_rotation_pair arm present");
    assert_eq!(pair_arm.same_kernel.total_cap_rotation_exits_emitted, 2);
    let cosize_arm = rep
        .arms
        .iter()
        .find(|a| a.name == "m24a_cap_rotation_cosize")
        .expect("m24a arm present");
    assert_eq!(cosize_arm.same_kernel.total_cap_rotation_exits_emitted, 0);

    // Part 2: End-to-end CLI runner `run_portfolio_ablation_cli_args` with temp manifest + tapes,
    // `--json-out`, `--markdown-out`, `--strict-parity`, `--include-pair-rotation`, `min_m_cum_trials`,
    // and fail-closed sealed cohort & sealed output-path guards.
    let dir =
        std::env::temp_dir().join(format!("alephtx_m26_b_ablation_cli_{}", std::process::id()));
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
                        "bids": [{ "price": pb, "contracts": "5" }],
                        "asks": [{ "price": pa, "contracts": "5" }],
                        "available_notional": "1000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                },
                {
                    "book": {
                        "market": sym,
                        "timestamp_ms": now_ms,
                        "tradable": true,
                        "bids": [{ "price": hb, "contracts": "5" }],
                        "asks": [{ "price": ha, "contracts": "5" }],
                        "available_notional": "1000"
                    },
                    "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
                }
            ]
        })
        .to_string()
    };

    std::fs::write(dir.join("a.json"), serde_json::to_string(&cfg_a).unwrap()).unwrap();
    std::fs::write(dir.join("b.json"), serde_json::to_string(&cfg_b).unwrap()).unwrap();
    std::fs::write(dir.join("c.json"), serde_json::to_string(&cfg_c).unwrap()).unwrap();
    for (fname, sym) in [("a.ndjson", "SYM_A"), ("b.ndjson", "SYM_B")] {
        let content = [
            mk_tape_line(1_000, "99.78", "99.80", "99.98", "100.00", sym),
            mk_tape_line(8_000, "100.00", "100.02", "99.98", "100.00", sym),
            mk_tape_line(31_000, "100.00", "100.02", "99.98", "100.00", sym),
        ]
        .join("\n")
            + "\n";
        std::fs::write(dir.join(fname), content).unwrap();
    }
    let c_content = [
        mk_tape_line(1_000, "99.99", "100.01", "99.99", "100.01", "SYM_C"),
        mk_tape_line(8_000, "99.74", "99.76", "99.98", "100.00", "SYM_C"),
        mk_tape_line(31_000, "100.00", "100.02", "99.98", "100.00", "SYM_C"),
    ]
    .join("\n")
        + "\n";
    std::fs::write(dir.join("c.ndjson"), c_content).unwrap();

    let disk_manifest = PortfolioReplayManifest {
        portfolio_max_gross_notional_usd: Some(410.0),
        min_m_cum_trials: Some(1200),
        cap_rotation: CapRotationConfig {
            enabled: false,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 10_000,
            force_ioc: true,
            ..Default::default()
        },
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYM_A".into(),
                venue_pair: "entropy_x_lighter".into(),
                config_path: PathBuf::from("a.json"),
                tape_path: PathBuf::from("a.ndjson"),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYM_B".into(),
                venue_pair: "entropy_x_lighter".into(),
                config_path: PathBuf::from("b.json"),
                tape_path: PathBuf::from("b.ndjson"),
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYM_C".into(),
                venue_pair: "entropy_x_lighter".into(),
                config_path: PathBuf::from("c.json"),
                tape_path: PathBuf::from("c.ndjson"),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let manifest_path = dir.join("manifest.json");
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&disk_manifest).unwrap(),
    )
    .unwrap();
    let json_out = dir.join("out/ablation.json");
    let md_out = dir.join("out/ablation.md");

    let cli_val = run_portfolio_ablation_cli_args(&[
        "--cohort".into(),
        "W34-W40_cli_test".into(),
        "--json-out".into(),
        json_out.to_string_lossy().into_owned(),
        "--markdown-out".into(),
        md_out.to_string_lossy().into_owned(),
        "--strict-parity".into(),
        "--include-pair-rotation".into(),
        manifest_path.to_string_lossy().into_owned(),
    ])
    .expect("ablation CLI runner must succeed on unsealed cohort");

    assert_eq!(cli_val["cohort_label"], "W34-W40_cli_test");
    assert_eq!(cli_val["all_parity_passed"], true);
    assert_eq!(cli_val["all_conservation_passed"], true);
    assert_eq!(cli_val["arms"].as_array().unwrap().len(), 10);
    let expected_mcum = read_mcum_trials_env().map_or(1200, |e| e.max(1200));
    assert_eq!(
        cli_val["m_cum_trials_applied"].as_u64(),
        Some(expected_mcum)
    );

    let disk_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json_out).unwrap()).unwrap();
    assert_eq!(disk_json, cli_val);
    let disk_md = std::fs::read_to_string(&md_out).unwrap();
    assert!(disk_md.contains("# Portfolio Ablation Matrix — W34-W40_cli_test"));
    assert!(disk_md.contains("`m26a_cap_rotation_pair`"));
    assert!(disk_md.contains("| PASS |"));

    // Fail-closed sealed cohort & sealed output path rejection on CLI.
    assert!(
        run_portfolio_ablation_cli_args(&[
            "--cohort".into(),
            "W41-W43".into(),
            manifest_path.to_string_lossy().into_owned(),
        ])
        .is_err(),
        "CLI must reject sealed cohort W41-W43"
    );
    let sealed_md = dir.join("W42/out.md");
    assert!(
        run_portfolio_ablation_cli_args(&[
            "--cohort=W34-W40".into(),
            format!("--markdown-out={}", sealed_md.display()),
            manifest_path.to_string_lossy().into_owned(),
        ])
        .is_err(),
        "CLI must reject sealed output path under W42"
    );
    assert!(!sealed_md.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m26_a_pair_enabled_manifest_does_not_change_historical_control_arms() {
    for count in [1, 2] {
        let base_rot = CapRotationConfig {
            max_incumbents_per_rotation: count,
            ..Default::default()
        };
        let arms_m25 = crate::strategy::basis_replay::ablation::default_m19_m25_ablation_arms(
            FundingCarryRankingConfig::default(),
            ImminentFundingExitConfig::default(),
            base_rot,
        );
        assert_eq!(arms_m25.len(), 9);
        for arm in &arms_m25 {
            assert_eq!(
                arm.cap_rotation.max_incumbents_per_rotation, 1,
                "m25 control arm {} must stay single-incumbent when base count={count}",
                arm.name
            );
        }

        let arms_m26 = default_m19_m26_ablation_arms(
            FundingCarryRankingConfig::default(),
            ImminentFundingExitConfig::default(),
            base_rot,
        );
        assert_eq!(arms_m26.len(), 10);
        for arm in &arms_m26 {
            let is_pair = matches!(
                arm.name.as_str(),
                "m26a_cap_rotation_pair" | "m19_m26_joint_full_stack"
            );
            assert_eq!(
                arm.cap_rotation.max_incumbents_per_rotation,
                if is_pair { 2 } else { 1 },
                "m26 arm {} (base count={count})",
                arm.name
            );
        }
    }
}

#[path = "basis_replay_m26_r2_tests.rs"]
mod r2;
