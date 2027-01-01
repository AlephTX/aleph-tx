use super::*;
use aleph_domain::VirtualClock;

fn temp_file(name: &str, content: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "aleph-tx-shadow-test-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn cli_parser_validates_tracks_and_modes() {
    let args: Vec<String> = [
        "--track",
        "1",
        "--config",
        "examples/track01_lead_lag_shadow.toml",
        "--check",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(
        parse_args(&args).unwrap(),
        CliArgs {
            track: TrackKind::Track01,
            config: PathBuf::from("examples/track01_lead_lag_shadow.toml"),
            mode: RunMode::Check,
        }
    );

    let bad_args: Vec<String> = ["--track", "2", "--config", "a.toml"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(parse_args(&bad_args).is_err());

    let dup_modes: Vec<String> = [
        "--track", "1", "--config", "a.toml", "--check", "--replay", "b.jsonl",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert!(parse_args(&dup_modes).is_err());
}

#[test]
fn check_and_replay_work_for_track01() {
    let cfg_toml = r#"
capital_usd = 10000.0
daily_loss_limit_pct = 0.02
allowlisted_symbols = ["ETH"]

[[arms]]
symbol = "ETH"
symbol_id = 1002
ref_exchange_id = 6
tgt_exchange_id = 2
clip_usd = 500.0
max_l1_depth_fraction = 0.5
taker_fee_bps = 0.0

[arms.strategy]
theta_bps = 4.0
tau_ms = 2000
hold_ms = 1000
taker_delay_ms = 200
warmup_ms = 1000
"#;
    let cfg_path = temp_file("t1.toml", cfg_toml);
    let check = run_check(TrackKind::Track01, &cfg_path).unwrap();
    assert_eq!(check["status"], "Configuration OK");
    assert_eq!(check["arms"], 1);

    let mut lines = Vec::new();
    let mut t = 10_000_u64;
    for _ in 0..15 {
        lines.push(format!(
            r#"{{"kind":"track1_bbo","symbol_id":1002,"now_ms":{t},"ref_bid":99.99,"ref_ask":100.01,"ref_recv_ms":{t},"tgt_bid":99.99,"tgt_ask":100.01,"tgt_recv_ms":{t},"tgt_bid_sz":10.0,"tgt_ask_sz":10.0}}"#
        ));
        t += 100;
    }
    lines.push(format!(
        r#"{{"kind":"bbo_pair","symbol_id":1002,"now_ms":{t},"ref_bid":100.09,"ref_ask":100.11,"ref_recv_ms":{t},"tgt_bid":99.99,"tgt_ask":100.01,"tgt_recv_ms":{t},"tgt_bid_sz":10.0,"tgt_ask_sz":10.0}}"#
    ));
    let entry_arrive_t = t + 200;
    lines.push(format!(
        r#"{{"kind":"track1_bbo","symbol_id":1002,"now_ms":{entry_arrive_t},"ref_bid":100.09,"ref_ask":100.11,"ref_recv_ms":{entry_arrive_t},"tgt_bid":99.99,"tgt_ask":100.01,"tgt_recv_ms":{entry_arrive_t},"tgt_bid_sz":10.0,"tgt_ask_sz":10.0}}"#
    ));
    let exit_t = entry_arrive_t + 1_000;
    lines.push(format!(
        r#"{{"kind":"track1_bbo","symbol_id":1002,"now_ms":{exit_t},"ref_bid":100.09,"ref_ask":100.11,"ref_recv_ms":{exit_t},"tgt_bid":100.09,"tgt_ask":100.11,"tgt_recv_ms":{exit_t},"tgt_bid_sz":10.0,"tgt_ask_sz":10.0}}"#
    ));
    let exit_arrive_t = exit_t + 200;
    lines.push(format!(
        r#"{{"kind":"track1_bbo","symbol_id":1002,"now_ms":{exit_arrive_t},"ref_bid":100.09,"ref_ask":100.11,"ref_recv_ms":{exit_arrive_t},"tgt_bid":100.09,"tgt_ask":100.11,"tgt_recv_ms":{exit_arrive_t},"tgt_bid_sz":10.0,"tgt_ask_sz":10.0}}"#
    ));
    let replay_path = temp_file("t1.jsonl", &lines.join("\n"));

    let clock = VirtualClock::new(1_700_000_000_000);
    let ShadowOutput::Track01(rep) =
        run_replay(TrackKind::Track01, &cfg_path, &replay_path, &clock).unwrap()
    else {
        panic!("expected Track01 report");
    };
    assert_eq!(rep.trades, 1);
    assert_eq!(rep.wins, 1);
    assert!(rep.realized_pnl_usd > 0.0);

    // Enabling `--ledger-out` must keep the summary JSON byte-identical while emitting
    // exact additive per-intent attribution rows, including distinct `tape_event_index`
    // even when consecutive events share the same `now_ms`.
    let ledger_path = temp_file("t1_ledger.ndjson", "");
    let rep_with_ledger = run_replay_with_ledger(
        TrackKind::Track01,
        &cfg_path,
        &replay_path,
        &clock,
        Some(&ledger_path),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_vec(&ShadowOutput::Track01(rep.clone())).unwrap(),
        serde_json::to_vec(&rep_with_ledger).unwrap(),
    );
    let ledger_rows: Vec<serde_json::Value> = fs::read_to_string(&ledger_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let signals: Vec<_> = ledger_rows
        .iter()
        .filter(|r| r["event"] == "entry_signal" && r["admitted"] == true)
        .collect();
    let fills: Vec<_> = ledger_rows
        .iter()
        .filter(|r| r["event"] == "entry_fill")
        .collect();
    let slices: Vec<_> = ledger_rows
        .iter()
        .filter(|r| r["event"] == "exit_slice")
        .collect();
    assert_eq!((signals.len(), fills.len(), slices.len()), (1, 1, 1));
    assert_eq!(slices[0]["intent_id"], signals[0]["intent_id"]);
    assert_eq!(slices[0]["exit_kind"], "ioc");
    let net_sum: f64 = slices
        .iter()
        .map(|s| s["net_slice_pnl_usd"].as_f64().unwrap())
        .sum();
    assert!((net_sum - rep.realized_pnl_usd).abs() < 1e-9);
    let s0 = &slices[0];
    let decomp = s0["mid_move_usd"].as_f64().unwrap()
        - s0["entry_spread_cost_usd"].as_f64().unwrap()
        - s0["exit_spread_cost_usd"].as_f64().unwrap()
        - s0["entry_fee_share_usd"].as_f64().unwrap()
        - s0["exit_fee_usd"].as_f64().unwrap();
    assert!((decomp - s0["net_slice_pnl_usd"].as_f64().unwrap()).abs() < 1e-9);

    // Reject invalid `--ledger-out` flag combinations cleanly.
    for bad_args in [
        vec![
            "--track",
            "2",
            "--config",
            "c.toml",
            "--replay",
            "r.jsonl",
            "--ledger-out",
            "l.ndjson",
        ],
        vec![
            "--track",
            "1",
            "--config",
            "c.toml",
            "--check",
            "--ledger-out",
            "l.ndjson",
        ],
        vec![
            "--track",
            "1",
            "--config",
            "c.toml",
            "--shm-path",
            "/shm",
            "--duration-secs",
            "10",
            "--ledger-out",
            "l.ndjson",
        ],
    ] {
        let owned: Vec<String> = bad_args.into_iter().map(str::to_owned).collect();
        assert!(parse_args(&owned).is_err(), "expected error for {owned:?}");
    }

    fs::remove_file(ledger_path).unwrap();
    fs::remove_file(cfg_path).unwrap();
    fs::remove_file(replay_path).unwrap();
}

#[test]
fn check_and_replay_work_for_track02() {
    let cfg_toml = r#"
capital_usd = 20000.0
daily_loss_limit_pct = 0.02

[[pairs]]
label = "lighter>arcus ETH"
symbol_id = 1002
maker_exchange_id = 2
hedge_exchange_id = 7
ref_exchange_id = 6
clip_usd = 500.0
expected_gross_edge_bps = 6.0
min_net_edge_bps = 0.5
max_hedge_stale_ms = 5000
require_fail_closed_shield = true

[pairs.economics]
maker_fee_bps = 0.0
hedge_taker_fee_bps = 2.30
cross_stablecoin_drag_bps = 0.0
expected_hedge_slip_bps = 1.42
cross_stablecoin = false
same_risk_domain = false

[pairs.strategy]
e0_bps = 6.0
skew_bps_per_clip = 0.5
q_max_clips = 4.0
tau_ms = 60000
warmup_ms = 1000
tick_size = 0.01

[pairs.strategy.ref_shield]
enabled = true
adverse_move_bps = 2.5
lookback_ms = 200
allow_reduce_only_through_shield = false
fail_closed_when_unready = true
"#;
    let cfg_path = temp_file("t2.toml", cfg_toml);
    let check = run_check(TrackKind::Track02, &cfg_path).unwrap();
    assert_eq!(check["status"], "Configuration OK");
    assert_eq!(check["pairs"], 1);

    let mut lines = Vec::new();
    let mut t = 10_000_u64;
    for _ in 0..15 {
        lines.push(format!(
            r#"{{"kind":"track2_pair","symbol_id":1002,"now_ms":{t},"maker_bid":99.99,"maker_ask":100.01,"maker_recv_ms":{t},"hedge_bid":99.99,"hedge_ask":100.01,"hedge_recv_ms":{t}}}"#
        ));
        t += 100;
    }
    lines.push(format!(
        r#"{{"kind":"track2_ref","symbol_id":1002,"now_ms":{t},"ref_mid":100.0}}"#
    ));
    t += 50;
    lines.push(format!(
        r#"{{"kind":"track2_ref","symbol_id":1002,"now_ms":{t},"ref_mid":100.0}}"#
    ));
    t += 50;
    lines.push(format!(
        r#"{{"kind":"track2_pair","symbol_id":1002,"now_ms":{t},"maker_bid":99.99,"maker_ask":100.01,"maker_recv_ms":{t},"hedge_bid":99.99,"hedge_ask":100.01,"hedge_recv_ms":{t}}}"#
    ));
    lines.push(format!(
        r#"{{"kind":"track2_print","symbol_id":1002,"now_ms":{t},"trade_px":99.90,"trade_sz":10.0,"is_buy_aggressor":false,"hedge_bid":99.99,"hedge_ask":100.01,"hedge_recv_ms":{t}}}"#
    ));
    let replay_path = temp_file("t2.jsonl", &lines.join("\n"));

    let ShadowOutput::Track02(rep) =
        run_replay(TrackKind::Track02, &cfg_path, &replay_path, &SystemClock).unwrap()
    else {
        panic!("expected Track02 report");
    };
    assert_eq!(rep.fills, 1);
    assert_eq!(rep.fill_evidence_mode, "public_trade_prints");
    assert_eq!(rep.fill_evidence_note, "trade_print_strict_trade_through");
    assert_eq!(rep.hedge_slip_mode, "expected_adverse_bps_applied");
    assert!(rep.total_fees_usd > 0.0);
    assert!(rep.total_modeled_hedge_slip_usd > 0.0);
    assert_eq!(rep.unhedged_maker_notional_usd, 0.0);
    assert!(rep.pairs[0].net_unhedged_base_qty.abs() < 1e-12);
    assert!(!rep.halted);

    let serialized = serde_json::to_value(&rep).unwrap();
    assert_eq!(serialized["fill_evidence_mode"], "public_trade_prints");
    assert_eq!(
        serialized["hedge_slip_mode"],
        "expected_adverse_bps_applied"
    );
    assert!(serialized["total_modeled_hedge_slip_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(
        serialized["unhedged_maker_notional_usd"].as_f64().unwrap(),
        0.0
    );
    assert!(serialized["pairs"][0]["net_unhedged_base_qty"].is_number());
    assert!(serialized["max_gap_ms"].is_u64());
    assert_eq!(serialized["stale_book_drops"], 0);
    assert_eq!(serialized["clock_regression_drops"], 0);
    assert_eq!(serialized["crossed_book_drops"], 0);
    assert_eq!(serialized["venue_feed_health"].as_array().unwrap().len(), 3);

    fs::remove_file(cfg_path).unwrap();
    fs::remove_file(replay_path).unwrap();
}

#[test]
fn decode_shm_slot_distinguishes_empty_invalid_crossed_and_valid() {
    let mut slots = [(0_u8, ShmBboMessage::default()); NUM_EXCHANGES];
    for (idx, item) in slots.iter_mut().enumerate() {
        item.0 = idx as u8;
    }
    assert_eq!(decode_shm_slot(&slots, 2, 1002), ShmSlotDecode::Empty);

    slots[2].1 = ShmBboMessage {
        seqlock: 2,
        msg_type: 1,
        exchange_id: 2,
        symbol_id: 1002,
        timestamp_ns: 1_794_712_726_000_000_000,
        bid_price: 100.05,
        bid_size: 5.0,
        ask_price: 100.00,
        ask_size: 5.0,
        ..ShmBboMessage::default()
    };
    assert_eq!(
        decode_shm_slot(&slots, 2, 1002),
        ShmSlotDecode::InvalidOrCrossed
    );

    slots[2].1.bid_price = f64::NAN;
    slots[2].1.ask_price = 100.10;
    assert_eq!(
        decode_shm_slot(&slots, 2, 1002),
        ShmSlotDecode::InvalidOrCrossed
    );

    slots[2].1.bid_price = 100.00;
    slots[2].1.ask_price = 100.02;
    assert_eq!(
        decode_shm_slot(&slots, 2, 1002),
        ShmSlotDecode::Valid(ShmSlotData {
            bid: 100.00,
            ask: 100.02,
            bid_sz: 5.0,
            ask_sz: 5.0,
            recv_ms: 1_794_712_726_000,
            feeder_receipt_ms: None,
        })
    );
}

#[test]
fn cli_parser_accepts_track3_and_rejects_invalid_track() {
    let args: Vec<String> = [
        "--track",
        "3",
        "--config",
        "examples/track03_queue_priority_mm_shadow.toml",
        "--check",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(
        parse_args(&args).unwrap(),
        CliArgs {
            track: TrackKind::Track03,
            config: PathBuf::from("examples/track03_queue_priority_mm_shadow.toml"),
            mode: RunMode::Check,
        }
    );

    let bad_track: Vec<String> = ["--track", "4", "--config", "a.toml", "--check"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(parse_args(&bad_track).is_err());
}

#[test]
fn check_and_replay_work_for_track03() {
    let cfg_toml = r#"
capital_usd = 10000.0
daily_loss_limit_pct = 0.02
allowlisted_symbols = ["AAPL"]

[[arms]]
symbol = "AAPL"
symbol_id = 1006
target_exchange_id = 2
ref_exchange_ids = [7]
maker_fee_bps = 0.0
taker_fee_bps = 0.0
rebate_bps = 0.0
queue_ahead_fraction = 0.5
allowed_utc_sessions = ["overnight_asia", "us_extended", "weekend"]
account_fee_status = "public_tier0_unverified"
ioc_exit_delay_ms = 140

[arms.strategy]
tick_size = 0.01
lot_size = 0.01
min_notional_usd = 10.0
maker_fee_bps = 0.0
quote_notional_usd = 200.0
max_position_notional_usd = 400.0
ladder_levels = 1
min_penny_spread_ticks = 99
min_entry_edge_bps = 0.10
lead_cancel_threshold_bps = 1.50
basis_ewma_tau_ms = 120000.0
inventory_skew_bps_per_full_limit = 2.0
max_queue_keep_ticks = 3
sweep_print_pull_ratio = 0.75
sweep_cooldown_ms = 1200
submit_rtt_ms = 0.0
as_inventory_skew_gamma = 2.0
vol_spread_mult = 0.5
directional_markout_skew_mult = 1.0
quiet_regime_min_spread_to_vol = 0.80
quiet_regime_max_entry_vol_bps = 1.2
max_book_age_ms = 5000
max_session_loss_usd = 20.0
max_inventory_hold_ms = 15000
require_fresh_reference = false

[arms.strategy.hedge_mode]
mode = "passive_inventory_cycle"
"#;
    let cfg_path = temp_file("t3.toml", cfg_toml);
    let check = run_check(TrackKind::Track03, &cfg_path).unwrap();
    assert_eq!(check["status"], "Configuration OK");
    assert_eq!(check["track"], "03_incentive_turnover");
    assert_eq!(check["arms"], 1);

    let t0 = 1_795_564_800_000_u64;
    let t1 = t0 + 1_200;
    let t_rth = t0 + 14 * 3_600_000;
    let lines = [
        format!(
            r#"{{"kind":"track3_ref","symbol_id":1006,"exchange_id":7,"now_ms":{t0},"bid":99.99,"ask":100.01}}"#
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t0},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t0},"bids":[[99.98,10.0],[99.97,15.0]],"asks":[[100.02,10.0],[100.03,15.0]]}}"#
        ),
        format!(
            r#"{{"kind":"track3_print","symbol_id":1006,"now_ms":{},"price":99.97,"size":5.0,"is_buy_aggressor":false}}"#,
            t0 + 100
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t1},"bid":100.02,"ask":100.06,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t1}}}"#
        ),
        format!(
            r#"{{"kind":"track3_print","symbol_id":1006,"now_ms":{},"price":100.07,"size":5.0,"is_buy_aggressor":true}}"#,
            t1 + 50
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t_rth},"bid":100.02,"ask":100.06,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t_rth}}}"#
        ),
    ];
    let replay_path = temp_file("t3.jsonl", &lines.join("\n"));

    let ShadowOutput::Track03(rep) =
        run_replay(TrackKind::Track03, &cfg_path, &replay_path, &SystemClock).unwrap()
    else {
        panic!("expected Track03 report");
    };
    assert_eq!(rep.track, "03_incentive_turnover");
    assert_eq!(rep.fill_evidence_mode, "public_trade_prints");
    assert_eq!(rep.maker_fills, 2);
    assert_eq!(rep.cycles, 1);
    assert_eq!(rep.fees_usd, 0.0);
    assert_eq!(rep.session_gated_ticks, 1);
    assert!(rep.realized_pnl_usd > 0.0);
    assert!(rep.double_sided_usd_per_m < 0.0);
    assert!(rep.markout_1s_bps.unwrap() > 0.0);
    assert_eq!(rep.stale_book_drops, 0);
    assert_eq!(rep.venue_feed_health.len(), 2);

    let serialized = serde_json::to_value(&rep).unwrap();
    assert!(serialized["spread_capture_bps"].is_number());
    assert!(serialized["holding_drift_bps"].is_number());
    assert!(serialized["passive_exit_pnl_bps"].is_number());
    assert!(serialized["taker_exit_slippage_bps"].is_number());
    assert!(serialized["double_sided_usd_per_m"].is_number());
    assert_eq!(
        serialized["arms"][0]["account_fee_status"],
        "public_tier0_unverified"
    );
    assert_eq!(serialized["defense_state_transitions"], 0);
    assert_eq!(serialized["defense_blocked_entries"], 0);
    assert_eq!(serialized["stale_exit_blocks"], 0);
    assert_eq!(serialized["arms"][0]["stale_exit_blocks"], 0);

    fs::remove_file(cfg_path).unwrap();
    fs::remove_file(replay_path).unwrap();
}

