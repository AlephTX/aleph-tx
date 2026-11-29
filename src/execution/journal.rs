//! Durable fail-closed execution journal (§3.2, §4 FMEA #5 & #6).
//!
//! Persists a strictly monotonic `session_epoch: u16` across restarts, requires every
//! `SessionStart` to pair with `CleanShutdown`, treats `ShutdownUnverified` as a startup
//! blocker, and keeps `IntentAccepted202` UNRESOLVED until `IntentTerminal` arrives.
//!
//! Epoch sidecar: the highest allocated epoch is also kept in `<journal>.epoch`
//! ([`epoch_sidecar_path`]), fsync'd when the journal is opened and before any `SessionStart`
//! can be written. The next epoch is `max(journal, sidecar) + 1`, so deleting or replacing the
//! journal file cannot reuse an epoch whose client ids (`a-{epoch:04x}-…`) a venue already saw.
//! A corrupt sidecar fails closed.
//!
//! Torn tail: a crash during [`ExecutionJournal::append`] can leave a final line with no
//! trailing newline that does not parse. The record was never acknowledged as durable, so no
//! venue action depended on it. Startup reports it as [`TornJournalTail`] (still a restart
//! blocker); an operator clears it with [`ExecutionJournal::truncate_torn_tail`], after which
//! the normal dirty-session checks apply. Damage anywhere else is a hard error.

use super::types::{ArcusClientOrderId, JournalNs};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// A crash-torn final journal line: no trailing newline and not a parseable record.
///
/// Returned (inside the `anyhow::Error`) by [`ExecutionJournal::check_clean_restart`],
/// [`ExecutionJournal::open_and_check_restart`] and
/// [`ExecutionJournal::record_reconciled_recovery`]; recover it with
/// `err.downcast_ref::<TornJournalTail>()`. It blocks automatic restart. Only
/// [`ExecutionJournal::truncate_torn_tail`] clears it. The tail bytes are not included.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "torn journal tail {}:{line_no}: {len} bytes at offset {offset} without trailing newline; \
     an operator must call ExecutionJournal::truncate_torn_tail before restart",
    path.display()
)]
pub struct TornJournalTail {
    pub path: PathBuf,
    /// 1-based line number of the torn line.
    pub line_no: usize,
    /// Byte offset where the torn line starts; the journal is truncated to this length.
    pub offset: u64,
    /// Length of the torn line in bytes (the file ends right after it).
    pub len: u64,
}

/// Arcus maker + Lighter-RH hedge (turnover track) session parameters recorded with
/// `SessionStart` for audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnoverSessionContext {
    pub network: String,
    pub arcus_symbol: String,
    pub lighter_rh_market_id: i64,
    pub dry_run: bool,
    pub live_enabled: bool,
}

/// Two-venue (Arcus / Lighter-RH) position and open-order evidence for audit. Quantities
/// are exact decimal strings; `None` means the value was not observed (unknown, not zero).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnoverPositionAudit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arc_pos: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rh_pos: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_orders_arcus: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_orders_rh: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ExecutionJournalRecord {
    SessionStart {
        session_epoch: u16,
        venue: String,
        track: String,
        symbol: String,
        journal_ns: JournalNs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<TurnoverSessionContext>,
    },
    IntentPendingCreate {
        client_id: String,
        venue: String,
        market_id: u32,
        side: String,
        qty: String,
        price: String,
        journal_ns: JournalNs,
        /// Intent class for audit (e.g. `arcus_alo_maker`, `lighter_rh_ioc_hedge`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    /// HTTP/WS `202 Accepted` gateway ACK: MUST remain unresolved on crash/restart until `IntentTerminal`!
    ///
    /// Also used for a `200` submit receipt: neither is terminal evidence.
    IntentAccepted202 {
        client_id: String,
        order_id: Option<String>,
        journal_ns: JournalNs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        http_status: Option<u16>,
        /// Venue-reported submit status, verbatim.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    IntentCancelledLocally {
        client_id: String,
        reason: String,
        journal_ns: JournalNs,
    },
    IntentTerminal {
        client_id: String,
        order_id: Option<String>,
        status: String,
        filled_qty: String,
        avg_price: Option<String>,
        journal_ns: JournalNs,
        /// Positions observed when the intent was released.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        positions: Option<TurnoverPositionAudit>,
    },
    CleanShutdown {
        session_epoch: u16,
        journal_ns: JournalNs,
    },
    ShutdownUnverified {
        session_epoch: u16,
        reason: String,
        unresolved_count: usize,
        journal_ns: JournalNs,
        /// Best-effort post-failure venue state; unobserved values stay `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        positions: Option<TurnoverPositionAudit>,
    },
    /// Operator- or supervisor-recorded proof that a dirty session was reconciled against
    /// every venue it touched. Written only by [`ExecutionJournal::record_reconciled_recovery`].
    RecoveryReconciled {
        /// Session whose unpaired start or `ShutdownUnverified` this record closes.
        recovered_epoch: u16,
        /// Intents verified terminal (or absent with fill watermark caught up) on the venue.
        resolved_client_ids: Vec<String>,
        /// Venues reconciled, for audit.
        venues: Vec<String>,
        /// Short non-sensitive description of the evidence (no raw venue payloads).
        evidence: String,
        journal_ns: JournalNs,
    },
}

