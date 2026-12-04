use super::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_journal_path(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "alephtx_exec_journal_{name}_{}_{nanos}.jsonl",
        std::process::id()
    ))
}

fn cleanup(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(epoch_sidecar_path(path));
}

#[test]
fn persisted_epoch_prevents_cid_collision_and_202_stays_unresolved() {
    let path = temp_journal_path("epoch_202");
    {
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        assert_eq!(j.session_epoch(), 1);
        j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(10))
            .unwrap();
        let cid = j.next_arcus_client_order_id().unwrap();
        assert_eq!(cid.as_str(), "a-0001-000000000001");

        j.append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: cid.to_string(),
            venue: "arcus".into(),
            market_id: 15,
            side: "BUY".into(),
            qty: "1".into(),
            price: "100".into(),
            journal_ns: JournalNs(11),
            kind: None,
        })
        .unwrap();
        j.append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: cid.to_string(),
            order_id: Some("oid-1".into()),
            journal_ns: JournalNs(12),
            http_status: None,
            status: None,
        })
        .unwrap();

        assert!(j.write_clean_shutdown(JournalNs(13)).is_err());
    }
    assert!(ExecutionJournal::check_clean_restart(&path).is_err());

    {
        let file = lock_journal_file(&path).unwrap();
        let mut j = ExecutionJournal::from_locked(file, 1);
        j.append(&ExecutionJournalRecord::IntentTerminal {
            client_id: "a-0001-000000000001".into(),
            order_id: Some("oid-1".into()),
            status: "CANCELED".into(),
            filled_qty: "0".into(),
            avg_price: None,
            journal_ns: JournalNs(14),
            positions: None,
        })
        .unwrap();
        j.write_clean_shutdown(JournalNs(15)).unwrap();
    }

    let mut j2 = ExecutionJournal::open_and_check_restart(&path).unwrap();
    assert_eq!(j2.session_epoch(), 2);
    assert!(j2.next_arcus_client_order_id().is_err());
    j2.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(20))
        .unwrap();
    let cid2 = j2.next_arcus_client_order_id().unwrap();
    assert_eq!(cid2.as_str(), "a-0002-000000000001");
    cleanup(&path);
}

#[test]
fn unpaired_session_start_blocks_restart_even_without_unverified_record() {
    let path = temp_journal_path("unpaired_start");
    {
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(10))
            .unwrap();
    }
    let err = ExecutionJournal::check_clean_restart(&path)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unpaired SessionStart"));
    cleanup(&path);
}

#[test]
fn shutdown_unverified_blocks_restart() {
    let path = temp_journal_path("unverified");
    {
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(10))
            .unwrap();
        j.write_shutdown_unverified("HTTP 429 cooldown", JournalNs(20))
            .unwrap();
    }
    let err = ExecutionJournal::check_clean_restart(&path)
        .unwrap_err()
        .to_string();
    assert!(err.contains("prior shutdown unverified"));
    cleanup(&path);
}

#[test]
fn reconciled_recovery_clears_unverified_shutdown_only_with_full_coverage() {
    let path = temp_journal_path("recovery");
    {
        let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(10))
            .unwrap();
        j.append(&ExecutionJournalRecord::IntentAccepted202 {
            client_id: "a-0001-000000000001".into(),
            order_id: None,
            journal_ns: JournalNs(11),
            http_status: None,
            status: None,
        })
        .unwrap();
        j.write_shutdown_unverified("ws disconnect", JournalNs(20))
            .unwrap();
    }
    assert!(ExecutionJournal::check_clean_restart(&path).is_err());

    let mut proof = ReconciledRecovery {
        recovered_epoch: 1,
        resolved_client_ids: Vec::new(),
        venues: vec!["arcus".into()],
        evidence: "openOrders empty; fill watermark past session end".into(),
    };
    assert!(ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(30)).is_err());
    proof.resolved_client_ids = vec!["a-0001-000000000001".into()];
    proof.recovered_epoch = 2;
    assert!(ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(30)).is_err());
    proof.recovered_epoch = 1;
    let no_venue = ReconciledRecovery {
        venues: Vec::new(),
        ..proof.clone()
    };
    assert!(ExecutionJournal::record_reconciled_recovery(&path, &no_venue, JournalNs(30)).is_err());
    assert!(ExecutionJournal::check_clean_restart(&path).is_err());

    let summary =
        ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(31)).unwrap();
    assert_eq!(summary.next_session_epoch, 2);
    let j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    assert_eq!(j.session_epoch(), 2);
    drop(j);
    assert!(ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(32)).is_err());
    cleanup(&path);
}

