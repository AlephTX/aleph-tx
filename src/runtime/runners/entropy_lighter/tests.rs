use super::live_exec::{
    check_and_reserve_portfolio_entry, compute_slot_gross_components, estimate_leg_fee_usd,
    sync_portfolio_ledger,
};
use super::venues::validate_lighter_core_env_and_l1_isolation;
use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::hyperliquid::{self, PerpMarket as HlPerpMarket};
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SessionBandParams, SessionBandsConfig,
    ShortfallOutcome,
};
use crate::strategy::slow_band::CorporateActionGuard;
use aleph_domain::Clock;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn book(
    source_ms: u64,
    receipt_ms: u64,
    bid: &str,
    bid_sz: &str,
    ask: &str,
    ask_sz: &str,
) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(source_ms, receipt_ms, d(bid), d(bid_sz), d(ask), d(ask_sz)).unwrap()
}

#[test]
fn cli_flags_enforce_confirm_live_canary_gate() {
    let chk = parse_command(&["--check".into(), "cfg.toml".into()]).unwrap();
    assert_eq!(
        chk,
        Command::Check {
            config: PathBuf::from("cfg.toml")
        }
    );

    let sh = parse_command(&[
        "--shadow".into(),
        "cfg.toml".into(),
        "--duration-secs".into(),
        "10".into(),
        "--telemetry-out".into(),
        "state/shadow.json".into(),
    ])
    .unwrap();
    assert_eq!(
        sh,
        Command::Shadow {
            config: PathBuf::from("cfg.toml"),
            duration_secs: 10,
            env: None,
            telemetry_out: Some(PathBuf::from("state/shadow.json")),
        }
    );

    let pre = parse_command(&[
        "--canary-preflight".into(),
        "cfg.toml".into(),
        "--env".into(),
        ".env".into(),
    ])
    .unwrap();
    assert_eq!(
        pre,
        Command::CanaryPreflight {
            config: PathBuf::from("cfg.toml"),
            env_path: PathBuf::from(".env")
        }
    );

    assert!(
        parse_command(&[
            "--canary".into(),
            "cfg.toml".into(),
            "--env".into(),
            ".env".into()
        ])
        .is_err()
    );

    let live = parse_command(&[
        "--canary".into(),
        "cfg.toml".into(),
        "--env".into(),
        ".env".into(),
        "--confirm-live-canary".into(),
    ])
    .unwrap();
    assert_eq!(
        live,
        Command::CanaryLive {
            config: PathBuf::from("cfg.toml"),
            env_path: PathBuf::from(".env")
        }
    );
}

#[test]
fn example_config_passes_check_and_hold_live_preflight_blocks_dry_run() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("config.entropy_lighter_basis.example.toml");
    let cfg = load_config(&path).unwrap();
    assert_eq!(cfg.hl_dex, "io");
    assert_eq!(cfg.hl_coin, "io:NVDA");
    assert_eq!(cfg.lighter_market_id, 110);
    assert_eq!(cfg.lighter_symbol, "NVDA");
    assert!(cfg.dry_run);
    assert!(!cfg.live_enabled);
    assert!(cfg.enforce_roundtrip_fee_gate);
    assert!(!cfg.dynamic_leg_switching);
    assert!((cfg.max_worst_case_residual_notional_usd - 500.0).abs() < 1e-9);
    assert_eq!(cfg.orphan_unwind.unwind_delay_ms, 100);
    assert!(run_check(&path).is_ok());

    assert!(cfg.validate_canary_live().is_err());

    let mut live_cfg = cfg;
    live_cfg.dry_run = false;
    assert!(live_cfg.validate_canary_live().is_err());

    live_cfg.live_enabled = true;
    assert!(live_cfg.validate_canary_live().is_ok());
}

