//! Crash/restart-durable persistence for per-pair `incomplete_cash_cycles` and active
//! UTC-day `intra_window_unpriced_reserve_usd` risk latches.
//!
//! Mirrors [`crate::daily_loss::DailyLossGuard`] durability semantics:
//! - Atomic write via [`crate::checkpoint::write_private_checkpoint`] (`0600` tmp + fsync + rename).
//! - Rejects symlinks, non-regular files, corrupt JSON, negative/non-finite fields, inconsistent
//!   overflow/reserve bounds, and backward UTC days fail-closed on startup (`open`).
//! - Rolls cleanly on UTC midnight rollover (`today > stored.utc_day`), persisting the new UTC day.
//! - Losslessly round-trips `f64::INFINITY` reserves via explicit overflow flags so serialized JSON
//!   always stays valid RFC 8259.
//! - On mid-session persistence failure (disk full, permission error, symlink tampering, or backward
//!   UTC day), latches `persist_failed = true` fail-closed for new entries without panicking or
//!   blocking exits / Priority-0 single-leg reductions.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct CashGuardSnapshot {
    pub(super) incomplete_cash_cycles: u64,
    pub(super) unpriced_loss_reserve_usd: f64,
    pub(super) intra_window_unpriced_reserve_usd: f64,
    pub(super) last_unpriced_reserve_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct CashGuardDiskState {
    /// Days since CE in UTC (`chrono::NaiveDate::num_days_from_ce`).
    utc_day: i32,
    incomplete_cash_cycles: u64,
    /// Finite cumulative unpriced reserve on `utc_day`; `0.0` when `cumulative_reserve_overflowed`.
    unpriced_loss_reserve_usd: f64,
    /// Finite active intra-window reserve awaiting reconcile; `0.0` when `intra_window_reserve_overflowed`.
    intra_window_unpriced_reserve_usd: f64,
    #[serde(default)]
    last_unpriced_reserve_ms: u64,
    #[serde(default)]
    cumulative_reserve_overflowed: bool,
    #[serde(default)]
    intra_window_reserve_overflowed: bool,
    #[serde(default)]
    carried_over_reserve_only: bool,
}

impl CashGuardDiskState {
    fn empty(utc_day: i32) -> Self {
        Self {
            utc_day,
            incomplete_cash_cycles: 0,
            unpriced_loss_reserve_usd: 0.0,
            intra_window_unpriced_reserve_usd: 0.0,
            last_unpriced_reserve_ms: 0,
            cumulative_reserve_overflowed: false,
            intra_window_reserve_overflowed: false,
            carried_over_reserve_only: false,
        }
    }

    fn has_pending_intra(&self) -> bool {
        self.intra_window_reserve_overflowed || self.intra_window_unpriced_reserve_usd > 0.0
    }

    /// Deterministic UTC-day rollover shared identically by startup (`CashGuardStore::open`)
    /// and live 24/7 execution (`roll_cash_guard_if_new_day`):
    /// - Resets daily `incomplete_cash_cycles` to `0`.
    /// - Carries over any still-unreconciled `intra_window_unpriced_reserve_usd` (and its
    ///   `last_unpriced_reserve_ms`) until an authoritative `observed_at_ms >= last_unpriced_reserve_ms`
    ///   account snapshot reconciles it, preserving `intra <= cum` and marking
    ///   `carried_over_reserve_only = true` so clearing it before any new Day `D+1` fill leaves a
    ///   clean Day `D+1` checkpoint.
    fn roll_to_day(self, today: i32) -> Self {
        if !self.has_pending_intra() {
            return Self::empty(today);
        }
        Self {
            utc_day: today,
            incomplete_cash_cycles: 0,
            unpriced_loss_reserve_usd: self.intra_window_unpriced_reserve_usd,
            intra_window_unpriced_reserve_usd: self.intra_window_unpriced_reserve_usd,
            last_unpriced_reserve_ms: self.last_unpriced_reserve_ms,
            cumulative_reserve_overflowed: self.intra_window_reserve_overflowed,
            intra_window_reserve_overflowed: self.intra_window_reserve_overflowed,
            carried_over_reserve_only: true,
        }
    }

