//! Journal scanner, file lock, and monotonic `.epoch` sidecar persistence.

use super::{ExecutionJournalRecord, JournalRestartSummary, TornJournalTail};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(super) struct JournalScan {
    pub(super) unresolved: HashSet<String>,
    pub(super) max_epoch: Option<u16>,
    pub(super) open_epoch: Option<u16>,
    pub(super) blocking_unverified: Option<(u16, String)>,
    pub(super) total_records: usize,
    pub(super) missing_final_newline: bool,
}

impl JournalScan {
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
            missing_final_newline: self.missing_final_newline,
        })
    }
}

pub(super) fn scan_journal(path: &Path) -> Result<JournalScan> {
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
            ExecutionJournalRecord::IntentPendingCreate { client_id, .. }
            | ExecutionJournalRecord::IntentAccepted202 { client_id, .. } => {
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