#[test]
fn replay_track03_p0_declared_end_drain_and_stale_requeue() {
    let t0 = 1_795_564_800_000_u64;
    let end_ms = t0 + 10_000;
    let cfg_toml = format!(
        r#"
capital_usd = 10000.0
daily_loss_limit_pct = 0.02
allowlisted_symbols = ["AAPL"]
declared_end_ms = {end_ms}
terminal_drain_ms = 1000

[[arms]]
symbol = "AAPL"
symbol_id = 1006
target_exchange_id = 8
ref_exchange_ids = [7]
maker_fee_bps = 0.0
taker_fee_bps = 0.0
rebate_bps = 0.0
queue_ahead_fraction = 0.5
allowed_utc_sessions = ["overnight_asia", "us_extended", "weekend"]
account_fee_status = "verified_account_tier"
ioc_exit_delay_ms = 330
max_l1_depth_fraction = 1.0

[arms.strategy]
tick_size = 0.01
lot_size = 0.01
min_notional_usd = 10.0
maker_fee_bps = 0.0
quote_notional_usd = 200.0
max_position_notional_usd = 400.0
ladder_levels = 1
min_penny_spread_ticks = 99
min_entry_edge_bps = 0.10
lead_cancel_threshold_bps = 1.50
basis_ewma_tau_ms = 120000.0
inventory_skew_bps_per_full_limit = 2.0
max_queue_keep_ticks = 3
sweep_print_pull_ratio = 0.75
sweep_cooldown_ms = 1200
submit_rtt_ms = 0.0
as_inventory_skew_gamma = 0.0
vol_spread_mult = 0.0
directional_markout_skew_mult = 0.0
quiet_regime_min_spread_to_vol = 0.0
max_book_age_ms = 5000
max_session_loss_usd = 20.0
max_inventory_hold_ms = 4000
require_fresh_reference = false

[arms.strategy.hedge_mode]
mode = "passive_inventory_cycle"
"#
    );
    let cfg_path = temp_file("t3_p0.toml", &cfg_toml);
    let check = run_check(TrackKind::Track03, &cfg_path).unwrap();
    assert_eq!(check["declared_end_ms"], end_ms);
    assert_eq!(check["terminal_drain_ms"], 1000);

    let lines = [
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t0},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t0}}}"#
        ),
        format!(
            r#"{{"kind":"track3_print","symbol_id":1006,"now_ms":{},"price":99.97,"size":5.0,"is_buy_aggressor":false}}"#,
            t0 + 100
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 4_000,
            t0 + 4_000
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 4_200,
            t0 + 4_200
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 9_400,
            t0 + 9_400
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 9_750,
            t0 + 9_750
        ),
        format!(
            r#"{{"kind":"track3_ref","symbol_id":1006,"exchange_id":7,"now_ms":{},"bid":105.0,"ask":105.04}}"#,
            end_ms + 500
        ),
    ];
    let replay_path = temp_file("t3_p0.jsonl", &lines.join("\n"));
    let ShadowOutput::Track03(rep) =
        run_replay(TrackKind::Track03, &cfg_path, &replay_path, &SystemClock).unwrap()
    else {
        panic!("expected Track03 report");
    };
    assert_eq!(rep.stale_exit_blocks, 1);
    assert_eq!(rep.taker_exits, 1);
    assert!(rep.terminal_residual_notional_usd.abs() < 1e-9);
    assert_eq!(rep.arms[0].total_book_ticks, 5);

    fs::remove_file(cfg_path).unwrap();
    fs::remove_file(replay_path).unwrap();
}

