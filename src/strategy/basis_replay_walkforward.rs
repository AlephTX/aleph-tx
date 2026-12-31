//! Multi-window non-overlapping causal walk-forward risk calibration & out-of-sample dual-kernel
//! (`Legacy` vs `SameKernel`) ablation pipeline (`Milestone 29A + 29B`).
//!
//! Strictly offline, zero network I/O, zero `.unwrap()`/`.expect()`, fail-closed against sealed
//! holdout cohorts (`W22`, `W28`, `W41–W46`), chronological window overlap, cross-window look-ahead,
//! and unmapped risk-cap symbol mismatches.

#[path = "basis_replay_walkforward_cli.rs"]
mod cli;
use super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_manifest, validate_unsealed_path,
};
use super::ablation::{
    AblationRiskCapMode, ParityTolerance, PortfolioAblationMatrixReport,
    append_risk_cap_plan_ablation_arms, default_m19_m25_ablation_arms,
    default_m19_m26_ablation_arms, run_ablation_matrix_from_loaded_manifest,
};
use super::dossier::{validate_optional_sha256_hex, verify_optional_file_sha256};
use super::promotion::{
    WalkForwardPromotionAudit, WalkForwardPromotionOverrides, WalkForwardPromotionPolicy,
    evaluate_walkforward_promotion,
};
use super::risk_calibrator::{
    BasisPortfolioRiskCalibrationConfig, BasisPortfolioRiskCalibrationReport,
    calibrate_basis_portfolio_risk_from_manifest_file,
    calibrate_prior_manifest_file_for_target_eval_start,
};
use super::*;
use crate::strategy::basis_funding_ranking::ImminentFundingExitConfig;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::portfolio_risk_apply::{
    RiskCapBindingSummary, RiskCapSlotMatchKey, clamp_basis_core_caps,
    resolve_risk_cap_allocations, summarize_risk_cap_binding,
};
pub use cli::run_portfolio_walkforward_cli_args;
use std::collections::HashSet;

fn default_true() -> bool {
    true
}

/// How each walk-forward window's `risk_cap_plan` is causally calibrated prior to OOS evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalkForwardCalibrationMode {
    /// Calibrate strictly from each window's own causal warmup (`< min_i(eval_start_ms)`).
    #[default]
    WarmupSelf,
    /// Calibrate strictly from an explicit earlier, non-overlapping `calibration_manifest_path`
    /// whose `max_i(drain_end_ms) <= target_eval_start_ms`.
    PriorWindow,
}

/// One chronological evaluation window inside [`WalkForwardSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkForwardWindowSpec {
    pub window_label: String,
    pub manifest_path: PathBuf,
    /// Optional 64-char hex SHA-256 of `manifest_path` verified against disk (`Milestone 32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_manifest_path: Option<PathBuf>,
    /// Optional 64-char hex SHA-256 of `calibration_manifest_path` verified against disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_manifest_sha256: Option<String>,
}

/// Specification file driving [`run_walkforward_from_spec_file`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkForwardSpec {
    /// Optional executable digest checked by `aleph_sealed_eval_gateway.py` (`Milestone 32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_sha256: Option<String>,
    /// Optional preregistered cumulative trial floor shared with `aleph-sealed-eval`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_m_cum_trials: Option<u64>,
    #[serde(default)]
    pub calibration_mode: WalkForwardCalibrationMode,
    pub calibration: BasisPortfolioRiskCalibrationConfig,
    /// When `true` (default), pin historical arms to `Disable` and append isolated/joint M27
    /// calibrated risk-cap arms; when `false`, apply the calibrated plan across all arms.
    #[serde(default = "default_true")]
    pub ablate_risk_cap_plan: bool,
    /// Opt-in M26 two-incumbent pair-rotation arm inclusion (default `false`).
    #[serde(default)]
    pub include_pair_rotation: bool,
    /// Optional statistical promotion gate policy (`Milestone 30A/B`, default `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_policy: Option<WalkForwardPromotionPolicy>,
    pub windows: Vec<WalkForwardWindowSpec>,
}

