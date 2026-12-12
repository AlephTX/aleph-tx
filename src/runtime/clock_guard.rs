//! Off-hot-path host clock synchronization guard (`chronyc -c tracking`) with
//! deterministic probe injection and fail-closed intent admission.
//!
//! Risk-reducing exits, emergency hedges, and cancel intents are ALWAYS exempt
//! so a skewed host clock can never trap open inventory or prevent cancellation.
//! Risk-increasing entries and DMS lease renewals (`ScheduleCancel`) fail closed
//! when clock skew, stratum/sync state, or probe staleness violates policy.

use aleph_exec::ExecutionIntentKind;
use std::io::ErrorKind;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Default maximum tolerated absolute system clock offset in milliseconds.
pub const DEFAULT_MAX_HOST_CLOCK_SKEW_MS: f64 = 50.0;
/// Default maximum age of a cached probe snapshot before failing closed (`StaleProbe`).
pub const DEFAULT_HOST_CLOCK_TTL: Duration = Duration::from_secs(30);
/// Default timeout for a single `chronyc -c tracking` subprocess invocation.
pub const DEFAULT_CHRONY_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Behavior when the host clock probe binary (e.g., `chronyc`) is absent on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClockPolicy {
    /// Production default: fail closed whenever the host clock cannot be verified.
    FailClosed,
    /// Dev-host option: log a warning and allow intents ONLY when the probe binary is
    /// unavailable and no prior snapshot exists. Skewed, unsynced, stale, or failed
    /// probes still fail closed.
    WarnIfUnavailable,
}

/// Configuration for [`HostClockGuard`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostClockConfig {
    pub max_skew_ms: f64,
    pub max_root_dispersion_ms: Option<f64>,
    pub snapshot_ttl: Duration,
    pub policy: HostClockPolicy,
}

impl Default for HostClockConfig {
    fn default() -> Self {
        Self {
            max_skew_ms: DEFAULT_MAX_HOST_CLOCK_SKEW_MS,
            max_root_dispersion_ms: None,
            snapshot_ttl: DEFAULT_HOST_CLOCK_TTL,
            policy: HostClockPolicy::FailClosed,
        }
    }
}

impl HostClockConfig {
    /// Validate configuration invariants (finite positive thresholds and non-zero TTL).
    pub fn validate(&self) -> Result<(), HostClockProbeError> {
        let bad = |msg: &str| Err(HostClockProbeError::InvalidConfig(msg.to_owned()));
        if !self.max_skew_ms.is_finite() || self.max_skew_ms < 0.0 {
            return bad("max_skew_ms must be finite and non-negative");
        }
        if self
            .max_root_dispersion_ms
            .is_some_and(|d| !d.is_finite() || d < 0.0)
        {
            return bad("max_root_dispersion_ms must be finite and non-negative");
        }
        if self.snapshot_ttl.is_zero() {
            return bad("snapshot_ttl must be non-zero");
        }
        Ok(())
    }
}

/// Snapshot sampled from host time-sync daemon (e.g. `chronyc -c tracking`).
#[derive(Debug, Clone, PartialEq)]
pub struct HostClockSnapshot {
    pub offset_ms: f64,
    pub root_dispersion_ms: f64,
    pub stratum: u8,
    pub leap_status: String,
    pub sampled_mono_ns: u64,
}

/// Evaluated host clock health verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClockVerdict {
    Healthy,
    SkewExceeded,
    Unsynced,
    StaleProbe,
    ProbeFailed,
}

/// Explicit rejection returned by [`HostClockGuard::allows_intent`].
#[derive(Debug, Error, Clone, PartialEq)]
#[error("host clock guard blocked {intent:?} ({verdict:?}): {detail}")]
pub struct HostClockBlock {
    pub intent: ExecutionIntentKind,
    pub verdict: HostClockVerdict,
    pub detail: String,
}

/// Errors produced while probing or parsing host clock sync telemetry.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HostClockProbeError {
    #[error("host clock probe unavailable: {0}")]
    Unavailable(String),
    #[error("host clock probe timed out after {0:?}")]
    Timeout(Duration),
    #[error("host clock probe command failed: {0}")]
    CommandFailed(String),
    #[error("malformed chronyc tracking CSV: {0}")]
    ParseError(String),
    #[error("invalid host clock guard config: {0}")]
    InvalidConfig(String),
}