#[test]
fn all_four_example_shadow_configs_pass_check() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let t1 = run_check(
        TrackKind::Track01,
        &manifest_dir.join("examples/track01_lead_lag_shadow.toml"),
    )
    .unwrap();
    assert_eq!(t1["status"], "Configuration OK");
    assert_eq!(t1["defense_enabled"], true);

    let t2 = run_check(
        TrackKind::Track02,
        &manifest_dir.join("examples/track02_shielded_maker_hedge_shadow.toml"),
    )
    .unwrap();
    assert_eq!(t2["status"], "Configuration OK");
    assert_eq!(t2["defense_enabled"], true);

    let t3_legacy = run_check(
        TrackKind::Track03,
        &manifest_dir.join("examples/track03_queue_priority_mm_shadow.toml"),
    )
    .unwrap();
    assert_eq!(t3_legacy["status"], "Configuration OK");
    assert_eq!(t3_legacy["defense_enabled"], false);

    let t3_rh = run_check(
        TrackKind::Track03,
        &manifest_dir.join("examples/track03_lighter_rh_standard_shadow.toml"),
    )
    .unwrap();
    assert_eq!(t3_rh["status"], "Configuration OK");
    assert_eq!(t3_rh["defense_enabled"], true);

    let t3_core4 = run_check(
        TrackKind::Track03,
        &manifest_dir.join("examples/track03_core4_patient_shadow.toml"),
    )
    .unwrap();
    assert_eq!(t3_core4["status"], "Configuration OK");
    assert_eq!(t3_core4["defense_enabled"], true);
}

