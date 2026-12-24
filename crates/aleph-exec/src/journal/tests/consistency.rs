use super::*;
use ExecutionJournalRecord as Record;

fn start(session_epoch: u16) -> Record {
    Record::SessionStart {
        session_epoch,
        venue: "synthetic".into(),
        track: "fixture".into(),
        symbol: "slot".into(),
        journal_ns: JournalNs(1),
        context: None,
    }
}

fn unverified(session_epoch: u16) -> Record {
    Record::ShutdownUnverified {
        session_epoch,
        reason: "synthetic".into(),
        unresolved_count: 0,
        journal_ns: JournalNs(2),
        positions: None,
    }
}

fn recovery(recovered_epoch: u16) -> Record {
    Record::RecoveryReconciled {
        recovered_epoch,
        resolved_client_ids: vec!["same".into()],
        venues: vec!["synthetic".into()],
        evidence: "synthetic".into(),
        journal_ns: JournalNs(5),
    }
}

fn append_fixture(path: &Path, record: &Record) {
    let mut bytes = serde_json::to_vec(record).unwrap();
    bytes.push(b'\n');
    append_raw(path, &bytes);
}

#[test]
fn both_readers_reject_invalid_session_transitions_before_allocating_an_epoch() {
    let clean = Record::CleanShutdown {
        session_epoch: 2,
        journal_ns: JournalNs(6),
    };
    for malformed in [
        vec![start(1), unverified(1), start(2), clean.clone()],
        vec![start(1), unverified(2)],
        vec![start(1), recovery(2)],
        vec![start(1), unverified(1), recovery(2)],
        vec![pending("orphan"), terminal("orphan")],
        vec![accepted("orphan"), terminal("orphan")],
        vec![
            start(2),
            clean,
            accepted("late"),
            start(3),
            terminal("late"),
        ],
    ] {
        let path = temp_journal_path("malformed");
        fs::File::create(&path).unwrap();
        for record in malformed {
            append_fixture(&path, &record);
        }
        assert!(RecoveryJournal::inspect_recovery(&path).is_err());
        assert!(scan_journal(&path).is_err());
        assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
        assert!(!epoch_sidecar_path(&path).exists());
        cleanup(&path);
    }
}

#[test]
fn conflicting_requests_survive_terminal_cancel_and_legacy_clean_shutdown() {
    let path = temp_journal_path("pending_conflict");
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    journal.append(&start(1)).unwrap();
    let mut changed = pending("same");
    if let Record::IntentPendingCreate { qty, .. } = &mut changed {
        *qty = "2".into();
    }
    journal.append(&pending("same")).unwrap();
    journal.append(&changed).unwrap();
    journal.append(&terminal("same")).unwrap();
    journal
        .append(&Record::IntentCancelledLocally {
            client_id: "same".into(),
            reason: "synthetic".into(),
            journal_ns: JournalNs(4),
        })
        .unwrap();
    assert!(journal.is_unresolved("same"));
    assert!(journal.write_clean_shutdown(JournalNs(5)).is_err());
    drop(journal);
    append_fixture(
        &path,
        &Record::CleanShutdown {
            session_epoch: 1,
            journal_ns: JournalNs(6),
        },
    );
    assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
    let snapshot = RecoveryJournal::inspect_recovery(&path).unwrap();
    assert_eq!(snapshot.unresolved["same"].pending, Some(pending("same")));
    assert!(snapshot.unresolved["same"].conflicting);
    assert_eq!(
        scan_journal(&path).unwrap().recovery.unresolved,
        snapshot.unresolved
    );
    assert!(
        ExecutionJournal::record_reconciled_recovery(
            &path,
            &synthetic_proof(&["same"]),
            JournalNs(7)
        )
        .is_err()
    );
    cleanup(&path);
}

#[test]
fn recovery_record_cannot_erase_conflicting_acks() {
    let path = temp_journal_path("ack_conflict");
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    journal.append(&start(1)).unwrap();
    for oid in ["one", "two"] {
        journal
            .append(&Record::IntentAccepted202 {
                client_id: "same".into(),
                order_id: Some(oid.into()),
                journal_ns: JournalNs(3),
                http_status: Some(202),
                status: None,
            })
            .unwrap();
    }
    drop(journal);
    append_fixture(&path, &recovery(1));
    let snapshot = RecoveryJournal::inspect_recovery(&path).unwrap();
    assert_eq!(snapshot.dirty_epoch, Some(1));
    assert!(snapshot.unresolved["same"].conflicting);
    assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
    cleanup(&path);
}

#[test]
fn append_rejects_wrong_epochs_and_direct_recovery_without_mutating_the_journal() {
    let path = temp_journal_path("raw_append");
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    journal.append(&start(1)).unwrap();
    let original = fs::read(&path).unwrap();
    for record in [
        unverified(2),
        Record::CleanShutdown {
            session_epoch: 2,
            journal_ns: JournalNs(4),
        },
        recovery(1),
        recovery(2),
    ] {
        assert!(journal.append(&record).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    journal.append(&pending("same")).unwrap();
    journal.append(&pending("same")).unwrap();
    journal.append(&terminal("same")).unwrap();
    journal.write_clean_shutdown(JournalNs(5)).unwrap();
    drop(journal);
    assert!(ExecutionJournal::check_clean_restart(&path).is_ok());
    cleanup(&path);
}

#[test]
fn io_failed_poison_latch_blocks_subsequent_writes_and_clean_shutdown() {
    let path = temp_journal_path("io_poison_latch");
    {
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("arcus", "pair_basis", "NVDA-USD", JournalNs(10))
            .unwrap();
    }
    // Open read-only so the first write fails with EBADF and latches `io_failed`.
    let ro_file = OpenOptions::new().read(true).open(&path).unwrap();
    let mut poisoned = ExecutionJournal::from_locked(ro_file, 1);
    let first_err = poisoned.append(&pending("cid-poison-1")).unwrap_err();
    assert!(
        !first_err.to_string().contains("poisoned"),
        "initial failure should report underlying I/O error: {first_err:#}"
    );
    let second_err = poisoned.append(&pending("cid-poison-2")).unwrap_err();
    assert!(
        second_err
            .to_string()
            .contains("execution journal poisoned after prior I/O failure"),
        "{second_err:#}"
    );
    let close_err = poisoned.write_clean_shutdown(JournalNs(20)).unwrap_err();
    assert!(
        close_err
            .to_string()
            .contains("execution journal poisoned after prior I/O failure"),
        "{close_err:#}"
    );
    cleanup(&path);
}