/// Caller-supplied proof for [`ExecutionJournal::record_reconciled_recovery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciledRecovery {
    /// Must equal the journal's dirty session epoch.
    pub recovered_epoch: u16,
    /// Must cover every unresolved intent in the journal.
    pub resolved_client_ids: Vec<String>,
    /// Must be non-empty.
    pub venues: Vec<String>,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRestartSummary {
    pub next_session_epoch: u16,
    pub last_completed_epoch: Option<u16>,
    pub total_records: usize,
    /// The final record parsed but has no trailing newline (crash between the record bytes
    /// and the newline). [`ExecutionJournal::open_and_check_restart`] terminates it.
    pub missing_final_newline: bool,
}

#[derive(Debug)]
pub struct ExecutionJournal {
    file: File,
    session_epoch: u16,
    next_seq: u64,
    /// Client ids with a durable `IntentPendingCreate` / `IntentAccepted202` and no durable
    /// `IntentTerminal` / `IntentCancelledLocally` yet, keyed by client id so duplicates and
    /// out-of-order records cannot skew the count.
    unresolved: HashSet<String>,
    /// This process durably wrote its `SessionStart`; client ids may be allocated.
    session_started: bool,
}

impl ExecutionJournal {
    /// Open and exclusively lock `path`, verify clean prior restart, and allocate the next
    /// strictly monotonic `session_epoch: u16`.
    ///
    /// Call [`Self::write_session_start`] before allocating client ids.
    pub fn open_and_check_restart(path: &Path) -> Result<Self> {
        let mut file = lock_journal_file(path)?;
        let summary = Self::check_clean_restart(path)?;
        if summary.missing_final_newline {
            // The last record parsed but its newline never landed; terminate it so the next
            // append starts a new line instead of corrupting this one.
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        // Claim the epoch in the sidecar before any SessionStart can be written, so a deleted
        // or replaced journal never hands out the same epoch (and client ids) again.
        write_epoch_sidecar(&epoch_sidecar_path(path), summary.next_session_epoch)?;
        Ok(Self::from_locked(file, summary.next_session_epoch))
    }

    fn from_locked(file: File, session_epoch: u16) -> Self {
        Self {
            file,
            session_epoch,
            next_seq: 1,
            unresolved: HashSet::new(),
            session_started: false,
        }
    }

    /// Inspect `path` and fail closed on any:
    /// - corrupt line,
    /// - non-monotonic `session_epoch`,
    /// - unresolved `IntentPendingCreate` or `IntentAccepted202`,
    /// - unpaired `SessionStart` without a matching `CleanShutdown` (even without `ShutdownUnverified`),
    /// - unrecovered `ShutdownUnverified`.
    ///
    /// The only way to clear the last three without new venue terminals is an explicit
    /// [`ExecutionJournalRecord::RecoveryReconciled`] written by
    /// [`Self::record_reconciled_recovery`].
    pub fn check_clean_restart(path: &Path) -> Result<JournalRestartSummary> {
        let scan = scan_journal(path)?;
        ensure!(
            scan.unresolved.is_empty(),
            "dirty journal {}: unresolved intents {:?}; reconcile venues before restart",
            path.display(),
            scan.unresolved
        );
        if let Some(unclosed) = scan.open_epoch {
            bail!(
                "dirty journal {}: unpaired SessionStart(epoch={unclosed}) without CleanShutdown; \
                 reconcile venues before restart",
                path.display()
            );
        }
        if let Some((_, reason)) = scan.blocking_unverified.as_ref() {
            bail!(
                "dirty journal {}: prior shutdown unverified ({reason}); reconcile before restart",
                path.display()
            );
        }
        scan.summary(read_epoch_sidecar(&epoch_sidecar_path(path))?)
    }

    /// Append a [`ExecutionJournalRecord::RecoveryReconciled`] record that clears a dirty
    /// session, then re-verify that the journal is clean.
    ///
    /// Safety contract (fail closed): call ONLY after both venues of every affected market were
    /// reconciled from authoritative sources (open orders, order status, and a fill watermark
    /// at or past the session end). The read-only audit cannot authorize this. The function
    /// refuses unless the journal is actually dirty, `recovered_epoch` names the dirty session,
    /// `venues` is non-empty, and `resolved_client_ids` covers every unresolved intent. Corrupt
    /// or non-monotonic journals are never recoverable here. The journal is locked for the
    /// duration, so it cannot race a live session.
    pub fn record_reconciled_recovery(
        path: &Path,
        proof: &ReconciledRecovery,
        journal_ns: JournalNs,
    ) -> Result<JournalRestartSummary> {
        let mut file = lock_journal_file(path)?;
        let scan = scan_journal(path)?;
        let dirty_epoch = scan
            .blocking_unverified
            .as_ref()
            .map(|(epoch, _)| *epoch)
            .or(scan.open_epoch);
        let dirty_epoch = match dirty_epoch {
            Some(epoch) => epoch,
            None if !scan.unresolved.is_empty() => scan
                .max_epoch
                .context("unresolved intents without any SessionStart")?,
            None => bail!(
                "journal {} is already clean; nothing to recover",
                path.display()
            ),
        };
        ensure!(
            proof.recovered_epoch == dirty_epoch,
            "recovery epoch {} does not match dirty session epoch {dirty_epoch}",
            proof.recovered_epoch
        );
        ensure!(
            !proof.venues.is_empty(),
            "recovery requires at least one reconciled venue"
        );
        let covered: HashSet<&str> = proof
            .resolved_client_ids
            .iter()
            .map(String::as_str)
            .collect();
        let missing: Vec<&String> = scan
            .unresolved
            .iter()
            .filter(|cid| !covered.contains(cid.as_str()))
            .collect();
        ensure!(
            missing.is_empty(),
            "recovery does not cover unresolved intents {missing:?}"
        );
        let record = ExecutionJournalRecord::RecoveryReconciled {
            recovered_epoch: proof.recovered_epoch,
            resolved_client_ids: proof.resolved_client_ids.clone(),
            venues: proof.venues.clone(),
            evidence: proof.evidence.clone(),
            journal_ns,
        };
        let mut encoded = Vec::new();
        if scan.missing_final_newline {
            encoded.push(b'\n');
        }
        serde_json::to_writer(&mut encoded, &record)?;
        encoded.push(b'\n');
        file.write_all(&encoded)?;
        file.sync_all()?;
        Self::check_clean_restart(path)
    }

    /// Operator recovery for a crash-torn final line ([`TornJournalTail`]).
    ///
    /// Truncates the journal to `torn.offset`, removing exactly the torn line, after
    /// re-verifying under the journal lock that the file still ends in that same torn line
    /// (same offset and length, no trailing newline, unparsable). Everything before it must
    /// parse. The torn record was never durably acknowledged, so nothing a venue saw depends
    /// on it, but the session that tore it did not shut down cleanly: the returned journal is
    /// normally still dirty and needs [`Self::record_reconciled_recovery`] before restart.
    ///
    /// Use only after confirming no live process holds the journal; the exclusive lock
    /// refuses while one does.
    pub fn truncate_torn_tail(path: &Path, torn: &TornJournalTail) -> Result<()> {
        let file = lock_journal_file(path)?;
        let found = match scan_journal(path) {
            Ok(_) => bail!("journal {} has no torn tail to truncate", path.display()),
            Err(err) => match err.downcast_ref::<TornJournalTail>() {
                Some(found) => found.clone(),
                None => return Err(err.context("journal is corrupt, not torn; refusing")),
            },
        };
        ensure!(
            found.offset == torn.offset && found.len == torn.len && found.line_no == torn.line_no,
            "torn tail changed (expected line {} at offset {} len {}, found line {} at offset {} len {})",
            torn.line_no,
            torn.offset,
            torn.len,
            found.line_no,
            found.offset,
            found.len
        );
        let file_len = file.metadata()?.len();
        ensure!(
            found.offset.checked_add(found.len) == Some(file_len),
            "torn tail does not end the journal ({} + {} != {file_len})",
            found.offset,
            found.len
        );
        file.set_len(found.offset)?;
        file.sync_all()?;
        // The remaining journal must parse; it may still be dirty.
        scan_journal(path).map(|_| ())
    }

    pub fn session_epoch(&self) -> u16 {
        self.session_epoch
    }

    /// Number of distinct client ids written in this session that are still unresolved.
    pub fn unresolved_count(&self) -> usize {
        self.unresolved.len()
    }

    /// Whether `client_id` has an unresolved intent in this session.
    pub fn is_unresolved(&self, client_id: &str) -> bool {
        self.unresolved.contains(client_id)
    }

    /// Allocate the next unique 19-byte Arcus `clientId` under the current persisted `session_epoch`.
    ///
    /// Fails until this process has durably written its `SessionStart`: the epoch is only
    /// claimed once that record is on disk, so ids allocated earlier could repeat after a
    /// crash and restart under the same epoch.
    pub fn next_arcus_client_order_id(&mut self) -> Result<ArcusClientOrderId> {
        ensure!(
            self.session_started,
            "no durable SessionStart(epoch={}) in this process; write_session_start first",
            self.session_epoch
        );
        let seq = self.next_seq;
        let next = seq
            .checked_add(1)
            .context("Arcus client sequence overflow")?;
        let id = ArcusClientOrderId::format(self.session_epoch, seq)?;
        self.next_seq = next;
        Ok(id)
    }

    /// Durably append `record`. In-memory state changes only after `sync_all` succeeds.
    ///
    /// A `SessionStart` must carry this journal's epoch and may be written once per process;
    /// a second one would leave an unpaired start that blocks every later restart.
    pub fn append(&mut self, record: &ExecutionJournalRecord) -> Result<()> {
        if let ExecutionJournalRecord::SessionStart { session_epoch, .. } = record {
            ensure!(
                *session_epoch == self.session_epoch,
                "SessionStart epoch {session_epoch} does not match allocated epoch {}",
                self.session_epoch
            );
            ensure!(
                !self.session_started,
                "SessionStart(epoch={session_epoch}) already written in this process"
            );
        }
        let mut encoded = serde_json::to_vec(record)?;
        encoded.push(b'\n');
        self.file.write_all(&encoded)?;
        self.file.sync_all()?;
        match record {
            ExecutionJournalRecord::SessionStart { .. } => self.session_started = true,
            ExecutionJournalRecord::IntentPendingCreate { client_id, .. }
            | ExecutionJournalRecord::IntentAccepted202 { client_id, .. } => {
                self.unresolved.insert(client_id.clone());
            }
            ExecutionJournalRecord::IntentCancelledLocally { client_id, .. }
            | ExecutionJournalRecord::IntentTerminal { client_id, .. } => {
                self.unresolved.remove(client_id);
            }
            ExecutionJournalRecord::RecoveryReconciled {
                resolved_client_ids,
                ..
            } => {
                for cid in resolved_client_ids {
                    self.unresolved.remove(cid);
                }
            }
            ExecutionJournalRecord::CleanShutdown { .. }
            | ExecutionJournalRecord::ShutdownUnverified { .. } => {}
        }
        Ok(())
    }

    pub fn write_session_start(
        &mut self,
        venue: impl Into<String>,
        track: impl Into<String>,
        symbol: impl Into<String>,
        journal_ns: JournalNs,
    ) -> Result<()> {
        self.append(&ExecutionJournalRecord::SessionStart {
            session_epoch: self.session_epoch,
            venue: venue.into(),
            track: track.into(),
            symbol: symbol.into(),
            journal_ns,
            context: None,
        })
    }

    pub fn write_clean_shutdown(&mut self, journal_ns: JournalNs) -> Result<()> {
        self.append(&ExecutionJournalRecord::CleanShutdown {
            session_epoch: self.session_epoch,
            journal_ns,
        })
    }

    pub fn write_shutdown_unverified(
        &mut self,
        reason: impl Into<String>,
        journal_ns: JournalNs,
    ) -> Result<()> {
        self.write_shutdown_unverified_with_positions(reason, None, journal_ns)
    }

    /// [`Self::write_shutdown_unverified`] plus best-effort post-failure venue evidence.
    /// `unresolved_count` is this session's in-memory unresolved intent count.
    pub fn write_shutdown_unverified_with_positions(
        &mut self,
        reason: impl Into<String>,
        positions: Option<TurnoverPositionAudit>,
        journal_ns: JournalNs,
    ) -> Result<()> {
        self.append(&ExecutionJournalRecord::ShutdownUnverified {
            session_epoch: self.session_epoch,
            reason: reason.into(),
            unresolved_count: self.unresolved.len(),
            journal_ns,
            positions,
        })
    }
}

/// Parsed journal state. Hard corruption (bad line, non-monotonic epoch) is an error here;
/// dirty-but-parseable state is returned for the caller to judge.
struct JournalScan {
    unresolved: HashSet<String>,
    max_epoch: Option<u16>,
    open_epoch: Option<u16>,
    blocking_unverified: Option<(u16, String)>,
    total_records: usize,
    missing_final_newline: bool,
}

impl JournalScan {
    /// `sidecar_epoch` is the highest epoch ever allocated per the `.epoch` sidecar (0 = none).
    fn summary(&self, sidecar_epoch: u16) -> Result<JournalRestartSummary> {
        let next_session_epoch = self
            .max_epoch
            .unwrap_or(0)
            .max(sidecar_epoch)
            .checked_add(1)
            .context("execution journal session_epoch u16 overflow")?;
        Ok(JournalRestartSummary {
            next_session_epoch,
            last_completed_epoch: self.max_epoch,
            total_records: self.total_records,
            missing_final_newline: self.missing_final_newline,
        })
    }
}

/// Scan `path`. A torn final line returns a [`TornJournalTail`] error; every other parse
/// failure (including an unparsable line that does end in a newline) is hard corruption.
fn scan_journal(path: &Path) -> Result<JournalScan> {
    let mut scan = JournalScan {
        unresolved: HashSet::new(),
        max_epoch: None,
        open_epoch: None,
        blocking_unverified: None,
        total_records: 0,
        missing_final_newline: false,
    };
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(err) => {
            return Err(err).with_context(|| format!("open journal {}", path.display()));
        }
    };

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut offset: u64 = 0;
    let mut line_no: usize = 0;
    loop {
        buf.clear();
        let read = reader
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("read journal {}:{}", path.display(), line_no + 1))?;
        if read == 0 {
            break;
        }
        line_no = line_no.saturating_add(1);
        let line_offset = offset;
        offset = offset.saturating_add(read as u64);
        let terminated = buf.last() == Some(&b'\n');
        let body = buf.trim_ascii();
        if body.is_empty() {
            continue;
        }
        let record: ExecutionJournalRecord = match serde_json::from_slice(body) {
            Ok(record) => record,
            // Only the last line can lack a newline, so this is the file's tail.
            Err(_) if !terminated => {
                return Err(TornJournalTail {
                    path: path.to_path_buf(),
                    line_no,
                    offset: line_offset,
                    len: read as u64,
                }
                .into());
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("corrupt journal {}:{line_no}", path.display()));
            }
        };
        scan.missing_final_newline = !terminated;
        scan.total_records = scan.total_records.saturating_add(1);
        match record {
            ExecutionJournalRecord::SessionStart { session_epoch, .. } => {
                ensure!(
                    session_epoch > 0,
                    "dirty journal {}: invalid session_epoch 0 at line {line_no}",
                    path.display(),
                );
                if let Some(prev) = scan.max_epoch {
                    ensure!(
                        session_epoch > prev,
                        "dirty journal {}: non-monotonic session_epoch {} <= {} at line {line_no}",
                        path.display(),
                        session_epoch,
                        prev,
                    );
                }
                if let Some(unclosed) = scan.open_epoch {
                    bail!(
                        "dirty journal {}: unpaired SessionStart(epoch={unclosed}) before epoch {session_epoch}",
                        path.display()
                    );
                }
                scan.max_epoch = Some(session_epoch);
                scan.open_epoch = Some(session_epoch);
            }
            ExecutionJournalRecord::IntentPendingCreate { client_id, .. } => {
                scan.unresolved.insert(client_id);
            }
            ExecutionJournalRecord::IntentAccepted202 { client_id, .. } => {
                // Accepted 202 is NEVER terminal and MUST keep the intent unresolved!
                scan.unresolved.insert(client_id);
            }
            ExecutionJournalRecord::IntentCancelledLocally { client_id, .. }
            | ExecutionJournalRecord::IntentTerminal { client_id, .. } => {
                scan.unresolved.remove(&client_id);
            }
            ExecutionJournalRecord::CleanShutdown { session_epoch, .. } => {
                ensure!(
                    scan.open_epoch == Some(session_epoch),
                    "dirty journal {}: CleanShutdown(epoch={session_epoch}) does not match active SessionStart({:?})",
                    path.display(),
                    scan.open_epoch
                );
                scan.open_epoch = None;
                scan.blocking_unverified = None;
            }
            ExecutionJournalRecord::ShutdownUnverified {
                session_epoch,
                reason,
                ..
            } => {
                if scan.open_epoch == Some(session_epoch) {
                    scan.open_epoch = None;
                }
                scan.blocking_unverified = Some((session_epoch, reason));
            }
            ExecutionJournalRecord::RecoveryReconciled {
                recovered_epoch,
                resolved_client_ids,
                ..
            } => {
                for cid in &resolved_client_ids {
                    scan.unresolved.remove(cid);
                }
                if scan.open_epoch == Some(recovered_epoch) {
                    scan.open_epoch = None;
                }
                if scan
                    .blocking_unverified
                    .as_ref()
                    .is_some_and(|(epoch, _)| *epoch == recovered_epoch)
                {
                    scan.blocking_unverified = None;
                }
            }
        }
    }
    Ok(scan)
}

