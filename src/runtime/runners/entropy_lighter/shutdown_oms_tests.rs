use super::settle_oms_order_reconciled;
use aleph_domain::{LatencyTrace, MonotonicNs, VenueId, VenueMarketId};
use aleph_exec::{OmsCreateRequest, OmsSide, OmsTimeInForce, UnifiedOms};
use rust_decimal::Decimal;

#[test]
fn shutdown_terminal_fill_uses_original_venue_and_is_idempotent() {
    for venue in [
        VenueId::ARCUS,
        VenueId::TRADE_XYZ,
        VenueId::ENTROPY,
        VenueId::LIGHTER_CORE,
    ] {
        let mut oms = UnifiedOms::new();
        oms.submit_create(OmsCreateRequest {
            client_id: "owned".into(),
            venue_id: venue,
            market_id: VenueMarketId(9),
            side: OmsSide::Sell,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: true,
            price: Decimal::TEN,
            qty: Decimal::ONE,
            trace: LatencyTrace::new(),
        })
        .unwrap();
        for _ in 0..2 {
            settle_oms_order_reconciled(
                &mut oms,
                "owned",
                Some("42"),
                false,
                Decimal::ONE,
                Decimal::TEN,
                MonotonicNs(123),
            );
        }
        let order = oms.get_by_order_id(venue, "42").unwrap();
        assert_eq!(order.filled_qty, Decimal::ONE);
        assert_eq!(order.remaining_qty, Decimal::ZERO);
        if venue != VenueId::ENTROPY {
            assert!(oms.get_by_order_id(VenueId::ENTROPY, "42").is_none());
        }
    }
}

#[test]
fn journaled_dispatch_persists_the_venue_and_restart_blocks_the_unresolved_intent() {
    use super::journal_reserved_leg;
    use crate::execution::PreTradeRiskPipeline;
    use crate::strategy::sequential_basis::{
        EntropyLighterConfig, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
    };
    use aleph_domain::{JournalNs, SizeLots, VirtualClock};
    use aleph_exec::{
        DraftIntent, ExecutionIntentKind, ExecutionJournal, ExecutionJournalRecord,
        ExposureReservationLedger,
    };
    for (dex, coin, name, venue) in [
        ("arcus", "TEST", "arcus", VenueId::ARCUS),
        ("xyz", "xyz:TEST", "trade_xyz", VenueId::TRADE_XYZ),
        ("io", "io:TEST", "entropy", VenueId::ENTROPY),
    ] {
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: coin.into(),
            ..Default::default()
        };
        let engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 12, 1).unwrap();
        let path =
            std::env::temp_dir().join(format!("aleph-journal-{}.ndjson", uuid::Uuid::new_v4()));
        let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
        journal
            .append(&engine.session_start_journal_record(1, 1))
            .unwrap();
        let ledger = std::sync::Arc::new(ExposureReservationLedger::new(SizeLots::new(2)));
        let mut risk = PreTradeRiskPipeline::new(100.0).unwrap();
        let clock = VirtualClock::new(1000);
        for (leg, cid, expected, tif, reduce_only) in [
            (
                SequentialLeg::Entropy,
                "primary",
                venue,
                OmsTimeInForce::Alo,
                false,
            ),
            (
                SequentialLeg::Lighter,
                "hedge",
                VenueId::LIGHTER_CORE,
                OmsTimeInForce::Ioc,
                true,
            ),
        ] {
            let intent = DraftIntent {
                client_id: cid.to_owned(),
                venue_id: engine.venue_id_for(leg),
                market_id: VenueMarketId(12),
                side: OmsSide::Buy,
                time_in_force: tif,
                reduce_only,
                price: Decimal::TEN,
                qty: Decimal::ONE,
                lots: SizeLots::new(1),
                intent_kind: if reduce_only {
                    ExecutionIntentKind::ReduceOnlyExit
                } else {
                    ExecutionIntentKind::RiskIncreasingEntry
                },
                projected_exposure_usd: 10.0,
                trace: LatencyTrace::new(),
            };
            let mut wrong = intent.clone();
            wrong.venue_id = VenueId::BINANCE;
            wrong.client_id = "out-of-route".to_owned();
            let rejected = wrong
                .reserve_risk(&mut risk, &ledger, false, true, true, &clock)
                .unwrap();
            assert!(journal_reserved_leg(&engine, rejected, &mut journal, JournalNs(2)).is_err());
            assert_eq!(ledger.reserved_lots(), SizeLots::new(0));
            assert!(!journal.is_unresolved("out-of-route"));
            let reserved = intent
                .reserve_risk(&mut risk, &ledger, false, true, true, &clock)
                .unwrap();
            let written =
                journal_reserved_leg(&engine, reserved, &mut journal, JournalNs(2)).unwrap();
            assert_eq!(written.draft().venue_id, expected);
            assert!(journal.is_unresolved(cid));
        }
        drop(journal);
        let data = std::fs::read_to_string(&path).unwrap();
        let pending: Vec<_> = data
            .lines()
            .map(|s| serde_json::from_str::<ExecutionJournalRecord>(s).unwrap())
            .filter_map(|row| match row {
                ExecutionJournalRecord::IntentPendingCreate { venue, kind, .. } => {
                    Some((venue, kind))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            pending,
            vec![
                (name.to_owned(), Some("sequential_alo".into())),
                ("lighter".into(), Some("reduce_only_ioc".into()))
            ]
        );
        assert!(ExecutionJournal::check_clean_restart(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn legacy_wal_recovery_blocks_until_reconciled_and_advances_to_route_venue() {
    use crate::strategy::sequential_basis::{
        EntropyLighterConfig, SequentialBasisEngine, SequentialLegConstraints,
    };
    use aleph_domain::JournalNs;
    use aleph_exec::{ExecutionJournal, ExecutionJournalRecord, ReconciledRecovery};

    for (dex, coin, expected_pair) in [
        ("arcus", "TEST", "arcus_x_lighter"),
        ("xyz", "xyz:TEST", "trade_xyz_x_lighter"),
    ] {
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: coin.into(),
            ..Default::default()
        };
        let engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 12, 1).unwrap();
        let path = std::env::temp_dir().join(format!(
            "aleph-legacy-wal-{dex}-{}.ndjson",
            uuid::Uuid::new_v4()
        ));
        let sidecar = aleph_exec::epoch_sidecar_path(&path);

        // Pre-W7 WAL wrote "entropy_x_lighter" / "entropy" even on arcus and trade_xyz routes.
        let mut legacy = ExecutionJournal::open_and_check_restart(&path).unwrap();
        legacy
            .append(&ExecutionJournalRecord::SessionStart {
                session_epoch: 1,
                venue: "entropy_x_lighter".into(),
                track: "sequential_basis".into(),
                symbol: format!("{coin}/TEST"),
                journal_ns: JournalNs(1),
                context: None,
            })
            .unwrap();
        legacy
            .append(&ExecutionJournalRecord::IntentPendingCreate {
                client_id: "legacy-leg1".into(),
                venue: "entropy".into(),
                market_id: 12,
                side: "buy".into(),
                qty: "1".into(),
                price: "10".into(),
                journal_ns: JournalNs(2),
                kind: Some("sequential_ioc".into()),
            })
            .unwrap();
        drop(legacy);

        assert!(ExecutionJournal::check_clean_restart(&path).is_err());

        let summary = ExecutionJournal::record_reconciled_recovery(
            &path,
            &ReconciledRecovery {
                recovered_epoch: 1,
                resolved_client_ids: vec!["legacy-leg1".into()],
                venues: vec![dex.into(), "lighter".into()],
                evidence: "offline_test_verified_flat".into(),
            },
            JournalNs(10),
        )
        .unwrap();
        assert_eq!(summary.next_session_epoch, 2);

        let mut reopened = ExecutionJournal::open_and_check_restart(&path).unwrap();
        assert_eq!(reopened.session_epoch(), 2);
        let start = engine.session_start_journal_record(2, 20);
        assert!(matches!(
            &start,
            ExecutionJournalRecord::SessionStart { venue, .. } if venue == expected_pair
        ));
        reopened.append(&start).unwrap();
        reopened
            .append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch: 2,
                journal_ns: JournalNs(30),
            })
            .unwrap();
        drop(reopened);

        let next = ExecutionJournal::check_clean_restart(&path).unwrap();
        assert_eq!(next.next_session_epoch, 3);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&sidecar);
    }
}

