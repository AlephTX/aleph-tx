use super::super::build_rh_budget;
use super::super::cli::{Command, parse_command, read_tape, run_shadow, run_shadow_loop};
use super::super::live::run_canary_live_with_api;
use super::super::preflight::{
    load_config, run_check, validate_env_l1_isolation, validate_l1_address_isolation,
};
use super::fake_api::HttpFakeVenueApi;
use super::{base_live_test_cfg, default_loop_opts, temp_file, test_dir, write_test_shm_file};
use crate::execution::ExecutionJournal;
use crate::order_budget::OrderIntentClass;
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, LIGHTER_RH_JOURNAL_VENUE, OrderSide, TurnoverIntentOpenInput,
    TurnoverReplayEvent, run_deterministic_replay, turnover_intent_open_record,
    turnover_session_start_record,
};
use crate::strategy::tail_risk::{
    AdlRiskLevel, StablecoinPegSample, TailRiskAction, VenueMarginSnapshot,
};
use crate::venues::{
    CapabilityAssetScope, CrossStablecoinHedgePolicy, audited_execution_capabilities,
    select_execution_topology_with_policy,
};
use aleph_domain::{Clock, SystemClock};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn example_canary_toml_passes_check_and_refuses_live_without_gates() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cfg_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
    let check = run_check(&cfg_path).unwrap();
    assert_eq!(check["status"], "Configuration OK");
    assert_eq!(check["dry_run"], true);
    assert_eq!(check["live_enabled"], false);
    assert_eq!(check["hedge_delay_ms"], 330);

    let cfg = load_config(&cfg_path).unwrap();
    assert!(cfg.validate_live_canary(true).is_err());
}

#[test]
fn check_rejects_zero_hedge_delay_and_unknown_fields() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw =
        fs::read_to_string(manifest_dir.join("examples/arcus_rh_turnover_canary.toml")).unwrap();
    let zero_delay = raw.replace("hedge_delay_ms = 330", "hedge_delay_ms = 0");
    assert_ne!(raw, zero_delay);
    let path = temp_file("zero_delay.toml", &zero_delay);
    let err = run_check(&path).unwrap_err();
    assert!(err.to_string().contains("hedge_delay_ms"), "err={err}");
    fs::remove_file(path).unwrap();

    let unknown = format!("{raw}\nbogus_field = 123\n");
    let path2 = temp_file("unknown.toml", &unknown);
    assert!(run_check(&path2).is_err());
    fs::remove_file(path2).unwrap();
}

#[test]
fn cli_requires_confirm_live_canary_flag_for_canary() {
    let args = vec![
        "--canary".to_owned(),
        "examples/arcus_rh_turnover_canary.toml".to_owned(),
        "--env".to_owned(),
        "dummy.env".to_owned(),
    ];
    let err = parse_command(&args).unwrap_err();
    assert!(err.to_string().contains("--confirm-live-canary"));
    assert!(matches!(
        parse_command(&[
            "--check".to_owned(),
            "examples/arcus_rh_turnover_canary.toml".to_owned(),
        ])
        .unwrap(),
        Command::Check { .. }
    ));
}

#[test]
fn journal_rejects_dirty_unresolved_intent_and_unverified_shutdown() {
    let jpath = temp_file("dirty_journal.ndjson", "");
    let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    j.append(
        &turnover_session_start_record(&ArcusRhTurnoverConfig::default(), j.session_epoch(), 999)
            .unwrap(),
    )
    .unwrap();
    j.append(
        &turnover_intent_open_record(TurnoverIntentOpenInput {
            intent_id: "i1",
            venue: LIGHTER_RH_JOURNAL_VENUE,
            market_id: 15,
            kind: "lighter_rh_ioc_hedge",
            side: OrderSide::Sell,
            qty: 1.0,
            price: 100.0,
            journal_ms: 1_000,
        })
        .unwrap(),
    )
    .unwrap();
    drop(j);
    let err = ExecutionJournal::check_clean_restart(&jpath).unwrap_err();
    assert!(err.to_string().contains("unresolved intents"));
    fs::remove_file(crate::execution::epoch_sidecar_path(&jpath)).unwrap();
    fs::remove_file(jpath).unwrap();
}