impl WalkForwardSpec {
    pub fn validate(&self) -> Result<()> {
        validate_optional_sha256_hex(
            "walkforward.evaluator_sha256",
            self.evaluator_sha256.as_deref(),
        )?;
        if let Some(m) = self.min_m_cum_trials {
            ensure!(m >= 1, "walkforward.min_m_cum_trials must be >= 1 when set");
        }
        if let Some(policy) = &self.promotion_policy {
            policy.validate()?;
        }
        ensure!(
            !self.windows.is_empty(),
            "walk-forward spec requires at least one window"
        );
        let mut seen_labels = HashSet::with_capacity(self.windows.len());
        for w in &self.windows {
            let trimmed = w.window_label.trim();
            ensure!(!trimmed.is_empty(), "window_label must be non-empty");
            ensure!(
                seen_labels.insert(trimmed.to_ascii_uppercase()),
                "duplicate case-insensitive window_label '{trimmed}'"
            );
            ensure!(
                !w.manifest_path.as_os_str().is_empty(),
                "window '{trimmed}' manifest_path must be non-empty"
            );
            validate_optional_sha256_hex(
                &format!("window '{trimmed}' manifest_sha256"),
                w.manifest_sha256.as_deref(),
            )?;
            validate_optional_sha256_hex(
                &format!("window '{trimmed}' calibration_manifest_sha256"),
                w.calibration_manifest_sha256.as_deref(),
            )?;
            match self.calibration_mode {
                WalkForwardCalibrationMode::WarmupSelf => {
                    ensure!(
                        w.calibration_manifest_path.is_none(),
                        "window '{trimmed}' specifies calibration_manifest_path under warmup_self mode; switch calibration_mode to prior_window or omit calibration_manifest_path"
                    );
                    ensure!(
                        w.calibration_manifest_sha256.is_none(),
                        "window '{trimmed}' specifies calibration_manifest_sha256 without calibration_manifest_path"
                    );
                }
                WalkForwardCalibrationMode::PriorWindow => {
                    let cp = w.calibration_manifest_path.as_ref().with_context(|| {
                        format!(
                            "window '{trimmed}' requires calibration_manifest_path under prior_window mode"
                        )
                    })?;
                    ensure!(
                        !cp.as_os_str().is_empty(),
                        "window '{trimmed}' calibration_manifest_path must be non-empty"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Per-window causal calibration, risk-cap binding summary, and OOS dual-kernel ablation result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardWindowReport {
    pub window_label: String,
    pub eval_start_ms: u64,
    pub eval_end_ms: u64,
    pub drain_end_ms: u64,
    pub calibration: BasisPortfolioRiskCalibrationReport,
    pub risk_cap_binding: RiskCapBindingSummary,
    pub ablation: PortfolioAblationMatrixReport,
}

/// Cross-window aggregated SameKernel metrics, stitched close-to-close drawdown, and stability
/// diagnostics for one ablation arm across all walk-forward windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardArmAggregate {
    pub name: String,
    pub window_count: usize,
    pub positive_equity_windows: usize,
    pub total_entries_filled: u64,
    pub total_exits_filled: u64,
    pub cumulative_realized_pnl_usd: f64,
    pub cumulative_fees_usd: f64,
    pub cumulative_net_cash_usd: f64,
    pub cumulative_net_cash_with_funding_usd: f64,
    pub cumulative_terminal_equity_usd: f64,
    pub delta_cumulative_equity_vs_baseline_usd: f64,
    pub cumulative_traded_notional_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_breakeven_extra_bps: Option<f64>,
    pub peak_portfolio_gross_notional_usd: f64,
    pub worst_window_drawdown_usd: f64,
    pub stitched_close_max_drawdown_usd: f64,
    pub mean_window_equity_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub std_window_equity_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t_stat_window_equity: Option<f64>,
    pub worst_window_equity_usd: f64,
    pub best_window_equity_usd: f64,
    pub total_delayed_order_misses: u64,
    pub total_single_leg_orphans: u64,
    pub total_orphan_unwind_fills: u64,
    pub total_venue_cap_blocked_entries: u64,
    pub total_portfolio_downsized_entries: u64,
    pub total_rotations: u64,
    pub total_challengers_filled: u64,
    pub total_priority_windows_expired: u64,
    pub all_windows_parity_passed: bool,
    pub all_windows_conservation_passed: bool,
}

/// Complete multi-window causal walk-forward calibration & OOS ablation report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardReport {
    pub cohort_label: String,
    pub calibration_mode: WalkForwardCalibrationMode,
    pub window_count: usize,
    pub all_parity_passed: bool,
    pub all_conservation_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_audit: Option<WalkForwardPromotionAudit>,
    pub arms: Vec<WalkForwardArmAggregate>,
    pub windows: Vec<WalkForwardWindowReport>,
}

pub(super) fn load_manifest_and_configs(
    cohort_label: &str,
    manifest_path: &Path,
) -> Result<(PortfolioReplayManifest, Vec<BasisReplayConfig>)> {
    validate_unsealed_path("manifest_path", manifest_path)?;
    ensure!(
        manifest_path.is_file(),
        "portfolio manifest '{}' does not exist or is not a file",
        manifest_path.display()
    );
    let raw = fs::read_to_string(manifest_path)
        .with_context(|| format!("read portfolio manifest '{}'", manifest_path.display()))?;
    let manifest: PortfolioReplayManifest = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parse PortfolioReplayManifest '{}'",
            manifest_path.display()
        )
    })?;
    manifest.validate()?;
    let base_dir = manifest_path.parent();
    validate_unsealed_manifest(cohort_label, &manifest, base_dir)?;

    let mut configs = Vec::with_capacity(manifest.entries.len());
    for entry in &manifest.entries {
        let cfg_path = resolve_manifest_path(base_dir, &entry.config_path);
        ensure!(
            cfg_path.is_file(),
            "config file '{}' for symbol '{}' does not exist",
            cfg_path.display(),
            entry.symbol
        );
        if entry.config_sha256.is_some() {
            let _ = verify_optional_file_sha256(
                &format!("symbol '{}' config_sha256", entry.symbol),
                &cfg_path,
                entry.config_sha256.as_deref(),
            )?;
        }
        if entry.tape_sha256.is_some() {
            let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
            let _ = verify_optional_file_sha256(
                &format!("symbol '{}' tape_sha256", entry.symbol),
                &tape_path,
                entry.tape_sha256.as_deref(),
            )?;
        }
        let raw_cfg = fs::read_to_string(&cfg_path)
            .with_context(|| format!("read basis config '{}'", cfg_path.display()))?;
        let mut cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
            .with_context(|| format!("parse BasisReplayConfig '{}'", cfg_path.display()))?;
        entry.apply_overrides(&mut cfg)?;
        configs.push(cfg);
    }
    Ok((manifest, configs))
}

pub(super) fn compute_window_binding_summary(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    request: &crate::strategy::portfolio_risk::BasisPortfolioCapRequest,
) -> Result<RiskCapBindingSummary> {
    let keys: Vec<RiskCapSlotMatchKey<'_>> = manifest
        .entries
        .iter()
        .map(|e| RiskCapSlotMatchKey {
            exact_key: &e.symbol,
            base_source: &e.symbol,
            label: &e.symbol,
        })
        .collect();
    let (_plan, resolved) = resolve_risk_cap_allocations(request, &keys, true)?;
    let pre_cores: Vec<_> = configs.iter().map(|c| c.core.clone()).collect();
    let mut post_cores = pre_cores.clone();
    for (core, cap_opt) in post_cores.iter_mut().zip(resolved) {
        if let Some(cap) = cap_opt {
            clamp_basis_core_caps(core, cap.max_notional_usd, cap.clip_usd);
        }
    }
    summarize_risk_cap_binding(&pre_cores, &post_cores)
}

pub(super) fn build_window_ablation_arms(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    request: &crate::strategy::portfolio_risk::BasisPortfolioCapRequest,
    include_pair_rotation: bool,
    ablate_risk_cap_plan: bool,
) -> Vec<super::ablation::AblationArmSpec> {
    let mut base_rot = manifest.cap_rotation;
    if base_rot.min_net_rotation_gain_bps <= 0.0 {
        base_rot.min_net_rotation_gain_bps = CapRotationConfig::default().min_net_rotation_gain_bps;
    }
    let mut base_imminent = ImminentFundingExitConfig::default();
    if let Some(first) = configs.first() {
        let cand = first.core.funding_settlement.imminent_exit;
        if cand.horizon_ms > 0 && cand.min_adverse_funding_bps > 0.0 {
            base_imminent = cand;
        }
    }
    let mut arms = if include_pair_rotation {
        default_m19_m26_ablation_arms(manifest.funding_carry_ranking, base_imminent, base_rot)
    } else {
        default_m19_m25_ablation_arms(manifest.funding_carry_ranking, base_imminent, base_rot)
    };
    if ablate_risk_cap_plan {
        append_risk_cap_plan_ablation_arms(&mut arms, request);
    } else {
        for arm in &mut arms {
            arm.risk_cap_mode = AblationRiskCapMode::UsePlan {
                plan: Box::new(request.clone()),
            };
        }
    }
    arms
}

pub(super) fn aggregate_arms_across_windows(
    windows: &[WalkForwardWindowReport],
) -> Result<Vec<WalkForwardArmAggregate>> {
    let first = windows
        .first()
        .context("walk-forward report must contain at least one window")?;
    let arm_count = first.ablation.arms.len();
    ensure!(
        arm_count > 0,
        "ablation report must contain at least one arm"
    );
    let expected_names: Vec<&str> = first
        .ablation
        .arms
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    for w in windows.iter().skip(1) {
        let names: Vec<&str> = w.ablation.arms.iter().map(|a| a.name.as_str()).collect();
        ensure!(
            names == expected_names,
            "walk-forward arm mismatch on window '{}': expected {:?}, got {:?}",
            w.window_label,
            expected_names,
            names
        );
    }

    let k = windows.len();
    let mut aggregates = Vec::with_capacity(arm_count);
    let mut baseline_cum_eq: Option<f64> = None;

    for (arm_idx, &arm_name) in expected_names.iter().enumerate() {
        let mut positive_equity_windows = 0_usize;
        let mut total_entries_filled = 0_u64;
        let mut total_exits_filled = 0_u64;
        let mut cumulative_realized_pnl_usd = 0.0_f64;
        let mut cumulative_fees_usd = 0.0_f64;
        let mut cumulative_net_cash_usd = 0.0_f64;
        let mut cumulative_net_cash_with_funding_usd = 0.0_f64;
        let mut cumulative_terminal_equity_usd = 0.0_f64;
        let mut cumulative_traded_notional_usd = 0.0_f64;
        let mut peak_portfolio_gross_notional_usd = 0.0_f64;
        let mut worst_window_drawdown_usd = 0.0_f64;
        let mut running_peak_eq = 0.0_f64;
        let mut stitched_close_max_drawdown_usd = 0.0_f64;
        let mut worst_window_equity_usd = f64::INFINITY;
        let mut best_window_equity_usd = f64::NEG_INFINITY;
        let mut window_equities = Vec::with_capacity(k);
        let mut total_delayed_order_misses = 0_u64;
        let mut total_single_leg_orphans = 0_u64;
        let mut total_orphan_unwind_fills = 0_u64;
        let mut total_venue_cap_blocked_entries = 0_u64;
        let mut total_portfolio_downsized_entries = 0_u64;
        let mut total_rotations = 0_u64;
        let mut total_challengers_filled = 0_u64;
        let mut total_priority_windows_expired = 0_u64;
        let mut all_windows_parity_passed = true;
        let mut all_windows_conservation_passed = true;

        for w in windows {
            let arm = &w.ablation.arms[arm_idx];
            let sk = &arm.same_kernel;
            let eq = sk.portfolio_terminal_net_equity_delta_usd;
            ensure!(
                eq.is_finite()
                    && sk.portfolio_traded_notional_usd.is_finite()
                    && sk.portfolio_realized_pnl_usd.is_finite()
                    && sk.portfolio_fees_usd.is_finite()
                    && sk.portfolio_net_cash_usd.is_finite()
                    && sk.portfolio_net_cash_with_realized_funding_usd.is_finite()
                    && sk.peak_portfolio_gross_notional_usd.is_finite()
                    && sk.max_portfolio_drawdown_usd.is_finite(),
                "non-finite SameKernel metric on window '{}' arm '{arm_name}'",
                w.window_label
            );
            window_equities.push(eq);
            if eq > 0.0 {
                positive_equity_windows += 1;
            }
            worst_window_equity_usd = worst_window_equity_usd.min(eq);
            best_window_equity_usd = best_window_equity_usd.max(eq);
            total_entries_filled = total_entries_filled.saturating_add(sk.total_entries_filled);
            total_exits_filled = total_exits_filled.saturating_add(sk.total_exits_filled);
            cumulative_realized_pnl_usd += sk.portfolio_realized_pnl_usd;
            cumulative_fees_usd += sk.portfolio_fees_usd;
            cumulative_net_cash_usd += sk.portfolio_net_cash_usd;
            cumulative_net_cash_with_funding_usd += sk.portfolio_net_cash_with_realized_funding_usd;
            cumulative_terminal_equity_usd += eq;
            running_peak_eq = running_peak_eq.max(cumulative_terminal_equity_usd);
            stitched_close_max_drawdown_usd = stitched_close_max_drawdown_usd
                .max(running_peak_eq - cumulative_terminal_equity_usd);
            cumulative_traded_notional_usd += sk.portfolio_traded_notional_usd;
            peak_portfolio_gross_notional_usd =
                peak_portfolio_gross_notional_usd.max(sk.peak_portfolio_gross_notional_usd);
            worst_window_drawdown_usd =
                worst_window_drawdown_usd.max(sk.max_portfolio_drawdown_usd);
            total_delayed_order_misses =
                total_delayed_order_misses.saturating_add(sk.total_delayed_order_misses);
            total_single_leg_orphans =
                total_single_leg_orphans.saturating_add(sk.total_single_leg_orphans);
            total_orphan_unwind_fills =
                total_orphan_unwind_fills.saturating_add(sk.total_orphan_unwind_fills);
            total_venue_cap_blocked_entries =
                total_venue_cap_blocked_entries.saturating_add(sk.venue_cap_blocked_entries);
            total_portfolio_downsized_entries = total_portfolio_downsized_entries
                .saturating_add(sk.total_portfolio_downsized_entries);
            if let Some(attr) = &sk.rotation_attribution {
                total_rotations = total_rotations.saturating_add(attr.total_rotations);
                total_challengers_filled =
                    total_challengers_filled.saturating_add(attr.total_challengers_filled);
                total_priority_windows_expired = total_priority_windows_expired
                    .saturating_add(attr.total_priority_windows_expired);
            }
            all_windows_parity_passed &= arm.parity.parity_passed;
            all_windows_conservation_passed &= arm.parity.rotation_conservation_ok;
        }

        let base_eq = *baseline_cum_eq.get_or_insert(cumulative_terminal_equity_usd);
        let mean_window_equity_usd = cumulative_terminal_equity_usd / (k as f64);
        let (std_window_equity_usd, t_stat_window_equity) = if k >= 2 {
            let ss: f64 = window_equities
                .iter()
                .map(|&x| {
                    let d = x - mean_window_equity_usd;
                    d * d
                })
                .sum();
            let std = (ss / ((k - 1) as f64)).sqrt();
            let t_stat = if std.is_finite() && std > 1e-15 {
                let t = mean_window_equity_usd / (std / (k as f64).sqrt());
                t.is_finite().then_some(t)
            } else {
                None
            };
            (std.is_finite().then_some(std), t_stat)
        } else {
            (None, None)
        };
        let aggregate_breakeven_extra_bps = (cumulative_traded_notional_usd > 0.0)
            .then(|| (cumulative_terminal_equity_usd / cumulative_traded_notional_usd) * 10_000.0)
            .filter(|v| v.is_finite());

        aggregates.push(WalkForwardArmAggregate {
            name: arm_name.to_owned(),
            window_count: k,
            positive_equity_windows,
            total_entries_filled,
            total_exits_filled,
            cumulative_realized_pnl_usd,
            cumulative_fees_usd,
            cumulative_net_cash_usd,
            cumulative_net_cash_with_funding_usd,
            cumulative_terminal_equity_usd,
            delta_cumulative_equity_vs_baseline_usd: cumulative_terminal_equity_usd - base_eq,
            cumulative_traded_notional_usd,
            aggregate_breakeven_extra_bps,
            peak_portfolio_gross_notional_usd,
            worst_window_drawdown_usd,
            stitched_close_max_drawdown_usd,
            mean_window_equity_usd,
            std_window_equity_usd,
            t_stat_window_equity,
            worst_window_equity_usd,
            best_window_equity_usd,
            total_delayed_order_misses,
            total_single_leg_orphans,
            total_orphan_unwind_fills,
            total_venue_cap_blocked_entries,
            total_portfolio_downsized_entries,
            total_rotations,
            total_challengers_filled,
            total_priority_windows_expired,
            all_windows_parity_passed,
            all_windows_conservation_passed,
        });
    }

    Ok(aggregates)
}

/// Execute a multi-window chronological causal walk-forward calibration & OOS dual-kernel
/// ablation study from an unsealed on-disk [`WalkForwardSpec`] JSON file, merging optional CLI
/// promotion & PBO overrides cleanly onto `spec.promotion_policy`.
pub fn run_walkforward_from_spec_file_with_promotion_overrides(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    promotion_overrides: WalkForwardPromotionOverrides,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardReport, Option<u64>)> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    validate_unsealed_path("spec_path", spec_path)?;
    tol.validate()?;
    ensure!(
        spec_path.is_file(),
        "walk-forward spec '{}' does not exist or is not a file",
        spec_path.display()
    );
    let raw_spec = fs::read_to_string(spec_path)
        .with_context(|| format!("read walk-forward spec '{}'", spec_path.display()))?;
    let spec: WalkForwardSpec = serde_json::from_str(&raw_spec)
        .with_context(|| format!("parse WalkForwardSpec '{}'", spec_path.display()))?;
    spec.validate()?;
    let effective_promotion_policy = promotion_overrides.resolve(spec.promotion_policy)?;