#[test]
fn check_track03_rejects_zero_ioc_exit_delay_ms() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let valid_toml =
        fs::read_to_string(manifest_dir.join("examples/track03_lighter_rh_standard_shadow.toml"))
            .unwrap();
    let zero_delay_toml = valid_toml.replace("ioc_exit_delay_ms = 330", "ioc_exit_delay_ms = 0");
    assert_ne!(valid_toml, zero_delay_toml);
    let cfg_path = temp_file("t3_zero_ioc_delay.toml", &zero_delay_toml);
    let err = run_check(TrackKind::Track03, &cfg_path).unwrap_err();
    assert!(
        err.to_string().contains("ioc_exit_delay_ms = 0"),
        "unexpected error: {err}"
    );
    fs::remove_file(cfg_path).unwrap();
}

#[test]
fn shadow_replay_mcum_trials_json_unset_and_set() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cfg = manifest_dir.join("examples/track03_lighter_rh_standard_shadow.toml");
    let t0 = 1_700_000_000_000_u64;
    let lines = [
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t0},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t0}}}"#
        ),
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{},"bid":99.98,"ask":100.02,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 200,
            t0 + 200
        ),
    ];
    let replay_path = temp_file("shadow_mcum.jsonl", &lines.join("\n"));
    let report = run_replay(TrackKind::Track03, &cfg, &replay_path, &SystemClock).unwrap();

    let unset = super::format_replay_report_json(&report, None).unwrap();
    assert!(
        unset.get("m_cum_trials_applied").is_none(),
        "unset ALEPH_MCUM_TRIALS must omit m_cum_trials_applied: {unset}"
    );
    assert_eq!(unset, serde_json::to_value(&report).unwrap());

    let with_17 = super::format_replay_report_json(&report, Some(17)).unwrap();
    assert_eq!(with_17["m_cum_trials_applied"], serde_json::json!(17));

    fs::remove_file(replay_path).unwrap();
}

