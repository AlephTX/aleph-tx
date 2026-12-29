use super::*;
use crate::exchanges::arcus::{Fill, Order, OrderReceipt};
use crate::exchanges::hyperliquid::resolve_hl_trading_account;
use crate::runtime::runners::arcus_xyz::tests::example_cfg;
use crate::strategy::arcus_xyz_basis::{BasisJournal, BasisJournalEvent};

#[test]
fn maintenance_and_portfolio_scopes_preserve_legacy_vault_lock_identity() {
    use sha2::{Digest, Sha256};

    let (_, account) = resolve_hl_trading_account("Master", Some(" Synthetic-Vault "));
    let scopes = account_scopes("mainnet", "Synthetic-Arc", 2, &account);
    assert_eq!(
        scopes[0],
        hex::encode(Sha256::digest(b"mainnet/arcus/synthetic-arc/2"))
    );
    assert_eq!(
        scopes[1],
        hex::encode(Sha256::digest(b"mainnet/hl/synthetic-vault"))
    );
    assert_eq!(scopes[1], hl_scope("mainnet", &account));
    assert_ne!(scopes[1], hl_scope("mainnet", "Master"));
    assert_ne!(scopes[1], hl_scope("testnet", &account));
}

#[test]
fn scan_dirty_journal_state_recovers_unverified_epoch_and_unresolved_intent() {
    let dir = std::env::temp_dir().join(format!("pf_recover_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("journal.ndjson");
    {
        let j = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        j.append(&BasisJournalEvent::SessionStart {
            network: "mainnet".into(),
            arcus_symbol: "NBIS-USD".into(),
            hl_coin: "xyz:portfolio(18)".into(),
            dry_run: false,
            journal_ms: 1_000,
        })
        .unwrap();
        j.append(&BasisJournalEvent::IntentOpen {
            intent_id: "pair-1797268801484".into(),
            kind: "entry_pair".into(),
            arcus_client_id: None,
            hl_cloid: Some("0x3e3b".into()),
            qty: Decimal::new(23, 2),
            journal_ms: 2_000,
        })
        .unwrap();
        j.append(&BasisJournalEvent::ShutdownUnverified {
            reason: "ResidualPosition { inv_arc: 0, inv_xyz: 0.23 }".into(),
            cancel_ok: true,
            open_orders_arcus: Some(0),
            open_orders_hl: Some(0),
            inv_arc: Some(Decimal::ZERO),
            inv_xyz: Some(Decimal::new(23, 2)),
            journal_ms: 3_000,
        })
        .unwrap();
    }
    assert!(BasisJournal::check_clean_restart(&path).is_err());
    let snapshot = crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap();
    assert_eq!(snapshot.dirty_epoch, Some(1));
    assert_eq!(
        snapshot
            .unresolved
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["pair-1797268801484"]
    );
    assert!(
        reconcile_verified_flat_journal(&path, &snapshot, "flat".into(), JournalNs(4)).is_err()
    );
    assert_eq!(
        crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap(),
        snapshot
    );
    // A separate, independently obtained proof must name the logical intent.
    let proof = ReconciledRecovery {
        recovered_epoch: 1,
        resolved_client_ids: vec!["pair-1797268801484".to_owned()],
        venues: vec!["arcus".into(), "hyperliquid".into()],
        evidence: "synthetic terminal evidence for both legs and flat positions".into(),
    };
    crate::runtime::RecoveryJournal::record_reconciled_recovery_checked(
        &path,
        &snapshot,
        &proof,
        JournalNs(4_000_000_000),
    )
    .unwrap();
    assert!(BasisJournal::check_clean_restart(&path).is_ok());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portfolio_flatten_rejects_a_lone_202_and_a_stale_flat_proof() {
    let dir = std::env::temp_dir().join(format!("pf_202_{}", uuid::Uuid::new_v4()));
    let path = dir.join("journal.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    journal
        .write_session_start("arcus", "synthetic", "pair", JournalNs(1))
        .unwrap();
    let before = crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap();
    journal
        .append(&aleph_exec::ExecutionJournalRecord::IntentAccepted202 {
            client_id: "late".into(),
            order_id: Some("oid".into()),
            journal_ns: JournalNs(2),
            http_status: Some(202),
            status: None,
        })
        .unwrap();
    drop(journal);
    let current = crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap();
    assert_eq!(current.unresolved.len(), 1);
    for observed in [&before, &current] {
        assert!(
            reconcile_verified_flat_journal(&path, observed, "flat".into(), JournalNs(3)).is_err()
        );
    }
    assert_eq!(
        crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap(),
        current
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portfolio_flatten_reconciles_unverified_shutdown_without_unresolved_orders_once() {
    let dir = std::env::temp_dir().join(format!("pf_flat_{}", uuid::Uuid::new_v4()));
    let path = dir.join("journal.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    journal
        .write_session_start("arcus", "synthetic", "pair", JournalNs(1))
        .unwrap();
    journal
        .write_shutdown_unverified("cancel unknown", JournalNs(2))
        .unwrap();
    journal
        .write_shutdown_unverified("residual", JournalNs(3))
        .unwrap();
    drop(journal);
    for expected in [true, false] {
        let observed = crate::runtime::RecoveryJournal::inspect_recovery(&path).unwrap();
        assert_eq!(
            reconcile_verified_flat_journal(
                &path,
                &observed,
                "attributed and flat".into(),
                JournalNs(4)
            )
            .unwrap(),
            expected
        );
    }
    BasisJournal::check_clean_restart(&path).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

fn stale_equity_fixture() -> (std::path::PathBuf, ArcusXyzPortfolioConfig, [String; 2]) {
    let dir = std::env::temp_dir().join(format!("pf_verified_recovery_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mut config = ArcusXyzPortfolioConfig {
        portfolio_max_notional_usd: 150.0,
        base: example_cfg(),
        symbols: Vec::new(),
    };
    config.base.daily_loss_state_path = dir.join("daily_loss.json");
    config.base.allocated_capital_usd = 150.0;
    config.base.daily_loss_limit_pct = 0.033;
    fs::write(&config.base.daily_loss_state_path, "{}").unwrap();
    let scopes = ["synthetic_arc".to_owned(), "synthetic_hl".to_owned()];
    let mut tracker = ArcusLegPnlTracker::new(Decimal::ZERO, None);
    tracker.record_fill(true, Decimal::new(2, 1), Decimal::new(100, 0), 0.0005);
    let basis = PortfolioEquityBasis {
        scope: PortfolioEquityBasis::scope_for(&config, &scopes),
        allocated: config.base.allocated_capital_usd,
        limit_pct: config.base.daily_loss_limit_pct,
        initial_hl_equity: Decimal::new(68, 0),
        arc_trackers: BTreeMap::from([(37_u16, tracker)]),
        unattributed_arcus_positions: BTreeMap::new(),
        verified_recovery_clients: BTreeMap::new(),
    };
    assert!(
        !serde_json::to_string(&basis)
            .unwrap()
            .contains("unattributed_arcus_positions")
    );
    basis.persist(&config).unwrap();
    (dir, config, scopes)
}

fn synthetic_terminal() -> VerifiedArcusCloseFill {
    let intent = ArcusLegIntent {
        market_id: 37,
        client_id: "synthetic-close".into(),
        side: ArcusSide::Sell,
        qty: Decimal::new(2, 1),
        limit_price: Decimal::new(98, 0),
        sent_at_us: 10_000_000,
        prev_inv_arc: Decimal::new(2, 1),
    };
    let accepted = classify_arcus_submit(
        &Ok(OrderReceipt {
            http_status: 202,
            status: "accepted".into(),
            order_id: Some("synthetic-order".into()),
            client_id: Some(intent.client_id.clone()),
            rejection_reason: None,
        }),
        &intent.client_id,
    );
    let order = Order {
        order_id: "synthetic-order".into(),
        client_id: Some(intent.client_id.clone()),
        market_id: intent.market_id,
        side: intent.side,
        status: "filled".into(),
        price: intent.limit_price,
        cancel_reason: None,
        original_size: intent.qty,
        remaining_size: Decimal::ZERO,
        created_at: Some(10_000_100),
        updated_at: 10_010_000,
    };
    let fill = Fill {
        trade_id: "synthetic-fill".into(),
        order_id: order.order_id.clone(),
        client_id: Some(intent.client_id.clone()),
        market_id: intent.market_id,
        side: ArcusSide::Sell,
        size: intent.qty,
        price: Decimal::new(102, 0),
        fee: Decimal::new(3, 3),
        role: "TAKER".into(),
        created_at: 10_010_000,
    };
    assert!(
        verify_arcus_leg_terminal(
            &intent,
            &accepted,
            Some(&order),
            &[],
            &[],
            &[],
            Decimal::ZERO,
        )
        .unwrap()
        .is_none()
    );
    let terminal = verify_arcus_leg_terminal(
        &intent,
        &accepted,
        Some(&order),
        &[],
        &[],
        &[fill],
        Decimal::ZERO,
    )
    .unwrap();
    assert!(terminal.is_some());
    VerifiedArcusCloseFill {
        side: ArcusSide::Sell,
        client_id: intent.client_id,
        quote_asset: "USD".to_owned(),
        proof: terminal.unwrap(),
    }
}

#[test]
fn verified_recovery_uses_actual_execution_price_and_fee_idempotently() {
    let (dir, config, scopes) = stale_equity_fixture();
    let markets = BTreeSet::from([37]);
    let closes = BTreeMap::from([(37_u16, synthetic_terminal())]);
    let become_flat =
        reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &closes).unwrap();
    assert_eq!(become_flat.verified_fill_markets, [37]);
    assert!(become_flat.unattributed_markets.is_empty());
    let checkpoint = PortfolioEquityBasis::path(&config);
    let persisted = fs::read(&checkpoint).unwrap();
    let retry = reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &closes).unwrap();
    assert!(retry.verified_fill_markets.is_empty() && retry.unattributed_markets.is_empty());
    assert_eq!(persisted, fs::read(checkpoint).unwrap());
    let (state, created) =
        PortfolioEquityBasis::read(&config, &scopes, Decimal::new(68, 0), &[37]).unwrap();
    assert!(!created);
    let tracker = state.tracker_clone(37);
    assert!(tracker.position().is_zero());
    assert!((tracker.realized_pnl_usd() - 0.4).abs() < 1e-12);
    assert!((tracker.estimated_fees_usd() - 0.013).abs() < 1e-12);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn verified_recovery_preflat_keeps_cash_unattributed_and_retains_original_cost() {
    let (dir, config, scopes) = stale_equity_fixture();
    let markets = BTreeSet::from([37]);
    let no_closes = BTreeMap::new();
    let outcome =
        reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &no_closes).unwrap();
    assert_eq!(outcome.unattributed_markets, [37]);
    assert!(outcome.verified_fill_markets.is_empty());
    let checkpoint = PortfolioEquityBasis::path(&config);
    let persisted = fs::read(&checkpoint).unwrap();
    let state: PortfolioEquityBasis = serde_json::from_slice(&persisted).unwrap();
    let tracker = state.tracker_clone(37);
    assert!(tracker.position().is_zero());
    assert_eq!(tracker.realized_pnl_usd(), 0.0);
    assert!((tracker.estimated_fees_usd() - 0.01).abs() < 1e-12);
    let before = &state.unattributed_arcus_positions[&37];
    assert_eq!(before.position(), Decimal::new(2, 1));
    assert_eq!(before.avg_cost(), Decimal::new(100, 0));
    let err = PortfolioEquityBasis::read(&config, &scopes, Decimal::new(68, 0), &[37])
        .err()
        .unwrap();
    assert!(err.to_string().contains("unattributed Arcus closes"));
    let retry = reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &no_closes).unwrap();
    assert_eq!(retry.unattributed_markets, [37]);
    assert_eq!(persisted, fs::read(checkpoint).unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn verified_recovery_rejects_foreign_scope_and_marks_mismatched_quantity_unknown() {
    let (dir, config, scopes) = stale_equity_fixture();
    let checkpoint = PortfolioEquityBasis::path(&config);
    let original = fs::read(&checkpoint).unwrap();
    let mut wrong_size = synthetic_terminal();
    wrong_size.proof.filled_qty = Decimal::new(1, 1);
    let closes = BTreeMap::from([(37_u16, wrong_size)]);
    let markets = BTreeSet::from([37]);
    let other = ["other_arc".to_owned(), "synthetic_hl".to_owned()];
    assert!(reconcile_flat_equity_on_recovery(&config, &other, &markets, &closes).is_err());
    assert!(
        reconcile_flat_equity_on_recovery(&config, &scopes, &BTreeSet::from([99]), &closes)
            .is_err()
    );
    assert_eq!(original, fs::read(&checkpoint).unwrap());
    let result = reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &closes).unwrap();
    assert!(result.verified_fill_markets.is_empty());
    assert_eq!(result.unattributed_markets, [37]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn verified_recovery_records_the_proven_market_but_keeps_a_mixed_batch_closed() {
    let (dir, config, scopes) = stale_equity_fixture();
    let checkpoint = PortfolioEquityBasis::path(&config);
    let mut state: PortfolioEquityBasis =
        serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
    state.update_tracker(81, state.tracker_clone(37));
    state.persist(&config).unwrap();
    let markets = BTreeSet::from([37, 81]);
    let closes = BTreeMap::from([(37, synthetic_terminal())]);
    let outcome = reconcile_flat_equity_on_recovery(&config, &scopes, &markets, &closes).unwrap();
    assert_eq!(outcome.verified_fill_markets, [37]);
    assert_eq!(outcome.resynced_flat_markets, [81]);
    assert_eq!(outcome.unattributed_markets, [81]);
    let persisted = fs::read(&checkpoint).unwrap();
    let state: PortfolioEquityBasis = serde_json::from_slice(&persisted).unwrap();
    assert!((state.tracker_clone(37).realized_pnl_usd() - 0.4).abs() < 1e-12);
    assert_eq!(state.tracker_clone(81).realized_pnl_usd(), 0.0);
    assert_eq!(
        state.unattributed_arcus_positions[&81].position(),
        Decimal::new(2, 1)
    );
    assert!(PortfolioEquityBasis::read(&config, &scopes, Decimal::new(68, 0), &[37, 81]).is_err());
    fs::remove_dir_all(dir).unwrap();
}
