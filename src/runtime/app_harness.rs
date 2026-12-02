//! Shared credential loading, graceful shutdown latches, and preflight reports.

use anyhow::{Result, ensure};
use std::collections::HashMap;
use std::env;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Load allowed credential key/value pairs from `path` (or process env when `path == "-"`),
/// falling back to process environment variables for any missing keys without mutating `env`.
pub fn load_credential_env_map(
    path: &Path,
    allowed_keys: &[&str],
) -> Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    if path != Path::new("-") {
        ensure_env_file_not_shared_writable(path)?;
        for (key, value) in crate::env_file::read_env_entries(path)? {
            if allowed_keys.is_empty() || allowed_keys.contains(&key.as_str()) {
                ensure!(
                    values.insert(key.clone(), value).is_none(),
                    "duplicate trading credential '{key}' in {}",
                    path.display()
                );
            }
        }
    }
    for &key in allowed_keys {
        if !values.contains_key(key)
            && let Ok(val) = env::var(key)
        {
            values.insert(key.to_owned(), val);
        }
    }
    Ok(values)
}

#[cfg(unix)]
fn ensure_env_file_not_shared_writable(path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    let mode = meta.permissions().mode();
    ensure!(
        (mode & 0o022) == 0,
        "env file {} has unsafe group/world-writable mode {:04o}",
        path.display(),
        mode & 0o777
    );
    Ok(())
}

#[cfg(not(unix))]
fn ensure_env_file_not_shared_writable(_path: &Path) -> Result<()> {
    Ok(())
}

/// Shared cooperative shutdown latch backed by an `Arc<AtomicBool>`.
#[derive(Clone, Debug)]
pub struct ShutdownLatch {
    triggered: Arc<AtomicBool>,
}

impl Default for ShutdownLatch {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownLatch {
    /// Construct an untriggered shutdown latch.
    #[must_use]
    pub fn new() -> Self {
        Self {
            triggered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Construct a latch wrapping an existing shared flag.
    #[must_use]
    pub fn from_flag(triggered: Arc<AtomicBool>) -> Self {
        Self { triggered }
    }

    /// Signal all waiters to stop cleanly.
    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::Release);
    }

    /// Return `true` once shutdown has been requested.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }

    /// Clone the underlying atomic flag for legacy loops taking `Arc<AtomicBool>`.
    #[must_use]
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.triggered)
    }

    /// Spawn a background Tokio task waiting for Ctrl-C and tripping this latch.
    pub fn install_ctrlc_handler(&self) -> tokio::task::JoinHandle<()> {
        let latch = self.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            latch.trigger();
        })
    }
}

/// Single preflight readiness check record (operational metadata only; never secrets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreflightCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Aggregated preflight report emitted prior to entering a strategy runtime loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreflightReport {
    pub venue: String,
    pub network: String,
    pub mode: String,
    pub checks: Vec<PreflightCheck>,
}

impl PreflightReport {
    /// Initialize an empty preflight report for a venue/network/mode tuple.
    #[must_use]
    pub fn new(
        venue: impl Into<String>,
        network: impl Into<String>,
        mode: impl Into<String>,
    ) -> Self {
        Self {
            venue: venue.into(),
            network: network.into(),
            mode: mode.into(),
            checks: Vec::new(),
        }
    }

    /// Record the outcome of an individual preflight gate.
    pub fn push(&mut self, name: impl Into<String>, ok: bool, detail: impl Into<String>) {
        self.checks.push(PreflightCheck {
            name: name.into(),
            ok,
            detail: detail.into(),
        });
    }

    /// Return `true` iff at least one check ran and all checks passed.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.ok)
    }

    /// Format a compact single-line operator status summary without secret values.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let passed = self.checks.iter().filter(|c| c.ok).count();
        let failed: Vec<&str> = self
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.name.as_str())
            .collect();
        format!(
            "preflight venue={} network={} mode={} ready={} passed={}/{} failed=[{}]",
            self.venue,
            self.network,
            self.mode,
            self.is_ready(),
            passed,
            self.checks.len(),
            failed.join(",")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempEnvFile(PathBuf);

    impl TempEnvFile {
        fn new(content: &str, mode: u32) -> Self {
            let path = std::env::temp_dir().join(format!(
                "aleph-runtime-harness-{}.env",
                uuid::Uuid::new_v4()
            ));
            std::fs::write(&path, content).expect("write temp env");
            #[cfg(unix)]
            {
                let mut perms = std::fs::metadata(&path).expect("meta").permissions();
                perms.set_mode(mode);
                std::fs::set_permissions(&path, perms).expect("chmod");
            }
            let _ = mode;
            Self(path)
        }
    }

    impl Drop for TempEnvFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn loads_allowed_keys_and_rejects_duplicates_without_leaking_values() {
        let env_file = TempEnvFile::new(
            "ARCUS_ACCOUNT_ADDRESS=0xabc\nUNRELATED_KEY=ignored\nARCUS_API_KEY=demo\n",
            0o600,
        );
        let map = load_credential_env_map(&env_file.0, &["ARCUS_ACCOUNT_ADDRESS", "ARCUS_API_KEY"])
            .expect("load allowed keys");
        assert_eq!(
            map.get("ARCUS_ACCOUNT_ADDRESS").map(String::as_str),
            Some("0xabc")
        );
        assert_eq!(map.get("ARCUS_API_KEY").map(String::as_str), Some("demo"));
        assert!(!map.contains_key("UNRELATED_KEY"));

        let dup_file = TempEnvFile::new(
            "ARCUS_API_KEY=secret_one\nARCUS_API_KEY=secret_two\n",
            0o600,
        );
        let err = load_credential_env_map(&dup_file.0, &["ARCUS_API_KEY"])
            .expect_err("duplicate key must fail")
            .to_string();
        assert!(err.contains("ARCUS_API_KEY"));
        assert!(!err.contains("secret_one"));
        assert!(!err.contains("secret_two"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_group_or_world_writable_env_file() {
        let unsafe_file = TempEnvFile::new("ARCUS_API_KEY=demo\n", 0o660);
        let err = load_credential_env_map(&unsafe_file.0, &["ARCUS_API_KEY"])
            .expect_err("group-writable env must fail")
            .to_string();
        assert!(err.contains("unsafe group/world-writable"));
    }

    #[test]
    fn shutdown_latch_and_preflight_report_behave_deterministically() {
        let latch = ShutdownLatch::new();
        assert!(!latch.is_triggered());
        let flag = latch.flag();
        assert!(!flag.load(Ordering::Acquire));
        latch.trigger();
        assert!(latch.is_triggered());
        assert!(flag.load(Ordering::Acquire));

        let mut report = PreflightReport::new("arcus", "mainnet", "shadow");
        assert!(!report.is_ready());
        report.push("env_creds", true, "2 keys loaded");
        report.push("shm_header", false, "stale slot");
        assert!(!report.is_ready());
        let line = report.summary_line();
        assert!(line.contains("ready=false"));
        assert!(line.contains("passed=1/2"));
        assert!(line.contains("failed=[shm_header]"));

        report.checks[1].ok = true;
        assert!(report.is_ready());
    }
}