    struct PreloadedWindow {
        window_label: String,
        calib_label: String,
        eval_manifest_path: PathBuf,
        calib_manifest_path: Option<PathBuf>,
        eval_manifest: PortfolioReplayManifest,
        eval_configs: Vec<BasisReplayConfig>,
        eval_start_ms: u64,
        eval_end_ms: u64,
        drain_end_ms: u64,
    }

    let spec_dir = spec_path.parent();
    // Upfront full pre-flight across ALL windows (manifests, internal sealed paths, chronological
    // non-overlap, prior-window drain bounds, and m_cum_trials) BEFORE opening any tape stream.
    let mut preloaded = Vec::with_capacity(spec.windows.len());
    let mut prev_drain_end_ms: Option<u64> = None;
    let mut max_min_m_cum_trials: Option<u64> = spec.min_m_cum_trials;

    for w in &spec.windows {
        let w_label = w.window_label.trim();
        validate_unsealed_identifier("window_label", w_label)?;
        let calib_label = format!("{cohort_label}_{w_label}");
        let eval_manifest_path = resolve_manifest_path(spec_dir, &w.manifest_path);
        validate_unsealed_path("window manifest_path", &eval_manifest_path)?;
        if w.manifest_sha256.is_some() {
            let _ = verify_optional_file_sha256(
                &format!("window '{w_label}' manifest_sha256"),
                &eval_manifest_path,
                w.manifest_sha256.as_deref(),
            )?;
        }
        let (eval_manifest, eval_configs) =
            load_manifest_and_configs(&calib_label, &eval_manifest_path)?;
        if let Some(m) = eval_manifest.min_m_cum_trials {
            max_min_m_cum_trials = Some(max_min_m_cum_trials.map_or(m, |cur| cur.max(m)));
        }

        let eval_start_ms = eval_configs
            .iter()
            .map(|c| c.window.eval_start_ms)
            .min()
            .context("eval configs cannot be empty")?;
        let eval_end_ms = eval_configs
            .iter()
            .map(|c| c.window.eval_end_ms)
            .max()
            .context("eval configs cannot be empty")?;
        let drain_end_ms = eval_configs
            .iter()
            .map(|c| c.window.drain_end_ms)
            .max()
            .context("eval configs cannot be empty")?;

        if let Some(prev_end) = prev_drain_end_ms {
            ensure!(
                eval_start_ms >= prev_end,
                "walk-forward window '{}' eval_start_ms ({eval_start_ms}) overlaps previous window drain_end_ms ({prev_end}); chronological non-overlapping windows are required",
                w_label
            );
        }
        prev_drain_end_ms = Some(drain_end_ms);

        let calib_manifest_path = match spec.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => None,
            WalkForwardCalibrationMode::PriorWindow => {
                let raw_cp = w
                    .calibration_manifest_path
                    .as_ref()
                    .context("missing calibration_manifest_path")?;
                let resolved_cp = resolve_manifest_path(spec_dir, raw_cp);
                validate_unsealed_path("window calibration_manifest_path", &resolved_cp)?;
                if w.calibration_manifest_sha256.is_some() {
                    let _ = verify_optional_file_sha256(
                        &format!("window '{w_label}' calibration_manifest_sha256"),
                        &resolved_cp,
                        w.calibration_manifest_sha256.as_deref(),
                    )?;
                }
                let (prior_manifest, prior_configs) =
                    load_manifest_and_configs(&calib_label, &resolved_cp)?;
                if let Some(m) = prior_manifest.min_m_cum_trials {
                    max_min_m_cum_trials = Some(max_min_m_cum_trials.map_or(m, |cur| cur.max(m)));
                }
                let max_prior_drain = prior_configs
                    .iter()
                    .map(|c| c.window.drain_end_ms)
                    .max()
                    .context("prior calibration configs cannot be empty")?;
                ensure!(
                    max_prior_drain <= eval_start_ms,
                    "prior calibration manifest for window '{}' has drain_end_ms ({max_prior_drain}) overlapping eval_start_ms ({eval_start_ms}); cross-window look-ahead is forbidden",
                    w_label
                );
                Some(resolved_cp)
            }
        };