#[test]
fn reduce_only_exit_bypasses_entry_blockers_and_journals_route_venue() {
    use super::journal_reserved_leg;
    use crate::execution::PreTradeRiskPipeline;
    use crate::strategy::sequential_basis::{
        EntropyLighterConfig, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
    };
    use aleph_domain::{JournalNs, SizeLots, VirtualClock};
    use aleph_exec::{
        DraftIntent, ExecutionIntentKind, ExecutionJournal, ExecutionJournalRecord,
        ExposureReservationLedger,
    };

    for (dex, coin, expected_name) in [
        ("arcus", "TEST", "arcus"),
        ("xyz", "xyz:TEST", "trade_xyz"),
        ("io", "io:TEST", "entropy"),
    ] {
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: coin.into(),
            ..Default::default()
        };
        let engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 12, 1).unwrap();
        let path = std::env::temp_dir().join(format!(
            "aleph-reduce-only-{dex}-{}.ndjson",
            uuid::Uuid::new_v4()
        ));
        let sidecar = aleph_exec::epoch_sidecar_path(&path);
        let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
        journal
            .append(&engine.session_start_journal_record(1, 1))
            .unwrap();
        let ledger = std::sync::Arc::new(ExposureReservationLedger::new(SizeLots::new(1)));
        let mut risk = PreTradeRiskPipeline::new(10.0).unwrap();
        let clock = VirtualClock::new(1_000);

        let reduce_only_intent = DraftIntent {
            client_id: "ro-primary".to_owned(),
            venue_id: engine.venue_id_for(SequentialLeg::Entropy),
            market_id: VenueMarketId(12),
            side: OmsSide::Sell,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: true,
            price: Decimal::TEN,
            qty: Decimal::ONE,
            lots: SizeLots::new(5), // exceeds cap, exempt because ReduceOnlyExit
            intent_kind: ExecutionIntentKind::ReduceOnlyExit,
            projected_exposure_usd: 500.0, // exceeds max_exposure_usd, exempt
            trace: LatencyTrace::new(),
        };
        let reserved = reduce_only_intent
            .reserve_risk(&mut risk, &ledger, true, false, false, &clock)
            .expect("reduce-only exit must bypass daily loss, DMS, budget, and exposure caps");
        let journaled =
            journal_reserved_leg(&engine, reserved, &mut journal, JournalNs(2)).unwrap();
        assert!(journaled.draft().reduce_only);
        assert!(journal.is_unresolved("ro-primary"));
        drop(journal);

        let raw = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<ExecutionJournalRecord> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(rows.iter().any(|r| matches!(
            r,
            ExecutionJournalRecord::IntentPendingCreate {
                client_id,
                venue,
                kind,
                ..
            } if client_id == "ro-primary"
                && venue == expected_name
                && kind.as_deref() == Some("reduce_only_ioc")
        )));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&sidecar);
    }
}