#[test]
fn isolated_l1_lighter_address_and_chain_id_preflight_enforced() {
    let mut cfg = EntropyLighterConfig::default();
    let hl_addr = "0x1111111111111111111111111111111111111111";
    let lt_l1_same = hl_addr;
    let lt_l1_distinct = "0x2222222222222222222222222222222222222222";

    let mut env_map = HashMap::new();
    env_map.insert("LIGHTER_ACCOUNT_INDEX".into(), "42".into());
    env_map.insert("LIGHTER_API_KEY_INDEX".into(), "2".into());
    env_map.insert("LIGHTER_PRIVATE_KEY".into(), "a".repeat(80));
    env_map.insert("LIGHTER_CHAIN_ID".into(), "304".into());

    let (_, iso_warn) =
        validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
    assert!(!iso_warn.isolated);
    assert!(iso_warn.warning.is_some());

    env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_same.into());
    assert!(validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).is_err());

    env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_distinct.into());
    let (_, iso_ok) = validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
    assert!(iso_ok.isolated);
    assert!(iso_ok.warning.is_none());

    env_map.insert("LIGHTER_CHAIN_ID".into(), "466324".into());
    assert!(validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).is_err());

    env_map.insert("LIGHTER_CHAIN_ID".into(), "304".into());
    env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_same.into());
    cfg.require_isolated_lighter_address = false;
    let (_, iso_relaxed) =
        validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
    assert!(!iso_relaxed.isolated);
    assert!(iso_relaxed.warning.is_some());
}

#[test]
fn shadow_runner_executes_sequential_flow_and_orphan_unwind_and_budget_throttle() {
    let telemetry =
        std::env::temp_dir().join(format!("entropy-shadow-{}.ndjson", uuid::Uuid::new_v4()));
    let cfg = EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        session_bands: SessionBandsConfig {
            enabled: false,
            us_rth: SessionBandParams::default(),
            non_rth: SessionBandParams::default(),
        },
        is_telemetry_path: Some(telemetry.clone()),
        ..EntropyLighterConfig::default()
    };
    let mut runner =
        ShadowRunner::new(cfg, SequentialLegConstraints::default(), 120_001, None).unwrap();

    let e1 = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
    let l1 = book(1_000, 1_000, "100.18", "5.0", "100.19", "5.0");
    let act1 = runner.step_books(1_000, 1_000_000, &e1, &l1, None).unwrap();
    assert!(matches!(act1, SequentialAction::DispatchLeg1 { .. }));
    assert_eq!(runner.sim_fills, 2);
    assert_eq!(
        runner.engine.inv_entropy() + runner.engine.inv_lighter(),
        Decimal::ZERO
    );
    let record: crate::strategy::sequential_basis::ImplementationShortfallRecord =
        serde_json::from_str(&fs::read_to_string(&telemetry).unwrap()).unwrap();
    assert_eq!(record.outcome, ShortfallOutcome::PairedFilled);

    let e2 = book(2_000, 2_000, "99.99", "5.0", "100.00", "5.0");
    let l2 = book(2_000, 2_000, "100.25", "5.0", "100.26", "5.0");
    let l2_miss = NormalizedLegBook::from_l1(
        2_000,
        2_000,
        d("100.25"),
        d("0.0001"),
        d("100.26"),
        d("5.0"),
    )
    .unwrap();
    let _ = runner
        .step_books(2_000, 2_000_000, &e2, &l2_miss, None)
        .unwrap();
    let bad_mkt = HlPerpMarket {
        asset_id: 120_001,
        asset: hyperliquid::PerpAsset {
            name: "io:NVDA".to_owned(),
            sz_decimals: 2,
            max_leverage: 10,
            is_delisted: false,
            growth_mode: Some("disabled".to_owned()),
            deployer_fee_scale: Some("1.0".to_owned()),
        },
        collateral_token: Some(0),
        mark_price: d("100.0"),
        oracle_price: d("100.0"),
        hourly_funding: Decimal::ZERO,
        open_interest: d("1000"),
    };
    runner.engine.update_entropy_market_policy(Some(&bad_mkt));
    assert_ne!(
        runner.engine.entropy_market_policy(),
        &crate::strategy::sequential_basis::RuntimeEntropyMarketStatus::Normal
    );
    let held = runner.step_books(2_100, 3_000_000, &e2, &l2, None).unwrap();
    assert_eq!(
        held,
        SequentialAction::Hold {
            reason: "entropy_growth_mode_or_fee_scale_blocked"
        }
    );

    runner
        .engine
        .set_corporate_action(Some(CorporateActionGuard {
            symbol: "io:NVDA".to_owned(),
            action_kind: "split".to_owned(),
            announced_at_ms: 1_000,
            force_flat_at_ms: 2_200,
        }));
    let ca_flat = runner.step_books(2_300, 4_000_000, &e2, &l2, None).unwrap();
    assert!(matches!(ca_flat, SequentialAction::HaltAndFlatten { .. }));
    fs::remove_file(telemetry).unwrap();
}