fn pending(cid: &str) -> ExecutionJournalRecord {
    ExecutionJournalRecord::IntentPendingCreate {
        client_id: cid.into(),
        venue: "arcus".into(),
        market_id: 15,
        side: "BUY".into(),
        qty: "1".into(),
        price: "100".into(),
        journal_ns: JournalNs(1),
        kind: None,
    }
}

fn accepted(cid: &str) -> ExecutionJournalRecord {
    ExecutionJournalRecord::IntentAccepted202 {
        client_id: cid.into(),
        order_id: None,
        journal_ns: JournalNs(2),
        http_status: None,
        status: None,
    }
}

fn terminal(cid: &str) -> ExecutionJournalRecord {
    ExecutionJournalRecord::IntentTerminal {
        client_id: cid.into(),
        order_id: None,
        status: "CANCELED".into(),
        filled_qty: "0".into(),
        avg_price: None,
        journal_ns: JournalNs(3),
        positions: None,
    }
}

#[test]
fn unresolved_count_is_keyed_by_client_id() {
    let path = temp_journal_path("unresolved_keyed");
    let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(1))
        .unwrap();
    j.append(&accepted("a")).unwrap();
    assert_eq!(j.unresolved_count(), 1);
    j.append(&pending("a")).unwrap();
    j.append(&pending("b")).unwrap();
    assert_eq!(j.unresolved_count(), 2);
    j.append(&terminal("a")).unwrap();
    j.append(&terminal("a")).unwrap();
    j.append(&ExecutionJournalRecord::IntentCancelledLocally {
        client_id: "a".into(),
        reason: "dup".into(),
        journal_ns: JournalNs(4),
    })
    .unwrap();
    assert_eq!(j.unresolved_count(), 1);
    assert!(j.is_unresolved("b"));
    assert!(!j.is_unresolved("a"));
    j.append(&terminal("zzz")).unwrap();
    assert_eq!(j.unresolved_count(), 1);
    drop(j);
    cleanup(&path);
}

#[test]
fn client_ids_require_durable_session_start_and_one_start_per_process() {
    let path = temp_journal_path("cid_session");
    let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    assert!(j.next_arcus_client_order_id().is_err());
    assert!(
        j.append(&ExecutionJournalRecord::SessionStart {
            session_epoch: 7,
            venue: "arcus".into(),
            track: "t".into(),
            symbol: "s".into(),
            journal_ns: JournalNs(1),
            context: None,
        })
        .is_err()
    );
    assert!(j.next_arcus_client_order_id().is_err());
    j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(2))
        .unwrap();
    assert_eq!(
        j.next_arcus_client_order_id().unwrap().as_str(),
        "a-0001-000000000001"
    );
    assert!(
        j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(3))
            .is_err()
    );
    j.write_clean_shutdown(JournalNs(4)).unwrap();
    drop(j);
    assert!(ExecutionJournal::check_clean_restart(&path).is_ok());
    cleanup(&path);
}

fn write_clean_session(path: &Path) {
    let mut j = ExecutionJournal::open_and_check_restart(path).unwrap();
    j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(1))
        .unwrap();
    j.write_clean_shutdown(JournalNs(2)).unwrap();
}

fn append_raw(path: &Path, bytes: &[u8]) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn torn_final_line_blocks_restart_until_operator_truncates_it() {
    let path = temp_journal_path("torn_tail");
    write_clean_session(&path);
    let clean_len = fs::metadata(&path).unwrap().len();
    append_raw(&path, br#"{"event":"session_start","session_epo"#);

    let err = ExecutionJournal::check_clean_restart(&path).unwrap_err();
    let torn = err
        .downcast_ref::<TornJournalTail>()
        .expect("distinct torn-tail condition")
        .clone();
    assert_eq!(torn.offset, clean_len);
    assert_eq!(torn.line_no, 3);
    assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
    let proof = ReconciledRecovery {
        recovered_epoch: 1,
        resolved_client_ids: Vec::new(),
        venues: vec!["arcus".into()],
        evidence: "synthetic".into(),
    };
    assert!(ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(9)).is_err());
    let wrong = TornJournalTail {
        len: torn.len + 1,
        ..torn.clone()
    };
    assert!(ExecutionJournal::truncate_torn_tail(&path, &wrong).is_err());
    assert_eq!(fs::metadata(&path).unwrap().len(), clean_len + torn.len);

    ExecutionJournal::truncate_torn_tail(&path, &torn).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), clean_len);
    let summary = ExecutionJournal::check_clean_restart(&path).unwrap();
    assert_eq!(summary.next_session_epoch, 2);
    assert!(ExecutionJournal::truncate_torn_tail(&path, &torn).is_err());
    cleanup(&path);
}

