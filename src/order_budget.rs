//! Per-venue sliding-window order budget, soft-cap entry suppression, and 429 cooldown/halt guard.
//!
//! Risk-reducing exits, emergency hedges, and cancels are strictly exempt from all caps,
//! cooldowns, and halts so open exposure can always be flattened.

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static PORTFOLIO_LEDGER_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Classification of an order intent for per-venue budget admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderIntentClass {
    RiskIncreasingEntry,
    ReduceOnlyExit,
    EmergencyHedge,
    Cancel,
}

impl OrderIntentClass {
    /// Returns `true` for risk-reducing / cancel classes that are strictly exempt
    /// from soft caps, hard caps, rate-limit cooldowns, and halts.
    #[inline]
    pub const fn is_exempt(self) -> bool {
        !matches!(self, Self::RiskIncreasingEntry)
    }
}

/// How a multi-transaction batch (`SendTxBatch`) accounts quota weight (`OPT-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchQuotaMode {
    /// Legacy flat-weight accounting: one non-empty batch consumes 1 quota unit total.
    #[default]
    SingleUnit,
    /// Lighter `SendTxBatch` semantics: each admitted transaction consumes 1 quota unit.
    PerTransaction,
}

/// Per-batch admission breakdown returned by [`VenueOrderBudget::admit_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchBudgetDecision {
    pub mode: BatchQuotaMode,
    /// Per-intent decision aligned 1:1 with the input `&[OrderIntentClass]` slice.
    pub item_decisions: Vec<BudgetDecision>,
    pub admitted_count: usize,
    pub exempt_admitted: usize,
    pub entry_admitted: usize,
    pub entry_blocked: usize,
    /// Exact weight to pass to [`VenueOrderBudget::record_dispatch`] when sending the admitted items.
    pub admitted_weight: u32,
}

impl BatchBudgetDecision {
    pub fn is_allowed(&self, idx: usize) -> bool {
        self.item_decisions.get(idx).is_some_and(|d| d.is_allowed())
    }

    pub fn all_allowed(&self) -> bool {
        self.entry_blocked == 0
    }

    pub fn any_allowed(&self) -> bool {
        self.admitted_count > 0
    }
}

/// Per-venue sliding order weight budget and 429 rate-limit escalation settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrderBudgetConfig {
    pub window_ms: u64,
    pub max_weight_per_window: u32,
    pub entry_soft_cap_pct: u8,
    pub cooldown_ms_on_rate_limit: u64,
    pub max_consecutive_rate_limits_before_halt: u32,
}

impl Default for OrderBudgetConfig {
    fn default() -> Self {
        Self {
            window_ms: 60_000,
            max_weight_per_window: 60,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        }
    }
}

impl OrderBudgetConfig {
    /// Validate that every window, cap, cooldown, and escalation threshold is strictly positive and bounded.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.window_ms > 0, "order_budget.window_ms must be > 0");
        ensure!(
            self.max_weight_per_window > 0,
            "order_budget.max_weight_per_window must be > 0"
        );
        ensure!(
            (1..=100).contains(&self.entry_soft_cap_pct),
            "order_budget.entry_soft_cap_pct must be in 1..=100"
        );
        ensure!(
            self.cooldown_ms_on_rate_limit > 0,
            "order_budget.cooldown_ms_on_rate_limit must be > 0"
        );
        ensure!(
            self.max_consecutive_rate_limits_before_halt > 0,
            "order_budget.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(())
    }

    /// Soft entry weight threshold within one sliding window (`>= 1`).
    pub fn entry_soft_limit(&self) -> u32 {
        ((u64::from(self.max_weight_per_window) * u64::from(self.entry_soft_cap_pct)) / 100)
            .max(1)
            .min(u64::from(u32::MAX)) as u32
    }
}

/// Admission decision for an order intent against a single venue's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum BudgetDecision {
    Allowed,
    BlockedSoftCap { used_weight: u32, soft_limit: u32 },
    BlockedHardCap { used_weight: u32, max_weight: u32 },
    BlockedCooldown { remaining_ms: u64 },
    BlockedHalted { consecutive_rate_limits: u32 },
}

impl BudgetDecision {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn is_halted(self) -> bool {
        matches!(self, Self::BlockedHalted { .. })
    }

    const fn severity_rank(self) -> u8 {
        match self {
            Self::Allowed => 0,
            Self::BlockedSoftCap { .. } => 1,
            Self::BlockedHardCap { .. } => 2,
            Self::BlockedCooldown { .. } => 3,
            Self::BlockedHalted { .. } => 4,
        }
    }
}

#[inline]
const fn more_severe_block(a: BudgetDecision, b: BudgetDecision) -> BudgetDecision {
    if b.severity_rank() > a.severity_rank() {
        b
    } else {
        a
    }
}

#[derive(Debug, Clone, Copy)]
struct EntryGateState {
    halted: bool,
    consecutive_rate_limits: u32,
    cooldown_until_ms: u64,
    now: u64,
    baseline_weight: u32,
    add_weight: u32,
    soft_limit: u32,
    hard_limit: u32,
}

fn check_window_entry(state: EntryGateState) -> BudgetDecision {
    if state.halted {
        return BudgetDecision::BlockedHalted {
            consecutive_rate_limits: state.consecutive_rate_limits,
        };
    }
    if state.now < state.cooldown_until_ms {
        return BudgetDecision::BlockedCooldown {
            remaining_ms: state.cooldown_until_ms - state.now,
        };
    }
    let projected = state.baseline_weight.saturating_add(state.add_weight);
    if projected > state.hard_limit {
        return BudgetDecision::BlockedHardCap {
            used_weight: state.baseline_weight,
            max_weight: state.hard_limit,
        };
    }
    if projected > state.soft_limit {
        return BudgetDecision::BlockedSoftCap {
            used_weight: state.baseline_weight,
            soft_limit: state.soft_limit,
        };
    }
    BudgetDecision::Allowed
}

#[derive(Debug, Clone, Default)]
struct SlidingWindowCounter {
    events: VecDeque<(u64, u32)>,
    weight: u32,
}

impl SlidingWindowCounter {
    fn prune(&mut self, now: u64, window_ms: u64) {
        while let Some(&(ts, w)) = self.events.front() {
            if ts.saturating_add(window_ms) <= now {
                self.events.pop_front();
                self.weight = self.weight.saturating_sub(w);
            } else {
                break;
            }
        }
        if self.events.is_empty() {
            self.weight = 0;
        }
    }

    fn record(&mut self, now: u64, weight: u32) {
        if weight > 0 {
            self.events.push_back((now, weight));
            self.weight = self.weight.saturating_add(weight);
        }
    }

    fn record_observed(&mut self, at: u64, now: u64, window_ms: u64, weight: u32) {
        if weight > 0 && at.saturating_add(window_ms) > now {
            let index = self.events.partition_point(|&(ts, _)| ts <= at);
            self.events.insert(index, (at, weight));
            self.weight = self.weight.saturating_add(weight);
        }
    }
}

/// Default ring capacity for [`SharedQuotaBacking`].
pub const DEFAULT_SHARED_QUOTA_CAPACITY: u32 = 1024;
const SHARED_QUOTA_MAGIC: [u8; 8] = *b"ALPHQTA1";
const SHARED_QUOTA_VERSION: u32 = 1;
const SHARED_QUOTA_HEADER_BYTES: usize = 48;
const SHARED_QUOTA_ENTRY_BYTES: usize = 16;

/// One dispatch slot persisted in [`SharedQuotaBacking`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedQuotaEntry {
    pub ts_ms: u64,
    pub weight: u32,
    pub pid: u32,
}

/// Cross-process snapshot of a [`SharedQuotaBacking`] ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedQuotaSnapshot {
    pub window_weight: u32,
    pub last_now_ms: u64,
    pub cooldown_until_ms: u64,
    pub consecutive_rate_limits: u32,
    pub halted: bool,
    pub active_entries: usize,
    pub total_dispatches: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SharedQuotaHeader {
    capacity: u32,
    write_cursor: u64,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    consecutive_rate_limits: u32,
    halted: bool,
}

impl SharedQuotaHeader {
    fn encode(self) -> [u8; SHARED_QUOTA_HEADER_BYTES] {
        let mut buf = [0u8; SHARED_QUOTA_HEADER_BYTES];
        buf[0..8].copy_from_slice(&SHARED_QUOTA_MAGIC);
        buf[8..12].copy_from_slice(&SHARED_QUOTA_VERSION.to_le_bytes());
        buf[12..16].copy_from_slice(&self.capacity.to_le_bytes());
        buf[16..24].copy_from_slice(&self.write_cursor.to_le_bytes());
        buf[24..32].copy_from_slice(&self.last_now_ms.to_le_bytes());
        buf[32..40].copy_from_slice(&self.cooldown_until_ms.to_le_bytes());
        buf[40..44].copy_from_slice(&self.consecutive_rate_limits.to_le_bytes());
        buf[44] = u8::from(self.halted);
        buf
    }

    fn decode(buf: &[u8; SHARED_QUOTA_HEADER_BYTES]) -> Result<Self> {
        ensure!(
            buf[0..8] == SHARED_QUOTA_MAGIC,
            "shared quota ledger magic mismatch"
        );
        let version = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        ensure!(
            version == SHARED_QUOTA_VERSION,
            "unsupported shared quota ledger version: {version}"
        );
        let capacity = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        ensure!(capacity > 0, "shared quota ledger capacity must be > 0");
        ensure!(
            buf[44] <= 1,
            "shared quota ledger halted byte must be 0 or 1"
        );
        Ok(Self {
            capacity,
            write_cursor: u64::from_le_bytes([
                buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
            ]),
            last_now_ms: u64::from_le_bytes([
                buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
            ]),
            cooldown_until_ms: u64::from_le_bytes([
                buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
            ]),
            consecutive_rate_limits: u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
            halted: buf[44] != 0,
        })
    }
}

struct SharedLedgerGuard<'a> {
    _in_proc: parking_lot::MutexGuard<'a, ()>,
    file: &'a File,
}

impl<'a> SharedLedgerGuard<'a> {
    fn acquire(in_proc_lock: &'a Mutex<()>, file: &'a File) -> Result<Self> {
        let _in_proc = in_proc_lock.lock();
        file.lock()
            .context("failed to acquire flock on shared quota ledger")?;
        Ok(Self { _in_proc, file })
    }
}

impl Drop for SharedLedgerGuard<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Optional POSIX `flock`-backed cross-process circular quota ledger.
///
/// Stores a fixed circular buffer of `(ts_ms, weight, pid)` entries plus shared
/// `cooldown_until_ms`, `consecutive_rate_limits`, and `halted` state so multiple processes
/// sharing the same exchange L1 address / IP enforce a single ceiling without 429 storms.
#[derive(Debug, Clone)]
pub struct SharedQuotaBacking {
    path: PathBuf,
    file: Arc<File>,
    in_proc_lock: Arc<Mutex<()>>,
    capacity: u32,
}

impl SharedQuotaBacking {
    /// Open or initialize a shared quota ledger with [`DEFAULT_SHARED_QUOTA_CAPACITY`].
    pub fn open_default(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path, DEFAULT_SHARED_QUOTA_CAPACITY)
    }

    /// Open or initialize a shared quota ledger with an explicit circular buffer `capacity`.
    pub fn open(path: impl AsRef<Path>, capacity: u32) -> Result<Self> {
        ensure!(capacity > 0, "shared_quota.capacity must be > 0");
        let path_ref = path.as_ref();
        if let Some(parent) = path_ref.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating shared quota dir {}", parent.display()))?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts
            .open(path_ref)
            .with_context(|| format!("opening shared quota ledger {}", path_ref.display()))?;

        let in_proc_lock = Arc::new(Mutex::new(()));
        {
            let _guard = SharedLedgerGuard::acquire(&in_proc_lock, &file)?;
            let expected_len = Self::file_len_for_capacity(capacity)?;
            let len = file.metadata()?.len();
            let mut file_ref = &file;
            if len == 0 {
                let header = SharedQuotaHeader {
                    capacity,
                    write_cursor: 0,
                    last_now_ms: 0,
                    cooldown_until_ms: 0,
                    consecutive_rate_limits: 0,
                    halted: false,
                };
                file_ref.seek(SeekFrom::Start(0))?;
                file_ref.write_all(&header.encode())?;
                let zeros = vec![0u8; (capacity as usize) * SHARED_QUOTA_ENTRY_BYTES];
                file_ref.write_all(&zeros)?;
                file_ref.sync_data()?;
            } else {
                ensure!(
                    len == expected_len,
                    "shared quota ledger size mismatch: expected {expected_len} bytes, got {len}"
                );
                let header = Self::read_header_locked(&file)?;
                ensure!(
                    header.capacity == capacity,
                    "shared quota ledger capacity mismatch: expected {capacity}, got {}",
                    header.capacity
                );
            }
        }

        Ok(Self {
            path: path_ref.to_path_buf(),
            file: Arc::new(file),
            in_proc_lock,
            capacity,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    fn file_len_for_capacity(capacity: u32) -> Result<u64> {
        let entries_bytes = u64::from(capacity)
            .checked_mul(SHARED_QUOTA_ENTRY_BYTES as u64)
            .context("shared quota capacity overflow")?;
        Ok((SHARED_QUOTA_HEADER_BYTES as u64) + entries_bytes)
    }

    fn read_header_locked(mut file: &File) -> Result<SharedQuotaHeader> {
        let mut hbuf = [0u8; SHARED_QUOTA_HEADER_BYTES];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hbuf)?;
        SharedQuotaHeader::decode(&hbuf)
    }

    fn write_header_locked(mut file: &File, header: SharedQuotaHeader) -> Result<()> {
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header.encode())?;
        Ok(())
    }

    fn read_all_entries_locked(&self, mut file: &File) -> Result<Vec<SharedQuotaEntry>> {
        let mut raw = vec![0u8; (self.capacity as usize) * SHARED_QUOTA_ENTRY_BYTES];
        file.seek(SeekFrom::Start(SHARED_QUOTA_HEADER_BYTES as u64))?;
        file.read_exact(&mut raw)?;
        let mut out = Vec::with_capacity(self.capacity as usize);
        for chunk in raw.as_chunks::<SHARED_QUOTA_ENTRY_BYTES>().0 {
            out.push(SharedQuotaEntry {
                ts_ms: u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]),
                weight: u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
                pid: u32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]),
            });
        }
        Ok(out)
    }

    fn write_slot_locked(
        &self,
        mut file: &File,
        slot_idx: u64,
        entry: SharedQuotaEntry,
    ) -> Result<()> {
        let offset = (SHARED_QUOTA_HEADER_BYTES as u64)
            + (slot_idx % u64::from(self.capacity)) * (SHARED_QUOTA_ENTRY_BYTES as u64);
        let mut ebuf = [0u8; SHARED_QUOTA_ENTRY_BYTES];
        ebuf[0..8].copy_from_slice(&entry.ts_ms.to_le_bytes());
        ebuf[8..12].copy_from_slice(&entry.weight.to_le_bytes());
        ebuf[12..16].copy_from_slice(&entry.pid.to_le_bytes());
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&ebuf)?;
        Ok(())
    }

    fn compute_snapshot(
        header: SharedQuotaHeader,
        entries: &[SharedQuotaEntry],
        now: u64,
        window_ms: u64,
    ) -> SharedQuotaSnapshot {
        let mut window_weight = 0u32;
        let mut active_entries = 0usize;
        for entry in entries {
            if entry.weight > 0 && entry.ts_ms.saturating_add(window_ms) > now {
                window_weight = window_weight.saturating_add(entry.weight);
                active_entries += 1;
            }
        }
        SharedQuotaSnapshot {
            window_weight,
            last_now_ms: now,
            cooldown_until_ms: header.cooldown_until_ms,
            consecutive_rate_limits: header.consecutive_rate_limits,
            halted: header.halted,
            active_entries,
            total_dispatches: header.write_cursor,
        }
    }

    /// Read a consistent cross-process snapshot at `now_ms` for `window_ms`.
    pub fn snapshot(&self, now_ms: u64, window_ms: u64) -> Result<SharedQuotaSnapshot> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let mut header = Self::read_header_locked(&self.file)?;
        let now = header.last_now_ms.max(now_ms);
        if now != header.last_now_ms {
            header.last_now_ms = now;
            Self::write_header_locked(&self.file, header)?;
        }
        let entries = self.read_all_entries_locked(&self.file)?;
        Ok(Self::compute_snapshot(header, &entries, now, window_ms))
    }

    /// Read shared `halted` header flag under `flock`.
    pub fn is_halted(&self) -> Result<bool> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        Ok(Self::read_header_locked(&self.file)?.halted)
    }

    /// Return all active non-zero circular buffer entries (ordered by slot).
    pub fn entries(&self) -> Result<Vec<SharedQuotaEntry>> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let entries = self.read_all_entries_locked(&self.file)?;
        Ok(entries.into_iter().filter(|e| e.weight > 0).collect())
    }

    /// Record a dispatched `weight` under `flock` with explicit `pid`.
    pub fn record_dispatch(&self, now_ms: u64, weight: u32, pid: u32) -> Result<()> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let mut header = Self::read_header_locked(&self.file)?;
        let now = header.last_now_ms.max(now_ms);
        header.last_now_ms = now;
        if weight > 0 {
            let slot = header.write_cursor;
            header.write_cursor = header.write_cursor.saturating_add(1);
            self.write_slot_locked(
                &self.file,
                slot,
                SharedQuotaEntry {
                    ts_ms: now,
                    weight,
                    pid,
                },
            )?;
        }
        Self::write_header_locked(&self.file, header)
    }

    /// Atomically admit and record a dispatch under a single `flock` critical section.
    ///
    /// Exempt intents (`ReduceOnlyExit`, `EmergencyHedge`, `Cancel`) are ALWAYS admitted and
    /// still recorded into the shared ledger so other processes observe reduced headroom.
    pub fn try_admit_and_record(
        &self,
        now_ms: u64,
        window_ms: u64,
        class: OrderIntentClass,
        weight: u32,
        soft_limit: u32,
        hard_limit: u32,
    ) -> Result<BudgetDecision> {
        self.admit_and_record_with_pid(
            now_ms,
            window_ms,
            class,
            weight,
            (soft_limit, hard_limit),
            std::process::id(),
        )
    }

    fn admit_and_record_with_pid(
        &self,
        now_ms: u64,
        window_ms: u64,
        class: OrderIntentClass,
        weight: u32,
        limits: (u32, u32),
        pid: u32,
    ) -> Result<BudgetDecision> {
        let (soft_limit, hard_limit) = limits;
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let mut header = Self::read_header_locked(&self.file)?;
        let now = header.last_now_ms.max(now_ms);
        header.last_now_ms = now;
        let entries = self.read_all_entries_locked(&self.file)?;
        let snap = Self::compute_snapshot(header, &entries, now, window_ms);

        let decision = if class.is_exempt() {
            BudgetDecision::Allowed
        } else {
            check_window_entry(EntryGateState {
                halted: snap.halted,
                consecutive_rate_limits: snap.consecutive_rate_limits,
                cooldown_until_ms: snap.cooldown_until_ms,
                now,
                baseline_weight: snap.window_weight,
                add_weight: weight,
                soft_limit,
                hard_limit,
            })
        };

        if decision.is_allowed() && weight > 0 {
            let slot = header.write_cursor;
            header.write_cursor = header.write_cursor.saturating_add(1);
            self.write_slot_locked(
                &self.file,
                slot,
                SharedQuotaEntry {
                    ts_ms: now,
                    weight,
                    pid,
                },
            )?;
        }
        Self::write_header_locked(&self.file, header)?;
        Ok(decision)
    }

    /// Record a rate-limit cooldown and sticky halt escalation across processes.
    pub fn record_rate_limit(
        &self,
        now_ms: u64,
        cooldown_ms: u64,
        max_consecutive_before_halt: u32,
    ) -> Result<bool> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let mut header = Self::read_header_locked(&self.file)?;
        let now = header.last_now_ms.max(now_ms);
        header.last_now_ms = now;
        header.consecutive_rate_limits = header.consecutive_rate_limits.saturating_add(1);
        header.cooldown_until_ms = header
            .cooldown_until_ms
            .max(now.saturating_add(cooldown_ms));
        if header.consecutive_rate_limits >= max_consecutive_before_halt {
            header.halted = true;
        }
        Self::write_header_locked(&self.file, header)?;
        Ok(header.halted)
    }

    /// Reset consecutive rate-limit streak unless `halted` is latched.
    pub fn record_success(&self) -> Result<()> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.file)?;
        let mut header = Self::read_header_locked(&self.file)?;
        if !header.halted && header.consecutive_rate_limits != 0 {
            header.consecutive_rate_limits = 0;
            Self::write_header_locked(&self.file, header)?;
        }
        Ok(())
    }
}