/// Pluggable host clock probe interface (invoked strictly off the hot path).
pub trait HostClockProbe: Send + Sync {
    fn sample(&self, now_mono_ns: u64) -> Result<HostClockSnapshot, HostClockProbeError>;
}

/// Production host clock probe invoking `chronyc -c tracking` with a bounded timeout.
#[derive(Debug, Clone)]
pub struct ChronyHostClockProbe {
    program: String,
    timeout: Duration,
}

impl Default for ChronyHostClockProbe {
    fn default() -> Self {
        Self::new(DEFAULT_CHRONY_PROBE_TIMEOUT)
    }
}

impl ChronyHostClockProbe {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self::with_program("chronyc", timeout)
    }

    #[must_use]
    pub fn with_program(program: impl Into<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout: timeout.max(Duration::from_millis(1)),
        }
    }

    /// Run the synchronous `chronyc` subprocess probe on Tokio's blocking pool so
    /// async executors are never stalled by subprocess polling.
    pub async fn sample_async(
        &self,
        now_mono_ns: u64,
    ) -> Result<HostClockSnapshot, HostClockProbeError> {
        let probe = self.clone();
        tokio::task::spawn_blocking(move || probe.sample(now_mono_ns))
            .await
            .map_err(|err| HostClockProbeError::CommandFailed(format!("spawn_blocking: {err}")))?
    }
}

impl HostClockProbe for ChronyHostClockProbe {
    fn sample(&self, now_mono_ns: u64) -> Result<HostClockSnapshot, HostClockProbeError> {
        let mut child = Command::new(&self.program)
            .args(["-c", "tracking"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    HostClockProbeError::Unavailable(format!("{}: {err}", self.program))
                } else {
                    HostClockProbeError::CommandFailed(err.to_string())
                }
            })?;

        let deadline = Instant::now().checked_add(self.timeout);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(HostClockProbeError::Timeout(self.timeout));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(HostClockProbeError::CommandFailed(err.to_string()));
                }
            }
        }

        let output = child
            .wait_with_output()
            .map_err(|err| HostClockProbeError::CommandFailed(err.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(HostClockProbeError::CommandFailed(format!(
                "exit {}: {stderr}",
                output.status
            )));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|err| HostClockProbeError::ParseError(err.to_string()))?;
        parse_chronyc_tracking_csv(&stdout, now_mono_ns)
    }
}

fn parse_csv_col<T: std::str::FromStr>(
    cols: &[&str],
    idx: usize,
    name: &str,
) -> Result<T, HostClockProbeError>
where
    T::Err: std::fmt::Display,
{
    cols[idx]
        .trim()
        .parse()
        .map_err(|e| HostClockProbeError::ParseError(format!("{name}: {e}")))
}

/// Parse a single CSV line from `chronyc -c tracking` into [`HostClockSnapshot`].
///
/// Expected 14 comma-separated columns:
/// `ref_id,ref_ip,stratum,ref_time,system_time_s,last_offset_s,rms_offset_s,freq_ppm,resid_freq,skew,root_delay_s,root_dispersion_s,update_interval_s,leap_status`
pub fn parse_chronyc_tracking_csv(
    csv_output: &str,
    sampled_mono_ns: u64,
) -> Result<HostClockSnapshot, HostClockProbeError> {
    let err = |msg: &str| HostClockProbeError::ParseError(msg.to_owned());
    let line = csv_output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| err("empty chronyc output"))?;
    let cols: Vec<&str> = line.split(',').collect();
    if cols.len() != 14 {
        return Err(HostClockProbeError::ParseError(format!(
            "expected 14 CSV columns, got {}",
            cols.len()
        )));
    }
    let stratum: u8 = parse_csv_col(&cols, 2, "stratum")?;
    let offset_ms = parse_csv_col::<f64>(&cols, 4, "system_time_s")? * 1_000.0;
    let root_dispersion_ms = parse_csv_col::<f64>(&cols, 11, "root_dispersion_s")? * 1_000.0;
    let leap_status = cols[13].trim().to_owned();
    if leap_status.is_empty() {
        return Err(err("empty leap_status column"));
    }
    if !offset_ms.is_finite() || !root_dispersion_ms.is_finite() || root_dispersion_ms < 0.0 {
        return Err(err("non-finite offset/dispersion or negative dispersion"));
    }
    Ok(HostClockSnapshot {
        offset_ms,
        root_dispersion_ms,
        stratum,
        leap_status,
        sampled_mono_ns,
    })
}