#[test]
fn replay_cli_parses_async_jsonl_tape_and_enforces_cutoff() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut cfg =
        load_config(&manifest_dir.join("examples/arcus_rh_turnover_canary.toml")).unwrap();
    cfg.entry_edge_bps = -0.5;
    cfg.fx_drag_bps = 0.0;
    cfg.declared_end_ms = Some(1_700_000_002_000);
    let jsonl = [
        r#"{"kind":"arcus_book","now_ms":1700000000000,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
        r#"{"kind":"hedge_book","now_ms":1700000000000,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
        r#"{"kind":"arcus_trade","now_ms":1700000000200,"side":"SELL","price":99.99,"size":2.5}"#,
        r#"{"kind":"hedge_book","now_ms":1700000000600,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
        r#"{"kind":"arcus_trade","now_ms":1700000003000,"side":"BUY","price":105.00,"size":5.0}"#,
    ]
    .join("\n");
    let tape_path = temp_file("async_tape.jsonl", &jsonl);
    let events = read_tape(&tape_path).unwrap();
    let rep = run_deterministic_replay(cfg, &events, 0.0).unwrap();
    assert_eq!(rep.events_processed, 4);
    assert_eq!(rep.ignored_post_cutoff_events, 1);
    assert_eq!(rep.passive_fills, 1);
    assert_eq!(rep.hedges_completed, 1);
    assert!(rep.terminal_residual_notional_usd < 1e-9);
    fs::remove_file(tape_path).unwrap();
}

