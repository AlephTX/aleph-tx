use super::*;
use aleph_tx::strategy::arcus_xyz_basis::lock_state_file;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub(super) fn account_scopes(network: &str, arc: &str, index: u8, hl: &str) -> [String; 2] {
    [
        format!("{network}/arcus/{}/{index}", arc.to_ascii_lowercase()),
        format!("{network}/hl/{}", hl.to_ascii_lowercase()),
    ]
    .map(|s| hex::encode(Sha256::digest(s.as_bytes())))
}

fn account_state_root() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    let root = PathBuf::from("/var/lib/aleph-tx-arcus-xyz");
    #[cfg(not(target_os = "linux"))]
    let root = PathBuf::from(env::var_os("HOME").context("missing home directory")?)
        .join(".local/state/aleph-tx-arcus-xyz");
    Ok(root)
}

pub(super) fn account_locks(scopes: &[String; 2]) -> Result<Vec<File>> {
    let root = account_state_root()?;
    scopes
        .iter()
        .map(|scope| lock_state_file(&root.join("locks").join(scope)))
        .collect()
}

/// Retain the location of the private risk evidence across sessions. The
/// process locks serialize first use, including a CLI racing the service.
pub(super) struct StateBinding {
    marker: PathBuf,
    locations: String,
}
impl StateBinding {
    pub fn check(cfg: &ArcusXyzBasisConfig, scopes: &[String; 2]) -> Result<Option<Self>> {
        Self::check_at(&account_state_root()?, cfg, scopes)
    }