#[test]
fn track03_replay_routes_reference_trade_prints_to_lead_sweep_tracker() {
    let cfg_toml = r#"
capital_usd = 10000.0
daily_loss_limit_pct = 0.05
allowlisted_symbols = ["AAPL"]

[[arms]]
symbol = "AAPL"
symbol_id = 1006
target_exchange_id = 2
ref_exchange_ids = [7]
maker_fee_bps = 0.0
taker_fee_bps = 0.0
rebate_bps = 0.0
queue_ahead_fraction = 0.0
allowed_utc_sessions = ["overnight_asia", "us_extended", "weekend", "us_rth"]
account_fee_status = "public_tier0_unverified"
ioc_exit_delay_ms = 50
cancel_delay_ms = 0
max_l1_depth_fraction = 0.5

[arms.lead_cancel_shield]
adverse_move_bps = 1.5
min_ref_mid = 1.0
require_lead_book_collapse = true
require_sweep_surge = true
sweep_burst_window_ms = 500
min_sweep_burst_notional_usd = 500.0
min_sweep_burst_prints = 1

[arms.strategy]
tick_size = 0.01
lot_size = 0.01
min_notional_usd = 10.0
maker_fee_bps = 0.0
quote_notional_usd = 200.0
max_position_notional_usd = 400.0
ladder_levels = 1
min_penny_spread_ticks = 99
min_entry_edge_bps = 0.10
lead_cancel_threshold_bps = 50.0
basis_ewma_tau_ms = 120000.0
inventory_skew_bps_per_full_limit = 2.0
max_queue_keep_ticks = 3
sweep_print_pull_ratio = 0.75
sweep_cooldown_ms = 1200
submit_rtt_ms = 0.0
as_inventory_skew_gamma = 0.0
vol_spread_mult = 0.0
directional_markout_skew_mult = 0.0
quiet_regime_min_spread_to_vol = 0.0
max_book_age_ms = 5000
max_session_loss_usd = 50.0
max_inventory_hold_ms = 15000
require_fresh_reference = false

[arms.strategy.hedge_mode]
mode = "passive_inventory_cycle"
"#;
    let cfg_path = temp_file("t3_ref_print.toml", cfg_toml);
    let t0 = 1_795_564_800_000_u64;
    let lines = [
        format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t0},"bid":99.95,"ask":100.05,"bid_sz":50.0,"ask_sz":50.0,"recv_ms":{t0}}}"#
        ),
        format!(
            r#"{{"kind":"track3_ref","symbol_id":1006,"exchange_id":7,"now_ms":{t0},"bid":99.99,"ask":100.04,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{t0}}}"#
        ),
        format!(
            r#"{{"kind":"track3_print","symbol_id":1006,"exchange_id":7,"now_ms":{},"price":99.99,"size":10.0,"is_buy_aggressor":false,"recv_ms":{}}}"#,
            t0 + 10,
            t0 + 10
        ),
        // Ask-only tightening keeps bid L1 intact, so only routed lead_sweep_tracker triggers cancel.
        format!(
            r#"{{"kind":"track3_ref","symbol_id":1006,"exchange_id":7,"now_ms":{},"bid":99.99,"ask":99.995,"bid_sz":10.0,"ask_sz":10.0,"recv_ms":{}}}"#,
            t0 + 20,
            t0 + 20
        ),
    ];
    let replay_path = temp_file("t3_ref_print.jsonl", &lines.join("\n"));
    let ShadowOutput::Track03(rep) =
        run_replay(TrackKind::Track03, &cfg_path, &replay_path, &SystemClock).unwrap()
    else {
        panic!("expected Track03 report");
    };
    assert_eq!(rep.fills, 0, "ref trade print must not hit target fills");
    assert!(
        rep.lead_shield_cancels >= 1,
        "routed Track3Print(exchange_id=7) must trigger lead_sweep_tracker cancel: {rep:?}"
    );
    fs::remove_file(cfg_path).unwrap();
    fs::remove_file(replay_path).unwrap();
}
