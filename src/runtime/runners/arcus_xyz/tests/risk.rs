use super::example_cfg;
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::hyperliquid;
use crate::runtime::runners::arcus_xyz::risk::{
    EquityBasis, HardCapPolicy, MtmStopStore, PersistentHaltGate, StateBinding, account_scopes,
    compute_dynamic_max_notional_usd, enforce_rts6_startup_gates, open_live_daily_loss,
    persist_mtm_stop, run_manual_unlock, update_dynamic_equity_cap,
};
use crate::runtime::runners::arcus_xyz::{
    Command, append_path_suffix, effective_halt_state_path, parse_command,
};
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusXyzBasisEngine, BasisAction, VenueOrderConstraints, lock_state_file,
};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::fs;
use std::path::PathBuf;

#[test]
fn manual_restart_cannot_substitute_a_new_journal_or_daily_guard() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.journal_path = root.join("journal");
    cfg.daily_loss_state_path = root.join("guard");
    let scope = account_scopes("testnet", "arc", 0, "hl");
    let binding = StateBinding::check_at(&root, &cfg, &scope)
        .unwrap()
        .unwrap();
    fs::write(&cfg.journal_path, b"synthetic").unwrap();
    fs::write(&cfg.daily_loss_state_path, b"synthetic").unwrap();
    fs::write(EquityBasis::path(&cfg), b"synthetic").unwrap();
    binding.record().unwrap();
    assert!(
        StateBinding::check_at(&root, &cfg, &scope)
            .unwrap()
            .is_none()
    );
    let mut other = cfg.clone();
    other.daily_loss_state_path = root.join("alternate");
    assert!(StateBinding::check_at(&root, &other, &scope).is_err());
    other.daily_loss_state_path = cfg.daily_loss_state_path.clone();
    other.journal_path = root.join("alternate");
    assert!(StateBinding::check_at(&root, &other, &scope).is_err());
    fs::remove_file(EquityBasis::path(&cfg)).unwrap();
    assert!(StateBinding::check_at(&root, &cfg, &scope).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shared_venue_account_excludes_an_independent_runner_until_drop() {
    let a = account_scopes("mainnet", "SYN-ARC", 0, "SYN-HL");
    let b = account_scopes("mainnet", "OTHER-ARC", 0, "syn-hl");
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let locks: Vec<_> = a
        .iter()
        .map(|key| lock_state_file(&root.join(key)).unwrap())
        .collect();
    assert!(lock_state_file(&root.join(&b[1])).is_err());
    drop(locks);
    assert!(lock_state_file(&root.join(&b[1])).is_ok());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn startup_preview_leaves_new_state_absent_and_live_breach_survives_utc_rollover() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("guard");
    cfg.hard_cap_file_path = None;
    cfg.daily_loss_limit_pct = 0.05;
    let scope = account_scopes("testnet", "synthetic", 0, "synthetic");
    let (_, is_new) = EquityBasis::read(&cfg, &scope, Decimal::from(1000)).unwrap();
    assert!(is_new);
    DailyLossGuard::check_startup(&cfg.daily_loss_state_path, 0.05, 1000.0, 1).unwrap();
    assert!(!root.exists());

    let halt_path = Some(root.join("halt"));
    let mut gate = PersistentHaltGate::open(halt_path.clone()).unwrap();
    open_live_daily_loss(&cfg, &mut gate, 1000.0, 1, 86_400_000).unwrap();
    assert!(open_live_daily_loss(&cfg, &mut gate, 900.0, 1, 86_401_000).is_err());
    let mut reopened = PersistentHaltGate::open(halt_path).unwrap();
    assert!(open_live_daily_loss(&cfg, &mut reopened, 1000.0, 2, 172_800_000).is_err());
    assert!(reopened.can_resume(172_800_000).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn two_sessions_share_one_daily_loss_budget() {
    let mut cfg = example_cfg();
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    cfg.daily_loss_state_path = root.join("guard");
    let scope = account_scopes("testnet", "synthetic", 0, "synthetic");
    let mut basis = EquityBasis::restore(&cfg, &scope, Decimal::from(100)).unwrap();
    let path = Some(cfg.daily_loss_state_path.clone());
    let mut guard = DailyLossGuard::open(path.clone(), 0.05, 500., 1).unwrap();
    basis
        .arc
        .record_fill(true, Decimal::ONE, Decimal::from(100), 0.);
    assert_eq!(
        basis
            .equity(Decimal::from(90), Decimal::from(110))
            .unwrap()
            .0,
        500.
    );
    assert_eq!(
        basis
            .equity(Decimal::from(90), Decimal::from(100))
            .unwrap()
            .0,
        490.
    );
    basis
        .arc
        .record_fill(false, Decimal::ONE, Decimal::from(90), 0.);
    let eq = basis.equity(Decimal::from(90), Decimal::ZERO).unwrap().0;
    assert_eq!(eq, 480.);
    guard.check(eq, 1).unwrap();
    basis.persist(&cfg).unwrap();
    let resumed = EquityBasis::restore(&cfg, &scope, Decimal::from(90)).unwrap();
    let mut guard = DailyLossGuard::open(
        path.clone(),
        0.05,
        resumed.equity(Decimal::from(90), Decimal::ZERO).unwrap().0,
        1,
    )
    .unwrap();
    assert!(
        guard
            .check(
                resumed.equity(Decimal::from(80), Decimal::ZERO).unwrap().0,
                1
            )
            .is_err()
    );
    assert!(DailyLossGuard::open(path.clone(), 0.05, 500., 1).is_err());
    assert!(
        EquityBasis::restore(
            &cfg,
            &account_scopes("testnet", "other", 0, "synthetic"),
            Decimal::ZERO
        )
        .is_err()
    );
    fs::remove_file(EquityBasis::path(&cfg)).unwrap();
    assert!(EquityBasis::restore(&cfg, &scope, Decimal::from(100)).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wp1b_daily_loss_valuation_uses_configured_arcus_fee_rate_without_phantom_5bp() {
    let mut cfg = example_cfg();
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    cfg.daily_loss_state_path = root.join("guard");
    assert!((cfg.arcus_fee_rate(false) - 0.000112).abs() < 1e-12);
    cfg.arcus_entry_fee_bps = 2.25;
    cfg.arcus_exit_fee_bps = 2.25;
    assert!((cfg.arcus_fee_rate(false) - 0.000225).abs() < 1e-12);
    assert!((cfg.hl_fee_rate(false) - 0.00009).abs() < 1e-12);

    let scope = account_scopes("testnet", "synthetic", 0, "synthetic");
    let mut basis = EquityBasis::restore(&cfg, &scope, Decimal::from(100)).unwrap();
    basis.arc.record_fill(
        true,
        Decimal::from(1000),
        Decimal::from(100),
        cfg.arcus_fee_rate(false),
    );
    let (eq, _, arc_pnl) = basis
        .equity(Decimal::from(100), Decimal::from(100))
        .unwrap();
    assert!((arc_pnl - (-22.50)).abs() < 1e-9);
    assert!((eq - (500.0 - 22.50)).abs() < 1e-9);

    let mut guard = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        500.0,
        1,
    )
    .unwrap();
    assert!(guard.check(eq, 1).is_ok());

    basis.arc.record_fill(
        false,
        Decimal::from(1000),
        Decimal::from(100),
        cfg.arcus_fee_rate(true),
    );
    let (eq_after, _, _) = basis.equity(Decimal::from(100), Decimal::ZERO).unwrap();
    assert!((eq_after - 455.0).abs() < 1e-9);
    assert!(guard.check(eq_after, 1).is_err());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_operator_unlock_keeps_the_halt_in_memory_and_on_restart() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let path = root.join("halt");
    let mut gate = PersistentHaltGate::open(Some(path.clone())).unwrap();
    gate.record_sticky_breach(50, "synthetic breach").unwrap();
    let saved = root.join("saved");
    fs::rename(&path, &saved).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(gate.manual_unlock(100, "synthetic verification").is_err());
    assert!(gate.can_resume(200).is_err());
    fs::remove_dir(&path).unwrap();
    fs::rename(saved, &path).unwrap();
    assert!(
        PersistentHaltGate::open(Some(path))
            .unwrap()
            .can_resume(201)
            .is_err()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wp3_rts6_readonly_hard_cap_dynamic_equity_cap_and_sticky_halt_gate() {
    use crate::runtime::runners::arcus_xyz::risk::HaltClassification;

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let cap_path = root.join("hard_cap.json");
    fs::write(
        &cap_path,
        r#"{"max_order_usd":250.0,"max_position_usd":1000.0,"max_total_notional_usd":2000.0,"max_daily_loss_pct":0.04,"equity_weight":0.5}"#,
    )
    .unwrap();

    assert!(HardCapPolicy::load_readonly(&cap_path).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let cap = HardCapPolicy::load_readonly(&cap_path).unwrap();
    assert_eq!(cap.max_position_usd, 1000.0);

    let mut profile = example_cfg();
    profile.hard_cap_file_path = Some(cap_path.clone());
    profile.canary_max_order_usd = cap.max_order_usd;
    profile.max_notional_usd = cap.max_position_usd;
    profile.canary_max_total_notional_usd = cap.max_total_notional_usd;
    profile.daily_loss_limit_pct = cap.max_daily_loss_pct;
    profile.equity_weight = cap.equity_weight;
    HardCapPolicy::check_profile(&profile).unwrap();
    profile.max_notional_usd += 1.0;
    assert!(
        HardCapPolicy::check_profile(&profile)
            .unwrap_err()
            .to_string()
            .contains("position")
    );
    profile.max_notional_usd = cap.max_position_usd;
    profile.equity_weight += 0.01;
    assert!(
        HardCapPolicy::check_profile(&profile)
            .unwrap_err()
            .to_string()
            .contains("equity_weight")
    );

    let dyn_cap = compute_dynamic_max_notional_usd(0.5, 1_200.0, 200.0, 900.0, 100.0, 2.0);
    assert!((dyn_cap - 800.0).abs() < 1e-9);
    assert_eq!(
        compute_dynamic_max_notional_usd(0.0, 1_200.0, 200.0, 900.0, 100.0, 2.0),
        0.0
    );

    let halt_path = root.join("halt.json");
    let mut gate = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
    let t_class = PersistentHaltGate::classify_error("HTTP 429 too many requests");
    assert!(matches!(
        t_class,
        HaltClassification::AutoResumeTransient { .. }
    ));
    gate.record_halt(10_000, t_class).unwrap();
    assert!(gate.can_resume(11_000).is_err());
    assert!(gate.can_resume(16_000).is_ok());

    for reason in ["invalid size 429.5", "rejected oid=9050321"] {
        assert!(matches!(
            PersistentHaltGate::classify_error(reason),
            HaltClassification::ManualUnlockRequired { .. }
        ));
    }
    let m_class = PersistentHaltGate::classify_error("daily_loss_limit_breached");
    assert!(matches!(
        m_class,
        HaltClassification::ManualUnlockRequired { .. }
    ));
    gate.record_halt(20_000, m_class).unwrap();
    let mut reopened = PersistentHaltGate::open(Some(halt_path)).unwrap();
    assert!(reopened.can_resume(99_999_999).is_err());
    reopened.manual_unlock(100_000_001, "test unlock").unwrap();
    assert!(reopened.can_resume(100_000_000).is_ok());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wp3_gap2_dynamic_max_notional_enforced_as_open_cap() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("shadow-gap2-dl.json");
    cfg.persist_ms = 0;
    cfg.clip_usd = 500.0;
    cfg.max_notional_usd = 2_000.0;
    cfg.equity_weight = 0.5;
    cfg.equity_buffer_arcus_usd = 100.0;
    cfg.equity_buffer_hl_usd = 100.0;
    cfg.leverage = 1.0;

    let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    engine.set_constraints(VenueOrderConstraints {
        arcus_step_size: Decimal::new(1, 1),
        arcus_min_order_size: Decimal::new(1, 1),
        arcus_min_order_notional_usd: 5.0,
        hl_sz_decimals: 1,
        hl_min_order_notional_usd: 10.0,
    });
    let cap = update_dynamic_equity_cap(&mut engine, &cfg, 500.0, 400.0);
    assert!((cap - 150.0).abs() < 1e-9);

    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
    let arc = ArcusBookSnapshot {
        source_ms: 10_000,
        receipt_ms: 10_000,
        bid_px: Decimal::new(9989, 2),
        bid_sz: Decimal::from(10),
        ask_px: Decimal::new(9990, 2),
        ask_sz: Decimal::from(10),
    };
    let hl = hyperliquid::ValidatedBook {
        bbo: hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: 10_000,
            bid: Decimal::new(10010, 2),
            bid_size: Decimal::from(10),
            ask: Decimal::new(10011, 2),
            ask_size: Decimal::from(10),
        },
        bids: vec![(Decimal::new(10010, 2), Decimal::from(10))],
        asks: vec![(Decimal::new(10011, 2), Decimal::from(10))],
    };
    match engine.on_books(10_000, &arc, &hl, 10_000, &guard, true) {
        BasisAction::EnterPairIoc {
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        } => {
            let ref_px = arcus_limit_px.max(xyz_limit_px).to_f64().unwrap();
            assert!(qty > Decimal::ZERO);
            assert!(qty.to_f64().unwrap() * ref_px <= 150.0 + 1e-6);
        }
        other => panic!("expected capped EnterPairIoc, got {other:?}"),
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wp3_gap3_daily_loss_hard_cap_and_mtm_breaches_persist_sticky_halt() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();

    let cap_path = root.join("hard-cap-a.json");
    fs::write(
        &cap_path,
        r#"{"max_order_usd":10.0,"max_position_usd":100.0,"max_total_notional_usd":100.0,"max_daily_loss_pct":0.02,"equity_weight":1.0}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let halt_cap = root.join("halt-cap.json");
    let mut cfg = example_cfg();
    cfg.hard_cap_file_path = Some(cap_path.clone());
    cfg.halt_state_path = Some(halt_cap.clone());
    cfg.canary_max_order_usd = 100.0;
    let mut dl_a = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
    let mut gate_a = PersistentHaltGate::open(Some(halt_cap.clone())).unwrap();
    assert!(enforce_rts6_startup_gates(&cfg, &mut dl_a, &mut gate_a, 1_000.0, 1, 50_000).is_err());
    let mut reopened_a = PersistentHaltGate::open(Some(halt_cap)).unwrap();
    assert!(reopened_a.can_resume(999_999_999).is_err());
    reopened_a
        .manual_unlock(1_000_000_000, "test unlock")
        .unwrap();
    assert!(reopened_a.can_resume(999_999_999).is_ok());

    let halt_dl = root.join("halt-dl.json");
    cfg.hard_cap_file_path = None;
    cfg.halt_state_path = Some(halt_dl.clone());
    let mut dl_b = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
    let mut gate_b = PersistentHaltGate::open(Some(halt_dl.clone())).unwrap();
    assert!(enforce_rts6_startup_gates(&cfg, &mut dl_b, &mut gate_b, 900.0, 1, 60_000).is_err());
    let mut reopened_b = PersistentHaltGate::open(Some(halt_dl)).unwrap();
    assert!(reopened_b.can_resume(999_999_999).is_err());

    let halt_mtm = root.join("halt-mtm.json");
    cfg.allocated_capital_usd = 1_000.0;
    cfg.max_mtm_equity_drawdown_pct = 0.03;
    cfg.halt_state_path = Some(halt_mtm.clone());
    let mut eng_c = ArcusXyzBasisEngine::new(cfg).unwrap();
    let mut gate_c = PersistentHaltGate::open(Some(halt_mtm.clone())).unwrap();
    assert!(!eng_c.update_mtm_equity(1_000.0));
    assert!(eng_c.update_mtm_equity(940.0));
    gate_c
        .record_sticky_breach(70_000, "mtm_equity_stop_loss")
        .unwrap();
    let mut reopened_c = PersistentHaltGate::open(Some(halt_mtm)).unwrap();
    assert!(reopened_c.can_resume(999_999_999).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn manual_unlock_cli_parses_and_clears_sticky_halt_across_restart() {
    let parsed = parse_command(&[
        "--manual-unlock".into(),
        "cfg.toml".into(),
        "--reason".into(),
        "operator checked positions".into(),
    ])
    .unwrap();
    assert_eq!(
        parsed,
        Command::ManualUnlock {
            config: PathBuf::from("cfg.toml"),
            reason: "operator checked positions".into(),
        }
    );
    assert!(parse_command(&["--manual-unlock".into(), "cfg.toml".into()]).is_err());
    assert!(
        parse_command(&[
            "--manual-unlock".into(),
            "cfg.toml".into(),
            "--reason".into(),
            "   ".into(),
        ])
        .is_err()
    );

    let root = std::env::temp_dir().join(format!("arcus_xyz_manual_unlock_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("daily-loss.json");
    cfg.journal_path = root.join("journal.jsonl");
    cfg.halt_state_path = None;
    let cfg_path = root.join("test.toml");
    fs::write(&cfg_path, toml::to_string(&cfg).unwrap()).unwrap();

    let halt_path = effective_halt_state_path(&cfg);
    let mut gate = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
    gate.record_sticky_breach(123_456, "tail_risk_halt: test")
        .unwrap();
    drop(gate);

    let mut blocked = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
    assert!(blocked.can_resume(999_999_999).is_err());
    drop(blocked);

    cfg.max_mtm_equity_drawdown_pct = 0.03;
    let mut store = MtmStopStore::open(&cfg);
    let mut eng1 = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    assert!(!eng1.update_mtm_equity(1_000.0));
    assert!(!eng1.update_mtm_equity(1_010.0));
    persist_mtm_stop(&eng1, &mut store).unwrap();
    drop(eng1);
    let mut store2 = MtmStopStore::open(&cfg);
    let mut eng2 = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    eng2.restore_mtm_stop(store2.load().unwrap().unwrap());
    assert!(!eng2.update_mtm_equity(985.0));
    assert!(eng2.update_mtm_equity(979.0));
    persist_mtm_stop(&eng2, &mut store2).unwrap();
    assert!(store2.load().unwrap().unwrap().breached);

    let clk = VirtualClock::new(1_700_000_000_000);
    let live_lock =
        lock_state_file(&append_path_suffix(&cfg.daily_loss_state_path, ".lock")).unwrap();
    let busy = run_manual_unlock(&cfg_path, "verified flat", &clk).unwrap_err();
    assert!(
        format!("{busy:#}").contains("live canary state lock"),
        "{busy:#}"
    );
    assert!(
        PersistentHaltGate::open(Some(halt_path.clone()))
            .unwrap()
            .can_resume(999_999_999)
            .is_err()
    );
    drop(live_lock);

    run_manual_unlock(&cfg_path, "verified flat", &clk).unwrap();

    let mut unlocked = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
    assert!(unlocked.can_resume(999_999_999).is_ok());
    let rec: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&halt_path).unwrap()).unwrap();
    assert_eq!(rec["unlocked"], true);
    assert_eq!(rec["reason"], "tail_risk_halt: test");
    assert_eq!(rec["halted_at_ms"], 123_456);
    assert_eq!(rec["unlock_reason"], "verified flat");
    assert!(rec["unlocked_at_ms"].as_i64().unwrap() > 0);
    run_manual_unlock(&cfg_path, "second unlock", &clk).unwrap();
    let rec_again: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&halt_path).unwrap()).unwrap();
    assert_eq!(rec_again, rec);
    assert!(!MtmStopStore::path_for(&cfg).exists());
    assert!(MtmStopStore::open(&cfg).load().unwrap().is_none());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn release_on_verified_terminal_retains_lots_when_verification_fails() {
    use super::super::live_reconcile::release_on_verified_terminal;
    use crate::execution::{ExecutionJournal, PreTradeRiskPipeline};
    use crate::runtime::live_dispatch::{TypestateDraftParams, build_and_reserve_intent};
    use aleph_domain::{
        Bps, JournalNs, LatencyTrace, MonotonicNs, PriceTicks, SizeLots, VenueId, VenueMarketId,
        VirtualClock,
    };
    use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
    use std::sync::Arc;

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let clock = VirtualClock::new(1_700_000_000_000);
    let mut journal = ExecutionJournal::open_and_check_restart(&root.join("j.ndjson")).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();

    let mk_dispatched =
        |cid: &str, ns: u64, journal: &mut ExecutionJournal, risk: &mut PreTradeRiskPipeline| {
            let res = build_and_reserve_intent(
                TypestateDraftParams {
                    client_id: cid.into(),
                    venue_id: VenueId::ARCUS,
                    market_id: VenueMarketId(1),
                    side: OmsSide::Buy,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only: false,
                    price_ticks: PriceTicks::new(10_000),
                    lots: SizeLots::new(50),
                    tick_size: Decimal::new(1, 2),
                    lot_size: Decimal::new(1, 2),
                    slippage_bps: Bps::ZERO,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    projected_exposure_usd: 50.0,
                    daily_loss_breached: false,
                    dms_valid: true,
                    rate_budget_allowed: true,
                    trace: LatencyTrace::new(),
                },
                risk,
                &ledger,
                &clock,
            )
            .unwrap();
            let j = res
                .journal_with_kind(journal, "arcus", JournalNs(ns), Some("seq"))
                .unwrap();
            j.into_dispatched(MonotonicNs(ns))
        };

    let d1 = mk_dispatched("seq-fail", 1, &mut journal, &mut risk);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(50));
    let err_res: anyhow::Result<()> = Err(anyhow::anyhow!("non-terminal lookup"));
    assert!(release_on_verified_terminal(d1, err_res, "seq_arc_leg1_terminal").is_err());
    assert_eq!(
        ledger.reserved_lots(),
        SizeLots::new(50),
        "failed verification must retain lots fail-closed"
    );

    let d2 = mk_dispatched("seq-ok", 2, &mut journal, &mut risk);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(100));
    release_on_verified_terminal(d2, Ok(()), "seq_arc_leg1_terminal").unwrap();
    assert_eq!(ledger.reserved_lots(), SizeLots::new(50));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn preflight_tail_risk_rejects_halt_and_permits_reduce_only() {
    use super::super::preflight::ensure_preflight_tail_risk;
    use crate::strategy::tail_risk::{AdlRiskLevel, TailRiskAction, TailRiskAssessment};

    let halt = TailRiskAssessment {
        action: TailRiskAction::HaltAndFlatten,
        reasons: vec!["depeg_halt".to_owned()],
        max_margin_util: 0.95,
        min_liq_buffer_bps: Some(50.0),
        equity_imbalance_ratio: 0.2,
        max_depeg_bps: 120.0,
        worst_adl_level: AdlRiskLevel::High,
        distinct_collateral_assets: vec!["USDC".to_owned(), "USDG".to_owned()],
    };
    assert!(ensure_preflight_tail_risk(&halt).is_err());

    let reduce_only = TailRiskAssessment {
        action: TailRiskAction::ReduceOnly,
        reasons: vec!["missing_live_peg_sources".to_owned()],
        max_margin_util: 0.1,
        min_liq_buffer_bps: None,
        equity_imbalance_ratio: 0.0,
        max_depeg_bps: 0.0,
        worst_adl_level: AdlRiskLevel::Low,
        distinct_collateral_assets: vec!["USDC".to_owned(), "USDG".to_owned()],
    };
    assert!(ensure_preflight_tail_risk(&reduce_only).is_ok());
}

#[test]
fn hard_cap_rejection_before_daily_loss_open_preserves_state_file() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("guard");
    cfg.halt_state_path = Some(root.join("halt"));
    let policy_path = root.join("policy.json");
    fs::write(
        &policy_path,
        serde_json::to_vec(&HardCapPolicy {
            max_order_usd: 1.0,
            max_position_usd: 1.0,
            max_total_notional_usd: 1.0,
            max_daily_loss_pct: 0.01,
            equity_weight: 0.5,
        })
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o444)).unwrap();
    cfg.hard_cap_file_path = Some(policy_path);

    let before = serde_json::json!({
        "utc_day": 1,
        "start_equity": 1000.0,
        "breached": false
    });
    fs::write(
        &cfg.daily_loss_state_path,
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    let before_bytes = fs::read(&cfg.daily_loss_state_path).unwrap();

    let mut gate = PersistentHaltGate::open(cfg.halt_state_path.clone()).unwrap();
    assert!(open_live_daily_loss(&cfg, &mut gate, 1000.0, 2, 172_800_000).is_err());
    assert_eq!(fs::read(&cfg.daily_loss_state_path).unwrap(), before_bytes);

    let _ = fs::remove_dir_all(root);
}