/// Explicit two-component slot exposure for [`SharedPortfolioGrossLedger`], keeping filled
/// inventory notional distinct from in-flight entry notional.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SlotGrossExposure {
    pub filled_gross_usd: f64,
    pub in_flight_entry_gross_usd: f64,
}

impl SlotGrossExposure {
    #[inline]
    pub fn total_reserved_gross_usd(self) -> f64 {
        self.filled_gross_usd + self.in_flight_entry_gross_usd
    }
}

/// Per-process slot snapshot inside [`SharedPortfolioGrossLedger`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioGrossSlot {
    pub pid: u32,
    pub filled_gross_usd: f64,
    pub reserved_gross_usd: f64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SharedPortfolioGrossState {
    version: u32,
    slots: BTreeMap<String, PortfolioGrossSlot>,
}

/// Admission outcome from [`SharedPortfolioGrossLedger::try_reserve_entry`].
#[derive(Debug, Clone, PartialEq)]
pub enum PortfolioCapDecision {
    Allowed {
        total_reserved_usd: f64,
        cap_usd: f64,
    },
    Blocked {
        current_total_usd: f64,
        requested_add_usd: f64,
        cap_usd: f64,
    },
}

impl PortfolioCapDecision {
    #[inline]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

/// POSIX `flock`-backed cross-process shared portfolio gross notional ledger.
///
/// Tracks `filled_gross_usd` and `reserved_gross_usd` per `slot_id` (symbol/process).
/// Fail-closed across crashes: crashed slots retain their last reserved gross exposure
/// until that slot restarts, reconciles on-exchange inventory, and calls `sync_slot_gross`.
#[derive(Debug, Clone)]
pub struct SharedPortfolioGrossLedger {
    path: PathBuf,
    lock_file: Arc<File>,
    in_proc_lock: Arc<Mutex<()>>,
}

impl SharedPortfolioGrossLedger {
    fn lock_path_for(path: &Path) -> PathBuf {
        let mut os = path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        ensure!(
            !path_ref.as_os_str().is_empty(),
            "portfolio_cap.ledger_path must be non-empty"
        );
        if let Some(parent) = path_ref.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating portfolio ledger dir {}", parent.display()))?;
        }
        let lock_path = Self::lock_path_for(path_ref);
        let mut lock_opts = OpenOptions::new();
        lock_opts.read(true).write(true).create(true);
        #[cfg(unix)]
        lock_opts.mode(0o600);
        let lock_file = lock_opts
            .open(&lock_path)
            .with_context(|| format!("opening portfolio ledger lock {}", lock_path.display()))?;

        let in_proc_lock = Arc::new(Mutex::new(()));
        {
            let _guard = SharedLedgerGuard::acquire(&in_proc_lock, &lock_file)?;
            Self::cleanup_orphan_tmp_locked(path_ref);
            match std::fs::metadata(path_ref) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::write_state_locked(
                    path_ref,
                    &SharedPortfolioGrossState {
                        version: 1,
                        slots: BTreeMap::new(),
                    },
                )?,
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("statting portfolio ledger {}", path_ref.display())
                    });
                }
                Ok(_) => {
                    let _ = Self::read_state_locked(path_ref)?;
                }
            }
        }
        Ok(Self {
            path: path_ref.to_path_buf(),
            lock_file: Arc::new(lock_file),
            in_proc_lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup_orphan_tmp_locked(path: &Path) {
        let Some(base) = path.file_name().and_then(|s| s.to_str()) else {
            return;
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let prefix = format!("{base}.tmp.");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for ent in entries.flatten() {
                if ent
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&prefix))
                    && ent.file_type().is_ok_and(|t| t.is_file())
                {
                    let _ = std::fs::remove_file(ent.path());
                }
            }
        }
    }

    fn read_state_locked(path: &Path) -> Result<SharedPortfolioGrossState> {
        let mut raw = String::new();
        File::open(path)
            .with_context(|| format!("reading shared portfolio ledger {}", path.display()))?
            .read_to_string(&mut raw)?;
        ensure!(
            !raw.trim().is_empty(),
            "corrupted empty shared portfolio ledger {}",
            path.display()
        );
        let state: SharedPortfolioGrossState =
            serde_json::from_str(&raw).context("parsing shared portfolio gross ledger JSON")?;
        ensure!(
            state.version == 1,
            "unsupported shared portfolio ledger version {}",
            state.version
        );
        Ok(state)
    }

    fn write_state_locked(path: &Path, state: &SharedPortfolioGrossState) -> Result<()> {
        let encoded = serde_json::to_vec_pretty(state)?;
        let seq = PORTFOLIO_LEDGER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(format!(".tmp.{}.{seq}", std::process::id()));
        let tmp_path = PathBuf::from(tmp_os);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let write_res = (|| -> Result<()> {
            let mut tmp = opts
                .open(&tmp_path)
                .with_context(|| format!("creating {}", tmp_path.display()))?;
            tmp.write_all(&encoded)?;
            tmp.write_all(b"\n")?;
            tmp.sync_data()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err)
                .with_context(|| format!("renaming temp portfolio ledger to {}", path.display()));
        }
        Ok(())
    }

    /// Atomically check and reserve `add_gross_usd` for `slot_id` against `cap_usd`.
    pub fn try_reserve_entry(
        &self,
        slot_id: &str,
        current_filled_gross_usd: f64,
        add_gross_usd: f64,
        cap_usd: f64,
        now_ms: u64,
    ) -> Result<PortfolioCapDecision> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        ensure!(
            current_filled_gross_usd.is_finite()
                && current_filled_gross_usd >= 0.0
                && add_gross_usd.is_finite()
                && add_gross_usd >= 0.0
                && cap_usd.is_finite()
                && cap_usd > 0.0,
            "portfolio cap inputs must be finite and valid"
        );
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path)?;
        let other_total: f64 = state
            .slots
            .iter()
            .filter(|(k, _)| k.as_str() != slot_id)
            .map(|(_, s)| s.reserved_gross_usd.max(s.filled_gross_usd))
            .sum();
        let candidate_slot = current_filled_gross_usd + add_gross_usd;
        let next_total = other_total + candidate_slot;
        if next_total <= cap_usd + 1e-9 {
            state.slots.insert(
                slot_id.to_owned(),
                PortfolioGrossSlot {
                    pid: std::process::id(),
                    filled_gross_usd: current_filled_gross_usd,
                    reserved_gross_usd: candidate_slot,
                    updated_at_ms: now_ms,
                },
            );
            Self::write_state_locked(&self.path, &state)?;
            Ok(PortfolioCapDecision::Allowed {
                total_reserved_usd: next_total,
                cap_usd,
            })
        } else {
            Ok(PortfolioCapDecision::Blocked {
                current_total_usd: other_total + current_filled_gross_usd,
                requested_add_usd: add_gross_usd,
                cap_usd,
            })
        }
    }

    /// Reconcile `slot_id` to observed `filled_gross_usd` plus `in_flight_entry_gross_usd`.
    pub fn sync_slot_gross(
        &self,
        slot_id: &str,
        filled_gross_usd: f64,
        in_flight_entry_gross_usd: f64,
        now_ms: u64,
    ) -> Result<f64> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        ensure!(
            filled_gross_usd.is_finite()
                && filled_gross_usd >= 0.0
                && in_flight_entry_gross_usd.is_finite()
                && in_flight_entry_gross_usd >= 0.0,
            "sync_slot_gross notionals must be finite and >= 0"
        );
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path)?;
        state.slots.insert(
            slot_id.to_owned(),
            PortfolioGrossSlot {
                pid: std::process::id(),
                filled_gross_usd,
                reserved_gross_usd: filled_gross_usd + in_flight_entry_gross_usd,
                updated_at_ms: now_ms,
            },
        );
        Self::write_state_locked(&self.path, &state)?;
        Ok(state
            .slots
            .values()
            .map(|s| s.reserved_gross_usd.max(s.filled_gross_usd))
            .sum())
    }

    /// Reconcile `slot_id` using a typed [`SlotGrossExposure`].
    pub fn sync_slot_exposure(
        &self,
        slot_id: &str,
        exposure: SlotGrossExposure,
        now_ms: u64,
    ) -> Result<f64> {
        self.sync_slot_gross(
            slot_id,
            exposure.filled_gross_usd,
            exposure.in_flight_entry_gross_usd,
            now_ms,
        )
    }

    /// Read the current persisted snapshot for `slot_id` under `flock`, if present.
    pub fn read_slot_gross(&self, slot_id: &str) -> Result<Option<PortfolioGrossSlot>> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.lock_file)?;
        Ok(Self::read_state_locked(&self.path)?
            .slots
            .get(slot_id)
            .cloned())
    }

    /// Read current total reserved gross exposure across all slots under `flock`.
    pub fn total_reserved_gross_usd(&self) -> Result<f64> {
        let _guard = SharedLedgerGuard::acquire(&self.in_proc_lock, &self.lock_file)?;
        Ok(Self::read_state_locked(&self.path)?
            .slots
            .values()
            .map(|s| s.reserved_gross_usd.max(s.filled_gross_usd))
            .sum())
    }
}

/// Sliding-window order budget and 429 rate-limit circuit breaker for one venue.
#[derive(Debug, Clone)]
pub struct VenueOrderBudget {
    config: OrderBudgetConfig,
    batch_mode: BatchQuotaMode,
    window: SlidingWindowCounter,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    consecutive_rate_limits: u32,
    halted: bool,
    shared: Option<SharedQuotaBacking>,
}

impl VenueOrderBudget {
    /// Construct a validated per-venue order budget (defaults to [`BatchQuotaMode::SingleUnit`]).
    pub fn new(config: OrderBudgetConfig) -> Result<Self> {
        Self::with_batch_mode(config, BatchQuotaMode::SingleUnit)
    }