    fn from_snapshot(
        utc_day: i32,
        snap: CashGuardSnapshot,
        carried_over_reserve_only: bool,
    ) -> Self {
        let intra_ovf = !snap.intra_window_unpriced_reserve_usd.is_finite()
            || snap.intra_window_unpriced_reserve_usd < 0.0;
        let cum_ovf = intra_ovf
            || !snap.unpriced_loss_reserve_usd.is_finite()
            || snap.unpriced_loss_reserve_usd < 0.0;
        let intra_usd = if intra_ovf {
            0.0
        } else {
            snap.intra_window_unpriced_reserve_usd
        };
        let has_intra = intra_ovf || intra_usd > 0.0;
        Self {
            utc_day,
            incomplete_cash_cycles: snap.incomplete_cash_cycles,
            unpriced_loss_reserve_usd: if cum_ovf {
                0.0
            } else {
                snap.unpriced_loss_reserve_usd
            },
            intra_window_unpriced_reserve_usd: intra_usd,
            last_unpriced_reserve_ms: snap.last_unpriced_reserve_ms,
            cumulative_reserve_overflowed: cum_ovf,
            intra_window_reserve_overflowed: intra_ovf,
            carried_over_reserve_only: carried_over_reserve_only
                && has_intra
                && snap.incomplete_cash_cycles == 0,
        }
    }

    fn to_snapshot(self) -> CashGuardSnapshot {
        CashGuardSnapshot {
            incomplete_cash_cycles: self.incomplete_cash_cycles,
            unpriced_loss_reserve_usd: if self.cumulative_reserve_overflowed {
                f64::INFINITY
            } else {
                self.unpriced_loss_reserve_usd
            },
            intra_window_unpriced_reserve_usd: if self.intra_window_reserve_overflowed {
                f64::INFINITY
            } else {
                self.intra_window_unpriced_reserve_usd
            },
            last_unpriced_reserve_ms: self.last_unpriced_reserve_ms,
        }
    }

