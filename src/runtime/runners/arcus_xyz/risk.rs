use super::{append_path_suffix, effective_halt_state_path, load_config};
use crate::daily_loss::DailyLossGuard;
use crate::runtime::app_harness::ProcessLockGuard;
use crate::strategy::arcus_xyz_basis::{
    ArcusLegPnlTracker, ArcusXyzBasisConfig, ArcusXyzBasisEngine,
};
use crate::strategy::slow_band::MtmEquityStopLoss;
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
#[cfg(not(target_os = "linux"))]
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) fn account_scopes(network: &str, arc: &str, index: u8, hl: &str) -> [String; 2] {
    use crate::runtime::pair_basis_locks::{arcus_scope, hl_scope};
    [arcus_scope(network, arc, index), hl_scope(network, hl)]
}

fn account_state_root() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    let root = PathBuf::from("/var/lib/aleph-tx-arcus-xyz");
    #[cfg(not(target_os = "linux"))]
    let root = PathBuf::from(env::var_os("HOME").context("missing home directory")?)
        .join(".local/state/aleph-tx-arcus-xyz");
    Ok(root)
}

pub(crate) fn account_locks(scopes: &[String]) -> Result<Vec<ProcessLockGuard>> {
    // Also take the old route lock until all old binaries have drained.
    let mut locks = crate::runtime::pair_basis_locks::lock_scopes(scopes.iter().cloned())?;
    let root = account_state_root()?;
    locks.extend(
        scopes
            .iter()
            .map(|scope| ProcessLockGuard::acquire(root.join("locks").join(scope)))
            .collect::<Result<Vec<_>>>()?,
    );
    Ok(locks)
}

/// Retain the location of the private risk evidence across sessions. The
/// process locks serialize first use, including a CLI racing the service.
pub(crate) struct StateBinding {
    marker: PathBuf,
    locations: String,
}

impl StateBinding {
    pub(crate) fn check(cfg: &ArcusXyzBasisConfig, scopes: &[String; 2]) -> Result<Option<Self>> {
        Self::check_at(&account_state_root()?, cfg, scopes)
    }

