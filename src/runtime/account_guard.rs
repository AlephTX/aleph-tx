//! Cross-process account-level margin headroom and ADL/liquidation coordination guard.
//!
//! Multiple runner processes sharing the same L1 exchange account synchronize via a
//! POSIX `flock`-protected, `0o600` atomic-rename JSON ledger (`SharedAccountCoordinator`).
//!
//! Safety invariants:
//! - Risk-reducing exits, emergency hedges, cancels, and DMS safety leases are ALWAYS
//!   exempt (`is_account_guard_exempt`) and return immediately without touching disk.
//! - Risk-increasing entries fail closed on active ADL halts, cross-runner margin cap
//!   breaches, margin utilization ceiling breaches, stale/missing equity snapshots,
//!   clock regressions, account mismatches, or corrupt/symlinked ledger files.
//! - Crashed runner slots retain their last reserved margin until the slot restarts,
//!   reconciles on-exchange state, and calls `sync_slot_margin`.

use aleph_exec::ExecutionIntentKind;
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static ACCOUNT_GUARD_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default TTL (ms) for shared account equity snapshots before utilization checks fail closed.
pub const DEFAULT_ACCOUNT_EQUITY_TTL_MS: u64 = 30_000;
/// Maximum accepted shared account state JSON file size (1 MiB).
const MAX_ACCOUNT_STATE_BYTES: u64 = 1_048_576;

#[cfg(unix)]
const fn safe_regular_open_flags() -> i32 {
    #[cfg(target_os = "macos")]
    {
        // O_NOFOLLOW (0x0100) | O_NONBLOCK (0x0004)
        0x0100 | 0x0004
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        // Linux asm-generic/fcntl.h: O_NOFOLLOW (0o400000 = 0x20000) | O_NONBLOCK (0o4000 = 0x0800)
        0o400_000 | 0o4_000
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        // Linux arch/arm64/include/uapi/asm/fcntl.h: O_NOFOLLOW (0o100000 = 0x8000) | O_NONBLOCK (0o4000 = 0x0800)
        0o100_000 | 0o4_000
    }
    #[cfg(not(any(
        target_os = "macos",
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        0
    }
}

/// Risk-reducing exits, emergency hedges, cancels, and DMS lease renewals are never blocked
/// by account-level margin caps or ADL halts so open exposure can never be trapped.
#[inline]
#[must_use]
pub const fn is_account_guard_exempt(intent: ExecutionIntentKind) -> bool {
    matches!(
        intent,
        ExecutionIntentKind::ReduceOnlyExit
            | ExecutionIntentKind::EmergencyHedge
            | ExecutionIntentKind::Cancel
            | ExecutionIntentKind::CancelAll
            | ExecutionIntentKind::ScheduleCancel
    )
}

/// Policy thresholds enforced across all processes sharing an account coordinator.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccountGuardConfig {
    /// Hard cross-runner sum cap on margin used (USD). `None` disables the absolute cap.
    pub max_account_margin_usd: Option<f64>,
    /// Hard ceiling on `(total_margin_used_usd / equity_usd) * 100.0`. `None` disables utilization cap.
    pub max_margin_utilization_pct: Option<f64>,
    /// Maximum age of the latest equity snapshot when `max_margin_utilization_pct` is enabled.
    pub equity_ttl_ms: u64,
}

impl Default for AccountGuardConfig {
    fn default() -> Self {
        Self {
            max_account_margin_usd: None,
            max_margin_utilization_pct: Some(80.0),
            equity_ttl_ms: DEFAULT_ACCOUNT_EQUITY_TTL_MS,
        }
    }
}