    fn validate(&self, path: &Path) -> Result<()> {
        ensure!(
            self.unpriced_loss_reserve_usd.is_finite() && self.unpriced_loss_reserve_usd >= 0.0,
            "invalid unpriced_loss_reserve_usd in {}",
            path.display()
        );
        ensure!(
            self.intra_window_unpriced_reserve_usd.is_finite()
                && self.intra_window_unpriced_reserve_usd >= 0.0,
            "invalid intra_window_unpriced_reserve_usd in {}",
            path.display()
        );
        if self.cumulative_reserve_overflowed {
            ensure!(
                self.unpriced_loss_reserve_usd == 0.0,
                "overflowed cumulative reserve must store 0.0 payload in {}",
                path.display()
            );
        } else {
            ensure!(
                !self.intra_window_reserve_overflowed,
                "intra_window_reserve_overflowed without cumulative_reserve_overflowed in {}",
                path.display()
            );
            ensure!(
                self.intra_window_unpriced_reserve_usd <= self.unpriced_loss_reserve_usd + 1e-9,
                "intra_window_unpriced_reserve_usd exceeds cumulative reserve in {}",
                path.display()
            );
        }
        if self.intra_window_reserve_overflowed {
            ensure!(
                self.intra_window_unpriced_reserve_usd == 0.0,
                "overflowed intra_window reserve must store 0.0 payload in {}",
                path.display()
            );
        }
        if self.carried_over_reserve_only {
            ensure!(
                self.incomplete_cash_cycles == 0 && self.has_pending_intra(),
                "inconsistent carried_over_reserve_only in {}",
                path.display()
            );
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(in crate::strategy::pair_basis) struct CashGuardStore {
    path: PathBuf,
    state: CashGuardDiskState,
    file_exists: bool,
    persist_failed: bool,
}

impl CashGuardStore {
    /// Load today's cash-guard risk state from `path`, rolling cleanly on a new UTC day (while
    /// carrying over any unreconciled intra-window reserve until fresh startup/reconcile accounts
    /// prove `observed_at_ms >= last_unpriced_reserve_ms`) and failing closed on symlinks,
    /// non-regular files, corrupt JSON, invalid bounds, or backward UTC day transitions.
    pub(super) fn open(path: PathBuf, today: i32) -> Result<(Self, CashGuardSnapshot)> {
        let stored = load(&path)?;
        let (state, file_exists) = match stored {
            Some(prev) => {
                ensure!(
                    today >= prev.utc_day,
                    "UTC day moved backward ({today} < {}); refusing to reset cash guard state {}",
                    prev.utc_day,
                    path.display()
                );
                if today > prev.utc_day {
                    let rolled = prev.roll_to_day(today);
                    write_disk(&path, &rolled)?;
                    (rolled, true)
                } else {
                    (prev, true)
                }
            }
            None => (CashGuardDiskState::empty(today), false),
        };
        let snap = state.to_snapshot();
        Ok((
            Self {
                path,
                state,
                file_exists,
                persist_failed: false,
            },
            snap,
        ))
    }

    pub(super) fn utc_day(&self) -> i32 {
        self.state.utc_day
    }

    pub(super) fn carried_over_reserve_only(&self) -> bool {
        self.state.carried_over_reserve_only
    }

    pub(super) fn clear_carried_over_flag(&mut self) {
        self.state.carried_over_reserve_only = false;
    }

    /// True if a mid-session write error occurred or the clock moved backward past `state.utc_day`.
    pub(super) fn is_blocked_at(&self, today: i32) -> bool {
        self.persist_failed || today < self.state.utc_day
    }

    /// Roll an active 24/7 store forward when `today > state.utc_day`, returning `Some(snapshot)`
    /// with the rolled in-memory metrics (resetting `incomplete_cash_cycles` to `0` while carrying
    /// over any still-unreconciled `intra_window_unpriced_reserve_usd`). Persists atomically if a
    /// checkpoint file already exists or the rolled state carries a pending reserve.
    pub(super) fn roll_live_if_new_day(
        &mut self,
        today: i32,
        live_snap: CashGuardSnapshot,
    ) -> Result<Option<CashGuardSnapshot>> {
        if today <= self.state.utc_day {
            return Ok(None);
        }
        let current = CashGuardDiskState::from_snapshot(
            self.state.utc_day,
            live_snap,
            self.state.carried_over_reserve_only,
        );
        let rolled = current.roll_to_day(today);
        if self.file_exists || rolled.has_pending_intra() {
            if let Err(err) = write_disk(&self.path, &rolled) {
                self.persist_failed = true;
                self.state.utc_day = today;
                return Err(err);
            }
            self.file_exists = true;
        }
        self.state = rolled;
        Ok(Some(rolled.to_snapshot()))
    }

    /// Atomically persist the current cash-guard snapshot. On any backward UTC day or storage
    /// error, latches `persist_failed = true` fail-closed without panicking.
    pub(super) fn save(&mut self, today: i32, snap: CashGuardSnapshot) -> Result<()> {
        if today < self.state.utc_day {
            self.persist_failed = true;
            bail!(
                "UTC day moved backward ({today} < {}); refusing to overwrite cash guard {}",
                self.state.utc_day,
                self.path.display()
            );
        }
        let next =
            CashGuardDiskState::from_snapshot(today, snap, self.state.carried_over_reserve_only);
        if next == self.state && !self.persist_failed {
            return Ok(());
        }
        if let Err(err) = write_disk(&self.path, &next) {
            self.persist_failed = true;
            self.state.utc_day = self.state.utc_day.max(today);
            return Err(err);
        }
        self.file_exists = true;
        self.state = next;
        Ok(())
    }
}

fn check_regular_if_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink(),
                "refusing symlinked cash guard state {}",
                path.display()
            );
            ensure!(
                meta.is_file(),
                "cash guard state is not a regular file {}",
                path.display()
            );
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("stat cash guard {}", path.display())),
    }
}

