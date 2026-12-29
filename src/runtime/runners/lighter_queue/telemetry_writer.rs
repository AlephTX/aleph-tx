//! Non-blocking bounded background JSONL telemetry writer for `lighter_queue_mm`.
//!
//! Offloads file open/buffer/flush off the live trading thread onto a dedicated background
//! thread while guaranteeing deterministic full drain and flush on [`SessionTelemetryGuard`] drop.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};

const TELEMETRY_QUEUE_CAPACITY: usize = 2_048;

struct ActiveWriter {
    tx: SyncSender<String>,
    handle: Option<JoinHandle<()>>,
}

static ACTIVE_WRITERS: OnceLock<Mutex<HashMap<PathBuf, ActiveWriter>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, ActiveWriter>> {
    ACTIVE_WRITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII session guard activating non-blocking buffered JSONL output for `path`.
pub(super) struct SessionTelemetryGuard {
    path: Option<PathBuf>,
}

impl SessionTelemetryGuard {
    pub(super) fn open(path: Option<&Path>) -> Self {
        let Some(p) = path else {
            return Self { path: None };
        };
        let key = p.to_path_buf();
        let (tx, rx) = mpsc::sync_channel::<String>(TELEMETRY_QUEUE_CAPACITY);
        let thread_path = key.clone();
        let handle = thread::Builder::new()
            .name("lq-telemetry".to_owned())
            .spawn(move || {
                if let Some(parent) = thread_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = fs::create_dir_all(parent);
                }
                let Ok(file) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&thread_path)
                else {
                    return;
                };
                let mut writer = BufWriter::new(file);
                while let Ok(line) = rx.recv() {
                    let _ = writeln!(writer, "{line}");
                }
                let _ = writer.flush();
            })
            .ok();
        if let Some(h) = handle {
            let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                key.clone(),
                ActiveWriter {
                    tx,
                    handle: Some(h),
                },
            );
            return Self { path: Some(key) };
        }
        Self { path: None }
    }
}

impl Drop for SessionTelemetryGuard {
    fn drop(&mut self) {
        let Some(key) = self.path.take() else {
            return;
        };
        let removed = {
            let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&key)
        };
        if let Some(mut entry) = removed {
            drop(entry.tx);
            if let Some(h) = entry.handle.take() {
                let _ = h.join();
            }
        }
    }
}

/// Enqueue a JSONL line non-blockingly when a session writer is active for `path`,
/// falling back to a direct write only in standalone unit tests without a session guard.
pub(super) fn append_telemetry_line(path: Option<&Path>, payload: &serde_json::Value) {
    let Some(p) = path else {
        return;
    };
    let Ok(line) = serde_json::to_string(payload) else {
        return;
    };
    {
        let map = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = map.get(p) {
            let _ = active.tx.try_send(line);
            return;
        }
    }
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nonblocking_telemetry_writer_flushes_all_lines_on_guard_drop() {
        let path =
            std::env::temp_dir().join(format!("lq_tel_async_{}.jsonl", uuid::Uuid::new_v4()));
        {
            let _guard = SessionTelemetryGuard::open(Some(&path));
            for i in 0..10 {
                append_telemetry_line(Some(&path), &json!({"seq": i}));
            }
        }
        let content = fs::read_to_string(&path).expect("flushed telemetry file");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 10);
        let last: serde_json::Value = serde_json::from_str(lines[9]).unwrap();
        assert_eq!(last["seq"], 9);
        let _ = fs::remove_file(&path);
    }
}