fn lock_journal_file(path: &Path) -> Result<File> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    file.try_lock()
        .context("execution journal is already locked by another session")?;
    File::open(parent)?.sync_all()?;
    Ok(file)
}

/// Sidecar path `<journal>.epoch` holding the highest session epoch ever allocated.
pub fn epoch_sidecar_path(journal_path: &Path) -> PathBuf {
    let mut os = journal_path.as_os_str().to_owned();
    os.push(".epoch");
    PathBuf::from(os)
}

/// Read the sidecar epoch; a missing sidecar is 0. Anything unparsable fails closed.
fn read_epoch_sidecar(epoch_path: &Path) -> Result<u16> {
    match fs::read_to_string(epoch_path) {
        Ok(raw) => raw
            .trim()
            .parse::<u16>()
            .with_context(|| format!("corrupt session epoch sidecar {}", epoch_path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => {
            Err(err).with_context(|| format!("read epoch sidecar {}", epoch_path.display()))
        }
    }
}

/// Durably replace the sidecar with `epoch` (temp file + fsync + rename + directory fsync).
/// Caller must hold the journal lock.
fn write_epoch_sidecar(epoch_path: &Path, epoch: u16) -> Result<()> {
    let parent = epoch_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp_os = epoch_path.as_os_str().to_owned();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);
    {
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts
            .open(&tmp_path)
            .with_context(|| format!("open epoch sidecar {}", tmp_path.display()))?;
        writeln!(f, "{epoch}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, epoch_path)
        .with_context(|| format!("install epoch sidecar {}", epoch_path.display()))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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

            // Even if CleanShutdown were written, IntentAccepted202 stays UNRESOLVED!
            j.write_clean_shutdown(JournalNs(13)).unwrap();
        }
        assert!(ExecutionJournal::check_clean_restart(&path).is_err());

        // Appending IntentTerminal resolves it and allows restart with epoch = 2.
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
        }

        let mut j2 = ExecutionJournal::open_and_check_restart(&path).unwrap();
        assert_eq!(j2.session_epoch(), 2);
        // No id before this process durably claims its epoch.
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
            // Simulate hard crash: no CleanShutdown, no ShutdownUnverified.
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
        // Missing intent coverage, wrong epoch, or no venues: refused, journal stays dirty.
        assert!(
            ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(30)).is_err()
        );
        proof.resolved_client_ids = vec!["a-0001-000000000001".into()];
        proof.recovered_epoch = 2;
        assert!(
            ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(30)).is_err()
        );
        proof.recovered_epoch = 1;
        let no_venue = ReconciledRecovery {
            venues: Vec::new(),
            ..proof.clone()
        };
        assert!(
            ExecutionJournal::record_reconciled_recovery(&path, &no_venue, JournalNs(30)).is_err()
        );
        assert!(ExecutionJournal::check_clean_restart(&path).is_err());

        let summary =
            ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(31)).unwrap();
        assert_eq!(summary.next_session_epoch, 2);
        let j = ExecutionJournal::open_and_check_restart(&path).unwrap();
        assert_eq!(j.session_epoch(), 2);
        drop(j);
        // Clean journal: a second recovery is refused.
        assert!(
            ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(32)).is_err()
        );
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
        // 202 alone raises the count; a following PendingCreate for the same id does not.
        j.append(&accepted("a")).unwrap();
        assert_eq!(j.unresolved_count(), 1);
        j.append(&pending("a")).unwrap();
        j.append(&pending("b")).unwrap();
        assert_eq!(j.unresolved_count(), 2);
        // Duplicate terminals for "a" cannot hide "b".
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
        // A terminal for an unknown id does not underflow anything.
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
        // A SessionStart with a different epoch is refused and does not unlock ids.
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
        // Still blocks automatic restart and recovery.
        assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
        let proof = ReconciledRecovery {
            recovered_epoch: 1,
            resolved_client_ids: Vec::new(),
            venues: vec!["arcus".into()],
            evidence: "synthetic".into(),
        };
        assert!(ExecutionJournal::record_reconciled_recovery(&path, &proof, JournalNs(9)).is_err());
        // A mismatched descriptor is refused and leaves the file unchanged.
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
        // Nothing left to truncate.
        assert!(ExecutionJournal::truncate_torn_tail(&path, &torn).is_err());
        cleanup(&path);
    }

    #[test]
    fn corruption_before_the_tail_stays_a_hard_error() {
        let path = temp_journal_path("mid_corrupt");
        write_clean_session(&path);
        // Unparsable but newline-terminated: not a torn append.
        append_raw(&path, b"{not json}\n");
        let err = ExecutionJournal::check_clean_restart(&path).unwrap_err();
        assert!(err.downcast_ref::<TornJournalTail>().is_none());
        assert!(format!("{err:#}").contains("corrupt journal"));
        // Corrupt middle line followed by a torn tail: the middle is found first.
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
        // Truncate the final newline only: the record itself is complete.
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

        // Opening claims the epoch in the sidecar before SessionStart, so even a crash right
        // after open (no SessionStart written) burns the epoch.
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

        // A journal ahead of the sidecar (e.g. sidecar lost) still wins.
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
        // An exhausted epoch space is refused rather than wrapped.
        fs::write(epoch_sidecar_path(&path), format!("{}\n", u16::MAX)).unwrap();
        assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
        cleanup(&path);
    }
}