/// Deterministic test probe returning scripted outcomes or snapshots.
#[derive(Debug)]
pub struct MockHostClockProbe {
    next: Mutex<Result<HostClockSnapshot, HostClockProbeError>>,
    calls: Mutex<u64>,
}

impl MockHostClockProbe {
    fn from_result(res: Result<HostClockSnapshot, HostClockProbeError>) -> Self {
        Self {
            next: Mutex::new(res),
            calls: Mutex::new(0),
        }
    }

    #[must_use]
    pub fn with_snapshot(snapshot: HostClockSnapshot) -> Self {
        Self::from_result(Ok(snapshot))
    }

    #[must_use]
    pub fn with_error(err: HostClockProbeError) -> Self {
        Self::from_result(Err(err))
    }

    pub fn set_result(&self, res: Result<HostClockSnapshot, HostClockProbeError>) {
        if let Ok(mut guard) = self.next.lock() {
            *guard = res;
        }
    }

    #[must_use]
    pub fn call_count(&self) -> u64 {
        self.calls.lock().map(|g| *g).unwrap_or(0)
    }
}

impl HostClockProbe for MockHostClockProbe {
    fn sample(&self, now_mono_ns: u64) -> Result<HostClockSnapshot, HostClockProbeError> {
        if let Ok(mut c) = self.calls.lock() {
            *c = c.saturating_add(1);
        }
        let res = self
            .next
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Err(HostClockProbeError::CommandFailed("poisoned".to_owned())));
        res.map(|mut snap| {
            if snap.sampled_mono_ns == 0 {
                snap.sampled_mono_ns = now_mono_ns;
            }
            snap
        })
    }
}

#[derive(Debug, Clone)]
enum ProbeState {
    Uninitialized,
    Sampled(HostClockSnapshot),
    Unavailable(String),
    Failed(String),
}

/// Hot-path host clock guard caching off-hot-path probe snapshots with TTL expiry.
#[derive(Debug)]
pub struct HostClockGuard<P: HostClockProbe> {
    config: HostClockConfig,
    probe: P,
    state: ProbeState,
    ever_observed_probe: bool,
    last_refresh_mono_ns: Option<u64>,
}

impl<P: HostClockProbe> HostClockGuard<P> {
    pub fn new(config: HostClockConfig, probe: P) -> Result<Self, HostClockProbeError> {
        config.validate()?;
        Ok(Self {
            config,
            probe,
            state: ProbeState::Uninitialized,
            ever_observed_probe: false,
            last_refresh_mono_ns: None,
        })
    }

    /// Access the currently cached snapshot, if one has been sampled.
    #[must_use]
    pub fn cached_snapshot(&self) -> Option<&HostClockSnapshot> {
        match &self.state {
            ProbeState::Sampled(snap) => Some(snap),
            _ => None,
        }
    }

    /// Push a freshly sampled snapshot obtained by an off-hot-path background task.
    pub fn record_snapshot(&mut self, snapshot: HostClockSnapshot) {
        self.ever_observed_probe = true;
        self.last_refresh_mono_ns = Some(snapshot.sampled_mono_ns);
        self.state = ProbeState::Sampled(snapshot);
    }

    /// Refresh off the hot path if uninitialized or if `min_interval` has elapsed.
    pub fn refresh_if_due(&mut self, now_mono_ns: u64, min_interval: Duration) -> HostClockVerdict {
        let min_ns = u64::try_from(min_interval.as_nanos()).unwrap_or(u64::MAX);
        let due = match self.last_refresh_mono_ns {
            None => true,
            Some(prev) => now_mono_ns.saturating_sub(prev) >= min_ns || now_mono_ns < prev,
        };
        if due {
            return self.refresh_now(now_mono_ns);
        }
        self.verdict(now_mono_ns)
    }