        preloaded.push(PreloadedWindow {
            window_label: w_label.to_owned(),
            calib_label,
            eval_manifest_path,
            calib_manifest_path,
            eval_manifest,
            eval_configs,
            eval_start_ms,
            eval_end_ms,
            drain_end_ms,
        });
    }

    let use_pair_rot = spec.include_pair_rotation
        || include_pair_rotation_override
        || preloaded
            .iter()
            .any(|w| w.eval_manifest.cap_rotation.max_incumbents_per_rotation >= 2);
    let mut window_reports = Vec::with_capacity(preloaded.len());

    for pw in preloaded {
        let calibration = match spec.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => {
                calibrate_basis_portfolio_risk_from_manifest_file(
                    &pw.calib_label,
                    &pw.eval_manifest_path,
                    &spec.calibration,
                )?
            }
            WalkForwardCalibrationMode::PriorWindow => {
                let cp = pw
                    .calib_manifest_path
                    .as_ref()
                    .context("missing preloaded calibration_manifest_path")?;
                calibrate_prior_manifest_file_for_target_eval_start(
                    &pw.calib_label,
                    cp,
                    pw.eval_start_ms,
                    &spec.calibration,
                )?
            }
        };

        let risk_cap_binding = compute_window_binding_summary(
            &pw.eval_manifest,
            &pw.eval_configs,
            &calibration.request,
        )?;
        let arms = build_window_ablation_arms(
            &pw.eval_manifest,
            &pw.eval_configs,
            &calibration.request,
            use_pair_rot,
            spec.ablate_risk_cap_plan,
        );
        let ablation = run_ablation_matrix_from_loaded_manifest(
            &pw.calib_label,
            &pw.eval_manifest,
            pw.eval_manifest_path.parent(),
            &pw.eval_configs,
            &arms,
            tol,
        )?;

        window_reports.push(WalkForwardWindowReport {
            window_label: pw.window_label,
            eval_start_ms: pw.eval_start_ms,
            eval_end_ms: pw.eval_end_ms,
            drain_end_ms: pw.drain_end_ms,
            calibration,
            risk_cap_binding,
            ablation,
        });
    }

    let arms = aggregate_arms_across_windows(&window_reports)?;
    let all_parity_passed = window_reports.iter().all(|w| w.ablation.all_parity_passed);
    let all_conservation_passed = window_reports
        .iter()
        .all(|w| w.ablation.all_conservation_passed);

    let mut report = WalkForwardReport {
        cohort_label: cohort_label.to_owned(),
        calibration_mode: spec.calibration_mode,
        window_count: window_reports.len(),
        all_parity_passed,
        all_conservation_passed,
        promotion_audit: None,
        arms,
        windows: window_reports,
    };
    let effective_trials = effective_mcum_trials(m_cum_trials_env, max_min_m_cum_trials);
    if let Some(policy) = effective_promotion_policy {
        report.promotion_audit = Some(evaluate_walkforward_promotion(
            &report,
            effective_trials,
            &policy,
        )?);
    }

    Ok((report, max_min_m_cum_trials))
}

/// Convenience wrapper preserving the 6-argument walk-forward entry point (`Milestone 30B`).
pub fn run_walkforward_from_spec_file_with_options(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    evaluate_promotion_override: bool,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardReport, Option<u64>)> {
    run_walkforward_from_spec_file_with_promotion_overrides(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        WalkForwardPromotionOverrides {
            evaluate_promotion: evaluate_promotion_override,
            ..WalkForwardPromotionOverrides::default()
        },
        m_cum_trials_env,
        tol,
    )
}

/// Convenience wrapper preserving the 4-argument walk-forward entry point.
pub fn run_walkforward_from_spec_file(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    tol: ParityTolerance,
) -> Result<(WalkForwardReport, Option<u64>)> {
    run_walkforward_from_spec_file_with_options(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        false,
        None,
        tol,
    )
}
