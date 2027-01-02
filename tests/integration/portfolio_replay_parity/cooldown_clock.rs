use super::*;

fn flat(at: u64) -> BasisReplayFrame {
    frame(
        at,
        ("99.99", "2"),
        ("100", "2"),
        ("100", "2"),
        ("100.01", "2"),
    )
}

fn entry(at: u64) -> BasisReplayFrame {
    frame(
        at,
        ("99.98", "2"),
        ("100", "2"),
        ("100.14", "2"),
        ("100.16", "2"),
    )
}

fn exit(at: u64) -> BasisReplayFrame {
    frame(
        at,
        ("100.05", "2"),
        ("100.07", "2"),
        ("100", "2"),
        ("100.02", "2"),
    )
}

#[test]
fn sparse_symbol_429_blocks_only_its_shared_budget_until_the_event_deadline() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    // A has no price publication during B's opportunities. The venue refused
    // at 3_000 ms. The first legal entry under its 1 s Retry-After is at 4_000.
    let streams = vec![
        vec![flat(1_000), flat(10_000), flat(11_000)],
        vec![
            flat(1_001),
            entry(3_200),
            flat(3_210),
            exit(3_400),
            flat(3_410),
            entry(4_000),
            flat(4_010),
            exit(4_200),
            flat(4_210),
            flat(10_000),
            flat(11_000),
        ],
    ];
    for (scope, leg, shared, global, expected_blocks) in [
        ("account", PairedLeg::Hedge, true, false, 1),
        ("global", PairedLeg::Hedge, false, true, 1),
        ("single shared refusal", PairedLeg::Hedge, true, true, 1),
        ("private", PairedLeg::Hedge, false, false, 0),
        ("other venue", PairedLeg::Primary, true, false, 0),
    ] {
        let mut configs = vec![base_cfg(window); 2];
        let mut manifest = PortfolioReplayManifest {
            entries: ["A", "B"]
                .map(|symbol| PortfolioSymbolSpec {
                    symbol: symbol.into(),
                    venue_pair: "entropy-lighter".into(),
                    ..Default::default()
                })
                .into(),
            shared_hedge_budget: shared.then_some(ReplayLegBudgetConfig::SlidingWindow(
                aleph_tx::order_budget::OrderBudgetConfig {
                    cooldown_ms_on_rate_limit: 100,
                    // Two charges for one global event would halt the shared account.
                    max_consecutive_rate_limits_before_halt: 2,
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let burst = SyntheticRateLimitBurst {
            trigger_at_ms: 3_000,
            leg,
            retry_after_ms: Some(1_000),
        };
        if global {
            manifest.synthetic_rate_limit_bursts.push(burst);
        } else {
            configs[0]
                .execution_latency
                .synthetic_rate_limit_bursts
                .push(burst);
        }
        let legacy =
            run_portfolio_basis_replay(&manifest, &configs, streams.clone()).expect("legacy");
        let same = run_same_kernel_portfolio_basis_replay(&manifest, &configs, streams.clone())
            .expect("same-kernel");
        assert_portfolio_parity(scope, &legacy, &same);
        assert_eq!(
            same.total_rate_limit_blocked_entries, expected_blocks,
            "{scope}"
        );
        assert_eq!(same.total_entries_filled, 2 - expected_blocks, "{scope}");
        assert_eq!(
            same.total_entries_filled, same.total_exits_filled,
            "{scope}"
        );
        assert_eq!(same.unhedged_terminal_residual_symbols, 0, "{scope}");
    }
}

#[test]
fn standalone_replays_order_refusals_and_anchor_unspecified_times_at_first_frame() {
    use aleph_tx::strategy::basis_replay::{
        run_continuous_basis_replay, run_same_kernel_basis_replay,
    };
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let frames = vec![
        flat(1_000),
        entry(3_200),
        flat(3_210),
        exit(3_400),
        flat(3_410),
        entry(4_000),
        flat(4_010),
        exit(4_200),
        flat(4_210),
        flat(10_000),
        flat(11_000),
    ];
    let refusal = |at, retry| SyntheticRateLimitBurst {
        trigger_at_ms: at,
        leg: PairedLeg::Hedge,
        retry_after_ms: Some(retry),
    };
    // Both 600 and zero are known on the first frame at 1_000. A zero timestamp
    // anchors to 1_000, so its 3_000 ms retry expires exactly at the second entry.
    // The explicit 3_000 refusal ends earlier and cannot shorten the active wait.
    for (name, bursts, blocks) in [
        (
            "out of order",
            vec![refusal(3_000, 400), refusal(0, 3_000), refusal(600, 1_000)],
            1,
        ),
        (
            "all recovered",
            vec![refusal(3_000, 100), refusal(0, 2_000)],
            0,
        ),
        ("quiet book", vec![refusal(3_000, 1_000)], 1),
    ] {
        let mut cfg = base_cfg(window);
        cfg.execution_latency.synthetic_rate_limit_bursts = bursts;
        let legacy = run_continuous_basis_replay(&cfg, &frames).expect("legacy single");
        let same = run_same_kernel_basis_replay(&cfg, &frames).expect("same-kernel single");
        assert_single_parity(name, &legacy, &same);
        assert_eq!(same.rate_limit_blocked_entries, blocks, "{name}");
        assert_eq!(same.entries_filled, 2 - blocks, "{name}");
        assert_eq!(same.exits_filled, same.entries_filled, "{name}");
    }
}

#[cfg(feature = "venue-bulk")]
fn perp_ndjson_line(
    now_ms: u64,
    symbol: &str,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
) -> String {
    serde_json::json!({
        "now_ms": now_ms,
        "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": format!("io:{symbol}"),
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": p_bid.0, "contracts": p_bid.1 }],
                    "asks": [{ "price": p_ask.0, "contracts": p_ask.1 }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            },
            {
                "book": {
                    "market": symbol,
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": h_bid.0, "contracts": h_bid.1 }],
                    "asks": [{ "price": h_ask.0, "contracts": h_ask.1 }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            }
        ]
    })
    .to_string()
}

#[cfg(feature = "venue-bulk")]
#[test]
fn cli_basis_portfolio_replay_and_legacy_match_on_sparse_429_recovery() {
    let dir = std::env::temp_dir().join(format!(
        "aleph_cli_cooldown_clock_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let mut cfg_a = base_cfg(window);
    cfg_a
        .execution_latency
        .synthetic_rate_limit_bursts
        .push(SyntheticRateLimitBurst {
            trigger_at_ms: 3_000,
            leg: PairedLeg::Hedge,
            retry_after_ms: Some(1_000),
        });
    let cfg_b = base_cfg(window);

    let flat_line = |at: u64, sym: &str| {
        perp_ndjson_line(
            at,
            sym,
            ("99.99", "2"),
            ("100", "2"),
            ("100", "2"),
            ("100.01", "2"),
        )
    };
    let entry_line = |at: u64, sym: &str| {
        perp_ndjson_line(
            at,
            sym,
            ("99.98", "2"),
            ("100", "2"),
            ("100.14", "2"),
            ("100.16", "2"),
        )
    };
    let exit_line = |at: u64, sym: &str| {
        perp_ndjson_line(
            at,
            sym,
            ("100.05", "2"),
            ("100.07", "2"),
            ("100", "2"),
            ("100.02", "2"),
        )
    };

    let tape_a = [
        flat_line(1_000, "SYMA"),
        flat_line(10_000, "SYMA"),
        flat_line(11_000, "SYMA"),
    ]
    .join("\n");
    let tape_b = [
        flat_line(1_001, "SYMB"),
        entry_line(3_200, "SYMB"),
        flat_line(3_210, "SYMB"),
        exit_line(3_400, "SYMB"),
        flat_line(3_410, "SYMB"),
        entry_line(4_000, "SYMB"),
        flat_line(4_010, "SYMB"),
        exit_line(4_200, "SYMB"),
        flat_line(4_210, "SYMB"),
        flat_line(10_000, "SYMB"),
        flat_line(11_000, "SYMB"),
    ]
    .join("\n");

    let cfg_a_path = dir.join("cfg_a.json");
    let cfg_b_path = dir.join("cfg_b.json");
    let tape_a_path = dir.join("tape_a.ndjson");
    let tape_b_path = dir.join("tape_b.ndjson");
    let manifest_path = dir.join("manifest.json");
    std::fs::write(&cfg_a_path, serde_json::to_string_pretty(&cfg_a).unwrap()).unwrap();
    std::fs::write(&cfg_b_path, serde_json::to_string_pretty(&cfg_b).unwrap()).unwrap();
    std::fs::write(&tape_a_path, format!("{tape_a}\n")).unwrap();
    std::fs::write(&tape_b_path, format!("{tape_b}\n")).unwrap();

    let manifest = PortfolioReplayManifest {
        entries: vec![
            PortfolioSymbolSpec {
                symbol: "SYMA".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: cfg_a_path,
                tape_path: tape_a_path,
                ..Default::default()
            },
            PortfolioSymbolSpec {
                symbol: "SYMB".into(),
                venue_pair: "entropy-lighter".into(),
                config_path: cfg_b_path,
                tape_path: tape_b_path,
                ..Default::default()
            },
        ],
        shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(
            aleph_tx::order_budget::OrderBudgetConfig {
                cooldown_ms_on_rate_limit: 100,
                max_consecutive_rate_limits_before_halt: 2,
                ..Default::default()
            },
        )),
        ..Default::default()
    };
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let cross_bin = env!("CARGO_BIN_EXE_cross_venue");
    let run_cli = |args: &[&str]| -> PortfolioBasisReplayReport {
        let out = std::process::Command::new(cross_bin)
            .args(args)
            .env_remove("ALEPH_MCUM_TRIALS")
            .output()
            .expect("spawn cross_venue");
        assert!(
            out.status.success(),
            "cross_venue {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("parse PortfolioBasisReplayReport")
    };

    let m = manifest_path.to_str().unwrap();
    let same = run_cli(&["basis-portfolio-replay", m]);
    let legacy = run_cli(&["basis-portfolio-replay", "--legacy-replay", m]);
    let _ = std::fs::remove_dir_all(&dir);

    assert_portfolio_parity("cli_sparse_429_recovery", &legacy, &same);
    for (name, rep) in [("same_kernel_cli", &same), ("legacy_cli", &legacy)] {
        assert_eq!(rep.total_entries_filled, 1, "{name}");
        assert_eq!(rep.total_exits_filled, 1, "{name}");
        assert_eq!(rep.total_rate_limit_blocked_entries, 1, "{name}");
        assert_eq!(rep.unhedged_terminal_residual_symbols, 0, "{name}");
        for sym in &rep.symbols {
            assert!(
                sym.report.terminal_inv_primary.abs() <= 1e-9
                    && sym.report.terminal_inv_hedge.abs() <= 1e-9,
                "{name} {}: non-zero terminal inventory",
                sym.symbol
            );
        }
    }
}

#[test]
fn single_symbol_and_portfolio_drawdown_match_between_legacy_and_same_kernel() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    // Open at 3_000, adverse basis widening at 3_500 creates MTM drawdown, then exit cleanly at 4_200.
    let adverse = |at: u64| {
        frame(
            at,
            ("99.40", "2"),
            ("99.42", "2"),
            ("100.60", "2"),
            ("100.62", "2"),
        )
    };
    let streams = vec![vec![
        flat(1_000),
        entry(3_000),
        flat(3_010),
        adverse(3_500),
        exit(4_200),
        flat(4_210),
        flat(10_000),
        flat(11_000),
    ]];
    let mut cfg = base_cfg(window);
    cfg.execution_latency
        .synthetic_rate_limit_bursts
        .push(SyntheticRateLimitBurst {
            trigger_at_ms: 0,
            leg: PairedLeg::Hedge,
            retry_after_ms: Some(1_000),
        });
    let manifest = PortfolioReplayManifest {
        entries: vec![PortfolioSymbolSpec {
            symbol: "SOLO".into(),
            venue_pair: "entropy-lighter".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let legacy = run_portfolio_basis_replay(&manifest, std::slice::from_ref(&cfg), streams.clone())
        .expect("legacy single-symbol portfolio");
    let same =
        run_same_kernel_portfolio_basis_replay(&manifest, std::slice::from_ref(&cfg), streams)
            .expect("same-kernel single-symbol portfolio");
    assert_portfolio_parity("single_symbol_drawdown", &legacy, &same);
    assert_eq!(same.symbol_count, 1);
    assert_eq!(same.total_entries_filled, 1);
    assert_eq!(same.total_exits_filled, 1);
    assert!(
        same.max_portfolio_drawdown_usd > 0.0,
        "expected positive MTM drawdown to verify drawdown parity, got {}",
        same.max_portfolio_drawdown_usd
    );
}

#[test]
fn refusing_symbol_reenters_after_shared_hedge_cooldown_without_retry_after() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 70_000,
        drain_end_ms: 71_000,
    };
    let short_streams = vec![
        vec![
            flat(1_000),
            entry(3_050),
            flat(3_060),
            entry(3_200),
            flat(3_210),
            exit(3_400),
            flat(3_410),
            flat(70_000),
            flat(71_000),
        ],
        vec![flat(1_001), flat(70_000), flat(71_000)],
    ];
    let default_cooldown_streams = vec![
        vec![
            flat(1_000),
            entry(3_200),
            flat(3_210),
            entry(63_000),
            flat(63_010),
            exit(63_200),
            flat(63_210),
            flat(70_000),
            flat(71_000),
        ],
        vec![flat(1_001), flat(70_000), flat(71_000)],
    ];
    for (label, retry_after_ms, global, streams) in [
        (
            "per-symbol retry_after=100ms",
            Some(100),
            false,
            &short_streams,
        ),
        ("global retry_after=100ms", Some(100), true, &short_streams),
        (
            "per-symbol retry_after=None",
            None,
            false,
            &default_cooldown_streams,
        ),
        (
            "global retry_after=None",
            None,
            true,
            &default_cooldown_streams,
        ),
    ] {
        let mut configs = vec![base_cfg(window); 2];
        let mut manifest = PortfolioReplayManifest {
            entries: ["SYMA", "SYMB"]
                .map(|symbol| PortfolioSymbolSpec {
                    symbol: symbol.into(),
                    venue_pair: "entropy-lighter".into(),
                    ..Default::default()
                })
                .into(),
            shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(
                aleph_tx::order_budget::OrderBudgetConfig {
                    cooldown_ms_on_rate_limit: 100,
                    max_consecutive_rate_limits_before_halt: 5,
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        let burst = SyntheticRateLimitBurst {
            trigger_at_ms: 3_000,
            leg: PairedLeg::Hedge,
            retry_after_ms,
        };
        if global {
            manifest.synthetic_rate_limit_bursts.push(burst);
        } else {
            configs[0]
                .execution_latency
                .synthetic_rate_limit_bursts
                .push(burst);
        }
        let legacy =
            run_portfolio_basis_replay(&manifest, &configs, streams.clone()).expect("legacy");
        let same = run_same_kernel_portfolio_basis_replay(&manifest, &configs, streams.clone())
            .expect("same-kernel");
        assert_portfolio_parity(label, &legacy, &same);
        assert_eq!(
            same.symbols[0].report.rate_limit_blocked_entries, 1,
            "{label}: SYMA entry during active shared cooldown must be blocked"
        );
        assert_eq!(
            same.symbols[0].report.entries_filled, 1,
            "{label}: SYMA entry must fill identically after shared cooldown recovers"
        );
        assert_eq!(same.symbols[0].report.exits_filled, 1, "{label}");
        assert_eq!(same.unhedged_terminal_residual_symbols, 0, "{label}");
    }
}

#[test]
fn late_symbol_explicit_shared_burst_blocks_sibling_and_empty_stream_fails_identically() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let mut configs = vec![base_cfg(window); 2];
    configs[0]
        .execution_latency
        .synthetic_rate_limit_bursts
        .push(SyntheticRateLimitBurst {
            trigger_at_ms: 3_000,
            leg: PairedLeg::Hedge,
            retry_after_ms: Some(1_000),
        });
    let manifest = PortfolioReplayManifest {
        entries: ["A", "B"]
            .map(|symbol| PortfolioSymbolSpec {
                symbol: symbol.into(),
                venue_pair: "entropy-lighter".into(),
                ..Default::default()
            })
            .into(),
        shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(
            aleph_tx::order_budget::OrderBudgetConfig {
                cooldown_ms_on_rate_limit: 100,
                max_consecutive_rate_limits_before_halt: 2,
                ..Default::default()
            },
        )),
        ..Default::default()
    };
    let stream_b = vec![
        flat(1_001),
        entry(3_200),
        flat(3_210),
        exit(3_400),
        flat(3_410),
        entry(4_000),
        flat(4_010),
        exit(4_200),
        flat(4_210),
        flat(10_000),
        flat(11_000),
    ];

    // Symbol A starts only at 10_000 (after its explicit 3_000 burst and B's opportunities).
    let late_streams = vec![vec![flat(10_000), flat(11_000)], stream_b.clone()];
    let legacy =
        run_portfolio_basis_replay(&manifest, &configs, late_streams.clone()).expect("legacy");
    let same = run_same_kernel_portfolio_basis_replay(&manifest, &configs, late_streams)
        .expect("same-kernel");
    assert_portfolio_parity("late_symbol_explicit_shared_burst", &legacy, &same);
    assert_eq!(same.symbols[1].report.rate_limit_blocked_entries, 1);
    assert_eq!(same.symbols[1].report.entries_filled, 1);
    assert_eq!(same.symbols[1].report.exits_filled, 1);

    // Public entry points reject empty per-symbol streams consistently across both kernels.
    let empty_streams = vec![Vec::new(), stream_b];
    let legacy_err = run_portfolio_basis_replay(&manifest, &configs, empty_streams.clone())
        .expect_err("legacy rejects empty stream");
    let same_err = run_same_kernel_portfolio_basis_replay(&manifest, &configs, empty_streams)
        .expect_err("same-kernel rejects empty stream");
    assert_eq!(legacy_err.to_string(), same_err.to_string());
}