#[test]
fn corruption_before_the_tail_stays_a_hard_error() {
    let path = temp_journal_path("mid_corrupt");
    write_clean_session(&path);
    append_raw(&path, b"{not json}\n");
    let err = ExecutionJournal::check_clean_restart(&path).unwrap_err();
    assert!(err.downcast_ref::<TornJournalTail>().is_none());
    assert!(format!("{err:#}").contains("corrupt journal"));
    append_raw(&path, b"{\"event\":");
    let err = ExecutionJournal::check_clean_restart(&path).unwrap_err();
    assert!(err.downcast_ref::<TornJournalTail>().is_none());
    let fake = TornJournalTail {
        path: path.clone(),
        line_no: 4,
        offset: 0,
        len: 0,
    };
    assert!(ExecutionJournal::truncate_torn_tail(&path, &fake).is_err());
    cleanup(&path);
}

#[test]
fn parsable_final_line_without_newline_is_terminated_on_open() {
    let path = temp_journal_path("no_newline");
    write_clean_session(&path);
    let len = fs::metadata(&path).unwrap().len();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(len - 1)
        .unwrap();
    let summary = ExecutionJournal::check_clean_restart(&path).unwrap();
    assert!(summary.missing_final_newline);
    let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(3))
        .unwrap();
    j.write_clean_shutdown(JournalNs(4)).unwrap();
    drop(j);
    let summary = ExecutionJournal::check_clean_restart(&path).unwrap();
    assert_eq!(summary.next_session_epoch, 3);
    assert!(!summary.missing_final_newline);
    cleanup(&path);
}

#[test]
fn deleting_the_journal_never_reuses_a_session_epoch() {
    let path = temp_journal_path("epoch_sidecar");
    let sidecar = epoch_sidecar_path(&path);
    write_clean_session(&path);
    write_clean_session(&path);
    assert_eq!(fs::read_to_string(&sidecar).unwrap().trim(), "2");

    drop(ExecutionJournal::open_and_check_restart(&path).unwrap());
    assert_eq!(fs::read_to_string(&sidecar).unwrap().trim(), "3");

    fs::remove_file(&path).unwrap();
    let summary = ExecutionJournal::check_clean_restart(&path).unwrap();
    assert_eq!(summary.next_session_epoch, 4);
    let mut j = ExecutionJournal::open_and_check_restart(&path).unwrap();
    assert_eq!(j.session_epoch(), 4);
    j.write_session_start("arcus", "turnover", "NVDA-USD", JournalNs(1))
        .unwrap();
    assert_eq!(
        j.next_arcus_client_order_id().unwrap().as_str(),
        "a-0004-000000000001"
    );
    j.write_clean_shutdown(JournalNs(2)).unwrap();
    drop(j);

    fs::remove_file(&sidecar).unwrap();
    assert_eq!(
        ExecutionJournal::check_clean_restart(&path)
            .unwrap()
            .next_session_epoch,
        5
    );
    cleanup(&path);
}

#[test]
fn corrupt_epoch_sidecar_fails_closed() {
    let path = temp_journal_path("epoch_sidecar_corrupt");
    write_clean_session(&path);
    fs::write(epoch_sidecar_path(&path), "not-an-epoch\n").unwrap();
    let err = ExecutionJournal::check_clean_restart(&path).unwrap_err();
    assert!(format!("{err:#}").contains("corrupt session epoch sidecar"));
    assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
    fs::write(epoch_sidecar_path(&path), format!("{}\n", u16::MAX)).unwrap();
    assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
    cleanup(&path);
}
