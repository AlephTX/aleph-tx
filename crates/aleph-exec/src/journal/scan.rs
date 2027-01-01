//! Journal scanner, file lock, and monotonic `.epoch` sidecar persistence.

use super::{ExecutionJournalRecord, JournalRestartSummary, TornJournalTail};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// A late acknowledgement can reopen an intent without a matching pending record.
/// Never infer the missing request or discard a previous known order ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalPendingIntent {
    pub pending: Option<ExecutionJournalRecord>,
    pub order_id: Option<String>,
    pub conflicting: bool,
}

/// Supplied by the application so the execution core does not own another
/// crypto dependency. The journal feeds every raw byte, before JSON decoding.
pub trait JournalDigest {
    fn update(&mut self, bytes: &[u8]);
    fn finish(self) -> [u8; 32];
}

impl JournalPendingIntent {
    pub(super) fn observe_pending(&mut self, record: ExecutionJournalRecord) {
        if let Some(first) = &self.pending {
            self.conflicting |= first != &record;
        } else {
            self.pending = Some(record);
        }
    }

    pub(super) fn observe_ack(&mut self, oid: Option<&str>, status: Option<&str>) {
        self.conflicting |= status == Some(super::PAIR_BASIS_RECEIPT_CONFLICT);
        if let Some(oid) = oid {
            if let Some(first) = &self.order_id {
                self.conflicting |= first != oid;
            } else {
                self.order_id = Some(oid.to_owned());
            }
        }
    }
}

pub(super) fn resolve_intent(
    unresolved: &mut BTreeMap<String, JournalPendingIntent>,
    client_id: &str,
) {
    // Compare ACKs to ACKs. Legacy Lighter ACKs use a transaction hash, but
    // terminal records written by shutdown can carry a client order index.
    if unresolved.get(client_id).is_some_and(|i| !i.conflicting) {
        unresolved.remove(client_id);
    }
}

/// Read-only observations, not proof of any exchange outcome. The digest covers
/// every byte, including duplicate events and whitespace that leave IDs unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalRecoverySnapshot {
    pub file_exists: bool,
    pub dirty_epoch: Option<u16>,
    pub open_epoch: Option<u16>,
    pub last_session: Option<ExecutionJournalRecord>,
    /// True only when the last non-blank record is an explicit CleanShutdown.
    /// Always also check dirty_epoch and unresolved before allowing a cutover.
    pub last_record_is_clean_shutdown: bool,
    pub unresolved: BTreeMap<String, JournalPendingIntent>,
    pub missing_final_newline: bool,
    pub(super) sidecar_epoch: u16,
    digest: [u8; 32],
}

pub(super) struct JournalScan {
    pub(super) recovery: JournalRecoverySnapshot,
    pub(super) max_epoch: Option<u16>,
    pub(super) blocking_unverified: Option<(u16, String)>,
    pub(super) total_records: usize,
}

impl JournalScan {
    pub(super) fn dirty_epoch(&self) -> Result<Option<u16>> {
        if let Some((epoch, _)) = self.blocking_unverified {
            return Ok(Some(epoch));
        }
        if self.recovery.open_epoch.is_some() || self.recovery.unresolved.is_empty() {
            return Ok(self.recovery.open_epoch);
        }
        Ok(Some(
            self.max_epoch
                .context("unresolved intents without any SessionStart")?,
        ))
    }

    pub(super) fn summary(&self, sidecar_epoch: u16) -> Result<JournalRestartSummary> {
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
            missing_final_newline: self.recovery.missing_final_newline,
        })
    }
}

pub(super) fn scan_journal(path: &Path) -> Result<JournalScan> {
    scan_file(path, None)
}

pub(super) fn scan_for_recovery<D: JournalDigest + Default>(path: &Path) -> Result<JournalScan> {
    let mut digest = D::default();
    let mut scan = scan_file(path, Some(&mut digest))?;
    scan.recovery.digest = digest.finish();
    scan.recovery.sidecar_epoch = read_epoch_sidecar(&epoch_sidecar_path(path))?;
    Ok(scan)
}