#[test]
fn estimate_leg_fee_usd_matches_entry_exit_config() {
    let cfg = EntropyLighterConfig {
        entropy_entry_fee_bps: 0.90,
        entropy_exit_fee_bps: 0.30,
        lighter_entry_fee_bps: 0.0,
        lighter_exit_fee_bps: 1.5,
        ..Default::default()
    };

    use aleph_exec::OmsTimeInForce::{Alo, Ioc};
    let fee = |leg, ro, tif| estimate_leg_fee_usd(&cfg, leg, ro, tif, d("10"), d("100"));
    let (e_entry, e_exit) = (
        fee(SequentialLeg::Entropy, false, Ioc),
        fee(SequentialLeg::Entropy, true, Ioc),
    );
    let (l_entry, l_exit) = (
        fee(SequentialLeg::Lighter, false, Ioc),
        fee(SequentialLeg::Lighter, true, Ioc),
    );
    let maker_cfg = EntropyLighterConfig {
        entropy_maker_fee_bps: Some(0.30),
        ..cfg.clone()
    };
    let alo = estimate_leg_fee_usd(
        &maker_cfg,
        SequentialLeg::Entropy,
        false,
        Alo,
        d("10"),
        d("100"),
    );
    assert!(
        (alo - 0.03).abs() < 1e-12,
        "ALO entry must use the maker fee, got {alo}"
    );
    assert_eq!(
        fee(SequentialLeg::Entropy, false, Alo),
        e_entry,
        "no maker fee falls back to taker"
    );

    assert!((e_entry - 0.09).abs() < 1e-12);
    assert!((e_exit - 0.03).abs() < 1e-12);
    assert!(l_entry.abs() < 1e-12);
    assert!((l_exit - 0.15).abs() < 1e-12);
}

#[test]
fn trade_xyz_example_config_passes_check_and_hold_live_preflight_blocks_dry_run() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("config.trade_xyz_lighter_basis.example.toml");
    let cfg = load_config(&path).unwrap();
    assert_eq!(cfg.hl_dex, "xyz");
    assert_eq!(cfg.hl_coin, "xyz:TSLA");
    assert_eq!(cfg.lighter_market_id, 112);
    assert_eq!(cfg.lighter_symbol, "TSLA");
    assert_eq!(cfg.shm_book_feed.entropy_exchange_id, 10);
    assert!(cfg.require_hl_growth_mode);
    assert!(cfg.dry_run);
    assert!(!cfg.live_enabled);
    assert!(cfg.enforce_roundtrip_fee_gate);
    assert!(!cfg.dynamic_leg_switching);
    assert!(run_check(&path).is_ok());
    assert!(cfg.validate_canary_live().is_err());
}