    pub(crate) fn check_at(
        root: &Path,
        cfg: &ArcusXyzBasisConfig,
        scopes: &[String; 2],
    ) -> Result<Option<Self>> {
        let identity = serde_json::to_vec(&(scopes, &cfg.arcus_symbol, &cfg.hl_dex, &cfg.hl_coin))?;
        let marker = root
            .join("bindings")
            .join(hex::encode(Sha256::digest(identity)));
        let canonical = |p: &Path| -> Result<PathBuf> {
            let parent = p
                .parent()
                .filter(|v| !v.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(parent
                .canonicalize()?
                .join(p.file_name().context("invalid state file path")?))
        };
        let paths = [
            canonical(&cfg.journal_path)?,
            canonical(&cfg.daily_loss_state_path)?,
        ];
        let locations = hex::encode(Sha256::digest(serde_json::to_vec(&paths)?));
        match fs::read_to_string(&marker) {
            Ok(stored) => {
                ensure!(
                    stored == locations,
                    "this account and market already have a different journal or daily loss path; use the original state"
                );
                ensure!(
                    fs::metadata(&cfg.journal_path)?.len() > 0
                        && cfg.daily_loss_state_path.is_file()
                        && EquityBasis::path(cfg).is_file(),
                    "previously bound risk evidence is missing; reconcile before restart"
                );
                Ok(None)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Some(Self { marker, locations }))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn record(self) -> Result<()> {
        let parent = self.marker.parent().context("invalid binding path")?;
        fs::create_dir_all(parent)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&self.marker)?;
        file.write_all(self.locations.as_bytes())?;
        file.sync_all()?;
        File::open(parent)?.sync_all()?;
        File::open(parent.parent().context("invalid account state directory")?)?.sync_all()?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct EquityBasis {
    scope: String,
    allocated: f64,
    limit_pct: f64,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) initial_hl_equity: Decimal,
    pub(crate) arc: ArcusLegPnlTracker,
    /// Optional unrealized+realized Arcus PnL from sibling symbols in multi-symbol portfolio mode.
    #[serde(skip)]
    pub(crate) other_arc_pnl_usd: f64,
}

impl EquityBasis {
    pub(crate) fn path(cfg: &ArcusXyzBasisConfig) -> PathBuf {
        append_path_suffix(&cfg.daily_loss_state_path, ".basis")
    }

    #[cfg(test)]
    pub(crate) fn restore(
        cfg: &ArcusXyzBasisConfig,
        scopes: &[String; 2],
        hl: Decimal,
    ) -> Result<Self> {
        let (state, is_new) = Self::read(cfg, scopes, hl)?;
        if is_new {
            state.persist(cfg)?;
        }
        Ok(state)
    }

    pub(crate) fn read(
        cfg: &ArcusXyzBasisConfig,
        scopes: &[String; 2],
        hl: Decimal,
    ) -> Result<(Self, bool)> {
        let scope = format!(
            "{}/{}/{}/{}/{}",
            scopes[0], scopes[1], cfg.arcus_symbol, cfg.hl_dex, cfg.hl_coin
        );
        match fs::read(Self::path(cfg)) {
            Ok(bytes) => {
                let state: Self = serde_json::from_slice(&bytes)?;
                ensure!(
                    state.scope == scope
                        && state.allocated == cfg.allocated_capital_usd
                        && state.limit_pct == cfg.daily_loss_limit_pct
                        && state.arc.position().is_zero(),
                    "equity checkpoint does not match flat startup scope and allocation"
                );
                ensure!(
                    cfg.daily_loss_state_path.try_exists()?,
                    "equity checkpoint missing its daily loss state"
                );
                Ok((state, false))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ensure!(
                    !cfg.daily_loss_state_path.try_exists()?,
                    "existing guard lacks an attributable equity checkpoint; reconcile before restart"
                );
                let state = Self {
                    scope,
                    allocated: cfg.allocated_capital_usd,
                    limit_pct: cfg.daily_loss_limit_pct,
                    initial_hl_equity: hl,
                    arc: ArcusLegPnlTracker::new(Decimal::ZERO, None),
                    other_arc_pnl_usd: 0.0,
                };
                Ok((state, true))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Construct an in-memory slot view backed by a multi-symbol [`PortfolioEquityBasis`].
    pub(crate) fn for_portfolio_slot(
        allocated: f64,
        limit_pct: f64,
        initial_hl_equity: Decimal,
        arc: ArcusLegPnlTracker,
        other_arc_pnl_usd: f64,
    ) -> Self {
        Self {
            scope: String::new(),
            allocated,
            limit_pct,
            initial_hl_equity,
            arc,
            other_arc_pnl_usd,
        }
    }

    pub(crate) fn equity(&self, hl: Decimal, mid: Decimal) -> Result<(f64, f64, f64)> {
        let delta = (hl - self.initial_hl_equity)
            .to_f64()
            .context("invalid HL equity delta")?;
        let arc = self
            .arc
            .estimated_total_pnl_usd(mid.to_f64().context("invalid mark")?)
            .context("Arcus cost basis unavailable")?;
        let total = self.allocated + delta + arc + self.other_arc_pnl_usd;
        ensure!(total.is_finite(), "combined valuation unavailable");
        Ok((total, delta, arc + self.other_arc_pnl_usd))
    }

    pub(crate) fn persist(&self, cfg: &ArcusXyzBasisConfig) -> Result<()> {
        crate::checkpoint::write_private_checkpoint(&Self::path(cfg), &serde_json::to_vec(self)?)
    }
}

/// Read-only (`chmod 0444`) hard-cap policy enforced fail-closed at startup and runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HardCapPolicy {
    pub(crate) max_order_usd: f64,
    pub(crate) max_position_usd: f64,
    pub(crate) max_total_notional_usd: f64,
    pub(crate) max_daily_loss_pct: f64,
    pub(crate) equity_weight: f64,
}

impl HardCapPolicy {
    pub(crate) fn check_profile(cfg: &ArcusXyzBasisConfig) -> Result<()> {
        let Some(path) = &cfg.hard_cap_file_path else {
            return Ok(());
        };
        let cap = Self::load_readonly(path)?;
        for (name, requested, limit) in [
            ("order", cfg.canary_max_order_usd, cap.max_order_usd),
            ("position", cfg.max_notional_usd, cap.max_position_usd),
            (
                "total",
                cfg.canary_max_total_notional_usd,
                cap.max_total_notional_usd,
            ),
            (
                "daily_loss",
                cfg.daily_loss_limit_pct,
                cap.max_daily_loss_pct,
            ),
            ("equity_weight", cfg.equity_weight, cap.equity_weight),
        ] {
            ensure!(
                requested <= limit,
                "hard_cap_policy_exceeded: {name}={requested}/{limit}"
            );
        }
        Ok(())
    }

    /// Load and validate a hard-cap JSON/TOML policy file, refusing any file that is not
    /// strictly read-only (`mode & 0o222 == 0`, e.g., `chmod 0444`).
    pub(crate) fn load_readonly(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path)
            .with_context(|| format!("failed to stat hard-cap file {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o222 != 0 {
                bail!(
                    "hard-cap file {} must be read-only (chmod 0444, no write bits), found mode {mode:04o}",
                    path.display()
                );
            }
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read hard-cap file {}", path.display()))?;
        let parsed: Self = if raw.trim_start().starts_with('{') {
            serde_json::from_str(&raw)
                .with_context(|| format!("invalid JSON hard-cap file {}", path.display()))?
        } else {
            toml::from_str(&raw)
                .with_context(|| format!("invalid TOML hard-cap file {}", path.display()))?
        };
        if !parsed.max_order_usd.is_finite()
            || parsed.max_order_usd <= 0.0
            || !parsed.max_position_usd.is_finite()
            || parsed.max_position_usd <= 0.0
            || !parsed.max_total_notional_usd.is_finite()
            || parsed.max_total_notional_usd <= 0.0
            || !parsed.max_daily_loss_pct.is_finite()
            || parsed.max_daily_loss_pct <= 0.0
            || parsed.max_daily_loss_pct > 1.0
            || !parsed.equity_weight.is_finite()
            || parsed.equity_weight < 0.0
        {
            bail!(
                "invalid non-positive or non-finite values in hard-cap file {}",
                path.display()
            );
        }
        Ok(parsed)
    }
}

/// Compute RTS 6 dynamic equity cap:
/// `MaxNotional = weight * min(Equity_A - Buffer_A, Equity_B - Buffer_B) * leverage`.
/// `weight <= 0.0` yields `0.0` (exit-only mode).
pub(crate) fn compute_dynamic_max_notional_usd(
    weight: f64,
    equity_a_usd: f64,
    buffer_a_usd: f64,
    equity_b_usd: f64,
    buffer_b_usd: f64,
    leverage: f64,
) -> f64 {
    if !weight.is_finite()
        || weight <= 0.0
        || !leverage.is_finite()
        || leverage <= 0.0
        || !equity_a_usd.is_finite()
        || !equity_b_usd.is_finite()
    {
        return 0.0;
    }
    let eff_a = (equity_a_usd - buffer_a_usd.max(0.0)).max(0.0);
    let eff_b = (equity_b_usd - buffer_b_usd.max(0.0)).max(0.0);
    weight * eff_a.min(eff_b) * leverage
}

pub(crate) fn update_dynamic_equity_cap(
    engine: &mut ArcusXyzBasisEngine,
    cfg: &ArcusXyzBasisConfig,
    arc_eq_usd: f64,
    hl_eq_usd: f64,
) -> f64 {
    let cap = compute_dynamic_max_notional_usd(
        cfg.equity_weight,
        arc_eq_usd,
        cfg.equity_buffer_arcus_usd,
        hl_eq_usd,
        cfg.equity_buffer_hl_usd,
        cfg.leverage,
    );
    engine.set_dynamic_max_notional_usd(Some(cap));
    cap
}

pub(crate) fn open_live_daily_loss(
    cfg: &ArcusXyzBasisConfig,
    halt_gate: &mut PersistentHaltGate,
    session_eq: f64,
    today: i32,
    now_ms: i64,
) -> Result<DailyLossGuard> {
    halt_gate.can_resume(now_ms).map_err(anyhow::Error::msg)?;
    if let Err(err) = HardCapPolicy::check_profile(cfg) {
        halt_gate.record_sticky_breach(now_ms, format!("hard_cap_check_failed: {err:#}"))?;
        return Err(err);
    }
    let guard = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        session_eq,
        today,
    );
    if let Err(err) = &guard
        && err.is::<crate::daily_loss::DailyLossBreach>()
    {
        halt_gate.record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"))?;
    }
    let mut guard = guard?;
    enforce_rts6_startup_gates(cfg, &mut guard, halt_gate, session_eq, today, now_ms)?;
    Ok(guard)
}

pub(crate) fn enforce_rts6_startup_gates(
    cfg: &ArcusXyzBasisConfig,
    daily_loss: &mut DailyLossGuard,
    halt_gate: &mut PersistentHaltGate,
    session_eq: f64,
    today: i32,
    now_ms: i64,
) -> Result<()> {
    if let Err(reason) = halt_gate.can_resume(now_ms) {
        bail!("refusing startup while persistent halt is active: {reason}");
    }
    if let Err(err) = HardCapPolicy::check_profile(cfg) {
        halt_gate.record_sticky_breach(now_ms, format!("hard_cap_check_failed: {err:#}"))?;
        return Err(err);
    }
    if let Err(err) = daily_loss.check(session_eq, today) {
        halt_gate.record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"))?;
        return Err(err);
    }
    Ok(())
}

/// Classification separating transient rate-limit/outage halts (auto-resumable) from
/// risk/limit breaches (requiring explicit manual operator unlock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HaltClassification {
    AutoResumeTransient { backoff_ms: u64, reason: String },
    ManualUnlockRequired { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StickyHaltRecord {
    halted_at_ms: i64,
    reason: String,
    unlocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlocked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlock_reason: Option<String>,
}

/// Sticky RTS 6 halt gate persisting manual-unlock halts across restarts while allowing
/// transient 429 / outage events to auto-resume after backoff.
#[derive(Debug, Clone)]
pub(crate) struct PersistentHaltGate {
    state_path: Option<PathBuf>,
    sticky_reason: Option<String>,
    sticky_halted_at_ms: Option<i64>,
    transient_resume_at_ms: Option<i64>,
}

impl PersistentHaltGate {
    pub(crate) fn open(state_path: Option<PathBuf>) -> Result<Self> {
        let mut sticky_reason = None;
        let mut sticky_halted_at_ms = None;
        if let Some(ref path) = state_path
            && path.try_exists()?
        {
            let raw = fs::read_to_string(path)
                .with_context(|| format!("failed reading halt state {}", path.display()))?;
            let rec: StickyHaltRecord = serde_json::from_str(&raw)
                .with_context(|| format!("corrupt halt state {}", path.display()))?;
            if !rec.unlocked {
                sticky_reason = Some(rec.reason);
                sticky_halted_at_ms = Some(rec.halted_at_ms);
            }
        }
        Ok(Self {
            state_path,
            sticky_reason,
            sticky_halted_at_ms,
            transient_resume_at_ms: None,
        })
    }

    pub(crate) fn classify_error(err_msg: &str) -> HaltClassification {
        let lower = err_msg.to_ascii_lowercase();
        if crate::order_budget::looks_like_rate_limit_error(err_msg)
            || lower.contains("timeout")
            || lower.contains("temporarily unavailable")
            || crate::order_budget::mentions_http_status(err_msg, "503")
            || lower.contains("connection reset")
        {
            HaltClassification::AutoResumeTransient {
                backoff_ms: 5_000,
                reason: err_msg.to_string(),
            }
        } else {
            HaltClassification::ManualUnlockRequired {
                reason: err_msg.to_string(),
            }
        }
    }

    pub(crate) fn record_halt(&mut self, now_ms: i64, class: HaltClassification) -> Result<()> {
        match class {
            HaltClassification::AutoResumeTransient { backoff_ms, .. } => {
                let resume_at = now_ms.saturating_add(backoff_ms as i64);
                self.transient_resume_at_ms = Some(
                    self.transient_resume_at_ms
                        .map_or(resume_at, |prev| prev.max(resume_at)),
                );
                Ok(())
            }
            HaltClassification::ManualUnlockRequired { reason } => {
                self.sticky_reason = Some(reason.clone());
                self.sticky_halted_at_ms = Some(now_ms);
                if let Some(ref path) = self.state_path {
                    let rec = StickyHaltRecord {
                        halted_at_ms: now_ms,
                        reason,
                        unlocked: false,
                        unlocked_at_ms: None,
                        unlock_reason: None,
                    };
                    crate::checkpoint::write_private_checkpoint(
                        path,
                        &serde_json::to_vec_pretty(&rec)?,
                    )?;
                }
                Ok(())
            }
        }
    }

    /// Clear transient backoff once time passes; sticky manual-unlock halts refuse to auto-resume.
    pub(crate) fn can_resume(&mut self, now_ms: i64) -> std::result::Result<(), String> {
        if let Some(ref reason) = self.sticky_reason {
            return Err(format!("manual_unlock_required: {reason}"));
        }
        if let Some(until) = self.transient_resume_at_ms {
            if now_ms < until {
                return Err(format!("transient_backoff_until_{until}"));
            }
            self.transient_resume_at_ms = None;
        }
        Ok(())
    }

    /// Active sticky halt reason, if any (read-only, for operator output).
    pub(crate) fn sticky_reason(&self) -> Option<&str> {
        self.sticky_reason.as_deref()
    }

    /// Explicit operator unlock (never called automatically by runtime).
    pub(crate) fn manual_unlock(&mut self, now_ms: i64, operator_reason: &str) -> Result<()> {
        let Some(prior_reason) = self.sticky_reason.as_ref() else {
            return Ok(());
        };
        if let Some(ref path) = self.state_path {
            ensure!(path.try_exists()?, "sticky halt checkpoint is missing");
            let rec = StickyHaltRecord {
                halted_at_ms: self.sticky_halted_at_ms.unwrap_or(0),
                reason: prior_reason.clone(),
                unlocked: true,
                unlocked_at_ms: Some(now_ms),
                unlock_reason: Some(operator_reason.to_string()),
            };
            crate::checkpoint::write_private_checkpoint(path, &serde_json::to_vec_pretty(&rec)?)?;
        }
        self.sticky_reason = None;
        self.sticky_halted_at_ms = None;
        Ok(())
    }

    pub(crate) fn record_sticky_breach(
        &mut self,
        now_ms: i64,
        reason: impl Into<String>,
    ) -> Result<()> {
        self.record_halt(
            now_ms,
            HaltClassification::ManualUnlockRequired {
                reason: reason.into(),
            },
        )
    }
}

/// Persisted opted-in MTM equity stop (`<daily_loss_state_path>.mtm.json`).
pub(crate) struct MtmStopStore {
    path: PathBuf,
    last_written: Option<(u64, bool)>,
}

impl MtmStopStore {
    pub(crate) fn path_for(cfg: &ArcusXyzBasisConfig) -> PathBuf {
        append_path_suffix(&cfg.daily_loss_state_path, ".mtm.json")
    }

    pub(crate) fn open(cfg: &ArcusXyzBasisConfig) -> Self {
        Self {
            path: Self::path_for(cfg),
            last_written: None,
        }
    }

    pub(crate) fn load(&mut self) -> Result<Option<MtmEquityStopLoss>> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let stop: MtmEquityStopLoss = serde_json::from_slice(&bytes)
                    .with_context(|| format!("corrupt MTM stop state {}", self.path.display()))?;
                ensure!(
                    stop.start_equity_usd.is_finite()
                        && stop.peak_equity_usd.is_finite()
                        && stop.peak_equity_usd >= stop.start_equity_usd,
                    "invalid MTM stop state {}",
                    self.path.display()
                );
                self.last_written = Some((stop.peak_equity_usd.to_bits(), stop.breached));
                Ok(Some(stop))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn persist_if_changed(&mut self, stop: &MtmEquityStopLoss) -> Result<()> {
        let key = (stop.peak_equity_usd.to_bits(), stop.breached);
        if self.last_written == Some(key) {
            return Ok(());
        }
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".mtm-{}", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(&serde_json::to_vec(stop)?)?;
        file.sync_all()?;
        fs::rename(tmp, &self.path)?;
        File::open(parent)?.sync_all()?;
        self.last_written = Some(key);
        Ok(())
    }

    pub(crate) fn archive_on_unlock(
        cfg: &ArcusXyzBasisConfig,
        now_ms: i64,
    ) -> Result<Option<PathBuf>> {
        let path = Self::path_for(cfg);
        if !path.try_exists()? {
            return Ok(None);
        }
        let archived = append_path_suffix(&path, &format!(".unlocked-{now_ms}"));
        fs::rename(&path, &archived)?;
        Ok(Some(archived))
    }
}

pub(crate) fn persist_mtm_stop(
    engine: &ArcusXyzBasisEngine,
    store: &mut MtmStopStore,
) -> Result<()> {
    match engine.mtm_stop_state() {
        Some(stop) => store.persist_if_changed(stop),
        None => Ok(()),
    }
}

pub fn run_manual_unlock<C: Clock>(config_path: &Path, reason: &str, clock: &C) -> Result<()> {
    let cfg = load_config(config_path)?;
    let guard_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    let _guard_lock = ProcessLockGuard::acquire(&guard_lock_path).context(
        "refusing manual unlock: live canary state lock is held (stop the canary first)",
    )?;
    let halt_path = effective_halt_state_path(&cfg);
    let mut gate = PersistentHaltGate::open(Some(halt_path.clone()))?;
    let prior_reason = gate.sticky_reason().map(str::to_owned);
    if prior_reason.is_none() {
        let record = json!({
            "status": "no_active_sticky_halt",
            "halt_state_path": halt_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&record)?);
        return Ok(());
    }
    let now_ms = i64::try_from(clock.now_unix_ms()).unwrap_or(i64::MAX);
    gate.manual_unlock(now_ms, reason)?;
    let archived_mtm = MtmStopStore::archive_on_unlock(&cfg, now_ms)?;
    let record = json!({
        "status": "unlocked",
        "halt_state_path": halt_path.display().to_string(),
        "prior_sticky_reason": prior_reason,
        "unlocked_at_ms": now_ms,
        "reason": reason,
        "archived_mtm_stop_path": archived_mtm.as_ref().map(|p| p.display().to_string()),
    });
    eprintln!(
        "{}",
        json!({"mode": "operator", "event": "manual_unlock", "detail": record})
    );
    println!("{}", serde_json::to_string_pretty(&record)?);
    Ok(())
}