impl AccountGuardConfig {
    /// Validate configuration thresholds before opening a coordinator.
    pub fn validate(&self) -> Result<()> {
        if let Some(cap) = self.max_account_margin_usd {
            ensure!(
                cap.is_finite() && cap > 0.0,
                "account_guard.max_account_margin_usd must be finite and > 0"
            );
        }
        if let Some(pct) = self.max_margin_utilization_pct {
            ensure!(
                pct.is_finite() && pct > 0.0 && pct <= 100.0,
                "account_guard.max_margin_utilization_pct must be finite and in (0, 100]"
            );
            ensure!(
                self.equity_ttl_ms > 0,
                "account_guard.equity_ttl_ms must be > 0 when max_margin_utilization_pct is set"
            );
        }
        Ok(())
    }
}

/// Per-runner margin reservation slot stored in the shared account state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountMarginSlot {
    pub pid: u32,
    pub margin_used_usd: f64,
    pub updated_at_ms: u64,
}

/// Latest observed account equity across runners sharing the account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountEquitySnapshot {
    pub equity_usd: f64,
    pub reported_by_slot: String,
    pub updated_at_ms: u64,
}

/// Account-wide ADL or liquidation warning halt shared across all peer runners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountAdlHalt {
    pub source_slot: String,
    pub reason: String,
    pub triggered_at_ms: u64,
    pub cooldown_until_ms: u64,
    pub requires_explicit_clear: bool,
}

/// Persisted cross-process account state (`version == 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedAccountState {
    pub version: u32,
    pub account_id: String,
    pub slots: BTreeMap<String, AccountMarginSlot>,
    pub equity_snapshot: Option<AccountEquitySnapshot>,
    pub adl_halt: Option<AccountAdlHalt>,
}

/// Admission outcome for an intent evaluated by [`SharedAccountCoordinator`].
#[derive(Debug, Clone, PartialEq)]
pub enum AccountGuardDecision {
    /// Intent is strictly risk-reducing / defensive and bypassed the gate.
    AllowedExempt,
    /// Risk-increasing entry is within ADL, absolute margin, and utilization bounds.
    Allowed {
        projected_total_margin_usd: f64,
        utilization_pct: Option<f64>,
    },
    /// Blocked by an active cross-runner ADL or liquidation halt latch.
    BlockedAdlHalt {
        source_slot: String,
        reason: String,
        requires_explicit_clear: bool,
        cooldown_until_ms: u64,
    },
    /// Blocked because projected cross-runner margin exceeds `max_account_margin_usd`.
    BlockedMarginCap {
        projected_total_margin_usd: f64,
        cap_usd: f64,
    },
    /// Blocked because projected utilization exceeds `max_margin_utilization_pct`.
    BlockedMarginUtilization {
        projected_total_margin_usd: f64,
        equity_usd: f64,
        projected_utilization_pct: f64,
        max_utilization_pct: f64,
    },
    /// Blocked fail-closed because utilization gating is active and equity is absent or stale.
    BlockedStaleEquity { reason: String },
    /// Blocked fail-closed because another PID owns a non-zero reservation on `slot_id`
    /// that must be explicitly reconciled via `sync_slot_margin` before opening new risk.
    BlockedUnreconciledSlot {
        slot_id: String,
        owner_pid: u32,
        retained_margin_usd: f64,
    },
}

impl AccountGuardDecision {
    #[inline]
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::AllowedExempt | Self::Allowed { .. })
    }
}

struct AccountFileLock<'a> {
    _in_proc: parking_lot::MutexGuard<'a, ()>,
    file: &'a File,
}

impl<'a> AccountFileLock<'a> {
    fn acquire(in_proc_lock: &'a Mutex<()>, file: &'a File) -> Result<Self> {
        let _in_proc = in_proc_lock.lock();
        file.lock()
            .context("failed to acquire flock on shared account coordinator")?;
        Ok(Self { _in_proc, file })
    }
}

impl Drop for AccountFileLock<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// POSIX `flock`-backed cross-process account margin and ADL coordinator.
#[derive(Debug, Clone)]
pub struct SharedAccountCoordinator {
    path: PathBuf,
    account_id: String,
    config: AccountGuardConfig,
    lock_file: Arc<File>,
    in_proc_lock: Arc<Mutex<()>>,
}

