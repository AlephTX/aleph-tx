use super::*;
use aleph_domain::VirtualClock;

fn temp_file(name: &str, content: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "aleph-tx-shadow-ledger-test-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::write(&path, content).unwrap();
    path
}

fn read_ndjson(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn bbo_line(
    now_ms: u64,
    ref_px: (f64, f64),
    tgt_px: (f64, f64),
    tgt_recv_ms: u64,
    tgt_sz: (f64, f64),
) -> String {
    format!(
        r#"{{"kind":"track1_bbo","symbol_id":1002,"now_ms":{now_ms},"ref_bid":{},"ref_ask":{},"ref_recv_ms":{now_ms},"tgt_bid":{},"tgt_ask":{},"tgt_recv_ms":{tgt_recv_ms},"tgt_bid_sz":{},"tgt_ask_sz":{}}}"#,
        ref_px.0, ref_px.1, tgt_px.0, tgt_px.1, tgt_sz.0, tgt_sz.1
    )
}

fn passive_cfg_toml(taker_delay_ms: u64) -> String {
    format!(
        r#"
capital_usd = 10000.0
daily_loss_limit_pct = 0.02
allowlisted_symbols = ["ETH"]

[[arms]]
symbol = "ETH"
symbol_id = 1002
ref_exchange_id = 6
tgt_exchange_id = 2
clip_usd = 100.0
max_l1_depth_fraction = 0.5
taker_fee_bps = 2.0

[arms.passive_exit]
maker_delay_ms = 100
cancel_delay_ms = 300
maker_fee_bps = 0.30

[arms.strategy]
theta_bps = 4.0
tau_ms = 2000
hold_ms = 1000
taker_delay_ms = {taker_delay_ms}
warmup_ms = 1000
max_ref_age_ms = 500
max_tgt_age_ms = 350

[arms.strategy.exit_mode]
kind = "passive_touch_then_taker"
min_passive_ms = 100
"#
    )
}

#[test]
fn track01_replay_ledger_tracks_passive_maker_and_partial_fallback_ioc() {
    let flat = (99.99, 100.01);
    let leader = (100.09, 100.11);
    let above = (100.04, 100.06);
    let cfg_path = temp_file("t1_passive_ledger.toml", &passive_cfg_toml(200));
    let clock = VirtualClock::new(1_700_000_000_000);

    // Scenario A: Full passive maker exit fill.
    let mut maker_lines = Vec::new();
    for now in (10_000..11_500).step_by(100) {
        maker_lines.push(bbo_line(now, flat, flat, now, (10.0, 10.0)));
    }
    maker_lines.push(bbo_line(11_500, leader, flat, 11_500, (10.0, 10.0)));
    maker_lines.push(bbo_line(11_700, leader, flat, 11_700, (10.0, 10.0)));
    maker_lines.push(bbo_line(11_800, leader, flat, 11_800, (10.0, 10.0)));
    maker_lines.push(bbo_line(11_900, flat, flat, 11_900, (10.0, 10.0)));
    maker_lines.push(bbo_line(12_000, above, above, 12_000, (10.0, 10.0)));
    let maker_replay = temp_file("t1_passive_maker.jsonl", &maker_lines.join("\n"));
    let maker_ledger = temp_file("t1_passive_maker.ndjson", "");

    let base_out = run_replay(TrackKind::Track01, &cfg_path, &maker_replay, &clock).unwrap();
    let ledger_out = run_replay_with_ledger(
        TrackKind::Track01,
        &cfg_path,
        &maker_replay,
        &clock,
        Some(&maker_ledger),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_vec(&base_out).unwrap(),
        serde_json::to_vec(&ledger_out).unwrap()
    );
    let ShadowOutput::Track01(maker_rep) = base_out else {
        panic!("expected Track01 report");
    };
    let rows = read_ndjson(&maker_ledger);
    let slices: Vec<_> = rows.iter().filter(|r| r["event"] == "exit_slice").collect();
    assert_eq!(slices.len(), 1);
    assert_eq!(slices[0]["exit_kind"], "passive_maker");
    assert_eq!(slices[0]["closed_round_trip"], true);
    let net = slices[0]["net_slice_pnl_usd"].as_f64().unwrap();
    assert!((net - maker_rep.realized_pnl_usd).abs() < 1e-9);

    // Scenario B: Partial passive maker fill + residual passive_fallback_ioc for the same intent_id.
    let mut mixed_lines = Vec::new();
    for now in (10_000..11_500).step_by(100) {
        mixed_lines.push(bbo_line(now, flat, flat, now, (10.0, 10.0)));
    }
    mixed_lines.push(bbo_line(11_500, leader, flat, 11_500, (10.0, 10.0)));
    mixed_lines.push(bbo_line(11_700, leader, flat, 11_700, (10.0, 10.0)));
    mixed_lines.push(bbo_line(11_800, leader, flat, 11_800, (10.0, 10.0)));
    mixed_lines.push(bbo_line(11_900, flat, flat, 11_900, (10.0, 10.0)));
    mixed_lines.push(bbo_line(12_700, flat, flat, 11_900, (10.0, 10.0)));
    mixed_lines.push(bbo_line(12_750, above, above, 12_750, (0.4, 10.0)));
    mixed_lines.push(bbo_line(13_000, above, above, 12_760, (10.0, 10.0)));
    mixed_lines.push(bbo_line(13_200, above, above, 13_200, (10.0, 10.0)));
    let mixed_replay = temp_file("t1_passive_mixed.jsonl", &mixed_lines.join("\n"));
    let mixed_ledger = temp_file("t1_passive_mixed.ndjson", "");

    let ShadowOutput::Track01(mixed_rep) = run_replay_with_ledger(
        TrackKind::Track01,
        &cfg_path,
        &mixed_replay,
        &clock,
        Some(&mixed_ledger),
    )
    .unwrap() else {
        panic!("expected Track01 report");
    };
    let rows = read_ndjson(&mixed_ledger);
    let signal = rows.iter().find(|r| r["event"] == "entry_signal").unwrap();
    let slices: Vec<_> = rows.iter().filter(|r| r["event"] == "exit_slice").collect();
    assert_eq!(slices.len(), 2);
    assert_eq!(slices[0]["intent_id"], signal["intent_id"]);
    assert_eq!(slices[1]["intent_id"], signal["intent_id"]);
    assert_eq!(
        slices[0]["signal_tape_event_index"],
        signal["tape_event_index"]
    );
    assert_eq!(
        slices[1]["signal_tape_event_index"],
        signal["tape_event_index"]
    );
    assert_eq!(slices[0]["exit_kind"], "passive_maker");
    assert_eq!(slices[0]["closed_round_trip"], false);
    assert_eq!(slices[1]["exit_kind"], "passive_fallback_ioc");
    assert_eq!(slices[1]["closed_round_trip"], true);
    let net_sum: f64 = slices
        .iter()
        .map(|s| s["net_slice_pnl_usd"].as_f64().unwrap())
        .sum();
    assert!((net_sum - mixed_rep.realized_pnl_usd).abs() < 1e-9);

    for path in [
        cfg_path,
        maker_replay,
        maker_ledger,
        mixed_replay,
        mixed_ledger,
    ] {
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn track01_replay_ledger_records_delayed_entry_skip_and_same_ms_indices() {
    let flat = (99.99, 100.01);
    let leader = (100.09, 100.11);
    let cfg_path = temp_file("t1_skip_ledger.toml", &passive_cfg_toml(200));

    let mut lines = Vec::new();
    for now in (10_000..11_500).step_by(100) {
        lines.push(bbo_line(now, flat, flat, now, (10.0, 10.0)));
    }
    // Two signals at identical `now_ms = 11_500`: first lacks L1 depth, second is admitted.
    lines.push(bbo_line(11_500, leader, flat, 11_500, (10.0, 0.0)));
    lines.push(bbo_line(11_500, leader, flat, 11_500, (10.0, 10.0)));
    // On arrival at `11_700`, target quote goes stale so delayed entry is skipped.
    lines.push(bbo_line(11_700, leader, flat, 11_000, (10.0, 10.0)));

    let replay_path = temp_file("t1_skip.jsonl", &lines.join("\n"));
    let ledger_path = temp_file("t1_skip.ndjson", "");
    let clock = VirtualClock::new(1_700_000_000_000);
    let ShadowOutput::Track01(rep) = run_replay_with_ledger(
        TrackKind::Track01,
        &cfg_path,
        &replay_path,
        &clock,
        Some(&ledger_path),
    )
    .unwrap() else {
        panic!("expected Track01 report");
    };
    assert_eq!(rep.skips, 2);

    let rows = read_ndjson(&ledger_path);
    let signals: Vec<_> = rows
        .iter()
        .filter(|r| r["event"] == "entry_signal")
        .collect();
    let skipped: Vec<_> = rows
        .iter()
        .filter(|r| r["event"] == "entry_skipped")
        .collect();
    assert_eq!(signals.len(), 2);
    assert_eq!(signals[0]["now_ms"], 11_500);
    assert_eq!(signals[1]["now_ms"], 11_500);
    assert_ne!(
        signals[0]["tape_event_index"],
        signals[1]["tape_event_index"]
    );
    assert_eq!(signals[0]["admitted"], false);
    assert_eq!(signals[0]["reason"], "insufficient_l1_depth");
    assert_eq!(signals[1]["admitted"], true);
    assert_eq!(skipped.len(), 1);
    assert_eq!(skipped[0]["intent_id"], signals[1]["intent_id"]);
    assert_eq!(
        skipped[0]["signal_tape_event_index"],
        signals[1]["tape_event_index"]
    );
    assert_eq!(skipped[0]["reason"], "stale_target_on_arrival");

    for path in [cfg_path, replay_path, ledger_path] {
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn track01_replay_ledger_closes_realized_and_unrealized_pnl_with_open_residual() {
    let flat = (99.99, 100.01);
    let leader = (100.09, 100.11);
    let cfg_path = temp_file("t1_residual_ledger.toml", &passive_cfg_toml(0));

    let mut lines = Vec::new();
    for now in (10_000..11_500).step_by(100) {
        lines.push(bbo_line(now, flat, flat, now, (10.0, 10.0)));
    }
    // Immediate zero-delay entry at 11_500, followed by price move up to (100.04, 100.06) without exiting.
    lines.push(bbo_line(11_500, leader, flat, 11_500, (10.0, 10.0)));
    lines.push(bbo_line(
        11_600,
        (100.04, 100.06),
        (100.04, 100.06),
        11_600,
        (10.0, 10.0),
    ));

    let replay_path = temp_file("t1_residual.jsonl", &lines.join("\n"));
    let ledger_path = temp_file("t1_residual.ndjson", "");
    let clock = VirtualClock::new(1_700_000_000_000);
    let ShadowOutput::Track01(rep) = run_replay_with_ledger(
        TrackKind::Track01,
        &cfg_path,
        &replay_path,
        &clock,
        Some(&ledger_path),
    )
    .unwrap() else {
        panic!("expected Track01 report");
    };
    assert!(rep.open_notional_usd > 0.0);

    let rows = read_ndjson(&ledger_path);
    let residuals: Vec<_> = rows
        .iter()
        .filter(|r| r["event"] == "terminal_residual")
        .collect();
    assert_eq!(residuals.len(), 1);
    let unamortized_fee = residuals[0]["unamortized_entry_fee_usd"].as_f64().unwrap();
    let open_mtm = residuals[0]["open_mtm_usd"].as_f64().unwrap();
    let slice_net: f64 = rows
        .iter()
        .filter(|r| r["event"] == "exit_slice")
        .map(|r| r["net_slice_pnl_usd"].as_f64().unwrap())
        .sum();
    assert!(((slice_net - unamortized_fee) - rep.realized_pnl_usd).abs() < 1e-9);
    assert!((open_mtm - rep.unrealized_pnl_usd).abs() < 1e-9);

    for path in [cfg_path, replay_path, ledger_path] {
        fs::remove_file(path).unwrap();
    }
}