fn load(path: &Path) -> Result<Option<CashGuardDiskState>> {
    if !check_regular_if_exists(path)? {
        return Ok(None);
    }
    let bytes = fs::read(path).with_context(|| format!("read cash guard {}", path.display()))?;
    let state: CashGuardDiskState = serde_json::from_slice(&bytes)
        .with_context(|| format!("corrupt cash guard state {}", path.display()))?;
    state.validate(path)?;
    Ok(Some(state))
}

fn write_disk(path: &Path, state: &CashGuardDiskState) -> Result<()> {
    let _ = check_regular_if_exists(path)?;
    let bytes = serde_json::to_vec(state).context("serialize cash guard state")?;
    crate::checkpoint::write_private_checkpoint(path, &bytes)
        .with_context(|| format!("write cash guard {}", path.display()))
}

impl<P: crate::runtime::venue_port::VenuePort, H: crate::runtime::venue_port::VenuePort>
    crate::strategy::pair_basis::PairBasisCoordinator<P, H>
{
    /// Read-only startup check validating an existing cash-guard file (rejecting symlinks,
    /// non-regular files, corrupt JSON, invalid bounds, and backward UTC days) BEFORE opening
    /// journals or allocating session epochs.
    pub(crate) fn check_cash_guard_startup(path: &Path, today_utc_day: i32) -> Result<()> {
        if let Some(prev) = load(path)? {
            ensure!(
                today_utc_day >= prev.utc_day,
                "UTC day moved backward ({today_utc_day} < {}); refusing to reset cash guard state {}",
                prev.utc_day,
                path.display()
            );
        }
        Ok(())
    }

    /// Attach crash/restart-durable persistence for `incomplete_cash_cycles` and active
    /// `intra_window_unpriced_reserve_usd` latches. Must be called at startup before dispatch.
    pub(crate) fn attach_cash_guard_path(
        &mut self,
        path: PathBuf,
        today_utc_day: i32,
    ) -> Result<()> {
        ensure!(
            self.seq_counter == 0,
            "cannot attach cash guard after pair has already dispatched"
        );
        let (store, snap) = CashGuardStore::open(path, today_utc_day)?;
        self.metrics.incomplete_cash_cycles = snap.incomplete_cash_cycles;
        self.metrics.unpriced_loss_reserve_usd = snap.unpriced_loss_reserve_usd;
        self.metrics.intra_window_unpriced_reserve_usd = snap.intra_window_unpriced_reserve_usd;
        self.metrics.last_unpriced_reserve_ms = snap.last_unpriced_reserve_ms;
        self.book_scalar_unpriced_reserve_both_legs(
            snap.intra_window_unpriced_reserve_usd,
            snap.last_unpriced_reserve_ms,
        );
        self.cash_guard = Some(store);
        Ok(())
    }

    /// Clear a persisted `intra_window_unpriced_reserve_usd` on single-pair startup ONLY when
    /// both authoritative startup accounts have valid non-negative equities (positive combined)
    /// and were observed at or after `last_unpriced_reserve_ms`.
    pub(crate) fn maybe_clear_startup_unpriced_reserve(
        &mut self,
        p_acct: &crate::runtime::venue_port::VenueAccountState,
        h_acct: &crate::runtime::venue_port::VenueAccountState,
        now_ms: u64,
    ) {
        if self.metrics.intra_window_unpriced_reserve_usd == 0.0 {
            return;
        }
        let total_eq = p_acct.equity_usd + h_acct.equity_usd;
        let need_ms = self.metrics.last_unpriced_reserve_ms;
        if p_acct.is_authoritative
            && h_acct.is_authoritative
            && p_acct.equity_usd.is_finite()
            && h_acct.equity_usd.is_finite()
            && p_acct.equity_usd >= 0.0
            && h_acct.equity_usd >= 0.0
            && total_eq.is_finite()
            && total_eq > 0.0
            && p_acct.observed_at_ms > 0
            && p_acct.observed_at_ms >= need_ms
            && h_acct.observed_at_ms > 0
            && h_acct.observed_at_ms >= need_ms
        {
            self.clear_intra_window_unpriced_reserve(
                now_ms.max(p_acct.observed_at_ms).max(h_acct.observed_at_ms),
            );
        }
    }

    pub(super) fn roll_cash_guard_if_new_day(&mut self, now_ms: u64) {
        let Some(store) = self.cash_guard.as_mut() else {
            return;
        };
        let today = crate::daily_loss::utc_day_from_ms(now_ms);
        let live_snap = CashGuardSnapshot {
            incomplete_cash_cycles: self.metrics.incomplete_cash_cycles,
            unpriced_loss_reserve_usd: self.metrics.unpriced_loss_reserve_usd,
            intra_window_unpriced_reserve_usd: self.metrics.intra_window_unpriced_reserve_usd,
            last_unpriced_reserve_ms: self.metrics.last_unpriced_reserve_ms,
        };
        match store.roll_live_if_new_day(today, live_snap) {
            Ok(Some(rolled)) => {
                self.metrics.incomplete_cash_cycles = rolled.incomplete_cash_cycles;
                self.metrics.unpriced_loss_reserve_usd = rolled.unpriced_loss_reserve_usd;
                self.metrics.intra_window_unpriced_reserve_usd =
                    rolled.intra_window_unpriced_reserve_usd;
                self.metrics.last_unpriced_reserve_ms = rolled.last_unpriced_reserve_ms;
                if rolled.intra_window_unpriced_reserve_usd == 0.0 {
                    self.metrics.intra_window_unpriced_reserve_by_leg_usd = [0.0, 0.0];
                    self.metrics.last_unpriced_reserve_ms_by_leg = [0, 0];
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::error!(
                    pair_id = %self.cfg.pair_id,
                    error = %err,
                    "pair_basis_cash_guard_rollover_failed: latching entries fail-closed"
                );
            }
        }
    }

    pub(super) fn note_new_day_unpriced_booking(&mut self, done_ms: u64) {
        self.roll_cash_guard_if_new_day(done_ms);
        if let Some(store) = self.cash_guard.as_mut() {
            store.clear_carried_over_flag();
        }
    }

    pub(super) fn persist_cash_guard(&mut self, today_utc_day: i32) {
        let Some(store) = self.cash_guard.as_mut() else {
            return;
        };
        let snap = CashGuardSnapshot {
            incomplete_cash_cycles: self.metrics.incomplete_cash_cycles,
            unpriced_loss_reserve_usd: self.metrics.unpriced_loss_reserve_usd,
            intra_window_unpriced_reserve_usd: self.metrics.intra_window_unpriced_reserve_usd,
            last_unpriced_reserve_ms: self.metrics.last_unpriced_reserve_ms,
        };
        if let Err(err) = store.save(today_utc_day, snap) {
            tracing::error!(
                pair_id = %self.cfg.pair_id,
                error = %err,
                "pair_basis_cash_guard_persist_failed: latching entries fail-closed"
            );
        }
    }

    pub(crate) fn clear_intra_window_unpriced_reserve(&mut self, now_ms: u64) {
        self.roll_cash_guard_if_new_day(now_ms);
        if self.metrics.intra_window_unpriced_reserve_usd == 0.0 {
            return;
        }
        self.metrics.intra_window_unpriced_reserve_usd = 0.0;
        self.metrics.intra_window_unpriced_reserve_by_leg_usd = [0.0, 0.0];
        self.metrics.last_unpriced_reserve_ms_by_leg = [0, 0];
        let clear_carried = self
            .cash_guard
            .as_ref()
            .is_some_and(CashGuardStore::carried_over_reserve_only)
            && self.metrics.incomplete_cash_cycles == 0;
        if clear_carried {
            self.metrics.unpriced_loss_reserve_usd = 0.0;
            self.metrics.last_unpriced_reserve_ms = 0;
            if let Some(store) = self.cash_guard.as_mut() {
                store.clear_carried_over_flag();
            }
        }
        self.persist_cash_guard(crate::daily_loss::utc_day_from_ms(now_ms));
    }
}

#[cfg(test)]
#[path = "pair_basis_m14_rollover_tests.rs"]
mod rollover_tests;