    /// Construct a validated per-venue order budget with an explicit [`BatchQuotaMode`].
    pub fn with_batch_mode(config: OrderBudgetConfig, batch_mode: BatchQuotaMode) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            batch_mode,
            window: SlidingWindowCounter::default(),
            last_now_ms: 0,
            cooldown_until_ms: 0,
            consecutive_rate_limits: 0,
            halted: false,
            shared: None,
        })
    }

    /// Attach an optional cross-process [`SharedQuotaBacking`] ledger.
    pub fn with_shared_backing(mut self, backing: SharedQuotaBacking) -> Self {
        self.shared = Some(backing);
        self
    }

    /// Set or clear the optional cross-process [`SharedQuotaBacking`] ledger.
    pub fn set_shared_backing(&mut self, backing: Option<SharedQuotaBacking>) {
        self.shared = backing;
    }

    /// Inspect the attached [`SharedQuotaBacking`], if any.
    pub fn shared_backing(&self) -> Option<&SharedQuotaBacking> {
        self.shared.as_ref()
    }

    pub fn batch_mode(&self) -> BatchQuotaMode {
        self.batch_mode
    }

    pub fn set_batch_mode(&mut self, batch_mode: BatchQuotaMode) {
        self.batch_mode = batch_mode;
    }

    fn apply_shared_snapshot(&mut self, snap: SharedQuotaSnapshot) {
        self.window.weight = snap.window_weight;
        self.last_now_ms = self.last_now_ms.max(snap.last_now_ms);
        self.cooldown_until_ms = self.cooldown_until_ms.max(snap.cooldown_until_ms);
        self.consecutive_rate_limits = snap.consecutive_rate_limits;
        self.halted = self.halted || snap.halted;
    }

    fn clamp_and_prune(&mut self, now_ms: u64) -> u64 {
        if let Some(shared) = &self.shared {
            match shared.snapshot(now_ms, self.config.window_ms) {
                Ok(snap) => {
                    self.apply_shared_snapshot(snap);
                    return self.last_now_ms;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "shared quota snapshot failed; failing closed for entries");
                    self.halted = true;
                }
            }
        }
        let now = self.last_now_ms.max(now_ms);
        self.last_now_ms = now;
        self.window.prune(now, self.config.window_ms);
        now
    }

    fn check_entry_at(&self, now: u64, baseline_weight: u32, add_weight: u32) -> BudgetDecision {
        check_window_entry(EntryGateState {
            halted: self.halted,
            consecutive_rate_limits: self.consecutive_rate_limits,
            cooldown_until_ms: self.cooldown_until_ms,
            now,
            baseline_weight,
            add_weight,
            soft_limit: self.config.entry_soft_limit(),
            hard_limit: self.config.max_weight_per_window,
        })
    }

    /// Admit or block an intent at `now_ms`.
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are
    /// NEVER blocked by soft cap, hard cap, 429 cooldown, or halt.
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        self.check_entry_at(now, self.window.weight, weight)
    }

    /// Atomically admit and record a single intent (under `flock` when [`SharedQuotaBacking`] is attached).
    pub fn try_admit_and_record(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        weight: u32,
    ) -> Result<BudgetDecision> {
        if let Some(shared) = self.shared.clone() {
            let decision = shared.try_admit_and_record(
                now_ms,
                self.config.window_ms,
                class,
                weight,
                self.config.entry_soft_limit(),
                self.config.max_weight_per_window,
            )?;
            let snap = shared.snapshot(now_ms, self.config.window_ms)?;
            self.apply_shared_snapshot(snap);
            return Ok(decision);
        }
        let decision = self.admit(now_ms, class, weight);
        if decision.is_allowed() {
            self.record_dispatch(now_ms, weight);
        }
        Ok(decision)
    }

    /// Admit or partially filter a batch of intents using the budget's configured [`BatchQuotaMode`].
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` items in a batch
    /// are ALWAYS admitted first and NEVER blocked or starved by `RiskIncreasingEntry` items in the
    /// same batch (regardless of slice ordering). Under [`BatchQuotaMode::PerTransaction`], each
    /// admitted transaction (exempt or entry) consumes 1 weight unit (`SendTxBatch` semantics), so
    /// exempt items reserve their tx weight before entry headroom is allocated.
    pub fn admit_batch(
        &mut self,
        now_ms: u64,
        intents: &[OrderIntentClass],
    ) -> BatchBudgetDecision {
        self.admit_batch_with_mode(now_ms, intents, self.batch_mode)
    }

    /// Admit or partially filter a batch of intents using an explicit [`BatchQuotaMode`].
    pub fn admit_batch_with_mode(
        &mut self,
        now_ms: u64,
        intents: &[OrderIntentClass],
        mode: BatchQuotaMode,
    ) -> BatchBudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if intents.is_empty() {
            return BatchBudgetDecision {
                mode,
                item_decisions: Vec::new(),
                admitted_count: 0,
                exempt_admitted: 0,
                entry_admitted: 0,
                entry_blocked: 0,
                admitted_weight: 0,
            };
        }

        let exempt_count = intents.iter().filter(|c| c.is_exempt()).count();
        let mut item_decisions = vec![BudgetDecision::Allowed; intents.len()];
        let mut entry_admitted = 0_usize;
        let mut entry_blocked = 0_usize;

        match mode {
            BatchQuotaMode::SingleUnit => {
                let entry_decision = self.check_entry_at(now, self.window.weight, 1);
                for (idx, class) in intents.iter().enumerate() {
                    if class.is_exempt() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                    } else if entry_decision.is_allowed() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        entry_admitted += 1;
                    } else {
                        item_decisions[idx] = entry_decision;
                        entry_blocked += 1;
                    }
                }
                let admitted_count = exempt_count + entry_admitted;
                BatchBudgetDecision {
                    mode,
                    item_decisions,
                    admitted_count,
                    exempt_admitted: exempt_count,
                    entry_admitted,
                    entry_blocked,
                    admitted_weight: u32::from(admitted_count > 0),
                }
            }
            BatchQuotaMode::PerTransaction => {
                // Reserve 1 weight unit per exempt item first so entries cannot push total
                // batch dispatch over soft/hard caps and entries can never starve exits/cancels.
                let exempt_weight = u32::try_from(exempt_count).unwrap_or(u32::MAX);
                let mut running_weight = self.window.weight.saturating_add(exempt_weight);

                for (idx, class) in intents.iter().enumerate() {
                    if class.is_exempt() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        continue;
                    }
                    let decision = self.check_entry_at(now, running_weight, 1);
                    if decision.is_allowed() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        running_weight = running_weight.saturating_add(1);
                        entry_admitted += 1;
                    } else {
                        item_decisions[idx] = decision;
                        entry_blocked += 1;
                    }
                }
                let admitted_count = exempt_count + entry_admitted;
                let admitted_weight = u32::try_from(admitted_count).unwrap_or(u32::MAX);
                BatchBudgetDecision {
                    mode,
                    item_decisions,
                    admitted_count,
                    exempt_admitted: exempt_count,
                    entry_admitted,
                    entry_blocked,
                    admitted_weight,
                }
            }
        }
    }

    /// Record a dispatched order weight in the sliding window.
    pub fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        if let Some(shared) = self.shared.clone() {
            if let Err(err) = shared.record_dispatch(now_ms, weight, std::process::id()) {
                tracing::warn!(error = %err, "shared quota record_dispatch failed");
            }
            if let Ok(snap) = shared.snapshot(now_ms, self.config.window_ms) {
                self.apply_shared_snapshot(snap);
            }
            return;
        }
        let now = self.clamp_and_prune(now_ms);
        self.window.record(now, weight);
    }

    /// Record a simulation dispatch whose existence was confirmed after its send time.
    pub(crate) fn record_observed_replay_dispatch(&mut self, at: u64, observed: u64, weight: u32) {
        assert!(self.shared.is_none() && at <= observed);
        let now = self.clamp_and_prune(observed);
        self.window
            .record_observed(at, now, self.config.window_ms, weight);
    }

    /// Convenience helper to record `decision.admitted_weight` from [`Self::admit_batch`].
    pub fn record_batch_dispatch(&mut self, now_ms: u64, decision: &BatchBudgetDecision) {
        self.record_dispatch(now_ms, decision.admitted_weight);
    }

    /// Remaining weight headroom before hitting the entry soft cap (0 if halted or in cooldown).
    pub fn remaining_entry_headroom(&mut self, now_ms: u64) -> u32 {
        let now = self.clamp_and_prune(now_ms);
        if self.halted || now < self.cooldown_until_ms {
            return 0;
        }
        self.config
            .entry_soft_limit()
            .saturating_sub(self.window.weight)
    }

    /// Current sliding-window weight utilization as a percentage of `max_weight_per_window`.
    pub fn utilization_pct(&mut self, now_ms: u64) -> f64 {
        self.clamp_and_prune(now_ms);
        (f64::from(self.window.weight) / f64::from(self.config.max_weight_per_window)) * 100.0
    }

    /// Record a rate-limit (HTTP 429 / throttle) response, arming cooldown and escalating
    /// to sticky `halted` after `max_consecutive_rate_limits_before_halt`. Returns `true` if halted.
    pub fn record_rate_limit(&mut self, now_ms: u64) -> bool {
        if let Some(shared) = self.shared.clone() {
            match shared.record_rate_limit(
                now_ms,
                self.config.cooldown_ms_on_rate_limit,
                self.config.max_consecutive_rate_limits_before_halt,
            ) {
                Ok(halted) => {
                    if let Ok(snap) = shared.snapshot(now_ms, self.config.window_ms) {
                        self.apply_shared_snapshot(snap);
                    }
                    self.halted = self.halted || halted;
                    return self.halted;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "shared quota record_rate_limit failed; failing closed");
                    self.halted = true;
                    return true;
                }
            }
        }
        let now = self.clamp_and_prune(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        self.cooldown_until_ms = self
            .cooldown_until_ms
            .max(now.saturating_add(self.config.cooldown_ms_on_rate_limit));
        if self.consecutive_rate_limits >= self.config.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    /// Reset the consecutive rate-limit streak after a clean non-rate-limited success.
    ///
    /// Once `halted` is triggered by sustained rate limits, both the sticky halt flag and its
    /// breach streak are preserved fail-closed.
    pub fn record_success(&mut self) {
        if let Some(shared) = &self.shared {
            if let Err(err) = shared.record_success() {
                tracing::warn!(error = %err, "shared quota record_success failed");
            } else if let Ok(halted) = shared.is_halted() {
                self.halted = self.halted || halted;
                if !self.halted {
                    self.consecutive_rate_limits = 0;
                }
            }
            return;
        }
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn is_halted(&self) -> bool {
        if self.halted {
            return true;
        }
        if let Some(shared) = &self.shared {
            return shared.is_halted().unwrap_or(true);
        }
        false
    }

    pub fn used_weight(&mut self, now_ms: u64) -> u32 {
        self.clamp_and_prune(now_ms);
        self.window.weight
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.clamp_and_prune(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }
}

/// Detect HTTP 429 / rate-limit / throttling messages case-insensitively without allocating.
pub fn looks_like_rate_limit_error(msg: &str) -> bool {
    const PATTERNS: [&[u8]; 6] = [
        b"429",
        b"rate limit",
        b"rate_limit",
        b"too many requests",
        b"too many cumulative requests",
        b"throttl",
    ];
    let bytes = msg.as_bytes();
    PATTERNS.iter().any(|needle| {
        bytes
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    })
}
/// Official Arcus per-IP base read weights and post-flight per-item charge helpers.
pub const ARCUS_IP_WEIGHT_ORDER: u32 = 2;
pub const ARCUS_IP_WEIGHT_ACCOUNT: u32 = 2;
pub const ARCUS_IP_WEIGHT_POSITIONS: u32 = 2;
pub const ARCUS_IP_WEIGHT_RATE_LIMIT: u32 = 2;
pub const ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE: u32 = 20;
pub const ARCUS_IP_WEIGHT_FILLS_BASE: u32 = 20;
/// `GET /v1/orders` (order history) base weight; its per-item divisor is the list default `20`.
pub const ARCUS_IP_WEIGHT_ORDERS_BASE: u32 = 20;
/// Arcus caps list pages (`openOrders`, `orders`, `fills`) at 1,000 rows
/// (<https://docs.arcus.xyz/api-reference/rate-limits.md>), which bounds every per-item charge.
pub const ARCUS_LIST_PAGE_MAX_ROWS: usize = 1_000;
/// Worst-case weight of one `GET /v1/openOrders` page: `20 + floor(1000 / 50) = 40`.
pub const ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX: u32 = ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE
    + arcus_open_orders_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS);
/// Worst-case weight of one `GET /v1/orders` page: `20 + floor(1000 / 20) = 70`.
pub const ARCUS_IP_WEIGHT_ORDERS_MAX: u32 =
    ARCUS_IP_WEIGHT_ORDERS_BASE + arcus_orders_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS);
const _: () = assert!(ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX == 40);
const _: () = assert!(ARCUS_IP_WEIGHT_ORDERS_MAX == 70);

/// Official Arcus post-flight add-on for `GET /v1/openOrders`: `floor(items / 50)`.
#[inline]
pub const fn arcus_open_orders_post_flight_weight(items: usize) -> u32 {
    let extra = items / 50;
    if extra > u32::MAX as usize {
        u32::MAX
    } else {
        extra as u32
    }
}

/// Official Arcus post-flight add-on for `GET /v1/fills`: `floor(items / 20)`.
#[inline]
pub const fn arcus_fills_post_flight_weight(items: usize) -> u32 {
    let extra = items / 20;
    if extra > u32::MAX as usize {
        u32::MAX
    } else {
        extra as u32
    }
}

/// Official Arcus post-flight add-on for `GET /v1/orders`: `floor(items / 20)`.
#[inline]
pub const fn arcus_orders_post_flight_weight(items: usize) -> u32 {
    arcus_fills_post_flight_weight(items)
}

/// Token-bucket IP read guard (default Arcus IP read bucket: capacity `1,500`, refill `25/s`).
#[derive(Debug, Clone)]
pub struct IpReadBucketGuard {
    capacity: u32,
    refill_per_sec: u32,
    /// Exact signed milli-tokens (`1_000` per whole token) so post-flight charges can
    /// briefly drive the bucket negative without losing debt accuracy.
    tokens_milli: i64,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    default_cooldown_ms: u64,
    consecutive_rate_limits: u32,
    max_consecutive_rate_limits_before_halt: u32,
    halted: bool,
}

impl Default for IpReadBucketGuard {
    fn default() -> Self {
        Self::new(1_500, 25, 10_000, 5).expect("valid default Arcus IP read bucket")
    }
}

impl IpReadBucketGuard {
    pub fn new(
        capacity: u32,
        refill_per_sec: u32,
        default_cooldown_ms: u64,
        max_consecutive_rate_limits_before_halt: u32,
    ) -> Result<Self> {
        ensure!(capacity > 0, "ip_read_bucket.capacity must be > 0");
        ensure!(
            refill_per_sec > 0,
            "ip_read_bucket.refill_per_sec must be > 0"
        );
        ensure!(
            default_cooldown_ms > 0,
            "ip_read_bucket.default_cooldown_ms must be > 0"
        );
        ensure!(
            max_consecutive_rate_limits_before_halt > 0,
            "ip_read_bucket.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(Self {
            capacity,
            refill_per_sec,
            tokens_milli: i64::from(capacity) * 1_000,
            last_now_ms: 0,
            cooldown_until_ms: 0,
            default_cooldown_ms,
            consecutive_rate_limits: 0,
            max_consecutive_rate_limits_before_halt,
            halted: false,
        })
    }

    fn refill_at(&mut self, now_ms: u64) -> u64 {
        let now = self.last_now_ms.max(now_ms);
        let elapsed_ms = now.saturating_sub(self.last_now_ms);
        self.last_now_ms = now;
        if elapsed_ms > 0 {
            let max_milli = i64::from(self.capacity) * 1_000;
            // `refill_per_sec` tokens per 1000 ms == `refill_per_sec` milli-tokens per 1 ms.
            let added_milli = elapsed_ms
                .saturating_mul(u64::from(self.refill_per_sec))
                .min(i64::MAX as u64) as i64;
            self.tokens_milli = self.tokens_milli.saturating_add(added_milli).min(max_milli);
        }
        now
    }

    /// Configured bucket capacity in read weight tokens.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Milliseconds until `try_acquire(now_ms + result, weight)` can succeed if nothing else
    /// consumes tokens, including any rate-limit cooldown. `None` when it never can: the guard
    /// is halted or `weight` exceeds the capacity.
    pub fn ms_until_acquirable(&mut self, now_ms: u64, weight: u32) -> Option<u64> {
        let now = self.refill_at(now_ms);
        if self.halted || weight > self.capacity {
            return None;
        }
        let deficit_milli = (i64::from(weight) * 1_000 - self.tokens_milli).max(0) as u64;
        // `refill_per_sec` tokens per second is `refill_per_sec` milli-tokens per millisecond.
        let refill_ms = deficit_milli.div_ceil(u64::from(self.refill_per_sec));
        Some(refill_ms.max(self.cooldown_until_ms.saturating_sub(now)))
    }

    /// Available whole read weight tokens at `now_ms`.
    pub fn available_tokens(&mut self, now_ms: u64) -> u32 {
        self.refill_at(now_ms);
        (self.tokens_milli.max(0) / 1_000).min(i64::from(self.capacity)) as u32
    }

    /// Non-consuming check whether `weight` is admitted at `now_ms`.
    pub fn check_acquire(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        let now = self.refill_at(now_ms);
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let cost_milli = i64::from(weight) * 1_000;
        if self.tokens_milli < cost_milli {
            let available = (self.tokens_milli.max(0) / 1_000).min(i64::from(self.capacity)) as u32;
            return BudgetDecision::BlockedHardCap {
                used_weight: self.capacity.saturating_sub(available),
                max_weight: self.capacity,
            };
        }
        BudgetDecision::Allowed
    }

    /// Admit or block an intent at `now_ms` without consuming tokens (`ReduceOnlyExit`,
    /// `EmergencyHedge`, and `Cancel` are ALWAYS allowed).
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        if class.is_exempt() {
            self.refill_at(now_ms);
            return BudgetDecision::Allowed;
        }
        self.check_acquire(now_ms, weight)
    }

    /// Check whether a read of `weight` is admitted at `now_ms` and consume its tokens if allowed.
    pub fn try_acquire(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        let decision = self.check_acquire(now_ms, weight);
        if decision.is_allowed() {
            let cost_milli = i64::from(weight) * 1_000;
            self.tokens_milli = self.tokens_milli.saturating_sub(cost_milli);
        }
        decision
    }

    /// Deduct post-flight per-item response weight (e.g., `floor(rows / 20)` or `floor(rows / 50)`),
    /// allowing the local mirror to briefly track negative server-side debt cleanly.
    pub fn consume_post_flight(&mut self, now_ms: u64, extra_weight: u32) {
        self.refill_at(now_ms);
        if extra_weight == 0 {
            return;
        }
        let min_milli = -(i64::from(self.capacity) * 1_000);
        let cost_milli = i64::from(extra_weight) * 1_000;
        self.tokens_milli = self.tokens_milli.saturating_sub(cost_milli).max(min_milli);
    }

    /// Record a 429 rate-limit response with optional precise `retry_after_ms`.
    pub fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        let now = self.refill_at(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let cooldown = retry_after_ms.unwrap_or(self.default_cooldown_ms).max(1);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    pub fn record_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.refill_at(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }
}

/// Lighter L2 transaction type for mainnet-verified independent `40/40/40/60s` quotas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LighterTxType {
    CreateOrder,
    CancelOrder,
    ModifyOrder,
}

impl LighterTxType {
    #[inline]
    const fn index(self) -> usize {
        match self {
            Self::CreateOrder => 0,
            Self::CancelOrder => 1,
            Self::ModifyOrder => 2,
        }
    }
}

/// Lighter Standard / Lighter-RH strict `60 REST/60s` + independent `40/40/40/60s` L2 TxType budget.
///
/// Enforces:
/// - `60 REST/60s` hard HTTP request cap (`sendTxBatch(K)` consumes `1` REST unit),
/// - configurable soft entry cap (default `45/60s`),
/// - independent `40 L2CreateOrder/60s`, `40 L2CancelOrder/60s`, and `40 L2ModifyOrder/60s`
///   (`PerTransaction`: `sendTxBatch(K)` consumes `K` TxType units),
/// - mandatory `>= 60s` cooldown on HTTP `429` or `405` and sticky halt escalation,
///
/// while strictly exempting `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel`.
#[derive(Debug, Clone)]
pub struct LighterStandardBudget {
    window_ms: u64,
    hard_cap_per_min: u32,
    soft_entry_cap: u32,
    tx_type_hard_cap: u32,
    tx_type_soft_entry_cap: u32,
    cooldown_ms_on_rate_limit: u64,
    max_consecutive_rate_limits_before_halt: u32,
    rest_window: SlidingWindowCounter,
    tx_windows: [SlidingWindowCounter; 3],
    last_now_ms: u64,
    cooldown_until_ms: u64,
    consecutive_rate_limits: u32,
    halted: bool,
    shared: Option<SharedQuotaBacking>,
    shared_tx: [Option<SharedQuotaBacking>; 3],
}

impl Default for LighterStandardBudget {
    fn default() -> Self {
        Self::new(45, 60_000, 3).expect("valid default Lighter Standard budget")
    }
}

impl LighterStandardBudget {
    pub const HARD_CAP_PER_MIN: u32 = 60;
    pub const REST_HARD_CAP_PER_MIN: u32 = 60;
    pub const TX_TYPE_HARD_CAP_PER_MIN: u32 = 40;
    pub const MIN_COOLDOWN_MS: u64 = 60_000;
    pub const WINDOW_MS: u64 = 60_000;

    pub fn new(
        soft_entry_cap: u32,
        cooldown_ms_on_rate_limit: u64,
        max_consecutive_rate_limits_before_halt: u32,
    ) -> Result<Self> {
        ensure!(
            (1..=Self::HARD_CAP_PER_MIN).contains(&soft_entry_cap),
            "lighter_standard.soft_entry_cap must be in 1..={}",
            Self::HARD_CAP_PER_MIN
        );
        ensure!(
            cooldown_ms_on_rate_limit >= Self::MIN_COOLDOWN_MS,
            "lighter_standard.cooldown_ms_on_rate_limit must be >= {}ms",
            Self::MIN_COOLDOWN_MS
        );
        ensure!(
            max_consecutive_rate_limits_before_halt > 0,
            "lighter_standard.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(Self {
            window_ms: Self::WINDOW_MS,
            hard_cap_per_min: Self::HARD_CAP_PER_MIN,
            soft_entry_cap,
            tx_type_hard_cap: Self::TX_TYPE_HARD_CAP_PER_MIN,
            tx_type_soft_entry_cap: Self::TX_TYPE_HARD_CAP_PER_MIN,
            cooldown_ms_on_rate_limit,
            max_consecutive_rate_limits_before_halt,
            rest_window: SlidingWindowCounter::default(),
            tx_windows: [
                SlidingWindowCounter::default(),
                SlidingWindowCounter::default(),
                SlidingWindowCounter::default(),
            ],
            last_now_ms: 0,
            cooldown_until_ms: 0,
            consecutive_rate_limits: 0,
            halted: false,
            shared: None,
            shared_tx: [None, None, None],
        })
    }

    /// Configure an optional soft entry cap for each `LighterTxType` (`1..=40`, default `40`).
    pub fn with_tx_type_soft_cap(mut self, soft_cap: u32) -> Result<Self> {
        ensure!(
            (1..=Self::TX_TYPE_HARD_CAP_PER_MIN).contains(&soft_cap),
            "lighter_standard.tx_type_soft_entry_cap must be in 1..={}",
            Self::TX_TYPE_HARD_CAP_PER_MIN
        );
        self.tx_type_soft_entry_cap = soft_cap;
        Ok(self)
    }

    /// Attach an optional cross-process [`SharedQuotaBacking`] ledger for the REST `60/60s` window
    /// and rate-limit circuit breaker.
    pub fn with_shared_backing(mut self, backing: SharedQuotaBacking) -> Self {
        self.shared = Some(backing);
        self
    }

    /// Set or clear the optional cross-process [`SharedQuotaBacking`] ledger.
    pub fn set_shared_backing(&mut self, backing: Option<SharedQuotaBacking>) {
        self.shared = backing;
    }

    /// Attach an optional cross-process [`SharedQuotaBacking`] ledger for a specific [`LighterTxType`].
    pub fn with_shared_tx_backing(
        mut self,
        tx_type: LighterTxType,
        backing: SharedQuotaBacking,
    ) -> Self {
        self.shared_tx[tx_type.index()] = Some(backing);
        self
    }

    /// Inspect the attached REST [`SharedQuotaBacking`], if any.
    pub fn shared_backing(&self) -> Option<&SharedQuotaBacking> {
        self.shared.as_ref()
    }

    fn apply_shared_snapshot(&mut self, snap: SharedQuotaSnapshot) {
        self.rest_window.weight = snap.window_weight;
        self.last_now_ms = self.last_now_ms.max(snap.last_now_ms);
        self.cooldown_until_ms = self.cooldown_until_ms.max(snap.cooldown_until_ms);
        self.consecutive_rate_limits = snap.consecutive_rate_limits;
        self.halted = self.halted || snap.halted;
    }

    fn clamp_and_prune(&mut self, now_ms: u64) -> u64 {
        let mut now = self.last_now_ms.max(now_ms);
        if let Some(shared) = &self.shared {
            match shared.snapshot(now, self.window_ms) {
                Ok(snap) => {
                    self.apply_shared_snapshot(snap);
                    now = self.last_now_ms;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "lighter shared REST snapshot failed; failing closed");
                    self.halted = true;
                }
            }
        } else {
            self.last_now_ms = now;
            self.rest_window.prune(now, self.window_ms);
        }

        for idx in 0..3 {
            if let Some(shared_tx) = &self.shared_tx[idx] {
                match shared_tx.snapshot(now, self.window_ms) {
                    Ok(snap) => {
                        self.tx_windows[idx].weight = snap.window_weight;
                        now = now.max(snap.last_now_ms);
                        self.last_now_ms = self.last_now_ms.max(now);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "lighter shared TxType snapshot failed; failing closed");
                        self.halted = true;
                    }
                }
            } else {
                self.tx_windows[idx].prune(now, self.window_ms);
            }
        }
        now
    }

    fn check_rest_entry(&self, now: u64, baseline_weight: u32, add_weight: u32) -> BudgetDecision {
        check_window_entry(EntryGateState {
            halted: self.halted,
            consecutive_rate_limits: self.consecutive_rate_limits,
            cooldown_until_ms: self.cooldown_until_ms,
            now,
            baseline_weight,
            add_weight,
            soft_limit: self.soft_entry_cap,
            hard_limit: self.hard_cap_per_min,
        })
    }

    fn check_tx_entry(&self, now: u64, baseline_weight: u32, add_weight: u32) -> BudgetDecision {
        check_window_entry(EntryGateState {
            halted: self.halted,
            consecutive_rate_limits: self.consecutive_rate_limits,
            cooldown_until_ms: self.cooldown_until_ms,
            now,
            baseline_weight,
            add_weight,
            soft_limit: self.tx_type_soft_entry_cap,
            hard_limit: self.tx_type_hard_cap,
        })
    }

    /// Admit or block an intent (`ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are ALWAYS allowed).
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        self.check_rest_entry(now, self.rest_window.weight, weight)
    }

    /// Admit or block a `sendTx` / `sendTxBatch(K)` request enforcing BOTH the `60 REST/60s`
    /// HTTP request cap (`1` REST unit when `tx_count > 0`) AND the independent `40/60s`
    /// per-[`LighterTxType`] cap (`tx_count` units).
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are ALWAYS allowed.
    pub fn admit_tx(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
        tx_count: u32,
    ) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        let rest_cost = u32::from(tx_count > 0);
        let rest_decision = self.check_rest_entry(now, self.rest_window.weight, rest_cost);
        let tx_decision =
            self.check_tx_entry(now, self.tx_windows[tx_type.index()].weight, tx_count);
        more_severe_block(rest_decision, tx_decision)
    }

    /// Admit or partially filter a mixed `sendTxBatch` (`1` REST unit total + `PerTransaction`
    /// accounting against each item's independent `40/60s` [`LighterTxType`] window).
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` items are ALWAYS
    /// admitted first and reserve their TxType headroom so entries can never starve exits/cancels.
    pub fn admit_tx_batch(
        &mut self,
        now_ms: u64,
        items: &[(OrderIntentClass, LighterTxType)],
    ) -> BatchBudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if items.is_empty() {
            return BatchBudgetDecision {
                mode: BatchQuotaMode::PerTransaction,
                item_decisions: Vec::new(),
                admitted_count: 0,
                exempt_admitted: 0,
                entry_admitted: 0,
                entry_blocked: 0,
                admitted_weight: 0,
            };
        }

        let mut running_tx = [
            self.tx_windows[0].weight,
            self.tx_windows[1].weight,
            self.tx_windows[2].weight,
        ];
        let mut exempt_count = 0usize;
        for &(class, tx_type) in items {
            if class.is_exempt() {
                exempt_count += 1;
                let idx = tx_type.index();
                running_tx[idx] = running_tx[idx].saturating_add(1);
            }
        }

        // One `sendTxBatch` HTTP request consumes 1 REST unit total regardless of K.
        let rest_entry_gate = self.check_rest_entry(now, self.rest_window.weight, 1);
        let mut item_decisions = vec![BudgetDecision::Allowed; items.len()];
        let mut entry_admitted = 0usize;
        let mut entry_blocked = 0usize;

        for (i, &(class, tx_type)) in items.iter().enumerate() {
            if class.is_exempt() {
                item_decisions[i] = BudgetDecision::Allowed;
                continue;
            }
            let tx_idx = tx_type.index();
            let tx_gate = self.check_tx_entry(now, running_tx[tx_idx], 1);
            let combined = more_severe_block(rest_entry_gate, tx_gate);
            if combined.is_allowed() {
                item_decisions[i] = BudgetDecision::Allowed;
                running_tx[tx_idx] = running_tx[tx_idx].saturating_add(1);
                entry_admitted += 1;
            } else {
                item_decisions[i] = combined;
                entry_blocked += 1;
            }
        }

        let admitted_count = exempt_count + entry_admitted;
        BatchBudgetDecision {
            mode: BatchQuotaMode::PerTransaction,
            item_decisions,
            admitted_count,
            exempt_admitted: exempt_count,
            entry_admitted,
            entry_blocked,
            admitted_weight: u32::try_from(admitted_count).unwrap_or(u32::MAX),
        }
    }

    /// Check whether an urgent hedge verification or recovery read of `weight` stays within
    /// Lighter's hard `60 req/min` ceiling (bypassing the `45/min` soft entry cap while still
    /// honoring cooldowns, halts, and the `60/min` hard cliff).
    pub fn admit_within_hard_cap(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let projected = self.rest_window.weight.saturating_add(weight);
        if projected > self.hard_cap_per_min {
            return BudgetDecision::BlockedHardCap {
                used_weight: self.rest_window.weight,
                max_weight: self.hard_cap_per_min,
            };
        }
        BudgetDecision::Allowed
    }

    /// Record any Lighter REST/write request weight (orders, cancels, activeOrders, account/positions).
    pub fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        if let Some(shared) = self.shared.clone() {
            if let Err(err) = shared.record_dispatch(now_ms, weight, std::process::id()) {
                tracing::warn!(error = %err, "lighter shared REST record_dispatch failed");
            }
            let _ = self.clamp_and_prune(now_ms);
            return;
        }
        let now = self.clamp_and_prune(now_ms);
        self.rest_window.record(now, weight);
    }

    pub(crate) fn record_observed_replay_dispatch(&mut self, at: u64, observed: u64, weight: u32) {
        assert!(self.shared.is_none() && at <= observed);
        let now = self.clamp_and_prune(observed);
        self.rest_window
            .record_observed(at, now, self.window_ms, weight);
    }

    fn record_tx_only(&mut self, now: u64, tx_type: LighterTxType, tx_count: u32) {
        if tx_count == 0 {
            return;
        }
        let idx = tx_type.index();
        if let Some(shared_tx) = self.shared_tx[idx].clone() {
            if let Err(err) = shared_tx.record_dispatch(now, tx_count, std::process::id()) {
                tracing::warn!(error = %err, "lighter shared TxType record_dispatch failed");
            }
            if let Ok(snap) = shared_tx.snapshot(now, self.window_ms) {
                self.tx_windows[idx].weight = snap.window_weight;
            }
        } else {
            self.tx_windows[idx].record(now, tx_count);
        }
    }

    /// Record a `sendTx` / `sendTxBatch(K)` dispatch: consumes `1` REST HTTP unit plus
    /// `tx_count` units in the corresponding [`LighterTxType`] window (no-op if `tx_count == 0`).
    pub fn record_tx_dispatch(&mut self, now_ms: u64, tx_type: LighterTxType, tx_count: u32) {
        if tx_count == 0 {
            return;
        }
        self.record_dispatch(now_ms, 1);
        let now = self.last_now_ms.max(now_ms);
        self.record_tx_only(now, tx_type, tx_count);
    }

    /// Atomically admit and record a Lighter `sendTx` / `sendTxBatch(K)` across both the REST
    /// `60/60s` window and the target [`LighterTxType`] `40/60s` window under combined `flock`s.
    ///
    /// Lock order is strictly deterministic: REST backing first, TxType backing second.
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are ALWAYS
    /// admitted and still recorded so concurrent workers observe reduced headroom.
    pub fn try_admit_and_record_tx(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        tx_type: LighterTxType,
        tx_count: u32,
    ) -> Result<BudgetDecision> {
        let idx = tx_type.index();
        if self.shared.is_none() && self.shared_tx[idx].is_none() {
            let decision = self.admit_tx(now_ms, class, tx_type, tx_count);
            if decision.is_allowed() {
                self.record_tx_dispatch(now_ms, tx_type, tx_count);
            }
            return Ok(decision);
        }

        let shared_rest = self.shared.clone();
        let shared_tx = self.shared_tx[idx].clone();
        let _rest_guard = match &shared_rest {
            Some(s) => Some(SharedLedgerGuard::acquire(&s.in_proc_lock, &s.file)?),
            None => None,
        };
        let _tx_guard = match &shared_tx {
            Some(s) => Some(SharedLedgerGuard::acquire(&s.in_proc_lock, &s.file)?),
            None => None,
        };

        let mut rest_state = match &shared_rest {
            Some(s) => Some((
                SharedQuotaBacking::read_header_locked(&s.file)?,
                s.read_all_entries_locked(&s.file)?,
            )),
            None => None,
        };
        let mut tx_state = match &shared_tx {
            Some(s) => Some((
                SharedQuotaBacking::read_header_locked(&s.file)?,
                s.read_all_entries_locked(&s.file)?,
            )),
            None => None,
        };

        let mut now = self.last_now_ms.max(now_ms);
        let orig_rest_now = rest_state.as_ref().map(|(h, _)| h.last_now_ms);
        let orig_tx_now = tx_state.as_ref().map(|(h, _)| h.last_now_ms);
        if let Some(t) = orig_rest_now {
            now = now.max(t);
        }
        if let Some(t) = orig_tx_now {
            now = now.max(t);
        }
        self.last_now_ms = now;

        if let Some((header, entries)) = &rest_state {
            let snap = SharedQuotaBacking::compute_snapshot(*header, entries, now, self.window_ms);
            self.apply_shared_snapshot(snap);
        } else {
            self.rest_window.prune(now, self.window_ms);
        }

        if let Some((header, entries)) = &tx_state {
            let snap = SharedQuotaBacking::compute_snapshot(*header, entries, now, self.window_ms);
            self.tx_windows[idx].weight = snap.window_weight;
        } else {
            self.tx_windows[idx].prune(now, self.window_ms);
        }

        let rest_cost = u32::from(tx_count > 0);
        let decision = if class.is_exempt() {
            BudgetDecision::Allowed
        } else {
            let rest_dec = self.check_rest_entry(now, self.rest_window.weight, rest_cost);
            let tx_dec = self.check_tx_entry(now, self.tx_windows[idx].weight, tx_count);
            more_severe_block(rest_dec, tx_dec)
        };

        let pid = std::process::id();
        if decision.is_allowed() && tx_count > 0 {
            if let (Some(s), Some((header, _))) = (&shared_rest, &mut rest_state) {
                let slot = header.write_cursor;
                header.write_cursor = header.write_cursor.saturating_add(1);
                header.last_now_ms = now;
                s.write_slot_locked(
                    &s.file,
                    slot,
                    SharedQuotaEntry {
                        ts_ms: now,
                        weight: rest_cost,
                        pid,
                    },
                )?;
                SharedQuotaBacking::write_header_locked(&s.file, *header)?;
                self.rest_window.weight = self.rest_window.weight.saturating_add(rest_cost);
            } else {
                self.rest_window.record(now, rest_cost);
            }

            if let (Some(s), Some((header, _))) = (&shared_tx, &mut tx_state) {
                let slot = header.write_cursor;
                header.write_cursor = header.write_cursor.saturating_add(1);
                header.last_now_ms = now;
                s.write_slot_locked(
                    &s.file,
                    slot,
                    SharedQuotaEntry {
                        ts_ms: now,
                        weight: tx_count,
                        pid,
                    },
                )?;
                SharedQuotaBacking::write_header_locked(&s.file, *header)?;
                self.tx_windows[idx].weight = self.tx_windows[idx].weight.saturating_add(tx_count);
            } else {
                self.tx_windows[idx].record(now, tx_count);
            }
        } else {
            if let (Some(s), Some((header, _))) = (&shared_rest, &mut rest_state)
                && Some(now) != orig_rest_now
            {
                header.last_now_ms = now;
                SharedQuotaBacking::write_header_locked(&s.file, *header)?;
            }
            if let (Some(s), Some((header, _))) = (&shared_tx, &mut tx_state)
                && Some(now) != orig_tx_now
            {
                header.last_now_ms = now;
                SharedQuotaBacking::write_header_locked(&s.file, *header)?;
            }
        }

        Ok(decision)
    }

    /// Record the admitted items from [`Self::admit_tx_batch`]: consumes `1` REST HTTP unit
    /// (if `decision.admitted_count > 0`) plus `1` unit per admitted item in its [`LighterTxType`].
    pub fn record_tx_batch_dispatch(
        &mut self,
        now_ms: u64,
        items: &[(OrderIntentClass, LighterTxType)],
        decision: &BatchBudgetDecision,
    ) {
        if decision.admitted_count == 0 {
            return;
        }
        let mut counts = [0u32; 3];
        for (idx, &(_, tx_type)) in items.iter().enumerate() {
            if decision.is_allowed(idx) {
                counts[tx_type.index()] = counts[tx_type.index()].saturating_add(1);
            }
        }
        let total = counts[0]
            .saturating_add(counts[1])
            .saturating_add(counts[2]);
        if total == 0 {
            return;
        }
        self.record_dispatch(now_ms, 1);
        let now = self.last_now_ms.max(now_ms);
        self.record_tx_only(now, LighterTxType::CreateOrder, counts[0]);
        self.record_tx_only(now, LighterTxType::CancelOrder, counts[1]);
        self.record_tx_only(now, LighterTxType::ModifyOrder, counts[2]);
    }

    /// Record an HTTP `429` or `405` rate limit (`>= 60s` cooldown enforced). Returns `true` if halted.
    pub fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        let cooldown = retry_after_ms
            .unwrap_or(self.cooldown_ms_on_rate_limit)
            .max(self.cooldown_ms_on_rate_limit);
        if let Some(shared) = self.shared.clone() {
            match shared.record_rate_limit(
                now_ms,
                cooldown,
                self.max_consecutive_rate_limits_before_halt,
            ) {
                Ok(halted) => {
                    let _ = self.clamp_and_prune(now_ms);
                    self.halted = self.halted || halted;
                    return self.halted;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "lighter shared record_rate_limit failed; failing closed");
                    self.halted = true;
                    return true;
                }
            }
        }
        let now = self.clamp_and_prune(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    /// Record an HTTP response status (`429`/`405` triggers cooldown/escalation; `2xx` resets streak).
    pub fn record_http_status(
        &mut self,
        now_ms: u64,
        status: u16,
        retry_after_ms: Option<u64>,
    ) -> bool {
        if matches!(status, 405 | 429) {
            return self.record_rate_limit(now_ms, retry_after_ms);
        }
        if (200..300).contains(&status) {
            self.record_success();
        }
        self.halted
    }

    pub fn record_success(&mut self) {
        if let Some(shared) = &self.shared {
            if let Err(err) = shared.record_success() {
                tracing::warn!(error = %err, "lighter shared record_success failed");
            } else if let Ok(halted) = shared.is_halted() {
                self.halted = self.halted || halted;
                if !self.halted {
                    self.consecutive_rate_limits = 0;
                }
            }
            return;
        }
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn used_weight(&mut self, now_ms: u64) -> u32 {
        self.clamp_and_prune(now_ms);
        self.rest_window.weight
    }

    /// Current sliding-window usage for a specific [`LighterTxType`] (`0..=40` under normal pacing).
    pub fn used_tx_weight(&mut self, now_ms: u64, tx_type: LighterTxType) -> u32 {
        self.clamp_and_prune(now_ms);
        self.tx_windows[tx_type.index()].weight
    }

    pub fn remaining_entry_headroom(&mut self, now_ms: u64) -> u32 {
        let now = self.clamp_and_prune(now_ms);
        if self.halted || now < self.cooldown_until_ms {
            return 0;
        }
        self.soft_entry_cap.saturating_sub(self.rest_window.weight)
    }

    /// Remaining entry headroom for a specific [`LighterTxType`] (`0` if halted or in cooldown).
    pub fn remaining_tx_entry_headroom(&mut self, now_ms: u64, tx_type: LighterTxType) -> u32 {
        let now = self.clamp_and_prune(now_ms);
        if self.halted || now < self.cooldown_until_ms {
            return 0;
        }
        self.tx_type_soft_entry_cap
            .saturating_sub(self.tx_windows[tx_type.index()].weight)
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.clamp_and_prune(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }

    pub fn is_halted(&self) -> bool {
        if self.halted {
            return true;
        }
        if let Some(shared) = &self.shared {
            return shared.is_halted().unwrap_or(true);
        }
        false
    }
}

/// Arcus lifetime pool baseline & `cancelAll` weight constants.
pub const ARCUS_ORDER_POOL_BASE_CAP: u64 = 20_000;
pub const ARCUS_CANCEL_POOL_BASE_CAP: u64 = 40_000;
pub const ARCUS_CANCEL_ALL_COST: u64 = 1_000;

/// Compute Arcus lifetime quota bonus points `floor(volume_usd / 0.10)`.
pub fn arcus_pool_bonus_points(lifetime_volume_usd: f64) -> u64 {
    if !lifetime_volume_usd.is_finite() || lifetime_volume_usd <= 0.0 {
        return 0;
    }
    let points = (lifetime_volume_usd / 0.10).floor();
    if points >= u64::MAX as f64 {
        u64::MAX
    } else {
        points as u64
    }
}

/// Cold-start pacer configuration for Arcus `OrderPool` headroom preservation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArcusColdStartPacerConfig {
    /// Minimum OrderPool points reserved for exits/unwind before blocking new entries.
    pub entry_reserve_floor: u64,
    /// Remaining OrderPool points below which quote throttling begins ramping up.
    pub pacer_start_remaining: u64,
    pub max_requote_threshold_multiplier: f64,
    pub max_min_quote_dwell_multiplier: f64,
}

impl Default for ArcusColdStartPacerConfig {
    fn default() -> Self {
        Self {
            entry_reserve_floor: 500,
            pacer_start_remaining: 10_000,
            max_requote_threshold_multiplier: 4.0,
            max_min_quote_dwell_multiplier: 5.0,
        }
    }
}

impl ArcusColdStartPacerConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pacer_start_remaining >= self.entry_reserve_floor,
            "arcus_pacer.pacer_start_remaining must be >= entry_reserve_floor"
        );
        ensure!(
            self.max_requote_threshold_multiplier.is_finite()
                && self.max_requote_threshold_multiplier >= 1.0,
            "arcus_pacer.max_requote_threshold_multiplier must be >= 1.0"
        );
        ensure!(
            self.max_min_quote_dwell_multiplier.is_finite()
                && self.max_min_quote_dwell_multiplier >= 1.0,
            "arcus_pacer.max_min_quote_dwell_multiplier must be >= 1.0"
        );
        Ok(())
    }
}

/// Dynamic cold-start pacer multipliers applied to quoting thresholds & dwell timers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ArcusPacerMultipliers {
    pub requote_threshold_multiplier: f64,
    pub min_quote_dwell_multiplier: f64,
}

/// Reconnect/recovery cancellation strategy chosen to protect Arcus `CancelPool` (`cancelAll = 1,000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ArcusCancelStrategy {
    PerOrder,
    CancelAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArcusPoolState {
    pub used: u64,
    pub cap: u64,
    pub next_available_ms: u64,
}

impl ArcusPoolState {
    pub fn remaining(&self) -> u64 {
        self.cap.saturating_sub(self.used)
    }
}

/// Arcus three-pool rate-limit governor (`OrderPool`, `CancelPool`, `IpReadBucketGuard`).
#[derive(Debug, Clone)]
pub struct ArcusThreePoolBudget {
    account_index: u32,
    order_pool: ArcusPoolState,
    cancel_pool: ArcusPoolState,
    pub ip_read: IpReadBucketGuard,
    pacer: ArcusColdStartPacerConfig,
    cooldown_until_ms: u64,
    default_write_cooldown_ms: u64,
    consecutive_rate_limits: u32,
    max_consecutive_rate_limits_before_halt: u32,
    halted: bool,
}

impl ArcusThreePoolBudget {
    pub fn new(
        account_index: u32,
        lifetime_volume_usd: f64,
        pacer: ArcusColdStartPacerConfig,
    ) -> Result<Self> {
        pacer.validate()?;
        let bonus = arcus_pool_bonus_points(lifetime_volume_usd);
        Ok(Self {
            account_index,
            order_pool: ArcusPoolState {
                used: 0,
                cap: ARCUS_ORDER_POOL_BASE_CAP.saturating_add(bonus),
                next_available_ms: 0,
            },
            cancel_pool: ArcusPoolState {
                used: 0,
                cap: ARCUS_CANCEL_POOL_BASE_CAP.saturating_add(bonus),
                next_available_ms: 0,
            },
            ip_read: IpReadBucketGuard::default(),
            pacer,
            cooldown_until_ms: 0,
            default_write_cooldown_ms: 10_000,
            consecutive_rate_limits: 0,
            max_consecutive_rate_limits_before_halt: 5,
            halted: false,
        })
    }

    pub fn account_index(&self) -> u32 {
        self.account_index
    }

    pub fn order_pool(&self) -> ArcusPoolState {
        self.order_pool
    }

    pub fn cancel_pool(&self) -> ArcusPoolState {
        self.cancel_pool
    }

    /// Admit an order write (`placeOrder` or `modifyOrder`) or exempt risk-reducing action.
    pub fn admit_order_write(&self, now_ms: u64, class: OrderIntentClass) -> BudgetDecision {
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now_ms < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now_ms,
            };
        }
        if now_ms < self.order_pool.next_available_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.order_pool.next_available_ms - now_ms,
            };
        }
        let remaining = self.order_pool.remaining();
        if remaining == 0 {
            return BudgetDecision::BlockedHardCap {
                used_weight: self.order_pool.used.min(u64::from(u32::MAX)) as u32,
                max_weight: self.order_pool.cap.min(u64::from(u32::MAX)) as u32,
            };
        }
        if remaining <= self.pacer.entry_reserve_floor {
            let soft_limit = self
                .order_pool
                .cap
                .saturating_sub(self.pacer.entry_reserve_floor)
                .min(u64::from(u32::MAX)) as u32;
            return BudgetDecision::BlockedSoftCap {
                used_weight: self.order_pool.used.min(u64::from(u32::MAX)) as u32,
                soft_limit,
            };
        }
        BudgetDecision::Allowed
    }

    /// Record one `placeOrder` or `modifyOrder` write (`1` point from `OrderPool`).
    pub fn record_order_write(&mut self) {
        self.order_pool.used = self.order_pool.used.saturating_add(1);
    }

    /// Record one per-order cancel (`cancelOrder`, `1` point from `CancelPool`).
    pub fn record_cancel_order(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(1);
    }

    /// Record one DMS `scheduleCancel` request (`1` point from `CancelPool`).
    pub fn record_schedule_cancel(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(1);
    }

    /// Record one `cancelAllOrders` (`1,000` points from `CancelPool`).
    pub fn record_cancel_all(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(ARCUS_CANCEL_ALL_COST);
    }

    /// Targeted cancel helper: `<= 2` open orders -> `PerOrder`, else `CancelAll`.
    pub const fn choose_cancel_strategy(open_order_count: usize) -> ArcusCancelStrategy {
        if open_order_count <= 2 {
            ArcusCancelStrategy::PerOrder
        } else {
            ArcusCancelStrategy::CancelAll
        }
    }

    /// Cold-start pacer multipliers scaling `requote_threshold` and `min_quote_dwell`
    /// smoothly as `OrderPool` remaining drops toward `entry_reserve_floor`.
    pub fn pacer_multipliers(&self) -> ArcusPacerMultipliers {
        let remaining = self.order_pool.remaining();
        if remaining >= self.pacer.pacer_start_remaining
            || self.pacer.pacer_start_remaining <= self.pacer.entry_reserve_floor
        {
            return ArcusPacerMultipliers {
                requote_threshold_multiplier: 1.0,
                min_quote_dwell_multiplier: 1.0,
            };
        }
        let span = (self.pacer.pacer_start_remaining - self.pacer.entry_reserve_floor) as f64;
        let clamped_rem = remaining.max(self.pacer.entry_reserve_floor);
        let pressure =
            ((self.pacer.pacer_start_remaining - clamped_rem) as f64 / span).clamp(0.0, 1.0);
        ArcusPacerMultipliers {
            requote_threshold_multiplier: 1.0
                + pressure * (self.pacer.max_requote_threshold_multiplier - 1.0),
            min_quote_dwell_multiplier: 1.0
                + pressure * (self.pacer.max_min_quote_dwell_multiplier - 1.0),
        }
    }

    /// Admit an authenticated/public read against the Arcus IP read bucket.
    pub fn admit_read(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        self.ip_read.try_acquire(now_ms, weight)
    }

    /// Synchronize `OrderPool` and `CancelPool` from an Arcus `/v1/rateLimit` snapshot.
    ///
    /// Asserts `resp.account_index == expected_account_index` (and matches this budget's
    /// configured `account_index`) to guard against Arcus silent fallback to `accountIndex=0`.
    pub fn sync_rate_limit_snapshot(
        &mut self,
        expected_account_index: u32,
        resp: &crate::exchanges::arcus::RateLimitSnapshot,
    ) -> Result<()> {
        ensure!(
            expected_account_index == self.account_index,
            "Arcus budget accountIndex mismatch: expected {expected_account_index}, budget={}",
            self.account_index
        );
        ensure!(
            resp.account_index == expected_account_index,
            "Arcus /v1/rateLimit accountIndex mismatch: expected {expected_account_index}, got {}",
            resp.account_index
        );
        self.order_pool = ArcusPoolState {
            used: resp.order.used,
            cap: resp.order.cap,
            next_available_ms: resp.order.next_available_ms.unwrap_or(0),
        };
        self.cancel_pool = ArcusPoolState {
            used: resp.cancel.used,
            cap: resp.cancel.cap,
            next_available_ms: resp.cancel.next_available_ms.unwrap_or(0),
        };
        Ok(())
    }

    /// Record a write-side 429 rate-limit (`reason` / `retryAfterMs`).
    pub fn record_write_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let cooldown = retry_after_ms
            .unwrap_or(self.default_write_cooldown_ms)
            .max(1);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now_ms.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    pub fn record_write_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }
}