#[tokio::test]
async fn shm_mandatory_enforced_in_check_shadow_and_canary_while_replay_allowed() {
    let clock = SystemClock;
    let dir = test_dir("shm_mandatory");
    let shm_path = dir.join("bbo.shm");
    let cfg_path = dir.join("cfg.toml");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw =
        fs::read_to_string(manifest_dir.join("examples/arcus_rh_turnover_canary.toml")).unwrap();
    let no_shm = raw
        .replace("shm_enabled = true", "shm_enabled = false")
        .replace(
            "bbo_shm_path = \"/dev/shm/aleph-matrix\"",
            &format!("bbo_shm_path = \"{}\"", shm_path.display()),
        );
    fs::write(&cfg_path, &no_shm).unwrap();

    assert!(run_check(&cfg_path).is_err());
    assert!(run_shadow(&cfg_path, 1).await.is_err());
    let mut cfg_no_shm = load_config(&cfg_path).unwrap();
    cfg_no_shm.dry_run = false;
    cfg_no_shm.live_enabled = true;
    assert!(cfg_no_shm.validate_live_canary(true).is_err());

    let tape = vec![TurnoverReplayEvent::Bbo {
        now_ms: 1_000,
        arc_bid: 99.98,
        arc_ask: 100.02,
        arc_bid_sz: 5.0,
        arc_ask_sz: 5.0,
        arc_recv_ms: Some(1_000),
        rh_bid: 99.99,
        rh_ask: 100.01,
        rh_bid_sz: 5.0,
        rh_ask_sz: 5.0,
        rh_recv_ms: Some(1_000),
    }];
    assert!(run_deterministic_replay(cfg_no_shm, &tape, 0.0).is_ok());

    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let with_shm = no_shm.replace("shm_enabled = false", "shm_enabled = true");
    fs::write(&cfg_path, &with_shm).unwrap();
    let cfg_shm = load_config(&cfg_path).unwrap();
    let mut reader = ShmReader::open(&cfg_shm.bbo_shm_path, NUM_SYMBOLS).unwrap();
    let (_polls, quotes, _m) = run_shadow_loop(
        &cfg_shm,
        &mut reader,
        0,
        async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            "test_done"
        },
        &clock,
    )
    .await
    .unwrap();
    assert!(
        quotes >= 2,
        "expected quotes emitted from SHM, got {quotes}"
    );

    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, 1_000_000)),
        Some((99.99, 100.01, 5.0, 5.0, 1_000_000)),
    );
    let (_polls2, quotes2, _m2) = run_shadow_loop(
        &cfg_shm,
        &mut reader,
        0,
        async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            "test_done"
        },
        &clock,
    )
    .await
    .unwrap();
    assert_eq!(quotes2, 0, "stale SHM must block all new entries");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_reports_separated_live_0ms_and_replay_330ms_delays_and_usdg_depeg_guard() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cfg_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
    let check = run_check(&cfg_path).unwrap();
    assert_eq!(check["live_hedge_dispatch_delay_ms"], 0);
    assert_eq!(check["replay_hedge_delay_ms"], 330);

    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .unwrap();
    let rh_cap = caps
        .iter()
        .find(|c| c.venue_id == "lighter_robinhood" && c.tier == "standard")
        .unwrap();

    let allowed_pairs = if arc_cap
        .settlement_currency
        .eq_ignore_ascii_case(rh_cap.settlement_currency)
    {
        Vec::new()
    } else {
        vec![(
            arc_cap.settlement_currency.to_owned(),
            rh_cap.settlement_currency.to_owned(),
        )]
    };
    let mut policy = CrossStablecoinHedgePolicy {
        allowed_pairs,
        ..Default::default()
    };
    policy.tail_risk.depeg_reduce_only_bps = 30.0;
    policy.tail_risk.depeg_halt_bps = 60.0;
    let now_ms = 1_800_000_000_000_u64;
    let venues = [
        VenueMarginSnapshot {
            venue: "arcus".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: 250.0,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: AdlRiskLevel::Low,
        },
        VenueMarginSnapshot {
            venue: "lighter_robinhood".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: 250.0,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: AdlRiskLevel::Low,
        },
    ];
    let healthy_pegs = [
        StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
    ];
    let ok_eval = select_execution_topology_with_policy(
        arc_cap,
        rh_cap,
        false,
        now_ms,
        &venues,
        &healthy_pegs,
        &policy,
    )
    .unwrap();
    assert_eq!(ok_eval.action, TailRiskAction::Normal);

    let mut depeg_ro = healthy_pegs.clone();
    depeg_ro[0].price_usd = 0.9960;
    let ro_eval = select_execution_topology_with_policy(
        arc_cap, rh_cap, false, now_ms, &venues, &depeg_ro, &policy,
    )
    .unwrap();
    assert_eq!(ro_eval.action, TailRiskAction::ReduceOnly);

    let mut depeg_halt = healthy_pegs;
    depeg_halt[0].price_usd = 0.9930;
    let halt_eval = select_execution_topology_with_policy(
        arc_cap,
        rh_cap,
        false,
        now_ms,
        &venues,
        &depeg_halt,
        &policy,
    )
    .unwrap();
    assert_eq!(halt_eval.action, TailRiskAction::HaltAndFlatten);
}