    /// Invoke the underlying probe immediately (call strictly off the hot path; for async
    /// Tokio runners use [`ChronyHostClockProbe::sample_async`] + [`Self::record_snapshot`]).
    pub fn refresh_now(&mut self, now_mono_ns: u64) -> HostClockVerdict {
        self.last_refresh_mono_ns = Some(now_mono_ns);
        match self.probe.sample(now_mono_ns) {
            Ok(snap) => {
                self.ever_observed_probe = true;
                self.state = ProbeState::Sampled(snap);
            }
            Err(HostClockProbeError::Unavailable(msg)) => {
                if self.ever_observed_probe {
                    tracing::error!(
                        detail = %msg,
                        "host clock probe disappeared after prior observation; failing closed"
                    );
                    self.state = ProbeState::Failed(format!(
                        "probe unavailable after prior observation: {msg}"
                    ));
                } else {
                    if self.config.policy == HostClockPolicy::WarnIfUnavailable {
                        tracing::warn!(detail = %msg, "host clock probe unavailable (WarnIfUnavailable)");
                    }
                    self.state = ProbeState::Unavailable(msg);
                }
            }
            Err(err) => {
                self.ever_observed_probe = true;
                tracing::error!(error = %err, "host clock probe failed");
                self.state = ProbeState::Failed(err.to_string());
            }
        }
        self.verdict(now_mono_ns)
    }

    /// Zero-I/O hot-path health evaluation against cached snapshot and TTL.
    #[must_use]
    pub fn verdict(&self, now_mono_ns: u64) -> HostClockVerdict {
        self.evaluate(now_mono_ns).0
    }

    /// Zero-I/O hot-path admission gate.
    ///
    /// `ReduceOnlyExit`, `EmergencyHedge`, `Cancel`, and `CancelAll` are ALWAYS exempt.
    /// `RiskIncreasingEntry` and `ScheduleCancel` (DMS lease renewal) fail closed on
    /// skew, unsynced stratum/leap state, stale probe TTL, or probe failure.
    pub fn allows_intent(
        &self,
        intent: ExecutionIntentKind,
        now_mono_ns: u64,
    ) -> Result<(), HostClockBlock> {
        if is_clock_guard_exempt(intent) {
            return Ok(());
        }
        if matches!(&self.state, ProbeState::Unavailable(_))
            && self.config.policy == HostClockPolicy::WarnIfUnavailable
        {
            return Ok(());
        }
        let (verdict, detail) = self.evaluate(now_mono_ns);
        if verdict == HostClockVerdict::Healthy {
            Ok(())
        } else {
            Err(HostClockBlock {
                intent,
                verdict,
                detail,
            })
        }
    }

    fn evaluate(&self, now_mono_ns: u64) -> (HostClockVerdict, String) {
        use HostClockVerdict::*;
        let snap = match &self.state {
            ProbeState::Uninitialized => return (StaleProbe, "no snapshot recorded".to_owned()),
            ProbeState::Unavailable(m) | ProbeState::Failed(m) => return (ProbeFailed, m.clone()),
            ProbeState::Sampled(snap) => snap,
        };
        let Some(age_ns) = now_mono_ns.checked_sub(snap.sampled_mono_ns) else {
            return (
                Unsynced,
                format!("mono regressed ({now_mono_ns} < {})", snap.sampled_mono_ns),
            );
        };
        let ttl_ns = u64::try_from(self.config.snapshot_ttl.as_nanos()).unwrap_or(u64::MAX);
        if age_ns > ttl_ns {
            return (StaleProbe, format!("age {age_ns}ns > ttl {ttl_ns}ns"));
        }
        if snap.stratum == 0 || snap.stratum >= 16 || !is_synced_leap_status(&snap.leap_status) {
            return (
                Unsynced,
                format!("stratum={} leap={:?}", snap.stratum, snap.leap_status),
            );
        }
        if !snap.offset_ms.is_finite()
            || !snap.root_dispersion_ms.is_finite()
            || snap.root_dispersion_ms < 0.0
        {
            return (
                SkewExceeded,
                format!(
                    "invalid offset={} disp={}",
                    snap.offset_ms, snap.root_dispersion_ms
                ),
            );
        }
        if snap.offset_ms.abs() > self.config.max_skew_ms {
            return (
                SkewExceeded,
                format!(
                    "|offset_ms|={} > {}",
                    snap.offset_ms.abs(),
                    self.config.max_skew_ms
                ),
            );
        }
        if let Some(max_disp) = self.config.max_root_dispersion_ms
            && snap.root_dispersion_ms > max_disp
        {
            return (
                SkewExceeded,
                format!("disp={} > {max_disp}", snap.root_dispersion_ms),
            );
        }
        (Healthy, "ok".to_owned())
    }
}

