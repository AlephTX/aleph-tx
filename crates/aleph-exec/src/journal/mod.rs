//! Durable fail-closed execution journal.
//!
//! Persists a strictly monotonic `session_epoch: u16` across restarts, requires every
//! `SessionStart` to pair with `CleanShutdown`, treats `ShutdownUnverified` as a startup
//! blocker, and keeps `IntentAccepted202` UNRESOLVED until `IntentTerminal` arrives.

mod scan;

#[cfg(test)]
mod tests;

use aleph_domain::{ArcusClientOrderId, JournalNs};
use anyhow::{Context, Result, bail, ensure};
pub use scan::epoch_sidecar_path;
use scan::{lock_journal_file, read_epoch_sidecar, scan_journal, write_epoch_sidecar};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// A crash-torn final journal line: no trailing newline and not a parseable record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "torn journal tail {}:{line_no}: {len} bytes at offset {offset} without trailing newline; \
     an operator must call ExecutionJournal::truncate_torn_tail before restart",
    path.display()
)]
pub struct TornJournalTail {
    pub path: PathBuf,
    pub line_no: usize,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnoverSessionContext {
    pub network: String,
    pub arcus_symbol: String,
    pub lighter_rh_market_id: i64,
    pub dry_run: bool,
    pub live_enabled: bool,
}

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    IntentAccepted202 {
        client_id: String,
        order_id: Option<String>,
        journal_ns: JournalNs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        http_status: Option<u16>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        positions: Option<TurnoverPositionAudit>,
    },
    RecoveryReconciled {
        recovered_epoch: u16,
        resolved_client_ids: Vec<String>,
        venues: Vec<String>,
        evidence: String,
        journal_ns: JournalNs,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciledRecovery {
    pub recovered_epoch: u16,
    pub resolved_client_ids: Vec<String>,
    pub venues: Vec<String>,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRestartSummary {
    pub next_session_epoch: u16,
    pub last_completed_epoch: Option<u16>,
    pub total_records: usize,
    pub missing_final_newline: bool,
}

#[derive(Debug)]
pub struct ExecutionJournal {
    file: File,
    session_epoch: u16,
    next_seq: u64,
    unresolved: HashSet<String>,
    session_started: bool,
}

impl ExecutionJournal {
    pub fn open_and_check_restart(path: &Path) -> Result<Self> {
        let mut file = lock_journal_file(path)?;
        let summary = Self::check_clean_restart(path)?;
        if summary.missing_final_newline {
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        write_epoch_sidecar(&epoch_sidecar_path(path), summary.next_session_epoch)?;
        Ok(Self::from_locked(file, summary.next_session_epoch))
    }

    pub(crate) fn from_locked(file: File, session_epoch: u16) -> Self {
        Self {
            file,
            session_epoch,
            next_seq: 1,
            unresolved: HashSet::new(),
            session_started: false,
        }
    }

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
        scan_journal(path).map(|_| ())
    }

    pub fn session_epoch(&self) -> u16 {
        self.session_epoch
    }

    pub fn unresolved_count(&self) -> usize {
        self.unresolved.len()
    }

    pub fn unresolved_client_ids(&self) -> impl Iterator<Item = &str> {
        self.unresolved.iter().map(String::as_str)
    }

    pub fn is_unresolved(&self, client_id: &str) -> bool {
        self.unresolved.contains(client_id)
    }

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

    pub fn append(&mut self, record: &ExecutionJournalRecord) -> Result<()> {
        if matches!(record, ExecutionJournalRecord::CleanShutdown { .. }) {
            ensure!(
                self.unresolved.is_empty(),
                "cannot record clean shutdown with unresolved intents"
            );
        }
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
