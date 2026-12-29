//! Deterministic Single-Seed Chaos Simulation (DST) for Layer 3 execution invariants.

mod rng;
mod rollover;
mod sweep;
mod world;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub use rng::{DstRng, fnv1a64};
pub use sweep::{DstSweepReport, run_dst_seed_sweep, run_dst_seed_sweep_with_cross_day};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
const TRACE_RING_CAP: usize = 32;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StepTrace {
    pub step: usize,
    pub unix_ms: u64,
    pub mark_cents: i64,
    pub pos_primary_milli: i64,
    pub pos_hedge_milli: i64,
    pub active_orders: usize,
    pub ws_pending: usize,
    pub fills: u64,
    pub reconciles: u64,
    pub crashes: u64,
}

pub(super) struct TraceRing {
    buf: [StepTrace; TRACE_RING_CAP],
    len: usize,
    next: usize,
}

impl TraceRing {
    pub(super) fn new() -> Self {
        Self {
            buf: [StepTrace::default(); TRACE_RING_CAP],
            len: 0,
            next: 0,
        }
    }

    pub(super) fn push(&mut self, entry: StepTrace) {
        self.buf[self.next] = entry;
        self.next = (self.next + 1) % TRACE_RING_CAP;
        self.len = (self.len + 1).min(TRACE_RING_CAP);
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn format_dump(&self) -> String {
        let mut out = String::new();
        let start = if self.len == TRACE_RING_CAP {
            self.next
        } else {
            0
        };
        for offset in 0..self.len {
            let e = self.buf[(start + offset) % TRACE_RING_CAP];
            let _ = writeln!(
                out,
                "step={} ts_ms={} mark_c={} pos=[{},{}] active={} ws_q={} fills={} rec={} crash={}",
                e.step,
                e.unix_ms,
                e.mark_cents,
                e.pos_primary_milli,
                e.pos_hedge_milli,
                e.active_orders,
                e.ws_pending,
                e.fills,
                e.reconciles,
                e.crashes
            );
        }
        out
    }
}

/// Configuration for deterministic single-seed chaos simulation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DstConfig {
    pub seed: u64,
    pub steps: usize,
    pub initial_capital_usd: f64,
    pub max_exposure_usd: f64,
    pub fault_scale_bps: u64,
    pub crash_bps: u64,
    pub force_all_fault_classes: bool,
    #[serde(default)]
    pub start_unix_ms: Option<u64>,
    #[serde(default)]
    pub cross_day_rollover: bool,
}

impl DstConfig {
    pub fn for_seed(seed: u64, steps: usize) -> Self {
        Self {
            seed,
            steps: steps.max(1),
            initial_capital_usd: 100_000.0,
            max_exposure_usd: 50_000.0,
            fault_scale_bps: 10_000,
            crash_bps: 200,
            force_all_fault_classes: true,
            start_unix_ms: None,
            cross_day_rollover: false,
        }
    }
}

/// Fault counts observed during a DST run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DstFaultCounts {
    pub ws_reordered: u64,
    pub ws_dropped: u64,
    pub ws_disconnects: u64,
    pub http_429_bursts: u64,
    pub http_502_rejects: u64,
    pub uncertain_timeouts: u64,
    pub partial_fills: u64,
    pub cancel_fill_races: u64,
    pub crashes_injected: u64,
}

/// Byte-exact deterministic summary emitted by [`run_dst_simulation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DstReport {
    pub passed: bool,
    pub seed: u64,
    pub steps: usize,
    pub steps_executed: usize,
    pub crashes_recovered: u64,
    pub faults_injected: u64,
    pub fault_counts: DstFaultCounts,
    pub orders_submitted: u64,
    pub fills_applied: u64,
    pub reconciliations: u64,
    pub max_abs_orphan_after_drain: f64,
    pub capital_conservation_err: f64,
    pub max_reserved_gap: f64,
    pub final_equity_usd: f64,
    pub final_session_epoch: u16,
    pub latency_decision_to_ack_count: u64,
    pub latency_decision_to_ack_p99_us: u64,
    #[serde(default)]
    pub utc_day_rollovers: u64,
    #[serde(default)]
    pub dms_blocks: u64,
    #[serde(default)]
    pub daily_loss_blocks: u64,
    #[serde(default)]
    pub ws_graceful_rollovers: u64,
    pub state_hash: String,
}