#[test]
fn kill_switch_path_detection_and_validation() {
    assert!(check_kill_switch(None).is_none());
    let uniq = SystemClock.now_unix_ns();
    let tmp_dir = std::env::temp_dir().join(format!("aleph_ks_test_{uniq}"));
    fs::create_dir_all(&tmp_dir).unwrap();
    let ks_file = tmp_dir.join("KILL_SWITCH");
    assert!(check_kill_switch(Some(&ks_file)).is_none());
    fs::write(&ks_file, b"halt\n").unwrap();
    assert_eq!(check_kill_switch(Some(&ks_file)), Some(ks_file.clone()));
    let _ = fs::remove_dir_all(&tmp_dir);

    let mut cfg = EntropyLighterConfig {
        kill_switch_path: Some(PathBuf::from("")),
        ..Default::default()
    };
    assert!(cfg.validate().is_err());
    cfg.kill_switch_path = Some(PathBuf::from("state/KILL_SWITCH"));
    assert!(cfg.validate().is_ok());

    let mut live_ready = cfg;
    live_ready.dry_run = false;
    live_ready.live_enabled = true;
    live_ready.lighter_budget.shared_quota_dir = Some(PathBuf::from("state/shared_lighter_quota"));
    assert!(live_ready.validate_canary_live().is_ok());

    let mut missing_ks = live_ready.clone();
    missing_ks.kill_switch_path = None;
    assert!(missing_ks.validate_canary_live().is_err());

    let mut missing_sqd = live_ready.clone();
    missing_sqd.lighter_budget.shared_quota_dir = None;
    assert!(missing_sqd.validate_canary_live().is_err());
}

#[test]
fn clean_shutdown_requires_flat_positions_zero_unresolved_and_no_flatten_errors() {
    assert!(can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        None
    ));
    assert!(can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&FlattenOutcome::default())
    ));
    assert!(!can_write_clean_shutdown(d("0.01"), Decimal::ZERO, 0, None));
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        d("-0.01"),
        0,
        None
    ));
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        1,
        None
    ));
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&FlattenOutcome {
            cancel_errors: 1,
            flatten_errors: 0,
            residual_non_flat: false,
            ..FlattenOutcome::default()
        })
    ));
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&FlattenOutcome {
            cancel_errors: 0,
            flatten_errors: 1,
            residual_non_flat: false,
            ..FlattenOutcome::default()
        })
    ));
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&FlattenOutcome {
            cancel_errors: 0,
            flatten_errors: 0,
            residual_non_flat: true,
            ..FlattenOutcome::default()
        })
    ));
}