impl SharedAccountCoordinator {
    fn lock_path_for(path: &Path) -> PathBuf {
        let mut os = path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    fn reject_non_regular_file(path: &Path) -> Result<()> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_file() => {
                bail!(
                    "refusing non-regular account coordinator path {}",
                    path.display()
                );
            }
            Ok(_) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("statting {}", path.display())),
        }
    }

    fn verify_open_regular_file(file: &File, path: &Path) -> Result<()> {
        ensure!(
            file.metadata()
                .with_context(|| format!("fstatting {}", path.display()))?
                .file_type()
                .is_file(),
            "account coordinator path is not a regular file: {}",
            path.display()
        );
        Ok(())
    }

    /// Open or initialize a shared account coordinator file bound to `account_id`.
    pub fn open(
        path: impl AsRef<Path>,
        account_id: impl Into<String>,
        config: AccountGuardConfig,
    ) -> Result<Self> {
        config.validate()?;
        let account_id = account_id.into();
        ensure!(
            !account_id.trim().is_empty(),
            "account_guard.account_id must be non-empty"
        );
        let path_ref = path.as_ref();
        ensure!(
            !path_ref.as_os_str().is_empty(),
            "account_guard state path must be non-empty"
        );
        if let Some(parent) = path_ref.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating account guard dir {}", parent.display()))?;
        }
        Self::reject_non_regular_file(path_ref)?;
        let lock_path = Self::lock_path_for(path_ref);
        Self::reject_non_regular_file(&lock_path)?;

        let mut lock_opts = OpenOptions::new();
        lock_opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            lock_opts.mode(0o600);
            lock_opts.custom_flags(safe_regular_open_flags());
        }
        let lock_file = lock_opts
            .open(&lock_path)
            .with_context(|| format!("opening account guard lock {}", lock_path.display()))?;
        Self::verify_open_regular_file(&lock_file, &lock_path)?;

        let in_proc_lock = Arc::new(Mutex::new(()));
        {
            let _guard = AccountFileLock::acquire(&in_proc_lock, &lock_file)?;
            Self::cleanup_orphan_tmp_locked(path_ref);
            Self::reject_non_regular_file(path_ref)?;
            match std::fs::symlink_metadata(path_ref) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let initial = SharedAccountState {
                        version: 1,
                        account_id: account_id.clone(),
                        slots: BTreeMap::new(),
                        equity_snapshot: None,
                        adl_halt: None,
                    };
                    Self::write_state_locked(path_ref, &initial)?;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("statting account guard {}", path_ref.display()));
                }
                Ok(_) => {
                    let _ = Self::read_state_locked(path_ref, &account_id)?;
                }
            }
        }
        Ok(Self {
            path: path_ref.to_path_buf(),
            account_id,
            config,
            lock_file: Arc::new(lock_file),
            in_proc_lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn config(&self) -> AccountGuardConfig {
        self.config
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

    fn validate_state(state: &SharedAccountState, expected_account_id: &str) -> Result<()> {
        ensure!(
            state.version == 1,
            "unsupported shared account state version {}",
            state.version
        );
        ensure!(
            state.account_id == expected_account_id,
            "shared account state bound to '{}' does not match expected '{}'",
            state.account_id,
            expected_account_id
        );
        for (slot_id, slot) in &state.slots {
            ensure!(
                !slot_id.trim().is_empty(),
                "corrupt empty slot_id in shared account state"
            );
            ensure!(
                slot.margin_used_usd.is_finite() && slot.margin_used_usd >= 0.0,
                "corrupt margin_used_usd for slot '{slot_id}'"
            );
        }
        if let Some(eq) = &state.equity_snapshot {
            ensure!(
                eq.equity_usd.is_finite() && eq.equity_usd > 0.0,
                "corrupt equity_usd in shared account state"
            );
            ensure!(
                !eq.reported_by_slot.trim().is_empty(),
                "corrupt empty reported_by_slot in equity snapshot"
            );
        }
        if let Some(halt) = &state.adl_halt {
            ensure!(
                !halt.source_slot.trim().is_empty() && !halt.reason.trim().is_empty(),
                "corrupt empty metadata in ADL halt record"
            );
            ensure!(
                halt.cooldown_until_ms >= halt.triggered_at_ms,
                "corrupt ADL halt cooldown_until_ms < triggered_at_ms"
            );
        }
        Ok(())
    }

    fn read_state_locked(path: &Path, expected_account_id: &str) -> Result<SharedAccountState> {
        Self::reject_non_regular_file(path)?;
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        opts.custom_flags(safe_regular_open_flags());
        let file = opts
            .open(path)
            .with_context(|| format!("reading shared account state {}", path.display()))?;
        Self::verify_open_regular_file(&file, path)?;
        let mut raw_bytes = Vec::new();
        file.take(MAX_ACCOUNT_STATE_BYTES + 1)
            .read_to_end(&mut raw_bytes)?;
        ensure!(
            (raw_bytes.len() as u64) <= MAX_ACCOUNT_STATE_BYTES,
            "shared account state exceeds {} byte safety cap: {}",
            MAX_ACCOUNT_STATE_BYTES,
            path.display()
        );
        let raw =
            String::from_utf8(raw_bytes).context("shared account state is not valid UTF-8")?;
        ensure!(
            !raw.trim().is_empty(),
            "corrupted empty shared account state {}",
            path.display()
        );
        let state: SharedAccountState =
            serde_json::from_str(&raw).context("parsing shared account state JSON")?;
        Self::validate_state(&state, expected_account_id)?;
        Ok(state)
    }

    fn write_state_locked(path: &Path, state: &SharedAccountState) -> Result<()> {
        let encoded = serde_json::to_vec_pretty(state)?;
        let seq = ACCOUNT_GUARD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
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
                .with_context(|| format!("renaming temp account state to {}", path.display()));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    fn evaluate_entry(
        &self,
        state: &SharedAccountState,
        slot_id: &str,
        current_margin_usd: f64,
        add_margin_usd: f64,
        now_ms: u64,
    ) -> Result<AccountGuardDecision> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        ensure!(
            current_margin_usd.is_finite()
                && current_margin_usd >= 0.0
                && add_margin_usd.is_finite()
                && add_margin_usd >= 0.0,
            "account margin inputs must be finite and >= 0"
        );

        if let Some(halt) = &state.adl_halt {
            let active = halt.requires_explicit_clear
                || now_ms < halt.triggered_at_ms
                || now_ms < halt.cooldown_until_ms;
            if active {
                return Ok(AccountGuardDecision::BlockedAdlHalt {
                    source_slot: halt.source_slot.clone(),
                    reason: halt.reason.clone(),
                    requires_explicit_clear: halt.requires_explicit_clear,
                    cooldown_until_ms: halt.cooldown_until_ms,
                });
            }
        }

        if let Some(existing) = state.slots.get(slot_id)
            && existing.pid != std::process::id()
            && existing.margin_used_usd > 0.0
        {
            return Ok(AccountGuardDecision::BlockedUnreconciledSlot {
                slot_id: slot_id.to_owned(),
                owner_pid: existing.pid,
                retained_margin_usd: existing.margin_used_usd,
            });
        }

        let other_margin_usd: f64 = state
            .slots
            .iter()
            .filter(|(k, _)| k.as_str() != slot_id)
            .map(|(_, s)| s.margin_used_usd)
            .sum();
        let projected_total_margin_usd = other_margin_usd + current_margin_usd + add_margin_usd;
        ensure!(
            projected_total_margin_usd.is_finite() && projected_total_margin_usd >= 0.0,
            "projected total account margin overflowed or became non-finite"
        );

        if let Some(cap_usd) = self.config.max_account_margin_usd
            && projected_total_margin_usd > cap_usd + 1e-9
        {
            return Ok(AccountGuardDecision::BlockedMarginCap {
                projected_total_margin_usd,
                cap_usd,
            });
        }

        let utilization_pct = if let Some(max_pct) = self.config.max_margin_utilization_pct {
            let Some(eq) = &state.equity_snapshot else {
                return Ok(AccountGuardDecision::BlockedStaleEquity {
                    reason: "no account equity snapshot recorded".to_owned(),
                });
            };
            let Some(age_ms) = now_ms.checked_sub(eq.updated_at_ms) else {
                return Ok(AccountGuardDecision::BlockedStaleEquity {
                    reason: format!(
                        "clock regressed (now_ms={now_ms} < equity_updated_at_ms={})",
                        eq.updated_at_ms
                    ),
                });
            };
            if age_ms > self.config.equity_ttl_ms {
                return Ok(AccountGuardDecision::BlockedStaleEquity {
                    reason: format!(
                        "equity snapshot stale (age_ms={age_ms} > ttl_ms={})",
                        self.config.equity_ttl_ms
                    ),
                });
            }
            let pct = (projected_total_margin_usd / eq.equity_usd) * 100.0;
            if !pct.is_finite() || pct > max_pct + 1e-9 {
                return Ok(AccountGuardDecision::BlockedMarginUtilization {
                    projected_total_margin_usd,
                    equity_usd: eq.equity_usd,
                    projected_utilization_pct: pct,
                    max_utilization_pct: max_pct,
                });
            }
            Some(pct)
        } else {
            state
                .equity_snapshot
                .as_ref()
                .map(|eq| (projected_total_margin_usd / eq.equity_usd) * 100.0)
                .filter(|v| v.is_finite())
        };

        Ok(AccountGuardDecision::Allowed {
            projected_total_margin_usd,
            utilization_pct,
        })
    }

    /// Evaluate whether `intent` is permitted without modifying persisted slot reservations.
    ///
    /// Exempt defensive intents return `AllowedExempt` immediately without touching disk.
    pub fn check_intent(
        &self,
        slot_id: &str,
        intent: ExecutionIntentKind,
        current_margin_usd: f64,
        add_margin_usd: f64,
        now_ms: u64,
    ) -> Result<AccountGuardDecision> {
        if is_account_guard_exempt(intent) {
            return Ok(AccountGuardDecision::AllowedExempt);
        }
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let state = Self::read_state_locked(&self.path, &self.account_id)?;
        self.evaluate_entry(&state, slot_id, current_margin_usd, add_margin_usd, now_ms)
    }

    /// Atomically verify ADL/margin bounds and persist the slot's reserved margin under `flock`.
    pub fn try_reserve_margin_entry(
        &self,
        slot_id: &str,
        current_margin_usd: f64,
        add_margin_usd: f64,
        now_ms: u64,
    ) -> Result<AccountGuardDecision> {
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path, &self.account_id)?;
        let decision =
            self.evaluate_entry(&state, slot_id, current_margin_usd, add_margin_usd, now_ms)?;
        if decision.is_allowed() {
            state.slots.insert(
                slot_id.to_owned(),
                AccountMarginSlot {
                    pid: std::process::id(),
                    margin_used_usd: current_margin_usd + add_margin_usd,
                    updated_at_ms: now_ms,
                },
            );
            Self::write_state_locked(&self.path, &state)?;
        }
        Ok(decision)
    }

    /// Reconcile `slot_id`'s observed margin usage after fills, exits, or startup recovery.
    pub fn sync_slot_margin(
        &self,
        slot_id: &str,
        observed_margin_usd: f64,
        now_ms: u64,
    ) -> Result<f64> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        ensure!(
            observed_margin_usd.is_finite() && observed_margin_usd >= 0.0,
            "observed_margin_usd must be finite and >= 0"
        );
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path, &self.account_id)?;
        state.slots.insert(
            slot_id.to_owned(),
            AccountMarginSlot {
                pid: std::process::id(),
                margin_used_usd: observed_margin_usd,
                updated_at_ms: now_ms,
            },
        );
        Self::write_state_locked(&self.path, &state)?;
        Ok(state.slots.values().map(|s| s.margin_used_usd).sum())
    }

    /// Publish a fresh account equity reading (monotonic in `now_ms`; stale updates are ignored).
    pub fn update_account_equity(
        &self,
        slot_id: &str,
        equity_usd: f64,
        now_ms: u64,
    ) -> Result<bool> {
        ensure!(!slot_id.trim().is_empty(), "slot_id must be non-empty");
        ensure!(
            equity_usd.is_finite() && equity_usd > 0.0,
            "equity_usd must be finite and > 0"
        );
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path, &self.account_id)?;
        if state
            .equity_snapshot
            .as_ref()
            .is_some_and(|prev| now_ms < prev.updated_at_ms)
        {
            return Ok(false);
        }
        state.equity_snapshot = Some(AccountEquitySnapshot {
            equity_usd,
            reported_by_slot: slot_id.to_owned(),
            updated_at_ms: now_ms,
        });
        Self::write_state_locked(&self.path, &state)?;
        Ok(true)
    }

    /// Broadcast an account-wide ADL or liquidation halt across all peer runners.
    ///
    /// Monotonic latch safety: if an explicit-clear halt is already active, a subsequent
    /// cooldown-only call cannot downgrade `requires_explicit_clear` or shorten `cooldown_until_ms`.
    pub fn trigger_adl_halt(
        &self,
        source_slot: &str,
        reason: &str,
        cooldown_ms: u64,
        requires_explicit_clear: bool,
        now_ms: u64,
    ) -> Result<AccountAdlHalt> {
        ensure!(
            !source_slot.trim().is_empty(),
            "source_slot must be non-empty"
        );
        ensure!(
            !reason.trim().is_empty(),
            "ADL halt reason must be non-empty"
        );
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path, &self.account_id)?;
        let candidate_until = now_ms.saturating_add(cooldown_ms);
        let merged = match &state.adl_halt {
            Some(existing)
                if existing.requires_explicit_clear || now_ms < existing.cooldown_until_ms =>
            {
                AccountAdlHalt {
                    source_slot: source_slot.to_owned(),
                    reason: reason.to_owned(),
                    triggered_at_ms: existing.triggered_at_ms.min(now_ms),
                    cooldown_until_ms: existing.cooldown_until_ms.max(candidate_until),
                    requires_explicit_clear: existing.requires_explicit_clear
                        || requires_explicit_clear,
                }
            }
            _ => AccountAdlHalt {
                source_slot: source_slot.to_owned(),
                reason: reason.to_owned(),
                triggered_at_ms: now_ms,
                cooldown_until_ms: candidate_until,
                requires_explicit_clear,
            },
        };
        state.adl_halt = Some(merged.clone());
        Self::write_state_locked(&self.path, &state)?;
        Ok(merged)
    }

    /// Explicitly clear an active account-wide ADL halt after operator/reconciliation recovery.
    pub fn clear_adl_halt(&self, cleared_by_slot: &str) -> Result<bool> {
        ensure!(
            !cleared_by_slot.trim().is_empty(),
            "cleared_by_slot must be non-empty"
        );
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        let mut state = Self::read_state_locked(&self.path, &self.account_id)?;
        let was_active = state.adl_halt.take().is_some();
        if was_active {
            Self::write_state_locked(&self.path, &state)?;
        }
        Ok(was_active)
    }

    /// Read a consistent snapshot of the shared account state under `flock`.
    pub fn snapshot(&self) -> Result<SharedAccountState> {
        let _guard = AccountFileLock::acquire(&self.in_proc_lock, &self.lock_file)?;
        Self::read_state_locked(&self.path, &self.account_id)
    }
}

#[cfg(test)]
#[path = "account_guard_tests.rs"]
mod tests;