/// Run a complete deterministic single-seed chaos simulation and verify all execution invariants.
pub fn run_dst_simulation(config: &DstConfig) -> Result<DstReport> {
    ensure!(config.steps >= 1 && config.initial_capital_usd > 0.0);
    let parent = std::env::temp_dir();
    fs::create_dir_all(&parent)?;
    run_in_workspace(&parent, &TMP_SEQ, |jpath| world::run_inner(config, jpath))
}

fn run_in_workspace<T, F>(parent: &Path, sequence: &AtomicU64, runner: F) -> Result<T>
where
    F: FnOnce(PathBuf) -> Result<T>,
{
    let dir = create_workspace(parent, sequence)?;
    match runner(dir.join("dst_journal.jsonl")) {
        Ok(report) => {
            let _ = fs::remove_dir_all(&dir);
            Ok(report)
        }
        Err(err) => Err(err.context(format!(
            "DST failure artifacts preserved at {}",
            dir.display()
        ))),
    }
}

fn create_workspace(parent: &Path, sequence: &AtomicU64) -> io::Result<PathBuf> {
    let pid = std::process::id();
    loop {
        let seq = sequence.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("aleph_dst_{pid}_{seq}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_skips_journal_left_by_previous_process_with_same_pid() {
        let parent = create_workspace(&std::env::temp_dir(), &TMP_SEQ).unwrap();
        let stale = create_workspace(&parent, &AtomicU64::new(1)).unwrap();
        let journal = stale.join("dst_journal.jsonl");
        fs::write(&journal, b"interrupted simulation").unwrap();

        let fresh = create_workspace(&parent, &AtomicU64::new(1)).unwrap();
        let fresh_has_journal = fresh.join("dst_journal.jsonl").exists();
        let stale_contents = fs::read(&journal).unwrap();
        fs::remove_dir_all(&parent).unwrap();

        assert_ne!(fresh, stale);
        assert!(!fresh_has_journal);
        assert_eq!(stale_contents, b"interrupted simulation");
    }

    #[test]
    fn failure_preserves_workspace_and_trace_ring_keeps_latest_32_steps() {
        let mut ring = TraceRing::new();
        for step in 0..40 {
            ring.push(StepTrace {
                step,
                unix_ms: 1_000 + step as u64,
                ..StepTrace::default()
            });
        }
        assert_eq!(ring.len(), TRACE_RING_CAP);
        let dump = ring.format_dump();
        let lines: Vec<_> = dump.lines().collect();
        assert_eq!(lines.len(), TRACE_RING_CAP);
        assert!(lines[0].starts_with("step=8 ts_ms=1008 "));
        assert!(lines[31].starts_with("step=39 ts_ms=1039 "));

        let parent = create_workspace(&std::env::temp_dir(), &TMP_SEQ).unwrap();
        let mut captured_dir = None;
        let err = run_in_workspace(&parent, &AtomicU64::new(1), |jpath| -> Result<()> {
            fs::write(&jpath, b"{\"event\":\"session_start\"}\n")?;
            fs::write(jpath.with_file_name("dst_failure_ring.txt"), &dump)?;
            captured_dir = jpath.parent().map(Path::to_path_buf);
            anyhow::bail!("injected invariant failure")
        })
        .unwrap_err();
        let preserved = captured_dir.expect("workspace dir");
        assert!(preserved.join("dst_journal.jsonl").exists());
        assert!(preserved.join("dst_failure_ring.txt").exists());
        assert!(format!("{err:#}").contains(&preserved.display().to_string()));
        fs::remove_dir_all(&parent).unwrap();
    }
}