/// Hummingbot-style `(limit_id, weight)` pair linking an intent to a named pool in [`MultiBucketOrderBudget`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LinkedLimitWeightPair {
    pub limit_id: String,
    pub weight: u32,
}

impl LinkedLimitWeightPair {
    /// Construct a [`LinkedLimitWeightPair`] with explicit weight.
    pub fn new(limit_id: impl Into<String>, weight: u32) -> Self {
        Self {
            limit_id: limit_id.into(),
            weight,
        }
    }

    /// Construct a weight-1 [`LinkedLimitWeightPair`].
    pub fn unit(limit_id: impl Into<String>) -> Self {
        Self::new(limit_id, 1)
    }
}

/// Polymorphic quota pool stored inside [`MultiBucketOrderBudget`].
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BudgetPool {
    SlidingWindow(VenueOrderBudget),
    TokenBucket(IpReadBucketGuard),
    LighterStandard(LighterStandardBudget),
}

impl BudgetPool {
    /// Non-consuming admission check against this pool (`ReduceOnlyExit`, `EmergencyHedge`,
    /// and `Cancel` always return `Allowed`).
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        match self {
            Self::SlidingWindow(budget) => budget.admit(now_ms, class, weight),
            Self::TokenBucket(bucket) => bucket.admit(now_ms, class, weight),
            Self::LighterStandard(lighter) => lighter.admit(now_ms, class, weight),
        }
    }

    /// Debit `weight` from this pool after dispatch (including for exempt intents).
    pub fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        match self {
            Self::SlidingWindow(budget) => budget.record_dispatch(now_ms, weight),
            Self::TokenBucket(bucket) => bucket.consume_post_flight(now_ms, weight),
            Self::LighterStandard(lighter) => lighter.record_dispatch(now_ms, weight),
        }
    }

    /// Record a rate-limit response against this pool. Returns `true` if halted.
    pub fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        match self {
            Self::SlidingWindow(budget) => budget.record_rate_limit(now_ms),
            Self::TokenBucket(bucket) => bucket.record_rate_limit(now_ms, retry_after_ms),
            Self::LighterStandard(lighter) => lighter.record_rate_limit(now_ms, retry_after_ms),
        }
    }

    /// Reset consecutive rate-limit streak on clean success (unless sticky halted).
    pub fn record_success(&mut self) {
        match self {
            Self::SlidingWindow(budget) => budget.record_success(),
            Self::TokenBucket(bucket) => bucket.record_success(),
            Self::LighterStandard(lighter) => lighter.record_success(),
        }
    }

    pub fn is_halted(&self) -> bool {
        match self {
            Self::SlidingWindow(budget) => budget.is_halted(),
            Self::TokenBucket(bucket) => bucket.is_halted(),
            Self::LighterStandard(lighter) => lighter.is_halted(),
        }
    }
}