#[test]
fn sync_portfolio_ledger_avoids_double_count_and_fails_closed_on_invalid_ref_px() {
    use crate::order_budget::PortfolioCapDecision;

    let dir = std::env::temp_dir().join(format!("aleph-elb-ledger-{}", uuid::Uuid::new_v4()));
    let ledger_path = dir.join("shared_portfolio_gross.json");
    let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();

    let cfg = EntropyLighterConfig {
        persist_ms: 0,
        require_reference_oracle_for_entry: false,
        clip_usd: 50.50,
        max_notional_usd: 200.0,
        canary_max_order_usd: 50.50,
        canary_max_total_notional_usd: 200.0,
        session_bands: SessionBandsConfig {
            enabled: false,
            us_rth: SessionBandParams::default(),
            non_rth: SessionBandParams::default(),
        },
        is_telemetry_path: None,
        ..EntropyLighterConfig::default()
    };
    let mut engine =
        SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1).unwrap();
    let daily_loss = DailyLossGuard::open(None, 0.05, 500.0, utc_day_now()).unwrap();

    engine.reconcile_positions(d("1.0"), d("-1.0"), 1_000, 1_000, 1_000);

    let e_book = book(1_100, 1_100, "99.99", "10.0", "100.00", "10.0");
    let l_book = book(1_100, 1_100, "100.25", "10.0", "100.26", "10.0");
    let act = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_100,
            mono_ns: 1_100_000,
            entropy_book: &e_book,
            lighter_book: &l_book,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    let qty = match act {
        SequentialAction::DispatchLeg1 { qty, .. } => qty,
        other => panic!("expected DispatchLeg1, got {other:?}"),
    };
    assert_eq!(qty, d("0.50"));
    assert_eq!(engine.oms().total_reserved_qty(None, None), d("0.50"));

    let components = compute_slot_gross_components(&engine, 100.0).unwrap();
    assert!((components.0 - 200.0).abs() < 1e-9);
    assert!((components.1 - 50.0).abs() < 1e-9);

    let portfolio = (ledger.clone(), "slot_a".to_owned(), 500.0);
    sync_portfolio_ledger(Some(&portfolio), &engine, 100.0, 1_200);

    let slot_a = ledger.read_slot_gross("slot_a").unwrap().unwrap();
    assert!((slot_a.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((slot_a.reserved_gross_usd - 250.0).abs() < 1e-9);

    assert_eq!(
        ledger
            .try_reserve_entry("slot_b", 0.0, 100.0, 500.0, 1_201)
            .unwrap(),
        PortfolioCapDecision::Allowed {
            total_reserved_usd: 350.0,
            cap_usd: 500.0,
        }
    );
    assert_eq!(
        ledger
            .try_reserve_entry("slot_c", 0.0, 200.0, 500.0, 1_202)
            .unwrap(),
        PortfolioCapDecision::Blocked {
            current_total_usd: 350.0,
            requested_add_usd: 200.0,
            cap_usd: 500.0,
        }
    );

    assert!(compute_slot_gross_components(&engine, 0.0).is_none());
    assert!(compute_slot_gross_components(&engine, f64::NAN).is_none());
    sync_portfolio_ledger(Some(&portfolio), &engine, 0.0, 1_300);
    sync_portfolio_ledger(Some(&portfolio), &engine, f64::NAN, 1_301);
    let slot_a_after = ledger.read_slot_gross("slot_a").unwrap().unwrap();
    assert!((slot_a_after.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((slot_a_after.reserved_gross_usd - 250.0).abs() < 1e-9);

    let invalid_block = check_and_reserve_portfolio_entry(
        &portfolio,
        &engine,
        d("0.50"),
        Decimal::ZERO,
        Decimal::ZERO,
        1_400,
    )
    .unwrap();
    assert_eq!(invalid_block, Some("portfolio_cap_invalid_ref_px"));
    let slot_a_still = ledger.read_slot_gross("slot_a").unwrap().unwrap();
    assert!((slot_a_still.reserved_gross_usd - 250.0).abs() < 1e-9);

    let portfolio_360 = (ledger.clone(), "slot_a".to_owned(), 360.0);
    let blocked_with_prior = check_and_reserve_portfolio_entry(
        &portfolio_360,
        &engine,
        d("0.20"),
        d("100.0"),
        d("100.0"),
        1_401,
    )
    .unwrap();
    assert_eq!(blocked_with_prior, Some("portfolio_cap_blocked"));

    let portfolio_370 = (ledger.clone(), "slot_a".to_owned(), 370.0);
    let allowed_with_prior = check_and_reserve_portfolio_entry(
        &portfolio_370,
        &engine,
        d("0.20"),
        d("100.0"),
        d("100.0"),
        1_402,
    )
    .unwrap();
    assert_eq!(allowed_with_prior, None);
    let slot_a_reserved = ledger.read_slot_gross("slot_a").unwrap().unwrap();
    assert!((slot_a_reserved.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((slot_a_reserved.reserved_gross_usd - 270.0).abs() < 1e-9);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quiet_defects_preflight_fields_wired_in_check_and_validate_canary_live() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("config.entropy_lighter_basis.example.toml");
    let cfg = load_config(&path).unwrap();
    let check_json = build_check_json(&cfg).unwrap();
    assert_eq!(check_json["session_bands_wired"], json!(true));
    assert_eq!(check_json["timezone_rth_boundary_verified"], json!(true));
    assert_eq!(check_json["notional_within_portfolio_cap"], json!(true));
    assert_eq!(check_json["roundtrip_fee_gate_active"], json!(true));

    let mut live_cfg = cfg;
    live_cfg.dry_run = false;
    live_cfg.live_enabled = true;
    assert!(validate_canary_live(&live_cfg).is_ok());

    live_cfg.portfolio_cap.max_gross_notional_usd = Some(75.0);
    let check_bad = build_check_json(&live_cfg).unwrap();
    assert_eq!(check_bad["notional_within_portfolio_cap"], json!(false));
    assert!(validate_canary_live(&live_cfg).is_err());
}

#[test]
fn shared_portfolio_gross_ledger_atomic_rename_and_fail_closed_on_truncated_file() {
    let dir = std::env::temp_dir().join(format!("aleph-elb-atomic-{}", uuid::Uuid::new_v4()));
    let ledger_path = dir.join("shared_portfolio_gross.json");
    let ledger_a = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();
    let ledger_b = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();

    ledger_a
        .sync_slot_gross("slot_a", 120.0, 30.0, 1_000)
        .unwrap();
    let read_via_b = ledger_b.read_slot_gross("slot_a").unwrap().unwrap();
    assert!((read_via_b.filled_gross_usd - 120.0).abs() < 1e-9);
    assert!((read_via_b.reserved_gross_usd - 150.0).abs() < 1e-9);

    // Simulating an interrupted write that leaves a 0-byte or truncated file MUST fail closed (never reset to $0).
    fs::write(&ledger_path, b"").unwrap();
    assert!(SharedPortfolioGrossLedger::open(&ledger_path).is_err());
    fs::write(&ledger_path, b"{\"version\":1,\"slots\":{broken").unwrap();
    assert!(SharedPortfolioGrossLedger::open(&ledger_path).is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_and_shutdown_require_lighter_open_order_and_venue_verification() {
    use super::live_exec::{init_verified_portfolio_slot, verify_shutdown_venue_state};
    use super::preflight::ensure_flat_start_venues;

    assert!(
        ensure_flat_start_venues(0, 1, Decimal::ZERO, Decimal::ZERO, "xyz", 15).is_err(),
        "startup MUST refuse residual Lighter active orders"
    );
    assert!(
        ensure_flat_start_venues(1, 0, Decimal::ZERO, Decimal::ZERO, "xyz", 15).is_err(),
        "startup MUST refuse residual Hyperliquid open orders"
    );
    assert!(ensure_flat_start_venues(0, 0, Decimal::ZERO, Decimal::ZERO, "xyz", 15).is_ok());

    let dir = std::env::temp_dir().join(format!("aleph-elb-shut-{}", uuid::Uuid::new_v4()));
    let ledger_path = dir.join("shared_portfolio_gross.json");
    let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();
    ledger.sync_slot_gross("slot_x", 150.0, 0.0, 1_000).unwrap();
    assert!(init_verified_portfolio_slot(&ledger, "slot_x", false, 1_001).is_err());
    assert!(
        (ledger
            .read_slot_gross("slot_x")
            .unwrap()
            .unwrap()
            .filled_gross_usd
            - 150.0)
            .abs()
            < 1e-9,
        "unverified startup must preserve prior slot gross reservation"
    );

    let mut out_lt_open = FlattenOutcome::default();
    let _ = verify_shutdown_venue_state(
        Ok(0),
        Ok(1),
        Ok(Decimal::ZERO),
        Ok(Decimal::ZERO),
        &mut out_lt_open,
    );
    assert_eq!(out_lt_open.unresolved_venue_open_orders, 1);
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&out_lt_open)
    ));

    let mut out_err = FlattenOutcome::default();
    let _ = verify_shutdown_venue_state(
        Ok(0),
        Err(anyhow::anyhow!("lighter timeout")),
        Ok(Decimal::ZERO),
        Ok(Decimal::ZERO),
        &mut out_err,
    );
    assert_eq!(out_err.venue_verify_errors, 1);
    assert!(!can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&out_err)
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shared_portfolio_gross_ledger_sync_slot_exposure_and_read_slot_gross_avoid_double_count() {
    use crate::order_budget::{PortfolioCapDecision, SlotGrossExposure};

    let dir = std::env::temp_dir().join(format!("aleph-slot-exp-{}", uuid::Uuid::new_v4()));
    let ledger_path = dir.join("shared_portfolio_gross.json");
    let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();

    assert!(ledger.read_slot_gross("slot_a").unwrap().is_none());
    assert!(ledger.read_slot_gross("   ").is_err());

    let exposure = SlotGrossExposure {
        filled_gross_usd: 200.0,
        in_flight_entry_gross_usd: 50.0,
    };
    assert!((exposure.total_reserved_gross_usd() - 250.0).abs() < 1e-9);

    let total_after_a = ledger
        .sync_slot_exposure("slot_a", exposure, 40_000)
        .unwrap();
    assert!((total_after_a - 250.0).abs() < 1e-9);
    let slot_a = ledger
        .read_slot_gross("slot_a")
        .unwrap()
        .expect("slot_a persisted");
    assert!((slot_a.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((slot_a.reserved_gross_usd - 250.0).abs() < 1e-9);
    assert_eq!(slot_a.updated_at_ms, 40_000);

    // Under $500 cap: Slot B ($100) is Allowed -> total $350; Slot C ($200) is Blocked ($550 > $500).
    let dec_b = ledger
        .try_reserve_entry("slot_b", 0.0, 100.0, 500.0, 40_001)
        .unwrap();
    assert_eq!(
        dec_b,
        PortfolioCapDecision::Allowed {
            total_reserved_usd: 350.0,
            cap_usd: 500.0,
        }
    );
    let dec_c = ledger
        .try_reserve_entry("slot_c", 0.0, 200.0, 500.0, 40_002)
        .unwrap();
    assert_eq!(
        dec_c,
        PortfolioCapDecision::Blocked {
            current_total_usd: 350.0,
            requested_add_usd: 200.0,
            cap_usd: 500.0,
        }
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_funding_clock_converts_lighter_and_fails_closed_when_missing() {
    use super::venues::build_live_funding_clock;
    use rust_decimal::Decimal;

    assert!(build_live_funding_clock(10_000, Decimal::new(1, 4), None).is_none());

    let clk =
        build_live_funding_clock(10_000, Decimal::new(1, 4), Some(-0.5)).expect("valid clock");
    assert_eq!(clk.next_settlement_ms, 3_600_000);
    assert!((clk.primary_funding_bps_per_period - 1.0).abs() < 1e-9);
    assert!((clk.hedge_funding_bps_per_period - (-0.5)).abs() < 1e-9);
    assert_eq!(clk.primary_daily_carry_bps, Some(24.0));
    assert_eq!(clk.hedge_daily_carry_bps, Some(-12.0));
    assert!(clk.carry_rates_synchronous);
}

#[test]
fn shared_lighter_budget_blocks_concurrent_entry_at_limit() {
    use crate::order_budget::{
        BudgetDecision, DEFAULT_SHARED_QUOTA_CAPACITY, LighterStandardBudget, LighterTxType,
        OrderIntentClass, SharedQuotaBacking,
    };

    let dir = std::env::temp_dir().join(format!("aleph-lt-atomic-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let q_path = dir.join("lighter_create.qta");

    let mut b1 = LighterStandardBudget::new(40, 60_000, 1)
        .unwrap()
        .with_shared_tx_backing(
            LighterTxType::CreateOrder,
            SharedQuotaBacking::open(&q_path, DEFAULT_SHARED_QUOTA_CAPACITY).unwrap(),
        );
    let mut b2 = LighterStandardBudget::new(40, 60_000, 1)
        .unwrap()
        .with_shared_tx_backing(
            LighterTxType::CreateOrder,
            SharedQuotaBacking::open(&q_path, DEFAULT_SHARED_QUOTA_CAPACITY).unwrap(),
        );

    for i in 0..39 {
        assert_eq!(
            b1.try_admit_and_record_tx(
                10_000 + i,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder,
                1,
            )
            .unwrap(),
            BudgetDecision::Allowed
        );
    }
    assert_eq!(
        b1.try_admit_and_record_tx(
            10_050,
            OrderIntentClass::RiskIncreasingEntry,
            LighterTxType::CreateOrder,
            1,
        )
        .unwrap(),
        BudgetDecision::Allowed
    );
    assert!(!matches!(
        b2.try_admit_and_record_tx(
            10_050,
            OrderIntentClass::RiskIncreasingEntry,
            LighterTxType::CreateOrder,
            1,
        )
        .unwrap(),
        BudgetDecision::Allowed
    ));
    let _ = fs::remove_dir_all(&dir);
}