fn scan_file(path: &Path, mut digest: Option<&mut dyn JournalDigest>) -> Result<JournalScan> {
    let mut scan = JournalScan {
        recovery: JournalRecoverySnapshot::default(),
        max_epoch: None,
        blocking_unverified: None,
        total_records: 0,
    };
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(err) => {
            return Err(err).with_context(|| format!("open journal {}", path.display()));
        }
    };

    scan.recovery.file_exists = true;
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
        if let Some(hash) = &mut digest {
            hash.update(&buf);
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
        scan.recovery.missing_final_newline = !terminated;
        scan.total_records = scan.total_records.saturating_add(1);
        scan.recovery.last_record_is_clean_shutdown =
            matches!(&record, ExecutionJournalRecord::CleanShutdown { .. });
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
                if let Some(unclosed) = scan.recovery.open_epoch {
                    bail!(
                        "dirty journal {}: unpaired SessionStart(epoch={unclosed}) before epoch {session_epoch}",
                        path.display()
                    );
                }
                ensure!(
                    scan.blocking_unverified.is_none() && scan.recovery.unresolved.is_empty(),
                    "session started before previous recovery at line {line_no}"
                );
                scan.recovery.last_session = Some(record);
                scan.max_epoch = Some(session_epoch);
                scan.recovery.open_epoch = Some(session_epoch);
            }
            ExecutionJournalRecord::IntentPendingCreate { ref client_id, .. } => {
                ensure!(
                    scan.max_epoch.is_some(),
                    "pending intent without SessionStart"
                );
                scan.recovery
                    .unresolved
                    .entry(client_id.clone())
                    .or_default()
                    .observe_pending(record);
            }
            ExecutionJournalRecord::IntentAccepted202 {
                client_id,
                order_id,
                status,
                ..
            } => {
                ensure!(
                    scan.max_epoch.is_some(),
                    "accepted intent without SessionStart"
                );
                scan.recovery
                    .unresolved
                    .entry(client_id)
                    .or_default()
                    .observe_ack(order_id.as_deref(), status.as_deref());
            }
            ExecutionJournalRecord::IntentCancelledLocally { client_id, .. }
            | ExecutionJournalRecord::IntentTerminal { client_id, .. } => {
                resolve_intent(&mut scan.recovery.unresolved, &client_id);
            }
            ExecutionJournalRecord::CleanShutdown { session_epoch, .. } => {
                ensure!(
                    scan.recovery.open_epoch == Some(session_epoch),
                    "dirty journal {}: CleanShutdown(epoch={session_epoch}) does not match active SessionStart({:?})",
                    path.display(),
                    scan.recovery.open_epoch
                );
                scan.recovery.open_epoch = None;
                scan.blocking_unverified = None;
            }
            ExecutionJournalRecord::ShutdownUnverified {
                session_epoch,
                reason,
                ..
            } => {
                // Arcus/XYZ can record several reasons for the same failed
                // shutdown. Each leaves that exact epoch blocked.
                ensure!(
                    scan.recovery.open_epoch == Some(session_epoch)
                        || scan
                            .blocking_unverified
                            .as_ref()
                            .is_some_and(|(epoch, _)| *epoch == session_epoch),
                    "ShutdownUnverified does not match active session at line {line_no}"
                );
                if scan.recovery.open_epoch == Some(session_epoch) {
                    scan.recovery.open_epoch = None;
                }
                scan.blocking_unverified = Some((session_epoch, reason));
            }
            ExecutionJournalRecord::RecoveryReconciled {
                recovered_epoch,
                resolved_client_ids,
                ..
            } => {
                ensure!(
                    scan.dirty_epoch()? == Some(recovered_epoch),
                    "RecoveryReconciled does not match dirty session at line {line_no}"
                );
                for cid in &resolved_client_ids {
                    resolve_intent(&mut scan.recovery.unresolved, cid);
                }
                if scan.recovery.open_epoch == Some(recovered_epoch) {
                    scan.recovery.open_epoch = None;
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
    scan.recovery.dirty_epoch = scan.dirty_epoch()?;
    Ok(scan)
}

pub(super) fn lock_journal_file(path: &Path) -> Result<File> {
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

pub(super) fn read_epoch_sidecar(epoch_path: &Path) -> Result<u16> {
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

pub(super) fn write_epoch_sidecar(epoch_path: &Path, epoch: u16) -> Result<()> {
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