/// Multi-pool Hummingbot-style rate-limit governor supporting atomic linked admission
/// across heterogeneous [`BudgetPool`] instances.
#[derive(Debug, Clone, Default)]
pub struct MultiBucketOrderBudget {
    pools: BTreeMap<String, BudgetPool>,
}

impl MultiBucketOrderBudget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_pool(
        &mut self,
        limit_id: impl Into<String>,
        pool: BudgetPool,
    ) -> Option<BudgetPool> {
        self.pools.insert(limit_id.into(), pool)
    }

    pub fn with_pool(mut self, limit_id: impl Into<String>, pool: BudgetPool) -> Self {
        self.insert_pool(limit_id, pool);
        self
    }

    pub fn pool(&self, limit_id: &str) -> Option<&BudgetPool> {
        self.pools.get(limit_id)
    }

    pub fn pool_mut(&mut self, limit_id: &str) -> Option<&mut BudgetPool> {
        self.pools.get_mut(limit_id)
    }

    pub fn is_any_halted(&self) -> bool {
        self.pools.values().any(BudgetPool::is_halted)
    }

    fn aggregate_pairs(pairs: &[LinkedLimitWeightPair]) -> BTreeMap<&str, u32> {
        let mut weights = BTreeMap::new();
        for pair in pairs {
            let entry = weights.entry(pair.limit_id.as_str()).or_insert(0u32);
            *entry = entry.saturating_add(pair.weight);
        }
        weights
    }

    /// Atomically evaluate `class` across all linked `(limit_id, weight)` pairs without debiting.
    ///
    /// Hard Safety Invariant: `OrderIntentClass::ReduceOnlyExit | EmergencyHedge | Cancel`
    /// ALWAYS returns `BudgetDecision::Allowed`.
    pub fn admit_linked(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        pairs: &[LinkedLimitWeightPair],
    ) -> BudgetDecision {
        let aggregated = Self::aggregate_pairs(pairs);
        if class.is_exempt() {
            for (limit_id, weight) in aggregated {
                if let Some(pool) = self.pools.get_mut(limit_id) {
                    let _ = pool.admit(now_ms, class, weight);
                }
            }
            return BudgetDecision::Allowed;
        }

        let mut worst = BudgetDecision::Allowed;
        for (limit_id, weight) in aggregated {
            let decision = match self.pools.get_mut(limit_id) {
                Some(pool) => pool.admit(now_ms, class, weight),
                None => {
                    tracing::warn!(
                        limit_id,
                        "unknown limit_id in MultiBucketOrderBudget::admit_linked"
                    );
                    BudgetDecision::BlockedHalted {
                        consecutive_rate_limits: 0,
                    }
                }
            };
            worst = more_severe_block(worst, decision);
        }
        worst
    }

    /// Fallible variant of [`Self::admit_linked`] that validates every referenced `limit_id` exists.
    pub fn try_admit_linked(
        &mut self,
        now_ms: u64,
        class: OrderIntentClass,
        pairs: &[LinkedLimitWeightPair],
    ) -> Result<BudgetDecision> {
        for pair in pairs {
            ensure!(
                self.pools.contains_key(&pair.limit_id),
                "unknown limit_id in MultiBucketOrderBudget: {}",
                pair.limit_id
            );
        }
        Ok(self.admit_linked(now_ms, class, pairs))
    }

    /// Debit every linked pool in `pairs` after dispatch (including exempt exits/hedges/cancels)
    /// so subsequent `RiskIncreasingEntry` checks observe accurate reduced headroom.
    pub fn record_linked_dispatch(&mut self, now_ms: u64, pairs: &[LinkedLimitWeightPair]) {
        let aggregated = Self::aggregate_pairs(pairs);
        for (limit_id, weight) in aggregated {
            if let Some(pool) = self.pools.get_mut(limit_id) {
                pool.record_dispatch(now_ms, weight);
            } else {
                tracing::warn!(
                    limit_id,
                    "unknown limit_id in MultiBucketOrderBudget::record_linked_dispatch"
                );
            }
        }
    }

    /// Fallible variant of [`Self::record_linked_dispatch`] that validates every `limit_id` exists
    /// before debiting any pool.
    pub fn try_record_linked_dispatch(
        &mut self,
        now_ms: u64,
        pairs: &[LinkedLimitWeightPair],
    ) -> Result<()> {
        for pair in pairs {
            ensure!(
                self.pools.contains_key(&pair.limit_id),
                "unknown limit_id in MultiBucketOrderBudget: {}",
                pair.limit_id
            );
        }
        self.record_linked_dispatch(now_ms, pairs);
        Ok(())
    }

    pub fn record_rate_limit(
        &mut self,
        now_ms: u64,
        limit_id: &str,
        retry_after_ms: Option<u64>,
    ) -> Result<bool> {
        let pool = self
            .pools
            .get_mut(limit_id)
            .with_context(|| format!("unknown limit_id in MultiBucketOrderBudget: {limit_id}"))?;
        Ok(pool.record_rate_limit(now_ms, retry_after_ms))
    }

    pub fn record_success(&mut self, limit_id: &str) -> Result<()> {
        let pool = self
            .pools
            .get_mut(limit_id)
            .with_context(|| format!("unknown limit_id in MultiBucketOrderBudget: {limit_id}"))?;
        pool.record_success();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_zero_and_out_of_range_bounds() {
        let valid = OrderBudgetConfig::default();
        assert!(valid.validate().is_ok());
        assert_eq!(valid.entry_soft_limit(), 48);

        let mut cfg = valid;
        cfg.window_ms = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.max_weight_per_window = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.entry_soft_cap_pct = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.entry_soft_cap_pct = 101;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.cooldown_ms_on_rate_limit = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.max_consecutive_rate_limits_before_halt = 0;
        assert!(cfg.validate().is_err());

        // Small max_weight floors soft limit at 1.
        cfg = valid;
        cfg.max_weight_per_window = 5;
        cfg.entry_soft_cap_pct = 10;
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.entry_soft_limit(), 1);
        assert!(
            VenueOrderBudget::new(OrderBudgetConfig {
                window_ms: 0,
                ..valid
            })
            .is_err()
        );
    }

    #[test]
    fn decision_helpers_reflect_allowed_and_halted_variants() {
        assert!(BudgetDecision::Allowed.is_allowed());
        assert!(!BudgetDecision::Allowed.is_halted());

        let soft = BudgetDecision::BlockedSoftCap {
            used_weight: 8,
            soft_limit: 8,
        };
        assert!(!soft.is_allowed());
        assert!(!soft.is_halted());

        let hard = BudgetDecision::BlockedHardCap {
            used_weight: 10,
            max_weight: 10,
        };
        assert!(!hard.is_allowed());
        assert!(!hard.is_halted());

        let cd = BudgetDecision::BlockedCooldown { remaining_ms: 500 };
        assert!(!cd.is_allowed());
        assert!(!cd.is_halted());

        let halt = BudgetDecision::BlockedHalted {
            consecutive_rate_limits: 5,
        };
        assert!(!halt.is_allowed());
        assert!(halt.is_halted());
    }

    #[test]
    fn soft_cap_and_hard_cap_block_entries_while_exempting_risk_reducing_classes() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft limit = 8
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 5,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        for i in 0..8 {
            assert_eq!(
                budget.admit(1_000 + i * 100, OrderIntentClass::RiskIncreasingEntry, 1),
                BudgetDecision::Allowed
            );
            budget.record_dispatch(1_000 + i * 100, 1);
        }
        assert_eq!(budget.used_weight(1_800), 8);

        // 9th unit exceeds soft cap (8) -> entry blocked with BlockedSoftCap.
        assert_eq!(
            budget.admit(1_800, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 8,
                soft_limit: 8,
            }
        );

        // Risk-reducing classes remain strictly allowed and can consume through hard cap.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(1_800, class, 1), BudgetDecision::Allowed);
        }
        budget.record_dispatch(1_800, 2); // weight now at 10 (hard cap)
        budget.record_dispatch(1_850, 1); // weight now at 11 (> hard cap)
        assert_eq!(budget.used_weight(1_850), 11);

        // Entry now hits BlockedHardCap while exempt classes remain Allowed.
        assert_eq!(
            budget.admit(1_900, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedHardCap {
                used_weight: 11,
                max_weight: 10,
            }
        );
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(1_900, class, 5), BudgetDecision::Allowed);
        }
    }

    #[test]
    fn sliding_window_recovers_after_window_ms_and_clamps_backward_clocks() {
        let cfg = OrderBudgetConfig {
            window_ms: 1_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 50, // soft limit = 5
            cooldown_ms_on_rate_limit: 2_000,
            max_consecutive_rate_limits_before_halt: 3,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        budget.record_dispatch(10_000, 3);
        budget.record_dispatch(10_500, 2);
        budget.record_dispatch(10_600, 0); // zero weight ignored
        assert_eq!(budget.used_weight(10_600), 5);
        assert_eq!(
            budget.admit(10_600, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 5,
                soft_limit: 5,
            }
        );

        // Just before first event expires (10_999 < 10_000 + 1_000): still blocked.
        assert_eq!(budget.used_weight(10_999), 5);
        assert!(
            !budget
                .admit(10_999, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_allowed()
        );

        // At 11_000: first event (ts=10_000, w=3) expires; remaining weight is 2.
        assert_eq!(budget.used_weight(11_000), 2);
        assert_eq!(
            budget.admit(11_000, OrderIntentClass::RiskIncreasingEntry, 3),
            BudgetDecision::Allowed
        );

        // Out-of-order earlier timestamp clamps to 11_000 and does not resurrect expired weight.
        assert_eq!(budget.used_weight(10_100), 2);

        // At 11_500: second event (ts=10_500, w=2) expires; window is completely clear.
        assert_eq!(budget.used_weight(11_500), 0);
    }

    #[test]
    fn rate_limit_cooldown_success_reset_and_sticky_halt_escalation() {
        let cfg = OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 60,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        // 4 rate limits: cooldown active, not yet halted.
        for i in 0..4 {
            let t = 1_000 + i * 1_000;
            assert!(!budget.record_rate_limit(t));
            assert!(!budget.is_halted());
        }
        // Cooldown until 4_000 + 15_000 = 19_000.
        assert_eq!(budget.cooldown_remaining_ms(10_000), 9_000);
        assert_eq!(
            budget.admit(10_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 9_000
            }
        );
        // Exempt intents remain allowed during cooldown.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(10_000, class, 1), BudgetDecision::Allowed);
        }

        // Cooldown expires at 19_000; record_success resets consecutive streak.
        assert_eq!(budget.cooldown_remaining_ms(19_000), 0);
        assert_eq!(
            budget.admit(19_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::Allowed
        );
        budget.record_success();

        // Another 4 rate limits do not halt because streak was reset; 5th halts.
        for i in 0..4 {
            assert!(!budget.record_rate_limit(20_000 + i * 100));
        }
        assert!(budget.record_rate_limit(20_500));
        assert!(budget.is_halted());

        // record_success does NOT clear sticky halt.
        budget.record_success();
        assert!(budget.is_halted());
        assert_eq!(
            budget.admit(100_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedHalted {
                consecutive_rate_limits: 5,
            }
        );
        assert!(
            budget
                .admit(100_000, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_halted()
        );

        // Exempt risk-reducing intents remain strictly allowed even when halted.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(100_000, class, 1), BudgetDecision::Allowed);
        }
    }

    #[test]
    fn looks_like_rate_limit_error_matches_case_insensitively() {
        for msg in [
            "HTTP 429 Too Many Requests",
            "Arcus rejected /v1/scheduleCancel with HTTP 429: cancel schedule rejected",
            "Rate Limit exceeded on exchange endpoint",
            "ERR_RATE_LIMIT: slow down",
            "too many requests from IP",
            "API request Throttled by gateway",
        ] {
            assert!(looks_like_rate_limit_error(msg), "expected match for {msg}");
        }
        for msg in [
            "HTTP 503 Service Unavailable",
            "insufficient margin",
            "timeout waiting for gateway",
            "42",
            "utf8 café \u{1f600}",
        ] {
            assert!(
                !looks_like_rate_limit_error(msg),
                "unexpected match for {msg}"
            );
        }
    }

    #[test]
    fn batch_single_unit_vs_per_transaction_accounts_weight_and_exempts_risk_reducing() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft_limit = 8
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 5,
        };

        // SingleUnit mode: 4 entries in one batch consume 1 unit total.
        let mut single = VenueOrderBudget::new(cfg).unwrap();
        assert_eq!(single.batch_mode(), BatchQuotaMode::SingleUnit);
        assert_eq!(single.remaining_entry_headroom(1_000), 8);
        assert!((single.utilization_pct(1_000) - 0.0).abs() < 1e-12);

        let batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::Cancel,
            OrderIntentClass::ReduceOnlyExit,
        ];
        let dec = single.admit_batch(1_000, &batch);
        assert_eq!(dec.mode, BatchQuotaMode::SingleUnit);
        assert!(dec.all_allowed());
        assert_eq!(dec.admitted_count, 4);
        assert_eq!(dec.exempt_admitted, 2);
        assert_eq!(dec.entry_admitted, 2);
        assert_eq!(dec.entry_blocked, 0);
        assert_eq!(dec.admitted_weight, 1);
        single.record_batch_dispatch(1_000, &dec);
        assert_eq!(single.used_weight(1_000), 1);
        assert_eq!(single.remaining_entry_headroom(1_000), 7);
        assert!((single.utilization_pct(1_000) - 10.0).abs() < 1e-12);

        // PerTransaction (Lighter SendTxBatch) mode: 1 weight unit per tx.
        let mut per_tx =
            VenueOrderBudget::with_batch_mode(cfg, BatchQuotaMode::PerTransaction).unwrap();
        assert_eq!(per_tx.batch_mode(), BatchQuotaMode::PerTransaction);

        // Seed 5 units -> soft headroom = 3.
        per_tx.record_dispatch(1_000, 5);
        assert_eq!(per_tx.remaining_entry_headroom(1_000), 3);
        assert!((per_tx.utilization_pct(1_000) - 50.0).abs() < 1e-12);

        // Mixed batch with entries BEFORE exempt items:
        // Exempt items (ReduceOnlyExit + Cancel = 2 units) reserve first -> 5 + 2 = 7 used,
        // leaving exactly 1 entry slot before soft_limit=8.
        // Thus entry[0] is Allowed (7->8), entry[1] is BlockedSoftCap, and BOTH exempt items
        // remain strictly Allowed (never starved by earlier entries!).
        let mixed = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::Cancel,
            OrderIntentClass::EmergencyHedge,
        ];
        // Wait: 3 exempt items -> 5 + 3 = 8 == soft_limit -> 0 entries allowed, all 3 exempt allowed!
        let dec_3_exempt = per_tx.admit_batch(1_100, &mixed);
        assert_eq!(dec_3_exempt.exempt_admitted, 3);
        assert_eq!(dec_3_exempt.entry_admitted, 0);
        assert_eq!(dec_3_exempt.entry_blocked, 2);
        assert_eq!(dec_3_exempt.admitted_weight, 3);
        assert!(!dec_3_exempt.is_allowed(0));
        assert!(!dec_3_exempt.is_allowed(1));
        assert!(dec_3_exempt.is_allowed(2));
        assert!(dec_3_exempt.is_allowed(3));
        assert!(dec_3_exempt.is_allowed(4));

        // Now with 1 exempt item (Cancel): 5 + 1 = 6 -> 2 entries fit (6->7->8), 3rd blocked!
        let partial_batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::Cancel,
        ];
        let dec_partial = per_tx.admit_batch(1_200, &partial_batch);
        assert_eq!(dec_partial.exempt_admitted, 1);
        assert_eq!(dec_partial.entry_admitted, 2);
        assert_eq!(dec_partial.entry_blocked, 1);
        assert_eq!(dec_partial.admitted_weight, 3);
        assert!(dec_partial.is_allowed(0));
        assert!(dec_partial.is_allowed(1));
        assert!(!dec_partial.is_allowed(2));
        assert!(dec_partial.is_allowed(3));
        per_tx.record_batch_dispatch(1_200, &dec_partial);
        assert_eq!(per_tx.used_weight(1_200), 8);
        assert_eq!(per_tx.remaining_entry_headroom(1_200), 0);
        assert!((per_tx.utilization_pct(1_200) - 80.0).abs() < 1e-12);
    }

    #[test]
    fn batch_cooldown_and_halt_block_entries_while_admitting_all_exempt_items() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 2,
        };
        let mut budget =
            VenueOrderBudget::with_batch_mode(cfg, BatchQuotaMode::PerTransaction).unwrap();
        let batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ];

        // 1st rate limit -> cooldown active -> headroom == 0, entries blocked, exempt items admitted.
        assert!(!budget.record_rate_limit(1_000));
        assert_eq!(budget.remaining_entry_headroom(1_500), 0);
        let cd = budget.admit_batch(1_500, &batch);
        assert_eq!(cd.entry_admitted, 0);
        assert_eq!(cd.entry_blocked, 1);
        assert_eq!(cd.exempt_admitted, 3);
        assert_eq!(cd.admitted_weight, 3);
        assert!(matches!(
            cd.item_decisions[0],
            BudgetDecision::BlockedCooldown {
                remaining_ms: 4_500
            }
        ));
        assert!(cd.is_allowed(1) && cd.is_allowed(2) && cd.is_allowed(3));

        // 2nd rate limit -> halted -> headroom == 0, entries blocked, exempt items admitted even past hard cap.
        assert!(budget.record_rate_limit(2_000));
        budget.record_dispatch(2_000, 12); // 120% utilization
        assert!((budget.utilization_pct(2_000) - 120.0).abs() < 1e-12);
        assert_eq!(budget.remaining_entry_headroom(2_000), 0);
        let halted = budget.admit_batch(2_000, &batch);
        assert_eq!(halted.entry_admitted, 0);
        assert_eq!(halted.entry_blocked, 1);
        assert_eq!(halted.exempt_admitted, 3);
        assert_eq!(halted.admitted_weight, 3);
        assert!(halted.item_decisions[0].is_halted());
        assert!(halted.is_allowed(1) && halted.is_allowed(2) && halted.is_allowed(3));

        // Empty batch returns zero admitted weight.
        let empty = budget.admit_batch(2_000, &[]);
        assert_eq!(empty.admitted_count, 0);
        assert_eq!(empty.admitted_weight, 0);
        assert!(empty.all_allowed());
        assert!(!empty.any_allowed());
    }

    #[test]
    fn ip_read_bucket_refills_handles_cooldown_and_escalates_halt() {
        let mut guard = IpReadBucketGuard::default();
        assert_eq!(guard.available_tokens(1_000), 1_500);
        assert_eq!(guard.try_acquire(1_000, 1_450), BudgetDecision::Allowed);
        assert_eq!(guard.available_tokens(1_000), 50);

        // Weight 100 exceeds remaining 50 -> BlockedHardCap.
        assert!(matches!(
            guard.try_acquire(1_000, 100),
            BudgetDecision::BlockedHardCap { .. }
        ));

        // After 2 seconds at 25/s -> +50 tokens = 100 available.
        assert_eq!(guard.available_tokens(3_000), 100);
        assert_eq!(guard.try_acquire(3_000, 100), BudgetDecision::Allowed);
        assert_eq!(guard.available_tokens(3_000), 0);

        // Rate limit with precise retry_after_ms=2_500 arms cooldown; 5th halts.
        assert!(!guard.record_rate_limit(4_000, Some(2_500)));
        assert_eq!(
            guard.try_acquire(5_000, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 1_500
            }
        );
        guard.record_success();
        for i in 0..4 {
            assert!(!guard.record_rate_limit(10_000 + i * 100, Some(500)));
        }
        assert!(guard.record_rate_limit(10_500, Some(500)));
        assert!(guard.is_halted());
        assert!(guard.try_acquire(99_000, 1).is_halted());
    }

    #[test]
    fn lighter_standard_budget_enforces_60_rpm_and_60s_cooldown_on_429_405() {
        let mut rh = LighterStandardBudget::default();
        for i in 0..45 {
            assert_eq!(
                rh.admit(1_000 + i * 10, OrderIntentClass::RiskIncreasingEntry, 1),
                BudgetDecision::Allowed
            );
            rh.record_dispatch(1_000 + i * 10, 1);
        }
        // 46th entry blocked at soft cap 45/min while exits/hedges/cancels remain allowed.
        assert_eq!(
            rh.admit(2_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 45,
                soft_limit: 45,
            }
        );
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(rh.admit(2_000, class, 1), BudgetDecision::Allowed);
        }

        // HTTP 405 forces >= 60s cooldown; HTTP 429 escalates to sticky halt on 3rd breach.
        assert!(!rh.record_http_status(3_000, 405, Some(1_000)));
        assert_eq!(rh.cooldown_remaining_ms(4_000), 59_000);
        assert_eq!(
            rh.admit(4_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 59_000
            }
        );
        assert!(!rh.record_http_status(5_000, 429, None));
        assert!(rh.record_http_status(6_000, 429, None));
        assert!(rh.is_halted());
        assert_eq!(
            rh.admit(200_000, OrderIntentClass::EmergencyHedge, 1),
            BudgetDecision::Allowed
        );
    }

    #[test]
    fn arcus_three_pool_budget_tracks_pools_pacer_snapshot_and_cancel_strategy() {
        let pacer = ArcusColdStartPacerConfig::default();
        let mut arc = ArcusThreePoolBudget::new(2, 100.0, pacer).unwrap();
        // Bonus = floor(100 / 0.10) = 1_000 -> Order=21_000, Cancel=41_000.
        assert_eq!(arc.order_pool().cap, 21_000);
        assert_eq!(arc.cancel_pool().cap, 41_000);
        assert_eq!(arc.pacer_multipliers().requote_threshold_multiplier, 1.0);

        arc.record_order_write();
        assert_eq!(arc.order_pool().used, 1);
        arc.record_cancel_order();
        arc.record_schedule_cancel();
        assert_eq!(arc.cancel_pool().used, 2);
        arc.record_cancel_all();
        assert_eq!(arc.cancel_pool().used, 1_002);

        // Targeted cancel helper: <= 2 -> PerOrder, else CancelAll.
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(0),
            ArcusCancelStrategy::PerOrder
        );
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(2),
            ArcusCancelStrategy::PerOrder
        );
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(3),
            ArcusCancelStrategy::CancelAll
        );

        // Snapshot sync validates accountIndex == expected.
        let bad_snap = crate::exchanges::arcus::RateLimitSnapshot {
            address: "0x11111111111111111111111111111111111111ab".into(),
            account_index: 0,
            order: crate::exchanges::arcus::RateLimitPool {
                used: 0,
                cap: 20_000,
                next_available_ms: None,
            },
            cancel: crate::exchanges::arcus::RateLimitPool {
                used: 0,
                cap: 40_000,
                next_available_ms: None,
            },
        };
        assert!(arc.sync_rate_limit_snapshot(2, &bad_snap).is_err());

        // Low remaining OrderPool ramps pacer multipliers and blocks entries at entry_reserve_floor.
        let low_snap = crate::exchanges::arcus::RateLimitSnapshot {
            address: "0x11111111111111111111111111111111111111ab".into(),
            account_index: 2,
            order: crate::exchanges::arcus::RateLimitPool {
                used: 19_500,
                cap: 20_000,
                next_available_ms: None,
            },
            cancel: crate::exchanges::arcus::RateLimitPool {
                used: 100,
                cap: 40_000,
                next_available_ms: None,
            },
        };
        arc.sync_rate_limit_snapshot(2, &low_snap).unwrap();
        let mults = arc.pacer_multipliers();
        assert!(mults.requote_threshold_multiplier > 3.5);
        assert!(mults.min_quote_dwell_multiplier > 4.5);
        assert!(matches!(
            arc.admit_order_write(1_000, OrderIntentClass::RiskIncreasingEntry),
            BudgetDecision::BlockedSoftCap { .. }
        ));
        assert_eq!(
            arc.admit_order_write(1_000, OrderIntentClass::ReduceOnlyExit),
            BudgetDecision::Allowed
        );
    }

    #[test]
    fn arcus_post_flight_weight_and_lighter_hard_cap_admit_work() {
        assert_eq!(arcus_fills_post_flight_weight(19), 0);
        assert_eq!(arcus_fills_post_flight_weight(20), 1);
        assert_eq!(arcus_fills_post_flight_weight(50), 2);
        assert_eq!(arcus_open_orders_post_flight_weight(49), 0);
        assert_eq!(arcus_open_orders_post_flight_weight(50), 1);
        assert_eq!(arcus_open_orders_post_flight_weight(100), 2);
        // Arcus rate-limits doc: a full 1,000-row page of a /20 list costs 20 + 50 = 70.
        assert_eq!(arcus_orders_post_flight_weight(1_000), 50);
        assert_eq!(
            ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS),
            70
        );
        assert_eq!(ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, 40);
        assert_eq!(ARCUS_IP_WEIGHT_ORDERS_MAX, 70);

        let mut bucket = IpReadBucketGuard::new(30, 10, 10_000, 3).unwrap();
        assert_eq!(
            bucket.try_acquire(1_000, ARCUS_IP_WEIGHT_FILLS_BASE),
            BudgetDecision::Allowed
        );
        assert_eq!(bucket.available_tokens(1_000), 10);
        // Post-flight deduction can briefly drive bucket negative, blocking reads until refilled.
        bucket.consume_post_flight(1_000, 15);
        assert_eq!(bucket.available_tokens(1_000), 0);
        assert!(matches!(
            bucket.try_acquire(1_000, 1),
            BudgetDecision::BlockedHardCap { .. }
        ));
        // At 10/s refill, +1s restores from -5 to +5 tokens.
        assert_eq!(bucket.available_tokens(2_000), 5);
        // 25 more tokens at 10/s take 2.5 s; a weight above capacity never fits.
        assert_eq!(bucket.ms_until_acquirable(2_000, 30), Some(2_500));
        assert_eq!(bucket.ms_until_acquirable(2_000, 5), Some(0));
        assert_eq!(bucket.ms_until_acquirable(2_000, 31), None);
        assert!(bucket.try_acquire(4_500, 30).is_allowed());
        // A cooldown longer than the refill wait dominates.
        bucket.record_rate_limit(4_500, Some(7_000));
        assert_eq!(bucket.ms_until_acquirable(4_500, 10), Some(7_000));

        let mut rh = LighterStandardBudget::new(45, 60_000, 2).unwrap();
        rh.record_dispatch(1_000, 45);
        assert!(matches!(
            rh.admit(1_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap { .. }
        ));
        // Hard-cap admit still permits recovery/verification polls up to 60/min, but blocks 61st.
        assert_eq!(rh.admit_within_hard_cap(1_000, 15), BudgetDecision::Allowed);
        rh.record_dispatch(1_000, 15);
        assert!(matches!(
            rh.admit_within_hard_cap(1_000, 1),
            BudgetDecision::BlockedHardCap {
                used_weight: 60,
                max_weight: 60
            }
        ));
        // Cooldown and halt also block `admit_within_hard_cap`.
        assert!(!rh.record_rate_limit(2_000, None));
        assert!(matches!(
            rh.admit_within_hard_cap(61_000, 1),
            BudgetDecision::BlockedCooldown { .. }
        ));
        assert!(rh.record_rate_limit(61_500, None));
        assert!(matches!(
            rh.admit_within_hard_cap(200_000, 1),
            BudgetDecision::BlockedHalted { .. }
        ));
    }

    #[test]
    fn lighter_tx_type_40_40_40_60s_and_send_tx_batch_k5_allows_80_combined_under_60_rest() {
        let mut rh = LighterStandardBudget::default();

        // 8 batches of sendTxBatch(K=5) CreateOrder = 40 Creates (8 REST units).
        for batch_idx in 0..8 {
            let t = 1_000 + batch_idx * 100;
            assert_eq!(
                rh.admit_tx(
                    t,
                    OrderIntentClass::RiskIncreasingEntry,
                    LighterTxType::CreateOrder,
                    5
                ),
                BudgetDecision::Allowed
            );
            rh.record_tx_dispatch(t, LighterTxType::CreateOrder, 5);
        }
        assert_eq!(rh.used_weight(2_000), 8);
        assert_eq!(rh.used_tx_weight(2_000, LighterTxType::CreateOrder), 40);
        assert_eq!(
            rh.remaining_tx_entry_headroom(2_000, LighterTxType::CreateOrder),
            0
        );

        // 9th batch (Create #41..45) hits the 40/60s CreateOrder hard cap even though REST is only 8/60.
        assert_eq!(
            rh.admit_tx(
                2_000,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder,
                5
            ),
            BudgetDecision::BlockedHardCap {
                used_weight: 40,
                max_weight: 40,
            }
        );
        let batch_41_45 = [(
            OrderIntentClass::RiskIncreasingEntry,
            LighterTxType::CreateOrder,
        ); 5];
        let dec_41_45 = rh.admit_tx_batch(2_000, &batch_41_45);
        assert_eq!(dec_41_45.entry_admitted, 0);
        assert_eq!(dec_41_45.entry_blocked, 5);
        assert!(matches!(
            dec_41_45.item_decisions[0],
            BudgetDecision::BlockedHardCap {
                used_weight: 40,
                max_weight: 40,
            }
        ));

        // Independent 40/60s ModifyOrder window allows 8 batches of K=5 = 40 Modifies -> 80 combined txs
        // while REST usage is only 16 <= 60 REST/60s!
        for batch_idx in 0..8 {
            let t = 2_100 + batch_idx * 100;
            assert_eq!(
                rh.admit_tx(
                    t,
                    OrderIntentClass::RiskIncreasingEntry,
                    LighterTxType::ModifyOrder,
                    5
                ),
                BudgetDecision::Allowed
            );
            rh.record_tx_dispatch(t, LighterTxType::ModifyOrder, 5);
        }
        assert_eq!(rh.used_tx_weight(3_000, LighterTxType::ModifyOrder), 40);
        assert_eq!(
            rh.used_tx_weight(3_000, LighterTxType::CreateOrder)
                + rh.used_tx_weight(3_000, LighterTxType::ModifyOrder),
            80
        );
        assert_eq!(rh.used_weight(3_000), 16);

        // 9th Modify batch (#41..45) also hits 40/60s, while CancelOrder still has full 40/60s headroom.
        assert_eq!(
            rh.admit_tx(
                3_000,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::ModifyOrder,
                5
            ),
            BudgetDecision::BlockedHardCap {
                used_weight: 40,
                max_weight: 40,
            }
        );
        assert_eq!(
            rh.remaining_tx_entry_headroom(3_000, LighterTxType::CancelOrder),
            40
        );
        assert_eq!(
            rh.admit_tx(
                3_000,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CancelOrder,
                5
            ),
            BudgetDecision::Allowed
        );

        // Exempt intents (ReduceOnlyExit / EmergencyHedge / Cancel) remain strictly allowed even at 40/40.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(
                rh.admit_tx(3_000, class, LighterTxType::CreateOrder, 5),
                BudgetDecision::Allowed
            );
        }

        // After 60s window expires from first Create batch (1_000 + 60_000 = 61_000), 5 Create slots recover.
        assert_eq!(rh.used_tx_weight(61_000, LighterTxType::CreateOrder), 35);
        assert_eq!(
            rh.admit_tx(
                61_000,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder,
                5
            ),
            BudgetDecision::Allowed
        );
    }

    #[test]
    fn lighter_tx_batch_partial_filter_exempt_reservation_and_60_rest_ceiling() {
        let mut rh = LighterStandardBudget::new(60, 60_000, 3).unwrap();
        // Seed 38 CreateOrder in 1 REST batch.
        rh.record_tx_dispatch(1_000, LighterTxType::CreateOrder, 38);
        assert_eq!(rh.used_weight(1_000), 1);
        assert_eq!(rh.used_tx_weight(1_000, LighterTxType::CreateOrder), 38);

        // Mixed batch with 1 exempt ReduceOnlyExit CreateOrder + 3 RiskIncreasingEntry CreateOrders:
        // Exempt item reserves 1 CreateOrder slot first (38 + 1 = 39), leaving 1 slot for entries!
        let mixed = [
            (
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder,
            ),
            (
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CreateOrder,
            ),
            (OrderIntentClass::ReduceOnlyExit, LighterTxType::CreateOrder),
            (
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::ModifyOrder,
            ),
        ];
        let dec = rh.admit_tx_batch(1_100, &mixed);
        assert!(dec.is_allowed(0)); // Create #40 allowed
        assert!(!dec.is_allowed(1)); // Create #41 blocked
        assert!(dec.is_allowed(2)); // Exempt ReduceOnlyExit ALWAYS allowed
        assert!(dec.is_allowed(3)); // Independent ModifyOrder #1 allowed
        assert_eq!(dec.admitted_count, 3);
        assert_eq!(dec.exempt_admitted, 1);
        assert_eq!(dec.entry_admitted, 2);
        assert_eq!(dec.entry_blocked, 1);
        assert_eq!(dec.admitted_weight, 3);

        rh.record_tx_batch_dispatch(1_100, &mixed, &dec);
        assert_eq!(rh.used_weight(1_100), 2); // 1 REST unit for the entire sendTxBatch
        assert_eq!(rh.used_tx_weight(1_100, LighterTxType::CreateOrder), 40);
        assert_eq!(rh.used_tx_weight(1_100, LighterTxType::ModifyOrder), 1);

        // Now drive REST to 60/60 while CancelOrder still has TxType headroom -> 61st REST is blocked!
        for i in 0..58 {
            let tx_type = if i % 2 == 0 {
                LighterTxType::CancelOrder
            } else {
                LighterTxType::ModifyOrder
            };
            rh.record_tx_dispatch(1_200 + i, tx_type, 1);
        }
        assert_eq!(rh.used_weight(1_300), 60);
        assert_eq!(
            rh.admit_tx(
                1_300,
                OrderIntentClass::RiskIncreasingEntry,
                LighterTxType::CancelOrder,
                1
            ),
            BudgetDecision::BlockedHardCap {
                used_weight: 60,
                max_weight: 60,
            }
        );
    }

    #[test]
    fn multi_bucket_order_budget_enforces_atomic_linked_admit_and_exempt_debit_invariant() {
        let create_cfg = OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 40,
            entry_soft_cap_pct: 100,
            cooldown_ms_on_rate_limit: 60_000,
            max_consecutive_rate_limits_before_halt: 3,
        };
        let mut multi = MultiBucketOrderBudget::new()
            .with_pool(
                "lighter_create",
                BudgetPool::SlidingWindow(
                    VenueOrderBudget::with_batch_mode(create_cfg, BatchQuotaMode::PerTransaction)
                        .unwrap(),
                ),
            )
            .with_pool(
                "lighter_rest",
                BudgetPool::LighterStandard(LighterStandardBudget::new(45, 60_000, 3).unwrap()),
            )
            .with_pool(
                "ip_read",
                BudgetPool::TokenBucket(IpReadBucketGuard::new(100, 10, 10_000, 3).unwrap()),
            );

        let entry_pairs = [
            LinkedLimitWeightPair::new("lighter_create", 35),
            LinkedLimitWeightPair::unit("lighter_rest"),
            LinkedLimitWeightPair::new("ip_read", 90),
        ];
        assert_eq!(
            multi
                .try_admit_linked(1_000, OrderIntentClass::RiskIncreasingEntry, &entry_pairs)
                .unwrap(),
            BudgetDecision::Allowed
        );
        multi
            .try_record_linked_dispatch(1_000, &entry_pairs)
            .unwrap();

        // Atomic rejection check: if `ip_read` lacks 20 tokens (only 10 left), NEITHER `lighter_create`
        // nor `lighter_rest` may be debited by `admit_linked`, and repeated `limit_id` weights sum!
        let blocked_pairs = [
            LinkedLimitWeightPair::new("lighter_create", 2),
            LinkedLimitWeightPair::unit("lighter_rest"),
            LinkedLimitWeightPair::new("ip_read", 15),
            LinkedLimitWeightPair::new("ip_read", 5),
        ];
        assert_eq!(
            multi.admit_linked(1_000, OrderIntentClass::RiskIncreasingEntry, &blocked_pairs),
            BudgetDecision::BlockedHardCap {
                used_weight: 90,
                max_weight: 100,
            }
        );

        // Exempt ReduceOnlyExit / EmergencyHedge / Cancel MUST ALWAYS return Allowed even when
        // pools are over cap / negative / halted, AND record_linked_dispatch MUST debit all pools!
        let exit_pairs = [
            LinkedLimitWeightPair::new("lighter_create", 10),
            LinkedLimitWeightPair::unit("lighter_rest"),
            LinkedLimitWeightPair::new("ip_read", 25),
        ];
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(
                multi.admit_linked(1_000, class, &exit_pairs),
                BudgetDecision::Allowed
            );
        }
        multi.record_linked_dispatch(1_000, &exit_pairs);

        // Subsequent RiskIncreasingEntry sees accurate reduced headroom across ALL linked pools:
        // lighter_create is now 35 + 10 = 45 > 40, and ip_read is 10 - 25 = -15 (0 available)!
        let probe_create = [LinkedLimitWeightPair::new("lighter_create", 1)];
        assert_eq!(
            multi.admit_linked(1_000, OrderIntentClass::RiskIncreasingEntry, &probe_create),
            BudgetDecision::BlockedHardCap {
                used_weight: 45,
                max_weight: 40,
            }
        );
        let probe_ip = [LinkedLimitWeightPair::new("ip_read", 1)];
        assert_eq!(
            multi.admit_linked(1_000, OrderIntentClass::RiskIncreasingEntry, &probe_ip),
            BudgetDecision::BlockedHardCap {
                used_weight: 100,
                max_weight: 100,
            }
        );

        // Rate-limit on one pool propagates BlockedCooldown / BlockedHalted to entries while exits stay Allowed.
        assert!(
            !multi
                .record_rate_limit(1_000, "lighter_rest", None)
                .unwrap()
        );
        let probe_rest = [LinkedLimitWeightPair::unit("lighter_rest")];
        assert!(matches!(
            multi.admit_linked(2_000, OrderIntentClass::RiskIncreasingEntry, &probe_rest),
            BudgetDecision::BlockedCooldown { .. }
        ));
        assert_eq!(
            multi.admit_linked(2_000, OrderIntentClass::EmergencyHedge, &probe_rest),
            BudgetDecision::Allowed
        );
        assert!(
            multi
                .try_admit_linked(
                    2_000,
                    OrderIntentClass::RiskIncreasingEntry,
                    &[LinkedLimitWeightPair::unit("missing_pool")]
                )
                .is_err()
        );
    }

    #[test]
    fn shared_quota_backing_persists_state_across_reopen_and_syncs_budgets() {
        let dir = std::env::temp_dir().join(format!("aleph-shared-quota-{}", uuid::Uuid::new_v4()));
        let ledger_path = dir.join("lighter_rest.ledger");

        let cfg = OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft = 8
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 2,
        };

        {
            let backing_a = SharedQuotaBacking::open(&ledger_path, 16).unwrap();
            let backing_b = SharedQuotaBacking::open(&ledger_path, 16).unwrap();
            let mut budget_a = VenueOrderBudget::new(cfg)
                .unwrap()
                .with_shared_backing(backing_a);
            let mut budget_b = VenueOrderBudget::new(cfg)
                .unwrap()
                .with_shared_backing(backing_b);

            for i in 0..5 {
                assert_eq!(
                    budget_a
                        .try_admit_and_record(
                            1_000 + i * 10,
                            OrderIntentClass::RiskIncreasingEntry,
                            1
                        )
                        .unwrap(),
                    BudgetDecision::Allowed
                );
            }
            for i in 0..3 {
                assert_eq!(
                    budget_b
                        .try_admit_and_record(
                            1_100 + i * 10,
                            OrderIntentClass::RiskIncreasingEntry,
                            1
                        )
                        .unwrap(),
                    BudgetDecision::Allowed
                );
            }
            // Combined weight = 8 -> budget_a sees soft cap block immediately.
            assert_eq!(
                budget_a
                    .try_admit_and_record(1_200, OrderIntentClass::RiskIncreasingEntry, 1)
                    .unwrap(),
                BudgetDecision::BlockedSoftCap {
                    used_weight: 8,
                    soft_limit: 8,
                }
            );
            // Exempt exit still allowed AND debited into shared ledger (8 -> 11 > hard cap 10).
            assert_eq!(
                budget_b
                    .try_admit_and_record(1_250, OrderIntentClass::ReduceOnlyExit, 3)
                    .unwrap(),
                BudgetDecision::Allowed
            );
            assert_eq!(budget_a.used_weight(1_250), 11);

            // Trigger 1st rate limit -> cooldown visible across both handles; 2nd -> sticky halt.
            assert!(!budget_a.record_rate_limit(1_300));
            assert_eq!(budget_b.cooldown_remaining_ms(2_000), 14_300);
            assert!(budget_b.record_rate_limit(2_100));
            assert!(budget_a.is_halted());
        }

        // Re-open in a fresh instance: entries & halted header persist on disk.
        let reopened = SharedQuotaBacking::open(&ledger_path, 16).unwrap();
        let snap = reopened.snapshot(2_500, 60_000).unwrap();
        assert!(snap.halted);
        assert_eq!(snap.consecutive_rate_limits, 2);
        assert_eq!(snap.window_weight, 11);
        assert_eq!(snap.total_dispatches, 9);
        assert_eq!(reopened.entries().unwrap().len(), 9);

        // Verify fixed circular buffer wrap-around with small capacity = 4 and LighterStandardBudget.
        let ring_path = dir.join("ring_wrap.ledger");
        let ring = SharedQuotaBacking::open(&ring_path, 4).unwrap();
        let mut rh_a = LighterStandardBudget::new(45, 60_000, 3)
            .unwrap()
            .with_shared_backing(ring.clone());
        let mut rh_b = LighterStandardBudget::new(45, 60_000, 3)
            .unwrap()
            .with_shared_backing(SharedQuotaBacking::open(&ring_path, 4).unwrap());
        for i in 0..4 {
            rh_a.record_dispatch(1_000 + i, 1);
        }
        rh_b.record_dispatch(1_010, 3); // overwrites slot 0 (weight 1) -> 3*1 + 3 = 6
        assert_eq!(rh_a.used_weight(1_010), 6);
        assert_eq!(ring.entries().unwrap().len(), 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_quota_backing_multiprocess_helper() {
        let Some(path) = std::env::var_os("ALEPH_SHARED_QUOTA_CHILD_PATH") else {
            return;
        };
        let backing = SharedQuotaBacking::open(path, 256).unwrap();
        let start_ms: u64 = std::env::var("ALEPH_SHARED_QUOTA_START_MS")
            .unwrap()
            .parse()
            .unwrap();
        let hard_limit: u32 = std::env::var("ALEPH_SHARED_QUOTA_HARD_LIMIT")
            .unwrap()
            .parse()
            .unwrap();

        let mut allowed_count = 0u32;
        for i in 0..40u64 {
            let dec = backing
                .try_admit_and_record(
                    start_ms + i,
                    60_000,
                    OrderIntentClass::RiskIncreasingEntry,
                    1,
                    hard_limit,
                    hard_limit,
                )
                .unwrap();
            if dec.is_allowed() {
                allowed_count += 1;
            }
        }
        assert!(allowed_count <= hard_limit);
    }

    #[test]
    fn shared_quota_backing_multi_process_contention_enforces_single_ceiling() {
        let dir = std::env::temp_dir().join(format!("aleph-shared-mp-{}", uuid::Uuid::new_v4()));
        let ledger_path = dir.join("shared_mp.ledger");
        let backing = SharedQuotaBacking::open(&ledger_path, 256).unwrap();

        let exe = std::env::current_exe().unwrap();
        let hard_limit = 30u32;
        let child_a = std::process::Command::new(&exe)
            .args([
                "--exact",
                "order_budget::tests::shared_quota_backing_multiprocess_helper",
                "--nocapture",
            ])
            .env("ALEPH_SHARED_QUOTA_CHILD_PATH", &ledger_path)
            .env("ALEPH_SHARED_QUOTA_START_MS", "10000")
            .env("ALEPH_SHARED_QUOTA_HARD_LIMIT", hard_limit.to_string())
            .spawn()
            .unwrap();
        let child_b = std::process::Command::new(&exe)
            .args([
                "--exact",
                "order_budget::tests::shared_quota_backing_multiprocess_helper",
                "--nocapture",
            ])
            .env("ALEPH_SHARED_QUOTA_CHILD_PATH", &ledger_path)
            .env("ALEPH_SHARED_QUOTA_START_MS", "10000")
            .env("ALEPH_SHARED_QUOTA_HARD_LIMIT", hard_limit.to_string())
            .spawn()
            .unwrap();

        // Parent also contends concurrently on the same flock-backed ledger.
        for i in 0..40u64 {
            let _ = backing
                .try_admit_and_record(
                    10_000 + i,
                    60_000,
                    OrderIntentClass::RiskIncreasingEntry,
                    1,
                    hard_limit,
                    hard_limit,
                )
                .unwrap();
        }

        let status_a = child_a.wait_with_output().unwrap();
        let status_b = child_b.wait_with_output().unwrap();
        assert!(status_a.status.success(), "child_a failed: {status_a:?}");
        assert!(status_b.status.success(), "child_b failed: {status_b:?}");

        let snap = backing.snapshot(10_500, 60_000).unwrap();
        assert_eq!(snap.window_weight, hard_limit);
        let pids: std::collections::BTreeSet<u32> = backing
            .entries()
            .unwrap()
            .into_iter()
            .map(|e| e.pid)
            .collect();
        assert!(!pids.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lighter_shared_quota_dir_stress_worker() {
        let Ok(dir) = std::env::var("ALEPH_MP_QUOTA_DIR") else {
            return;
        };
        let worker_idx: u64 = std::env::var("ALEPH_MP_WORKER_IDX")
            .unwrap()
            .parse()
            .unwrap();
        let soft_cap: u32 = std::env::var("ALEPH_MP_SOFT_CAP").unwrap().parse().unwrap();
        let rest_backing =
            SharedQuotaBacking::open(Path::new(&dir).join("lighter_rest.qta"), 256).unwrap();
        let create_backing =
            SharedQuotaBacking::open(Path::new(&dir).join("lighter_create.qta"), 256).unwrap();
        let cancel_backing =
            SharedQuotaBacking::open(Path::new(&dir).join("lighter_cancel.qta"), 256).unwrap();
        let modify_backing =
            SharedQuotaBacking::open(Path::new(&dir).join("lighter_modify.qta"), 256).unwrap();
        let mut budget = LighterStandardBudget::new(45, 60_000, 3)
            .unwrap()
            .with_tx_type_soft_cap(soft_cap)
            .unwrap()
            .with_shared_backing(rest_backing)
            .with_shared_tx_backing(LighterTxType::CreateOrder, create_backing)
            .with_shared_tx_backing(LighterTxType::CancelOrder, cancel_backing)
            .with_shared_tx_backing(LighterTxType::ModifyOrder, modify_backing);

        let mut entries_ok = 0u32;
        let mut cancels_ok = 0u32;
        let mut exits_ok = 0u32;
        for i in 0..10u64 {
            let ts = 20_000 + i * 10 + worker_idx;
            if budget
                .try_admit_and_record_tx(
                    ts,
                    OrderIntentClass::RiskIncreasingEntry,
                    LighterTxType::CreateOrder,
                    1,
                )
                .unwrap()
                .is_allowed()
            {
                entries_ok += 1;
            }
        }
        for i in 0..2u64 {
            let ts = 20_200 + i * 10 + worker_idx;
            assert!(
                budget
                    .try_admit_and_record_tx(
                        ts,
                        OrderIntentClass::Cancel,
                        LighterTxType::CancelOrder,
                        1,
                    )
                    .unwrap()
                    .is_allowed(),
                "exempt cancel must never be starved"
            );
            cancels_ok += 1;
            assert!(
                budget
                    .try_admit_and_record_tx(
                        ts,
                        OrderIntentClass::ReduceOnlyExit,
                        LighterTxType::CreateOrder,
                        1,
                    )
                    .unwrap()
                    .is_allowed(),
                "exempt reduce-only exit must never be starved"
            );
            exits_ok += 1;
        }
        println!("WORKER_RESULT {entries_ok} {cancels_ok} {exits_ok}");
    }

    #[test]
    fn multiprocess_shared_quota_dir_stress_respects_soft_cap_and_never_starves_exempt() {
        let dir = std::env::temp_dir().join(format!("aleph-mp-qdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Pre-create files before spawning children.
        for name in [
            "lighter_rest.qta",
            "lighter_create.qta",
            "lighter_cancel.qta",
            "lighter_modify.qta",
        ] {
            SharedQuotaBacking::open(dir.join(name), 256).unwrap();
        }
        let exe = std::env::current_exe().unwrap();
        let soft_cap = 30u32;
        let mut children = Vec::new();
        for w in 0..8u32 {
            children.push(
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "order_budget::tests::lighter_shared_quota_dir_stress_worker",
                        "--nocapture",
                    ])
                    .env("ALEPH_MP_QUOTA_DIR", &dir)
                    .env("ALEPH_MP_WORKER_IDX", w.to_string())
                    .env("ALEPH_MP_SOFT_CAP", soft_cap.to_string())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
        }

        let mut total_entries = 0u32;
        let mut total_cancels = 0u32;
        let mut total_exits = 0u32;
        for ch in children {
            let out = ch.wait_with_output().unwrap();
            assert!(out.status.success(), "worker failed: {out:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let line = stdout
                .lines()
                .find(|l| l.starts_with("WORKER_RESULT "))
                .expect("missing WORKER_RESULT line");
            let parts: Vec<u32> = line
                .split_whitespace()
                .skip(1)
                .map(|s| s.parse().unwrap())
                .collect();
            total_entries += parts[0];
            total_cancels += parts[1];
            total_exits += parts[2];
        }

        assert!(
            total_entries <= soft_cap && total_entries > 0,
            "total_entries={total_entries} must stay within (0, {soft_cap}] across 8 concurrent processes"
        );
        assert_eq!(total_cancels, 16, "all 16 cancels must succeed");
        assert_eq!(total_exits, 16, "all 16 reduce-only exits must succeed");

        let create_snap = SharedQuotaBacking::open(dir.join("lighter_create.qta"), 256)
            .unwrap()
            .snapshot(20_500, 60_000)
            .unwrap();
        assert_eq!(create_snap.window_weight, total_entries + total_exits);
        let cancel_snap = SharedQuotaBacking::open(dir.join("lighter_cancel.qta"), 256)
            .unwrap()
            .snapshot(20_500, 60_000)
            .unwrap();
        assert_eq!(cancel_snap.window_weight, total_cancels);
        let rest_snap = SharedQuotaBacking::open(dir.join("lighter_rest.qta"), 256)
            .unwrap()
            .snapshot(20_500, 60_000)
            .unwrap();
        assert_eq!(
            rest_snap.window_weight,
            total_entries + total_cancels + total_exits
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_portfolio_gross_ledger_worker() {
        let Ok(path) = std::env::var("ALEPH_MP_PORTFOLIO_LEDGER") else {
            return;
        };
        let slot_id = std::env::var("ALEPH_MP_SLOT_ID").unwrap();
        let add_usd: f64 = std::env::var("ALEPH_MP_ADD_USD").unwrap().parse().unwrap();
        let cap_usd: f64 = std::env::var("ALEPH_MP_CAP_USD").unwrap().parse().unwrap();
        let ledger = SharedPortfolioGrossLedger::open(path).unwrap();
        let dec = ledger
            .try_reserve_entry(&slot_id, 0.0, add_usd, cap_usd, 30_000)
            .unwrap();
        println!("PORTFOLIO_DECISION {}", u8::from(dec.is_allowed()));
    }

    #[test]
    fn multiprocess_shared_portfolio_gross_ledger_strictly_bounds_500_cap() {
        let dir = std::env::temp_dir().join(format!("aleph-mp-pcap-{}", uuid::Uuid::new_v4()));
        let ledger_path = dir.join("shared_portfolio_gross.json");
        let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();
        let exe = std::env::current_exe().unwrap();

        let spawn_batch = |range: std::ops::Range<u32>| -> u32 {
            let children: Vec<_> = range
                .map(|idx| {
                    std::process::Command::new(&exe)
                        .args([
                            "--exact",
                            "order_budget::tests::shared_portfolio_gross_ledger_worker",
                            "--nocapture",
                        ])
                        .env("ALEPH_MP_PORTFOLIO_LEDGER", &ledger_path)
                        .env("ALEPH_MP_SLOT_ID", format!("sym_{idx}"))
                        .env("ALEPH_MP_ADD_USD", "100.0")
                        .env("ALEPH_MP_CAP_USD", "500.0")
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .unwrap()
                })
                .collect();
            children
                .into_iter()
                .map(|ch| {
                    let out = ch.wait_with_output().unwrap();
                    assert!(out.status.success(), "portfolio worker failed: {out:?}");
                    String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .find(|l| l.starts_with("PORTFOLIO_DECISION "))
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .parse::<u32>()
                        .unwrap()
                })
                .sum()
        };

        let allowed = spawn_batch(0..12);
        assert_eq!(allowed, 5, "exact 5/12 processes allowed under $500 cap");
        assert!((ledger.total_reserved_gross_usd().unwrap() - 500.0).abs() < 1e-6);

        // Simulated crashed slot (`dead_pid_slot`) MUST stay reserved fail-closed until reconciled.
        assert!(
            ledger
                .try_reserve_entry("extra_sym", 0.0, 100.0, 500.0, 30_100)
                .unwrap()
                == PortfolioCapDecision::Blocked {
                    current_total_usd: 500.0,
                    requested_add_usd: 100.0,
                    cap_usd: 500.0,
                }
        );

        // Two slots close back to flat via sync_slot_gross -> exactly 2 more $100 entries fit.
        let raw_state: SharedPortfolioGrossState =
            serde_json::from_str(&std::fs::read_to_string(&ledger_path).unwrap()).unwrap();
        let occupied: Vec<String> = raw_state.slots.keys().take(2).cloned().collect();
        let mut cleared = 0u32;
        for sid in &occupied {
            ledger.sync_slot_gross(sid, 0.0, 0.0, 30_300).unwrap();
            cleared += 1;
        }
        assert_eq!(cleared, 2);

        let next_allowed = spawn_batch(20..24);
        assert_eq!(next_allowed, 2);
        assert!((ledger.total_reserved_gross_usd().unwrap() - 500.0).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