#[test]
fn config_backward_compatibility_and_new_isolation_quota_fields() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let example_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
    let base_cfg = load_config(&example_path).unwrap();
    assert_eq!(base_cfg.rh_shared_quota_dir, None);
    assert!(base_cfg.forbidden_shared_l1_addresses.is_empty());

    let base_check = run_check(&example_path).unwrap();
    assert!(base_check["rh_shared_quota_dir"].is_null());
    assert_eq!(base_check["forbidden_shared_l1_addresses_count"], 0);

    let dir = test_dir("cfg_compat");
    let quota_dir = dir.join("rh_quota");
    let raw = fs::read_to_string(&example_path).unwrap();
    let extended = format!(
        "{raw}\nrh_shared_quota_dir = \"{}\"\nforbidden_shared_l1_addresses = [\"0xAbCdEf0123456789aBcDeF0123456789AbCdEf01\"]\n",
        quota_dir.display()
    );
    let ext_path = dir.join("extended.toml");
    fs::write(&ext_path, extended).unwrap();

    let ext_cfg = load_config(&ext_path).unwrap();
    assert_eq!(
        ext_cfg.rh_shared_quota_dir.as_deref(),
        Some(quota_dir.as_path())
    );
    assert_eq!(
        ext_cfg.forbidden_shared_l1_addresses,
        vec!["0xAbCdEf0123456789aBcDeF0123456789AbCdEf01".to_owned()]
    );

    let ext_check = run_check(&ext_path).unwrap();
    assert_eq!(
        ext_check["rh_shared_quota_dir"].as_str().unwrap(),
        quota_dir.to_string_lossy()
    );
    assert_eq!(ext_check["forbidden_shared_l1_addresses_count"], 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rh_shared_quota_dir_wires_cross_process_flock_backing() {
    let dir = test_dir("rh_shared_quota_wiring");
    let mut cfg = ArcusRhTurnoverConfig::default();

    let unshared = build_rh_budget(&cfg).unwrap();
    assert!(unshared.shared_backing().is_none());

    cfg.rh_shared_quota_dir = Some(PathBuf::from("   "));
    assert!(build_rh_budget(&cfg).is_err());

    let quota_dir = dir.join("quota");
    cfg.rh_shared_quota_dir = Some(quota_dir.clone());
    let mut budget_a = build_rh_budget(&cfg).unwrap();
    let mut budget_b = build_rh_budget(&cfg).unwrap();
    assert!(budget_a.shared_backing().is_some());
    assert!(quota_dir.join("lighter_rest.qta").exists());
    assert!(quota_dir.join("lighter_create.qta").exists());
    assert!(quota_dir.join("lighter_cancel.qta").exists());
    assert!(quota_dir.join("lighter_modify.qta").exists());

    let now_ms = 1_700_000_000_000_u64;
    assert!(
        budget_a
            .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 45)
            .is_allowed()
    );
    budget_a.record_dispatch(now_ms, 45);
    assert!(
        !budget_b
            .admit(now_ms + 10, OrderIntentClass::RiskIncreasingEntry, 1)
            .is_allowed()
    );
    assert!(
        budget_b
            .admit(now_ms + 10, OrderIntentClass::ReduceOnlyExit, 1)
            .is_allowed()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn l1_address_isolation_rejects_shared_or_empty_and_allows_distinct() {
    assert!(validate_l1_address_isolation("", &[]).is_ok());
    assert!(
        validate_l1_address_isolation("0x1111111111111111111111111111111111111111", &[]).is_ok()
    );

    let forbidden = vec!["  0xAbCdEf0123456789aBcDeF0123456789AbCdEf01 ".to_owned()];

    assert!(validate_l1_address_isolation("", &forbidden).is_err());
    assert!(validate_l1_address_isolation("   ", &forbidden).is_err());

    assert!(
        validate_l1_address_isolation("0xabcdef0123456789abcdef0123456789abcdef01", &forbidden)
            .is_err()
    );
    assert!(
        validate_l1_address_isolation("  0xABCDEF0123456789ABCDEF0123456789ABCDEF01\t", &forbidden)
            .is_err()
    );

    assert!(
        validate_l1_address_isolation(
            "0x2222222222222222222222222222222222222222",
            &["".to_owned()]
        )
        .is_err()
    );

    assert!(
        validate_l1_address_isolation("0x2222222222222222222222222222222222222222", &forbidden)
            .is_ok()
    );
}

#[test]
fn env_l1_isolation_fails_closed_when_lighter_l1_missing_and_forbidden_configured() {
    let dir = test_dir("env_l1_isolation");
    let shm_path = dir.join("bbo.shm");
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    let arc_addr = "0x2222222222222222222222222222222222222222";
    let forbidden_addr = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01";

    let mut env_map = HashMap::new();
    assert!(validate_env_l1_isolation(&cfg, arc_addr, &env_map).is_ok());

    cfg.forbidden_shared_l1_addresses = vec![forbidden_addr.to_owned()];
    let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
    assert!(
        err.to_string().contains("LIGHTER_L1_ADDRESS"),
        "expected missing LIGHTER_L1_ADDRESS error, got {err}"
    );

    env_map.insert("LIGHTER_L1_ADDRESS".to_owned(), "   \t".to_owned());
    let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
    assert!(
        err.to_string().contains("LIGHTER_L1_ADDRESS"),
        "expected whitespace LIGHTER_L1_ADDRESS error, got {err}"
    );

    env_map.insert(
        "LIGHTER_L1_ADDRESS".to_owned(),
        forbidden_addr.to_ascii_lowercase(),
    );
    let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
    assert!(
        err.to_string().contains("forbidden shared L1 address"),
        "expected forbidden shared L1 error, got {err}"
    );

    env_map.insert(
        "LIGHTER_L1_ADDRESS".to_owned(),
        "0x3333333333333333333333333333333333333333".to_owned(),
    );
    assert!(validate_env_l1_isolation(&cfg, arc_addr, &env_map).is_ok());

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn canary_live_startup_rejects_forbidden_shared_l1_address_fail_closed() {
    let clock = SystemClock;
    let dir = test_dir("l1_isolation_live");
    let shm_path = dir.join("bbo.shm");
    write_test_shm_file(&shm_path, 1005, 7, 8, None, None);
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.forbidden_shared_l1_addresses =
        vec!["0X1111111111111111111111111111111111111111".to_owned()];
    let api = HttpFakeVenueApi::new("http://127.0.0.1:0".to_owned());
    let err = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending(),
        default_loop_opts(),
        &clock,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("forbidden shared L1 address"),
        "unexpected error: {err}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lighter_domain_core_and_robinhood_check_env_and_url() {
    use super::super::lighter_hedge_base_url;
    use super::super::preflight::validate_lighter_rh_env;

    assert_eq!(
        lighter_hedge_base_url("mainnet", "core").unwrap(),
        "https://mainnet.zklighter.elliot.ai"
    );
    assert_eq!(
        lighter_hedge_base_url("mainnet", "robinhood").unwrap(),
        "https://api.rh.lighter.xyz"
    );

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw =
        fs::read_to_string(manifest_dir.join("examples/arcus_rh_turnover_canary.toml")).unwrap();
    let core_raw = format!("{raw}\nlighter_domain = \"core\"\n");
    let core_path = temp_file("core_domain_check.toml", &core_raw);
    let check = run_check(&core_path).unwrap();
    assert_eq!(check["status"], "Configuration OK");
    assert_eq!(check["lighter_domain"], "core");

    let mut cfg = load_config(&core_path).unwrap();
    fs::remove_file(&core_path).unwrap();

    cfg.lighter_domain = "invalid".to_owned();
    assert!(cfg.validate().is_err());

    cfg.lighter_domain = "core".to_owned();
    let mut env_map = HashMap::from([
        ("LIGHTER_ACCOUNT_INDEX".to_owned(), "12345".to_owned()),
        ("LIGHTER_API_KEY_INDEX".to_owned(), "4".to_owned()),
        (
            "LIGHTER_PRIVATE_KEY".to_owned(),
            "0x11111111111111111111111111111111111111111111111111111111111111111111111111111111"
                .to_owned(),
        ),
        ("LIGHTER_CHAIN_ID".to_owned(), "304".to_owned()),
    ]);
    assert_eq!(
        validate_lighter_rh_env(&cfg, &env_map).unwrap(),
        (12345, 304)
    );

    env_map.insert("LIGHTER_CHAIN_ID".to_owned(), "466324".to_owned());
    assert!(validate_lighter_rh_env(&cfg, &env_map).is_err());

    cfg.lighter_domain = "robinhood".to_owned();
    assert_eq!(
        validate_lighter_rh_env(&cfg, &env_map).unwrap(),
        (12345, 466324)
    );
    env_map.insert("LIGHTER_CHAIN_ID".to_owned(), "304".to_owned());
    assert!(validate_lighter_rh_env(&cfg, &env_map).is_err());
}

#[test]
fn read_shm_books_raw_and_single_book_ignore_unrelated_stuck_exchange_seqlocks() {
    use super::super::{read_shm_book_raw, read_shm_books_raw};
    use crate::shm_reader::{NUM_EXCHANGES, SHM_MAGIC_V12, ShmBboMessage};

    let dir = test_dir("arcus_rh_slot_iso");
    let shm_path = dir.join("bbo.shm");
    let sym = 1005_u16;
    let now_ms = 1_797_548_355_000_u64;
    let header_bytes = NUM_SYMBOLS * 8;
    let slot_sz = std::mem::size_of::<ShmBboMessage>();
    let mut buf = vec![0_u8; header_bytes + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
    buf[header_bytes + 48..header_bytes + 64].copy_from_slice(&SHM_MAGIC_V12);

    let write_ok = |buf: &mut [u8], exch: u8, bid: f64, ask: f64| {
        let off = header_bytes + (usize::from(sym) * NUM_EXCHANGES + usize::from(exch)) * slot_sz;
        let msg = ShmBboMessage {
            seqlock: 2,
            msg_type: 1,
            exchange_id: exch,
            symbol_id: sym,
            timestamp_ns: now_ms * 1_000_000,
            bid_price: bid,
            bid_size: 4.0,
            ask_price: ask,
            ask_size: 6.0,
            _reserved: [0; 16],
        };
        // SAFETY: `ShmBboMessage` is a `#[repr(C)]` plain struct of size `slot_sz`.
        let raw = unsafe {
            std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_sz)
        };
        buf[off..off + slot_sz].copy_from_slice(raw);
    };
    write_ok(&mut buf, 7, 99.9, 100.1);
    write_ok(&mut buf, 8, 99.95, 100.15);
    for stuck in [0_usize, 2, 10] {
        let stuck_off = header_bytes + (usize::from(sym) * NUM_EXCHANGES + stuck) * slot_sz;
        buf[stuck_off..stuck_off + 4].copy_from_slice(&1_u32.to_le_bytes());
    }
    fs::write(&shm_path, &buf).unwrap();

    let cfg = base_live_test_cfg(&dir, &shm_path);
    let mut reader = ShmReader::open(shm_path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
    let t0 = std::time::Instant::now();
    let (arc_vb, rh_vb) = read_shm_books_raw(&mut reader, &cfg, now_ms + 5);
    assert_eq!(reader.exhausted_spins(), 0);
    assert!(t0.elapsed() < Duration::from_millis(20));
    assert_eq!((arc_vb.bid_px, arc_vb.ask_px), (99.9, 100.1));
    assert_eq!((rh_vb.bid_px, rh_vb.ask_px), (99.95, 100.15));

    // Corrupting slot 8 (Lighter RH) must leave targeted Arcus single-book reads unaffected.
    let rh_off = header_bytes + (usize::from(sym) * NUM_EXCHANGES + 8) * slot_sz;
    buf[rh_off..rh_off + 4].copy_from_slice(&1_u32.to_le_bytes());
    fs::write(&shm_path, &buf).unwrap();
    let mut reader2 = ShmReader::open(shm_path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
    let t1 = std::time::Instant::now();
    let arc_only = read_shm_book_raw(&mut reader2, cfg.symbol_id, cfg.arcus_exchange_id, now_ms);
    assert_eq!(reader2.exhausted_spins(), 0);
    assert!(t1.elapsed() < Duration::from_millis(20));
    assert!(arc_only.is_valid());
    let rh_stuck = read_shm_book_raw(
        &mut reader2,
        cfg.symbol_id,
        cfg.lighter_rh_exchange_id,
        now_ms,
    );
    assert!(!rh_stuck.is_valid());
    assert_eq!(reader2.exhausted_spins(), 1);
    fs::remove_dir_all(dir).unwrap();
}
