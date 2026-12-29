//! Shared credential loading, process locking, CPU/memory pinning, DMS helpers,
//! graceful shutdown latches, and preflight reports.

use aleph_domain::{CancelLeasePolicy, Clock, VenueId};
use aleph_exec::{CancelLeaseSupervisor, TrackLeaseRegistration};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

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
    triggered_at: Arc<OnceLock<Instant>>,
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
        Self::from_flag(Arc::new(AtomicBool::new(false)))
    }

    /// Construct a latch wrapping an existing shared flag.
    #[must_use]
    pub fn from_flag(triggered: Arc<AtomicBool>) -> Self {
        Self {
            triggered,
            triggered_at: Arc::default(),
        }
    }

    /// Signal all waiters to stop cleanly.
    pub fn trigger(&self) {
        self.triggered_at.get_or_init(Instant::now);
        self.triggered.store(true, Ordering::Release);
    }

    /// First cooperative stop signal. Legacy external flags have no signal timestamp.
    pub(crate) fn shutdown_start(&self) -> Instant {
        self.triggered_at
            .get()
            .copied()
            .unwrap_or_else(Instant::now)
    }

    /// Return `true` once shutdown has been requested.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Acquire)
    }

    /// Await `fut`, returning `None` promptly if any latch in `cancels` triggers first.
    pub async fn run_cancelable<F, T>(cancels: &[&Self], fut: F) -> Option<T>
    where
        F: Future<Output = T>,
    {
        if cancels.iter().any(|l| l.is_triggered()) {
            return None;
        }
        if cancels.is_empty() {
            return Some(fut.await);
        }
        let wait_cancel = async {
            loop {
                if cancels.iter().any(|l| l.is_triggered()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            biased;
            () = wait_cancel => None,
            out = fut => Some(out),
        }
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

    /// Spawn a background Tokio task waiting for `SIGINT`/`SIGTERM` (Unix) or Ctrl-C
    /// and tripping this latch.
    pub fn install_signal_handlers(&self) -> Result<tokio::task::JoinHandle<()>> {
        self.install_signal_handlers_with(|| {})
    }

    pub(crate) fn install_signal_handlers_with(
        &self,
        observed: impl FnOnce() + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let latch = self.clone();
        let fut = await_shutdown_signal()?;
        Ok(tokio::spawn(async move {
            let _ = fut.await;
            observed();
            latch.trigger();
        }))
    }

    /// Spawn a background Tokio task waiting for `SIGUSR1` (Unix) to arm graceful drain-to-flat
    /// mode (block new entries while letting open positions flatten naturally) without forcing
    /// immediate liquidation. Non-Unix targets return a pending no-op task.
    pub fn install_usr1_handler(&self) -> Result<tokio::task::JoinHandle<()>> {
        let latch = self.clone();
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigusr1 = signal(SignalKind::user_defined1())?;
            Ok(tokio::spawn(async move {
                if sigusr1.recv().await.is_some() {
                    latch.trigger();
                }
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = latch;
            Ok(tokio::spawn(std::future::pending()))
        }
    }
}

/// Future resolving with the OS signal name when `SIGINT` or `SIGTERM` (Unix) or Ctrl-C arrives.
pub fn await_shutdown_signal() -> Result<impl Future<Output = &'static str>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = sigint.recv() => "SIGINT",
                _ = sigterm.recv() => "SIGTERM",
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async move {
            let _ = tokio::signal::ctrl_c().await;
            "CTRL_C"
        })
    }
}

/// Exclusive or shared POSIX `flock` process lock guard held for the lifetime of a live/shadow runner.
#[derive(Debug)]
pub struct ProcessLockGuard {
    _file: File,
    path: PathBuf,
}

impl Drop for ProcessLockGuard {
    fn drop(&mut self) {
        // Explicitly unlock the underlying open file description before closing so lock
        // release is immediate even if another thread transiently forked a subprocess.
        let _ = self._file.unlock();
    }
}

impl ProcessLockGuard {
    /// Acquire an exclusive non-blocking `flock` lock on `path` (`0600` on Unix).
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self> {
        Self::acquire_inner(path, true)
    }

    /// Acquire a shared non-blocking `flock` lock on `path` (`0600` on Unix), allowing
    /// compatible co-resident multi-market runners while remaining mutually exclusive with
    /// any full-account [`Self::acquire`] holder.
    pub fn acquire_shared(path: impl AsRef<Path>) -> Result<Self> {
        Self::acquire_inner(path, false)
    }

    fn acquire_inner(path: impl AsRef<Path>, exclusive: bool) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts
            .open(&path)
            .with_context(|| format!("open process lock {}", path.display()))?;
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        res.with_context(|| {
            format!(
                "process {} lock {} is already held by another instance",
                if exclusive { "exclusive" } else { "shared" },
                path.display()
            )
        })?;
        File::open(parent)?.sync_all()?;
        Ok(Self { _file: file, path })
    }

    /// Path of the held lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Pin the current OS thread to `core_id` using `core_affinity`.
/// Returns `Ok(true)` if pinned, `Ok(false)` when `core_id` is `None`.
pub fn pin_current_thread_core(core_id: Option<usize>) -> Result<bool> {
    let Some(id) = core_id else {
        return Ok(false);
    };
    ensure!(
        core_affinity::set_for_current(core_affinity::CoreId { id }),
        "failed to pin current thread to CPU core {id}"
    );
    Ok(true)
}

/// Lock currently mapped pages into RAM via `mlockall(MCL_CURRENT)` on Linux.
///
/// Never sets `MCL_FUTURE` so subsequent heap allocations cannot trigger OOM kills.
/// Returns `Ok(())` as a no-op on non-Linux hosts.
#[cfg(target_os = "linux")]
pub fn lock_current_memory() -> Result<()> {
    const MCL_CURRENT: i32 = 1;
    unsafe extern "C" {
        fn mlockall(flags: i32) -> i32;
    }
    // SAFETY: `MCL_CURRENT` (1) locks currently mapped pages without `MCL_FUTURE`.
    let rc = unsafe { mlockall(MCL_CURRENT) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("mlockall(MCL_CURRENT) failed");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn lock_current_memory() -> Result<()> {
    Ok(())
}

/// Convert a [`Clock`]'s monotonic timestamp into a process-anchored [`Instant`] for legacy APIs.
#[must_use]
pub fn clock_to_monotonic_instant<C: Clock>(clock: &C) -> Instant {
    static MONO_ANCHOR: OnceLock<Instant> = OnceLock::new();
    let anchor = *MONO_ANCHOR.get_or_init(Instant::now);
    anchor + Duration::from_nanos(clock.now_monotonic_ns().0)
}

/// Registration parameters for a DMS (`CancelLeaseSupervisor`) track.
#[derive(Debug, Clone, Copy)]
pub struct DmsLeaseSpec<'a> {
    pub track_id: &'a str,
    pub venue_id: VenueId,
    pub account_index: u8,
    pub market_id: Option<u16>,
    pub policy: CancelLeasePolicy,
    pub max_daily_fires: u32,
    pub today_utc_day: i32,
}

/// Construct and register a single-track [`CancelLeaseSupervisor`].
pub fn build_dms_supervisor(spec: DmsLeaseSpec<'_>) -> Result<CancelLeaseSupervisor> {
    let mut supervisor = CancelLeaseSupervisor::new(spec.max_daily_fires)?;
    supervisor.register_track(
        TrackLeaseRegistration {
            track_id: spec.track_id.to_owned(),
            venue_id: spec.venue_id,
            account_index: spec.account_index,
            market_id: spec.market_id,
            policy: spec.policy,
        },
        spec.today_utc_day,
    )?;
    Ok(supervisor)
}

/// Renew a DMS lease using `clock` and an async `schedule_fn(deadline_us)` RPC.
pub async fn renew_dms_lease_with<C, F, Fut>(
    supervisor: &mut CancelLeaseSupervisor,
    track_id: &str,
    clock: &C,
    today_utc_day: i32,
    schedule_fn: F,
) -> Result<()>
where
    C: Clock,
    F: FnOnce(u64) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let wall_ns = clock.now_unix_ns();
    let sent_mono = clock_to_monotonic_instant(clock);
    let deadline_us = match supervisor.begin_renewal(track_id, wall_ns, sent_mono, today_utc_day) {
        Ok(d) => d,
        Err(err) => {
            let _ = supervisor.invalidate(track_id);
            return Err(err);
        }
    };
    match schedule_fn(deadline_us).await {
        Ok(()) => {
            let confirm_mono = clock_to_monotonic_instant(clock);
            if let Err(err) = supervisor.confirm_renewal(track_id, confirm_mono) {
                let _ = supervisor.invalidate(track_id);
                return Err(err);
            }
            Ok(())
        }
        Err(err) => {
            let _ = supervisor.invalidate(track_id);
            Err(err)
        }
    }
}

/// Disarm a DMS lease using `disarm_fn()`, verifying clean shutdown on `CancelLeaseSupervisor`.
pub async fn disarm_dms_lease_with<F, Fut>(
    supervisor: &mut CancelLeaseSupervisor,
    track_id: &str,
    disarm_fn: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(Option<u16>, String)>>,
{
    let (receipt_market_id, receipt_status) = disarm_fn().await?;
    supervisor.confirm_disarm(track_id, receipt_market_id, &receipt_status)?;
    supervisor.verify_clean_shutdown()
}

/// Renew an Arcus DMS lease via [`crate::exchanges::arcus::ArcusTrading::schedule_cancel`].
pub async fn renew_arcus_dms_lease<C: Clock>(
    trading: &crate::exchanges::arcus::ArcusTrading,
    supervisor: &mut CancelLeaseSupervisor,
    track_id: &str,
    market_id: Option<u16>,
    clock: &C,
    today_utc_day: i32,
) -> Result<()> {
    renew_dms_lease_with(
        supervisor,
        track_id,
        clock,
        today_utc_day,
        |deadline_us| async move {
            let _receipt = trading
                .schedule_cancel(market_id, Some(deadline_us))
                .await?;
            Ok(())
        },
    )
    .await
}

/// Disarm an Arcus DMS lease via [`crate::exchanges::arcus::ArcusTrading::schedule_cancel`].
pub async fn disarm_arcus_dms_lease(
    trading: &crate::exchanges::arcus::ArcusTrading,
    supervisor: &mut CancelLeaseSupervisor,
    track_id: &str,
    market_id: Option<u16>,
) -> Result<()> {
    disarm_dms_lease_with(supervisor, track_id, || async move {
        let receipt = trading.schedule_cancel(market_id, None).await?;
        Ok((receipt.market_id(), "disarmed".to_owned()))
    })
    .await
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

    #[test]
    fn process_lock_guard_excludes_second_holder_until_dropped() {
        let dir = std::env::temp_dir().join(format!("aleph-lock-test-{}", uuid::Uuid::new_v4()));
        let lock_path = dir.join("runner.lock");

        let guard1 = ProcessLockGuard::acquire(&lock_path).expect("first lock succeeds");
        assert_eq!(guard1.path(), lock_path.as_path());
        let would_block = |err: &anyhow::Error| {
            matches!(
                err.downcast_ref::<fs::TryLockError>(),
                Some(fs::TryLockError::WouldBlock)
            )
        };
        let held = ProcessLockGuard::acquire(&lock_path).expect_err("second lock while held");
        assert!(would_block(&held), "{held:#}");
        drop(guard1);

        // A concurrent fork can keep the descriptor open until the child execs.
        let deadline = Instant::now() + Duration::from_millis(100);
        let _guard2 = loop {
            match ProcessLockGuard::acquire(&lock_path) {
                Err(err) if would_block(&err) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => break result.expect("lock succeeds after drop"),
            }
        };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_current_thread_core_and_memory_lock_behave_safely() {
        assert!(!pin_current_thread_core(None).expect("None core is a no-op"));
        #[cfg(not(target_os = "linux"))]
        lock_current_memory().expect("non-Linux memory lock is a no-op");
    }

    #[tokio::test]
    async fn shared_dms_lease_helpers_renew_and_disarm_with_virtual_clock() {
        let clk = aleph_domain::VirtualClock::new(1_800_000_000_000);
        let today = 739_900;
        let mut sup = build_dms_supervisor(DmsLeaseSpec {
            track_id: "unit-dms",
            venue_id: VenueId::ARCUS,
            account_index: 1,
            market_id: Some(15),
            policy: CancelLeasePolicy::high_safety(),
            max_daily_fires: 3,
            today_utc_day: today,
        })
        .expect("build supervisor");

        let mut observed_deadline = 0_u64;
        renew_dms_lease_with(
            &mut sup,
            "unit-dms",
            &clk,
            today,
            |deadline_us| async move {
                let _ = deadline_us;
                Ok(())
            },
        )
        .await
        .expect("renew succeeds");

        let t0 = clock_to_monotonic_instant(&clk);
        assert!(sup.allows_new_exposure("unit-dms", t0, today));

        clk.advance_ms(11_000);
        assert!(sup.needs_renewal("unit-dms", clock_to_monotonic_instant(&clk)));
        renew_dms_lease_with(&mut sup, "unit-dms", &clk, today, |deadline_us| {
            observed_deadline = deadline_us;
            async move { Ok(()) }
        })
        .await
        .expect("second renew succeeds");
        assert!(observed_deadline > 0);

        disarm_dms_lease_with(&mut sup, "unit-dms", || async move {
            Ok((Some(15), "disarmed".to_owned()))
        })
        .await
        .expect("disarm succeeds");
        assert!(!sup.allows_new_exposure("unit-dms", clock_to_monotonic_instant(&clk), today));
    }
}