/// Allowlist of valid synchronized `chronyc tracking` leap statuses.
#[inline]
#[must_use]
fn is_synced_leap_status(leap_status: &str) -> bool {
    let norm = leap_status.trim();
    norm.eq_ignore_ascii_case("normal")
        || norm.eq_ignore_ascii_case("insert second")
        || norm.eq_ignore_ascii_case("delete second")
}

/// Risk-reducing exits, emergency hedges, and cancels are never blocked by host clock skew.
/// Entry orders and DMS lease renewals (`ScheduleCancel`) require a verified healthy host clock.
#[inline]
#[must_use]
pub const fn is_clock_guard_exempt(intent: ExecutionIntentKind) -> bool {
    matches!(
        intent,
        ExecutionIntentKind::ReduceOnlyExit
            | ExecutionIntentKind::EmergencyHedge
            | ExecutionIntentKind::Cancel
            | ExecutionIntentKind::CancelAll
    )
}

/// Default maximum tolerated venue vs. local wall-clock skew in milliseconds (including half-RTT).
pub const DEFAULT_MAX_VENUE_CLOCK_SKEW_MS: u64 = 5_000;
/// Default maximum tolerated probe round-trip time (ms) for a venue clock sample.
pub const DEFAULT_MAX_VENUE_PROBE_RTT_MS: u64 = 3_000;
/// Default maximum age of a cached venue clock sample before failing closed.
pub const DEFAULT_VENUE_CLOCK_TTL: Duration = Duration::from_secs(60);

/// Parse an HTTP `Date` header (RFC 7231 IMF-fixdate / UTC RFC 2822) into Unix epoch milliseconds.
pub fn parse_http_date_unix_ms(header_value: &str) -> Result<u64, HostClockProbeError> {
    let trimmed = header_value.trim();
    if trimmed.is_empty() {
        return Err(HostClockProbeError::ParseError(
            "empty HTTP Date header".to_owned(),
        ));
    }
    let dt = chrono::DateTime::parse_from_rfc2822(trimmed).map_err(|err| {
        HostClockProbeError::ParseError(format!("invalid HTTP Date header: {err}"))
    })?;
    if dt.offset().local_minus_utc() != 0 {
        return Err(HostClockProbeError::ParseError(
            "HTTP Date header must be UTC/GMT".to_owned(),
        ));
    }
    u64::try_from(dt.timestamp_millis()).map_err(|_| {
        HostClockProbeError::ParseError("HTTP Date header precedes Unix epoch".to_owned())
    })
}

/// Configuration for [`VenueClockSkewGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VenueClockSkewConfig {
    pub max_skew_ms: u64,
    pub max_probe_rtt_ms: u64,
    pub snapshot_ttl: Duration,
}

impl Default for VenueClockSkewConfig {
    fn default() -> Self {
        Self {
            max_skew_ms: DEFAULT_MAX_VENUE_CLOCK_SKEW_MS,
            max_probe_rtt_ms: DEFAULT_MAX_VENUE_PROBE_RTT_MS,
            snapshot_ttl: DEFAULT_VENUE_CLOCK_TTL,
        }
    }
}

impl VenueClockSkewConfig {
    pub fn validate(&self) -> Result<(), HostClockProbeError> {
        let bad = |msg: &str| Err(HostClockProbeError::InvalidConfig(msg.to_owned()));
        if self.max_skew_ms == 0 {
            return bad("venue max_skew_ms must be > 0");
        }
        if self.max_probe_rtt_ms == 0 {
            return bad("venue max_probe_rtt_ms must be > 0");
        }
        if self.snapshot_ttl.is_zero() {
            return bad("venue snapshot_ttl must be non-zero");
        }
        Ok(())
    }
}

