use super::*;

#[test]
fn pair_basis_checked_conflict_requires_unchanged_journal_and_bound_intent() {
    let path = temp_journal_path("checked_pair_basis_conflict");
    let mark = |snapshot: &JournalRecoverySnapshot, cid| {
        RecoveryJournal::record_pair_basis_conflict_checked(&path, snapshot, cid, JournalNs(4))
    };
    let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    j.write_session_start("arcus", "pair_basis_flatten", "slot", JournalNs(1))
        .unwrap();
    j.append(&pending("bound")).unwrap();
    let old = RecoveryJournal::inspect_recovery(&path).unwrap();
    assert!(mark(&old, "bound").is_err(), "writer holds lock");
    drop(j);
    append_raw(&path, b"\n");
    let before = fs::read(&path).unwrap();
    assert!(mark(&old, "bound").is_err(), "digest changed");
    let current = RecoveryJournal::inspect_recovery(&path).unwrap();
    assert!(mark(&current, "absent").is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    mark(&current, "bound").unwrap();
    let blocked = RecoveryJournal::inspect_recovery(&path).unwrap();
    assert!(blocked.unresolved["bound"].conflicting);
    assert!(!blocked.last_record_is_clean_shutdown);
    assert!(mark(&blocked, "bound").is_err());
    assert!(ExecutionJournal::check_clean_restart(&path).is_err());
    cleanup(&path);
}

#[test]
fn pair_basis_conflict_survives_late_terminal_and_recovery_with_or_without_oid() {
    for oid in [None, Some("real-oid".to_owned())] {
        let path = temp_journal_path("pair_basis_conflict");
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("synthetic", "fixture", "slot", JournalNs(1))
            .unwrap();
        j.append(&pending("same")).unwrap();
        j.append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: "same".into(),
            order_id: oid.clone(),
            http_status: None,
            status: Some(PAIR_BASIS_RECEIPT_CONFLICT.into()),
            journal_ns: JournalNs(3),
        })
        .unwrap();
        j.append(&terminal("same")).unwrap();
        assert!(j.is_unresolved("same"));
        assert!(j.write_clean_shutdown(JournalNs(5)).is_err());
        drop(j);
        let snapshot = RecoveryJournal::inspect_recovery(&path).unwrap();
        assert!(snapshot.unresolved["same"].conflicting);
        assert_eq!(snapshot.unresolved["same"].order_id, oid);
        assert!(
            ExecutionJournal::record_reconciled_recovery(
                &path,
                &synthetic_proof(&["same"]),
                JournalNs(6)
            )
            .is_err()
        );
        cleanup(&path);
    }
}

#[test]
fn conflicting_order_ids_cannot_be_cleared_by_terminal_or_local_cancel() {
    use ExecutionJournalRecord as R;
    let ack = |oid: &str| R::IntentAccepted202 {
        client_id: "same".into(),
        order_id: Some(oid.into()),
        journal_ns: JournalNs(3),
        http_status: Some(202),
        status: None,
    };
    for last in [
        terminal("same"),
        R::IntentCancelledLocally {
            client_id: "same".into(),
            reason: "synthetic".into(),
            journal_ns: JournalNs(4),
        },
    ] {
        let path = temp_journal_path("conflicting_acks");
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("synthetic", "fixture", "slot", JournalNs(1))
            .unwrap();
        for record in [pending("same"), ack("one"), ack("other"), last] {
            j.append(&record).unwrap();
        }
        assert!(j.is_unresolved("same"));
        assert!(j.write_clean_shutdown(JournalNs(5)).is_err());
        drop(j);
        // A legacy writer may already have marked this session clean.
        let mut clean = serde_json::to_vec(&R::CleanShutdown {
            session_epoch: 1,
            journal_ns: JournalNs(5),
        })
        .unwrap();
        clean.push(b'\n');
        append_raw(&path, &clean);
        assert!(ExecutionJournal::check_clean_restart(&path).is_err());
        let snapshot = RecoveryJournal::inspect_recovery(&path).unwrap();
        assert!(snapshot.last_record_is_clean_shutdown);
        assert!(snapshot.unresolved["same"].conflicting);
        assert!(
            ExecutionJournal::record_reconciled_recovery(
                &path,
                &synthetic_proof(&["same"]),
                JournalNs(6)
            )
            .is_err()
        );
        cleanup(&path);
    }
}