    fn check_at(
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

    pub fn record(self) -> Result<()> {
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
pub(super) struct EquityBasis {
    scope: String,
    allocated: f64,
    limit_pct: f64,
    #[serde(with = "rust_decimal::serde::str")]
    pub initial_hl_equity: Decimal,
    pub arc: ArcusLegPnlTracker,
}

impl EquityBasis {
    fn path(cfg: &ArcusXyzBasisConfig) -> PathBuf {
        let mut path = cfg.daily_loss_state_path.as_os_str().to_owned();
        path.push(".basis");
        path.into()
    }

    pub fn restore(cfg: &ArcusXyzBasisConfig, scopes: &[String; 2], hl: Decimal) -> Result<Self> {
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
                Ok(state)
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
                };
                state.persist(cfg)?;
                Ok(state)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn equity(&self, hl: Decimal, mid: Decimal) -> Result<(f64, f64, f64)> {
        let delta = (hl - self.initial_hl_equity)
            .to_f64()
            .context("invalid HL equity delta")?;
        let arc = self
            .arc
            .estimated_total_pnl_usd(mid.to_f64().context("invalid mark")?)
            .context("Arcus cost basis unavailable")?;
        let total = self.allocated + delta + arc;
        ensure!(total.is_finite(), "combined valuation unavailable");
        Ok((total, delta, arc))
    }

    pub fn persist(&self, cfg: &ArcusXyzBasisConfig) -> Result<()> {
        let path = Self::path(cfg);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".basis-{}", uuid::Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.sync_all()?;
        fs::rename(tmp, &path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }
}

/// Read-only (`chmod 0444`) hard-cap policy enforced fail-closed at startup and runtime.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct HardCapPolicy {
    pub max_order_usd: f64,
    pub max_position_usd: f64,
    pub max_total_notional_usd: f64,
    pub max_daily_loss_pct: f64,
    pub equity_weight: f64,
}

impl HardCapPolicy {
    /// Load and validate a hard-cap JSON/TOML policy file, refusing any file that is not
    /// strictly read-only (`mode & 0o222 == 0`, e.g., `chmod 0444`).
    pub(super) fn load_readonly(path: &Path) -> Result<Self> {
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
pub(super) fn compute_dynamic_max_notional_usd(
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

/// Classification separating transient rate-limit/outage halts (auto-resumable) from
/// risk/limit breaches (requiring explicit manual operator unlock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum HaltClassification {
    AutoResumeTransient { backoff_ms: u64, reason: String },
    ManualUnlockRequired { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StickyHaltRecord {
    halted_at_ms: i64,
    reason: String,
    unlocked: bool,
    /// Operator unlock audit trail; absent on halt records and on pre-audit files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlocked_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlock_reason: Option<String>,
}

/// Sticky RTS 6 halt gate persisting manual-unlock halts across restarts while allowing
/// transient 429 / outage events to auto-resume after backoff.
#[derive(Debug, Clone)]
pub(super) struct PersistentHaltGate {
    state_path: Option<std::path::PathBuf>,
    sticky_reason: Option<String>,
    sticky_halted_at_ms: Option<i64>,
    transient_resume_at_ms: Option<i64>,
}

impl PersistentHaltGate {
    pub(super) fn open(state_path: Option<std::path::PathBuf>) -> Result<Self> {
        let mut sticky_reason = None;
        let mut sticky_halted_at_ms = None;
        if let Some(ref path) = state_path
            && path.exists()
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

    pub(super) fn classify_error(err_msg: &str) -> HaltClassification {
        let lower = err_msg.to_ascii_lowercase();
        if lower.contains("429")
            || lower.contains("rate limit")
            || lower.contains("too many requests")
            || lower.contains("timeout")
            || lower.contains("temporarily unavailable")
            || lower.contains("503")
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

    pub(super) fn record_halt(&mut self, now_ms: i64, class: HaltClassification) -> Result<()> {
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
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let rec = StickyHaltRecord {
                        halted_at_ms: now_ms,
                        reason,
                        unlocked: false,
                        unlocked_at_ms: None,
                        unlock_reason: None,
                    };
                    fs::write(path, serde_json::to_string_pretty(&rec)?)?;
                }
                Ok(())
            }
        }
    }

    /// Clear transient backoff once time passes; sticky manual-unlock halts refuse to auto-resume.
    pub(super) fn can_resume(&mut self, now_ms: i64) -> std::result::Result<(), String> {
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
    pub(super) fn sticky_reason(&self) -> Option<&str> {
        self.sticky_reason.as_deref()
    }

    /// Explicit operator unlock (never called automatically by runtime). Keeps the original
    /// halt time and reason and records when and why the operator unlocked it.
    /// Without an active sticky halt it changes nothing, so a repeated unlock cannot overwrite
    /// the audit record of the halt that was already unlocked.
    pub(super) fn manual_unlock(&mut self, now_ms: i64, operator_reason: &str) -> Result<()> {
        let Some(prior_reason) = self.sticky_reason.take() else {
            return Ok(());
        };
        let prior_halted_at_ms = self.sticky_halted_at_ms.take();
        if let Some(ref path) = self.state_path
            && path.exists()
        {
            let rec = StickyHaltRecord {
                halted_at_ms: prior_halted_at_ms.unwrap_or(0),
                reason: prior_reason,
                unlocked: true,
                unlocked_at_ms: Some(now_ms),
                unlock_reason: Some(operator_reason.to_string()),
            };
            fs::write(path, serde_json::to_string_pretty(&rec)?)?;
        }
        Ok(())
    }

    pub(super) fn record_sticky_breach(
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

/// Persisted opted-in MTM equity stop (`<daily_loss_state_path>.mtm.json`) so its anchor and
/// peak survive restarts; otherwise each restart would re-anchor at the current equity and
/// drawdown across restarts would never accumulate.
pub(super) struct MtmStopStore {
    path: PathBuf,
    last_written: Option<(u64, bool)>,
}

impl MtmStopStore {
    pub fn path_for(cfg: &ArcusXyzBasisConfig) -> PathBuf {
        let mut path = cfg.daily_loss_state_path.as_os_str().to_owned();
        path.push(".mtm.json");
        path.into()
    }

    pub fn open(cfg: &ArcusXyzBasisConfig) -> Self {
        Self {
            path: Self::path_for(cfg),
            last_written: None,
        }
    }

    pub fn load(&mut self) -> Result<Option<aleph_tx::strategy::slow_band::MtmEquityStopLoss>> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let stop: aleph_tx::strategy::slow_band::MtmEquityStopLoss =
                    serde_json::from_slice(&bytes).with_context(|| {
                        format!("corrupt MTM stop state {}", self.path.display())
                    })?;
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

    /// Atomically persist when the peak or breach flag changed since the last write.
    pub fn persist_if_changed(
        &mut self,
        stop: &aleph_tx::strategy::slow_band::MtmEquityStopLoss,
    ) -> Result<()> {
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

    /// Move the persisted stop aside on operator unlock so the next session re-anchors; the
    /// archived file keeps the prior anchor, peak and breach as evidence.
    pub fn archive_on_unlock(cfg: &ArcusXyzBasisConfig, now_ms: i64) -> Result<Option<PathBuf>> {
        let path = Self::path_for(cfg);
        if !path.try_exists()? {
            return Ok(None);
        }
        let mut archived = path.as_os_str().to_owned();
        archived.push(format!(".unlocked-{now_ms}"));
        let archived = PathBuf::from(archived);
        fs::rename(&path, &archived)?;
        Ok(Some(archived))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_restart_cannot_substitute_a_new_journal_or_daily_guard() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.journal_path = root.join("journal");
        cfg.daily_loss_state_path = root.join("guard");
        let scope = account_scopes("testnet", "arc", 0, "hl");
        let binding = StateBinding::check_at(&root, &cfg, &scope)
            .unwrap()
            .unwrap();
        fs::write(&cfg.journal_path, b"synthetic").unwrap();
        fs::write(&cfg.daily_loss_state_path, b"synthetic").unwrap();
        fs::write(EquityBasis::path(&cfg), b"synthetic").unwrap();
        binding.record().unwrap();
        assert!(
            StateBinding::check_at(&root, &cfg, &scope)
                .unwrap()
                .is_none()
        );
        let mut other = cfg.clone();
        other.daily_loss_state_path = root.join("alternate");
        assert!(StateBinding::check_at(&root, &other, &scope).is_err());
        other.daily_loss_state_path = cfg.daily_loss_state_path.clone();
        other.journal_path = root.join("alternate");
        assert!(StateBinding::check_at(&root, &other, &scope).is_err());
        fs::remove_file(EquityBasis::path(&cfg)).unwrap();
        assert!(StateBinding::check_at(&root, &cfg, &scope).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shared_venue_account_excludes_an_independent_runner_until_drop() {
        let a = account_scopes("mainnet", "SYN-ARC", 0, "SYN-HL");
        let b = account_scopes("mainnet", "OTHER-ARC", 0, "syn-hl");
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let locks: Vec<_> = a
            .iter()
            .map(|key| lock_state_file(&root.join(key)).unwrap())
            .collect();
        assert!(lock_state_file(&root.join(&b[1])).is_err());
        drop(locks);
        assert!(lock_state_file(&root.join(&b[1])).is_ok());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn two_sessions_share_one_daily_loss_budget() {
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../../config.arcus_xyz_basis.example.toml")).unwrap();
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        cfg.daily_loss_state_path = root.join("guard");
        let scope = account_scopes("testnet", "synthetic", 0, "synthetic");
        let mut basis = EquityBasis::restore(&cfg, &scope, Decimal::from(100)).unwrap();
        let path = Some(cfg.daily_loss_state_path.clone());
        let mut guard = DailyLossGuard::open(path.clone(), 0.05, 500., 1).unwrap();
        basis
            .arc
            .record_fill(true, Decimal::ONE, Decimal::from(100), 0.);
        // A hedged price move washes out while a single-leg move changes guard equity.
        assert_eq!(
            basis
                .equity(Decimal::from(90), Decimal::from(110))
                .unwrap()
                .0,
            500.
        );
        assert_eq!(
            basis
                .equity(Decimal::from(90), Decimal::from(100))
                .unwrap()
                .0,
            490.
        );
        basis
            .arc
            .record_fill(false, Decimal::ONE, Decimal::from(90), 0.);
        let eq = basis.equity(Decimal::from(90), Decimal::ZERO).unwrap().0;
        assert_eq!(eq, 480.);
        guard.check(eq, 1).unwrap();
        basis.persist(&cfg).unwrap();
        let resumed = EquityBasis::restore(&cfg, &scope, Decimal::from(90)).unwrap();
        let mut guard = DailyLossGuard::open(
            path.clone(),
            0.05,
            resumed.equity(Decimal::from(90), Decimal::ZERO).unwrap().0,
            1,
        )
        .unwrap();
        assert!(
            guard
                .check(
                    resumed.equity(Decimal::from(80), Decimal::ZERO).unwrap().0,
                    1
                )
                .is_err()
        );
        assert!(DailyLossGuard::open(path.clone(), 0.05, 500., 1).is_err());
        assert!(
            EquityBasis::restore(
                &cfg,
                &account_scopes("testnet", "other", 0, "synthetic"),
                Decimal::ZERO
            )
            .is_err()
        );
        fs::remove_file(EquityBasis::path(&cfg)).unwrap();
        assert!(EquityBasis::restore(&cfg, &scope, Decimal::from(100)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wp1b_daily_loss_valuation_uses_configured_arcus_fee_rate_without_phantom_5bp() {
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../../config.arcus_xyz_basis.example.toml")).unwrap();
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        cfg.daily_loss_state_path = root.join("guard");
        // Example profile (`ANT-USD`) specifies 1.12 bp (0.000112); overriding to RWA level_0
        // taker 2.25 bp (0.000225) confirms neither uses the erroneous 5.0 bp (0.0005).
        assert!((cfg.arcus_fee_rate(false) - 0.000112).abs() < 1e-12);
        cfg.arcus_entry_fee_bps = 2.25;
        cfg.arcus_exit_fee_bps = 2.25;
        assert!((cfg.arcus_fee_rate(false) - 0.000225).abs() < 1e-12);
        assert!((cfg.hl_fee_rate(false) - 0.00009).abs() < 1e-12);

        let scope = account_scopes("testnet", "synthetic", 0, "synthetic");
        let mut basis = EquityBasis::restore(&cfg, &scope, Decimal::from(100)).unwrap();
        // $100,000 traded notional on Arcus (buy 1000 @ $100) -> fee = $22.50 (NOT $50.00).
        basis.arc.record_fill(
            true,
            Decimal::from(1000),
            Decimal::from(100),
            cfg.arcus_fee_rate(false),
        );
        let (eq, _, arc_pnl) = basis
            .equity(Decimal::from(100), Decimal::from(100))
            .unwrap();
        assert!((arc_pnl - (-22.50)).abs() < 1e-9);
        assert!((eq - (500.0 - 22.50)).abs() < 1e-9);

        // Daily loss guard ($25 budget = 5% of $500) stays unbreached at $22.50 real fee,
        // whereas the old erroneous 5.0 bp ($50.00) would have falsely tripped the guard.
        let mut guard = DailyLossGuard::open(
            Some(cfg.daily_loss_state_path.clone()),
            cfg.daily_loss_limit_pct,
            500.0,
            1,
        )
        .unwrap();
        assert!(guard.check(eq, 1).is_ok());

        // Real exit fee ($22.50) + adverse move pushes total loss over $25 -> trips guard cleanly.
        basis.arc.record_fill(
            false,
            Decimal::from(1000),
            Decimal::from(100),
            cfg.arcus_fee_rate(true),
        );
        let (eq_after, _, _) = basis.equity(Decimal::from(100), Decimal::ZERO).unwrap();
        assert!((eq_after - 455.0).abs() < 1e-9);
        assert!(guard.check(eq_after, 1).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wp3_rts6_readonly_hard_cap_dynamic_equity_cap_and_sticky_halt_gate() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let cap_path = root.join("hard_cap.json");
        fs::write(
            &cap_path,
            r#"{"max_order_usd":250.0,"max_position_usd":1000.0,"max_total_notional_usd":2000.0,"max_daily_loss_pct":0.04,"equity_weight":0.5}"#,
        )
        .unwrap();

        // Writable file must fail closed!
        assert!(HardCapPolicy::load_readonly(&cap_path).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        let cap = HardCapPolicy::load_readonly(&cap_path).unwrap();
        assert_eq!(cap.max_position_usd, 1000.0);

        // Dynamic equity cap: weight * min(Eq_A - Buf_A, Eq_B - Buf_B) * leverage
        let dyn_cap = compute_dynamic_max_notional_usd(0.5, 1_200.0, 200.0, 900.0, 100.0, 2.0);
        // min(1000, 800) = 800 * 0.5 * 2.0 = 800
        assert!((dyn_cap - 800.0).abs() < 1e-9);
        assert_eq!(
            compute_dynamic_max_notional_usd(0.0, 1_200.0, 200.0, 900.0, 100.0, 2.0),
            0.0
        );

        // Auto-resume transient vs manual-unlock sticky halt across restart
        let halt_path = root.join("halt.json");
        let mut gate = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        let t_class = PersistentHaltGate::classify_error("HTTP 429 too many requests");
        assert!(matches!(
            t_class,
            HaltClassification::AutoResumeTransient { .. }
        ));
        gate.record_halt(10_000, t_class).unwrap();
        assert!(gate.can_resume(11_000).is_err());
        assert!(gate.can_resume(16_000).is_ok());

        let m_class = PersistentHaltGate::classify_error("daily_loss_limit_breached");
        assert!(matches!(
            m_class,
            HaltClassification::ManualUnlockRequired { .. }
        ));
        gate.record_halt(20_000, m_class).unwrap();
        // Simulated restart reloads sticky halt and refuses auto-resume
        let mut reopened = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        assert!(reopened.can_resume(99_999_999).is_err());
        reopened.manual_unlock(100_000_001, "test unlock").unwrap();
        assert!(reopened.can_resume(100_000_000).is_ok());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
        }
        fs::remove_dir_all(root).unwrap();
    }
}