/// Single local-vs-venue wall-clock comparison sample (Christian's algorithm midpoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VenueClockSample {
    pub venue_unix_ms: u64,
    pub local_midpoint_unix_ms: u64,
    pub rtt_ms: u64,
    pub sampled_mono_ns: u64,
}

impl VenueClockSample {
    /// Conservative upper bound on absolute clock skew: `|local_mid - venue| + ceil(rtt / 2)`.
    #[inline]
    #[must_use]
    pub const fn worst_case_skew_ms(self) -> u64 {
        self.local_midpoint_unix_ms
            .abs_diff(self.venue_unix_ms)
            .saturating_add(self.rtt_ms.div_ceil(2))
    }
}

/// Fail-closed guard verifying host-to-venue wall-clock skew stays within safe signing/expiry bounds.
#[derive(Debug, Clone)]
pub struct VenueClockSkewGuard {
    config: VenueClockSkewConfig,
    last_sample: Option<VenueClockSample>,
}

impl VenueClockSkewGuard {
    pub fn new(config: VenueClockSkewConfig) -> Result<Self, HostClockProbeError> {
        config.validate()?;
        Ok(Self {
            config,
            last_sample: None,
        })
    }

    pub fn record_sample(&mut self, sample: VenueClockSample) -> HostClockVerdict {
        self.last_sample = Some(sample);
        self.verdict(sample.sampled_mono_ns)
    }

    #[must_use]
    pub fn verdict(&self, now_mono_ns: u64) -> HostClockVerdict {
        self.evaluate(now_mono_ns).0
    }

    /// Zero-I/O admission gate mirroring [`HostClockGuard::allows_intent`].
    ///
    /// Risk-reducing exits, emergency hedges, and cancels are ALWAYS exempt.
    pub fn allows_intent(
        &self,
        intent: ExecutionIntentKind,
        now_mono_ns: u64,
    ) -> Result<(), HostClockBlock> {
        if is_clock_guard_exempt(intent) {
            return Ok(());
        }
        let (verdict, detail) = self.evaluate(now_mono_ns);
        if verdict == HostClockVerdict::Healthy {
            Ok(())
        } else {
            Err(HostClockBlock {
                intent,
                verdict,
                detail,
            })
        }
    }

    fn evaluate(&self, now_mono_ns: u64) -> (HostClockVerdict, String) {
        use HostClockVerdict::*;
        let Some(sample) = self.last_sample else {
            return (StaleProbe, "no venue clock sample recorded".to_owned());
        };
        let Some(age_ns) = now_mono_ns.checked_sub(sample.sampled_mono_ns) else {
            return (
                Unsynced,
                format!(
                    "mono regressed ({now_mono_ns} < {})",
                    sample.sampled_mono_ns
                ),
            );
        };
        let ttl_ns = u64::try_from(self.config.snapshot_ttl.as_nanos()).unwrap_or(u64::MAX);
        if age_ns > ttl_ns {
            return (
                StaleProbe,
                format!("venue clock age {age_ns}ns > ttl {ttl_ns}ns"),
            );
        }
        if sample.venue_unix_ms == 0 || sample.local_midpoint_unix_ms == 0 {
            return (Unsynced, "zero venue or local epoch timestamp".to_owned());
        }
        if sample.rtt_ms > self.config.max_probe_rtt_ms {
            return (
                ProbeFailed,
                format!(
                    "venue clock probe rtt {}ms > max {}ms",
                    sample.rtt_ms, self.config.max_probe_rtt_ms
                ),
            );
        }
        let worst_skew = sample.worst_case_skew_ms();
        if worst_skew > self.config.max_skew_ms {
            return (
                SkewExceeded,
                format!(
                    "venue worst-case skew {}ms (raw={}ms, rtt={}ms) > max {}ms",
                    worst_skew,
                    sample.local_midpoint_unix_ms.abs_diff(sample.venue_unix_ms),
                    sample.rtt_ms,
                    self.config.max_skew_ms
                ),
            );
        }
        (Healthy, "ok".to_owned())
    }
}

#[cfg(test)]
#[path = "clock_guard_tests.rs"]
mod tests;
