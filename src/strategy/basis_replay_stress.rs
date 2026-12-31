//! In-memory zero-disk-mutation Attack-5 cost & execution-latency stress-envelope runner for
//! multi-window causal walk-forward studies (`Milestone 31B`).
//!
//! Calibrates each walk-forward window's inverse-volatility & PSD risk-cap plan ONCE strictly on
//! the un-stressed causal warmup/prior tape, then evaluates EVERY stress scenario's OOS dual-kernel
//! (`Legacy` vs `SameKernel`) ablation matrix in memory without mutating any on-disk configs.
//! Survival is audited on a SINGLE consistent target arm across all scenarios (zero cherry-picking).

#[path = "basis_replay_stress_cli.rs"]
mod cli;
use super::ablation::guard::{validate_unsealed_identifier, validate_unsealed_path};
use super::ablation::{
    MAX_PRELOAD_WINDOW_TAPE_BYTES, ParityTolerance, preload_window_frames_if_bounded,
    run_ablation_matrix_from_loaded_manifest_with_cache,
};
use super::dossier::{validate_optional_sha256_hex, verify_optional_file_sha256};
use super::elasticity::{
    StressElasticityPolicy, StressSensitivityAudit, compute_stress_sensitivity_audit,
};
use super::promotion::{
    PromotionVerdict, WalkForwardPromotionOverrides, evaluate_walkforward_promotion,
};
use super::risk_calibrator::{
    calibrate_basis_portfolio_risk_from_manifest_file,
    calibrate_prior_manifest_file_for_target_eval_start,
};
use super::walkforward::{
    WalkForwardCalibrationMode, WalkForwardReport, WalkForwardSpec, WalkForwardWindowReport,
    aggregate_arms_across_windows, build_window_ablation_arms, compute_window_binding_summary,
    load_manifest_and_configs,
};
use super::*;
pub use cli::run_portfolio_stress_cli_args;
use std::collections::HashSet;

/// One additive cost and execution/feed latency stress scenario (Attack-5 sensitivity point).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkForwardStressScenario {
    pub label: String,
    /// Additive fee/slippage stress in bps added per leg (`>= 0.0`, finite). Added to both
    /// `primary_taker_fee_bps` and `hedge_taker_fee_bps` (and `primary_maker_fee_bps` when `Some`,
    /// plus `4 * extra_fee_bps_per_leg` onto explicit `roundtrip_fee_bps` when `Some`).
    pub extra_fee_bps_per_leg: f64,
    /// Additive primary-leg order arrival latency in ms.
    pub add_primary_order_delay_ms: u64,
    /// Additive hedge-leg order arrival latency in ms.
    pub add_hedge_order_delay_ms: u64,
    /// Additive primary-leg feed arrival delay in ms.
    pub add_primary_feed_delay_ms: u64,
    /// Additive hedge-leg feed arrival delay in ms.
    pub add_hedge_feed_delay_ms: u64,
    /// Minimum cumulative OOS equity delta in USD required for survival (strictly `>`).
    pub min_survival_equity_usd: f64,
    /// Maximum allowed total single-leg orphans across all windows for survival (`<=`).
    pub max_survival_orphans: u64,
}

impl Default for WalkForwardStressScenario {
    fn default() -> Self {
        Self {
            label: "baseline_0bp_0ms".to_owned(),
            extra_fee_bps_per_leg: 0.0,
            add_primary_order_delay_ms: 0,
            add_hedge_order_delay_ms: 0,
            add_primary_feed_delay_ms: 0,
            add_hedge_feed_delay_ms: 0,
            min_survival_equity_usd: 0.0,
            max_survival_orphans: 0,
        }
    }
}

impl WalkForwardStressScenario {
    /// Returns `true` iff this scenario applies zero additive fee and zero additive order/feed
    /// latency stress (eligible as an unstressed baseline anchor for target-arm selection).
    #[must_use]
    pub fn is_zero_stress(&self) -> bool {
        self.extra_fee_bps_per_leg == 0.0
            && self.add_primary_order_delay_ms == 0
            && self.add_hedge_order_delay_ms == 0
            && self.add_primary_feed_delay_ms == 0
            && self.add_hedge_feed_delay_ms == 0
    }

    pub fn validate(&self) -> Result<()> {
        let trimmed = self.label.trim();
        ensure!(
            !trimmed.is_empty(),
            "stress scenario label must be non-empty"
        );
        ensure!(
            !trimmed
                .chars()
                .any(|c| matches!(c, '|' | '`' | '\n' | '\r')),
            "stress scenario label '{}' cannot contain Markdown control characters ('|', '`', newline)",
            trimmed
        );
        validate_unsealed_identifier("stress_scenario_label", trimmed)?;
        ensure!(
            self.extra_fee_bps_per_leg.is_finite() && self.extra_fee_bps_per_leg >= 0.0,
            "stress scenario '{}' extra_fee_bps_per_leg must be finite and >= 0",
            trimmed
        );
        ensure!(
            self.min_survival_equity_usd.is_finite(),
            "stress scenario '{}' min_survival_equity_usd must be finite",
            trimmed
        );
        Ok(())
    }

    /// Apply this scenario's additive cost & latency stress purely in memory onto cloned configs.
    pub fn apply_to_configs(
        &self,
        base_configs: &[BasisReplayConfig],
    ) -> Result<Vec<BasisReplayConfig>> {
        self.validate()?;
        let mut out = Vec::with_capacity(base_configs.len());
        for cfg in base_configs {
            let mut stressed = cfg.clone();
            if self.extra_fee_bps_per_leg > 0.0 {
                stressed.primary_taker_fee_bps += self.extra_fee_bps_per_leg;
                stressed.hedge_taker_fee_bps += self.extra_fee_bps_per_leg;
                if let Some(maker) = &mut stressed.primary_maker_fee_bps {
                    *maker += self.extra_fee_bps_per_leg;
                }
                if let Some(rt) = &mut stressed.execution_latency.roundtrip_fee_bps {
                    *rt += 4.0 * self.extra_fee_bps_per_leg;
                }
            }
            stressed.execution_latency.primary_order_delay_ms = stressed
                .execution_latency
                .primary_order_delay_ms
                .saturating_add(self.add_primary_order_delay_ms);
            stressed.execution_latency.hedge_order_delay_ms = stressed
                .execution_latency
                .hedge_order_delay_ms
                .saturating_add(self.add_hedge_order_delay_ms);
            stressed.execution_latency.primary_feed_delay_ms = stressed
                .execution_latency
                .primary_feed_delay_ms
                .saturating_add(self.add_primary_feed_delay_ms);
            stressed.execution_latency.hedge_feed_delay_ms = stressed
                .execution_latency
                .hedge_feed_delay_ms
                .saturating_add(self.add_hedge_feed_delay_ms);
            stressed.validate()?;
            out.push(stressed);
        }
        Ok(out)
    }
}

/// Canonical 5-point Attack-5 cost & leg-2 latency stress suite (`+0.25bp`, `+0.50bp`, `+250ms`,
/// and combined `+0.25bp / +250ms` on top of the `0bp / 0ms` baseline).
#[must_use]
pub fn default_attack5_scenarios() -> Vec<WalkForwardStressScenario> {
    vec![
        WalkForwardStressScenario::default(),
        WalkForwardStressScenario {
            label: "fee_plus_025bp".to_owned(),
            extra_fee_bps_per_leg: 0.25,
            ..Default::default()
        },
        WalkForwardStressScenario {
            label: "fee_plus_050bp".to_owned(),
            extra_fee_bps_per_leg: 0.50,
            ..Default::default()
        },
        WalkForwardStressScenario {
            label: "hedge_delay_plus_250ms".to_owned(),
            add_hedge_order_delay_ms: 250,
            ..Default::default()
        },
        WalkForwardStressScenario {
            label: "combined_025bp_250ms".to_owned(),
            extra_fee_bps_per_leg: 0.25,
            add_hedge_order_delay_ms: 250,
            ..Default::default()
        },
    ]
}

/// Declarative JSON spec for `cross_venue basis-portfolio-stress`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkForwardStressSpec {
    /// Optional executable digest checked by `aleph_sealed_eval_gateway.py` (`Milestone 32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_sha256: Option<String>,
    /// Optional preregistered cumulative trial floor shared with `aleph-sealed-eval`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_m_cum_trials: Option<u64>,
    pub walkforward: WalkForwardSpec,
    /// Optional explicit arm name audited consistently across ALL scenarios. When `None`, the
    /// baseline scenario (`scenarios[0]`) selects the single highest-equity parity-clean arm, and
    /// THAT SAME arm is audited across every stressed scenario (zero hindsight switching).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_arm: Option<String>,
    /// Ordered list of stress scenarios (`scenarios[0]` acts as the baseline anchor when
    /// `target_arm` is `None`). Defaults to [`default_attack5_scenarios`] when omitted.
    #[serde(default = "default_attack5_scenarios")]
    pub scenarios: Vec<WalkForwardStressScenario>,
    /// Optional Attack-5 stress-elasticity survival policy (`Milestone 39A`, default `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elasticity_policy: Option<StressElasticityPolicy>,
}

impl WalkForwardStressSpec {
    pub fn validate(&self) -> Result<()> {
        validate_optional_sha256_hex(
            "stress_spec.evaluator_sha256",
            self.evaluator_sha256.as_deref(),
        )?;
        if let Some(m) = self.min_m_cum_trials {
            ensure!(m >= 1, "stress_spec.min_m_cum_trials must be >= 1 when set");
        }
        self.walkforward.validate()?;
        if let Some(ep) = &self.elasticity_policy {
            ep.validate()?;
        }
        if let Some(target) = &self.target_arm {
            ensure!(
                !target.trim().is_empty(),
                "stress spec target_arm cannot be blank when provided"
            );
        }
        ensure!(
            !self.scenarios.is_empty(),
            "stress spec requires at least one scenario"
        );
        let mut seen = HashSet::with_capacity(self.scenarios.len());
        for sc in &self.scenarios {
            sc.validate()?;
            let key = sc.label.trim().to_ascii_uppercase();
            ensure!(
                seen.insert(key),
                "duplicate case-insensitive stress scenario label '{}'",
                sc.label.trim()
            );
        }
        ensure!(
            self.target_arm.is_some() || self.scenarios[0].is_zero_stress(),
            "stress spec with target_arm=None requires scenarios[0] ('{}') to be an unstressed zero-fee/zero-delay baseline to prevent hindsight arm selection",
            self.scenarios[0].label.trim()
        );
        Ok(())
    }
}

/// Single stress-scenario walk-forward evaluation & survival audit for the consistent target arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardStressScenarioReport {
    pub scenario: WalkForwardStressScenario,
    pub target_arm_name: String,
    pub target_cum_equity_usd: f64,
    pub target_stitched_drawdown_usd: f64,
    pub target_worst_window_drawdown_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_aggregate_breakeven_extra_bps: Option<f64>,
    pub target_total_orphans: u64,
    pub target_parity_passed: bool,
    pub target_conservation_passed: bool,
    pub best_arm_name: String,
    pub best_arm_cum_equity_usd: f64,
    pub scenario_survived: bool,
    pub survival_failure_reasons: Vec<String>,
    pub walkforward: WalkForwardReport,
}

/// Complete Attack-5 cost & latency stress-envelope walk-forward report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardStressReport {
    pub cohort_label: String,
    pub evaluated_target_arm: String,
    pub scenario_count: usize,
    pub all_scenarios_parity_passed: bool,
    pub all_scenarios_conservation_passed: bool,
    pub survived_all_scenarios: bool,
    pub worst_scenario_label: String,
    pub worst_target_cum_equity_usd: f64,
    pub worst_target_stitched_drawdown_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity_audit: Option<StressSensitivityAudit>,
    pub scenarios: Vec<WalkForwardStressScenarioReport>,
}

/// Rank two scenario outcomes for worst-scenario selection: failed scenarios ALWAYS rank worse
/// than surviving scenarios, non-finite equities rank worse than finite ones, then lower equity
/// wins (`f64::total_cmp`).
pub(super) fn is_worse_scenario_outcome(
    cand_survived: bool,
    cand_eq: f64,
    cur_survived: bool,
    cur_eq: f64,
) -> bool {
    match (cand_survived, cur_survived) {
        (false, true) => return true,
        (true, false) => return false,
        _ => {}
    }
    match (cand_eq.is_finite(), cur_eq.is_finite()) {
        (false, true) => true,
        (true, false) => false,
        (false, false) => false,
        (true, true) => cand_eq.total_cmp(&cur_eq).is_lt(),
    }
}

pub(super) fn pick_best_arm_index(
    arms: &[super::walkforward::WalkForwardArmAggregate],
) -> Option<usize> {
    let mut best: Option<(usize, f64, f64)> = None;
    for (idx, arm) in arms.iter().enumerate() {
        if !arm.all_windows_parity_passed
            || !arm.all_windows_conservation_passed
            || !arm.cumulative_terminal_equity_usd.is_finite()
            || !arm.stitched_close_max_drawdown_usd.is_finite()
        {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, best_eq, best_dd)) => {
                arm.cumulative_terminal_equity_usd > best_eq + 1e-12
                    || ((arm.cumulative_terminal_equity_usd - best_eq).abs() <= 1e-12
                        && arm.stitched_close_max_drawdown_usd < best_dd - 1e-12)
            }
        };
        if better {
            best = Some((
                idx,
                arm.cumulative_terminal_equity_usd,
                arm.stitched_close_max_drawdown_usd,
            ));
        }
    }
    best.map(|(idx, _, _)| idx)
}

pub(super) fn select_default_target_arm(baseline_wf: &WalkForwardReport) -> String {
    if let Some(promo) = &baseline_wf.promotion_audit {
        if let Some(best_ret) = &promo.best_retained_arm
            && baseline_wf.arms.iter().any(|a| a.name == *best_ret)
        {
            return best_ret.clone();
        }
        let hold_arms: Vec<super::walkforward::WalkForwardArmAggregate> = baseline_wf
            .arms
            .iter()
            .filter(|arm| {
                promo
                    .arms
                    .iter()
                    .any(|p| p.name == arm.name && p.verdict == PromotionVerdict::Hold)
            })
            .cloned()
            .collect();
        if let Some(best_hold) = pick_best_arm_index(&hold_arms) {
            return hold_arms[best_hold].name.clone();
        }
    }
    pick_best_arm_index(&baseline_wf.arms).map_or_else(
        || baseline_wf.arms[0].name.clone(),
        |idx| baseline_wf.arms[idx].name.clone(),
    )
}

/// Execute an in-memory Attack-5 walk-forward stress-envelope study from an unsealed on-disk
/// [`WalkForwardStressSpec`] JSON file.
pub fn run_walkforward_stress_from_spec_file_with_options(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    promotion_overrides: WalkForwardPromotionOverrides,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardStressReport, Option<u64>)> {
    run_walkforward_stress_from_spec_file_with_elasticity(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        promotion_overrides,
        StressElasticityPolicy::default(),
        m_cum_trials_env,
        tol,
    )
}

/// Execute a full in-memory Attack-5 stress sweep with explicit promotion and stress-elasticity
/// override policies (`Milestone 39A`).
pub fn run_walkforward_stress_from_spec_file_with_elasticity(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    promotion_overrides: WalkForwardPromotionOverrides,
    elasticity_overrides: StressElasticityPolicy,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardStressReport, Option<u64>)> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    validate_unsealed_path("stress_spec_path", spec_path)?;
    tol.validate()?;
    ensure!(
        spec_path.is_file(),
        "walk-forward stress spec '{}' does not exist or is not a file",
        spec_path.display()
    );
    let raw = fs::read_to_string(spec_path)
        .with_context(|| format!("read walk-forward stress spec '{}'", spec_path.display()))?;
    let spec: WalkForwardStressSpec = serde_json::from_str(&raw)
        .with_context(|| format!("parse WalkForwardStressSpec '{}'", spec_path.display()))?;
    spec.validate()?;

    let wf = &spec.walkforward;
    let effective_policy = promotion_overrides.resolve(wf.promotion_policy)?;
    let effective_elasticity = elasticity_overrides.resolve(spec.elasticity_policy)?;
    let spec_dir = spec_path.parent();

    struct PreloadedStressWindow {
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

    // (1) Full upfront pre-flight across ALL windows AND ALL stressed scenario configs BEFORE
    // opening any tape stream.
    let mut preloaded = Vec::with_capacity(wf.windows.len());
    let mut prev_drain_end_ms: Option<u64> = None;
    let mut max_min_m_cum_trials: Option<u64> = match (spec.min_m_cum_trials, wf.min_m_cum_trials) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };

    for w in &wf.windows {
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
        for sc in &spec.scenarios {
            let stressed_configs = sc.apply_to_configs(&eval_configs)?;
            super::ablation::ensure_dual_kernel_compatible(&stressed_configs)?;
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
                "walk-forward window '{}' eval_start_ms ({eval_start_ms}) overlaps previous window drain_end_ms ({prev_end})",
                w_label
            );
        }
        prev_drain_end_ms = Some(drain_end_ms);

        let calib_manifest_path = match wf.calibration_mode {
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
                    "prior calibration manifest for window '{}' has drain_end_ms ({max_prior_drain}) overlapping eval_start_ms ({eval_start_ms})",
                    w_label
                );
                Some(resolved_cp)
            }
        };

        preloaded.push(PreloadedStressWindow {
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

    let use_pair_rot = wf.include_pair_rotation
        || include_pair_rotation_override
        || preloaded
            .iter()
            .any(|w| w.eval_manifest.cap_rotation.max_incumbents_per_rotation >= 2);

    // (2) Calibrate each window ONCE strictly on the un-stressed causal warmup/prior tape.
    let mut calibrated_windows = Vec::with_capacity(preloaded.len());
    for pw in preloaded {
        let calibration = match wf.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => {
                calibrate_basis_portfolio_risk_from_manifest_file(
                    &pw.calib_label,
                    &pw.eval_manifest_path,
                    &wf.calibration,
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
                    &wf.calibration,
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
            wf.ablate_risk_cap_plan,
        );
        calibrated_windows.push((pw, calibration, risk_cap_binding, arms));
    }

    // (3) Evaluate every stress scenario purely in memory, preloading at most ONE window's tapes
    // at a time (<= 256 MiB peak RAM even for large multi-window cohorts) and sharing those
    // single-parsed frames read-only across all scenarios, arms, and both kernels.
    let effective_trials = effective_mcum_trials(m_cum_trials_env, max_min_m_cum_trials);
    let mut per_scenario_windows: Vec<Vec<WalkForwardWindowReport>> = (0..spec.scenarios.len())
        .map(|_| Vec::with_capacity(calibrated_windows.len()))
        .collect();

    for (pw, calibration, risk_cap_binding, arms) in &calibrated_windows {
        let preloaded_frames = preload_window_frames_if_bounded(
            &pw.eval_manifest,
            pw.eval_manifest_path.parent(),
            &pw.eval_configs,
            MAX_PRELOAD_WINDOW_TAPE_BYTES,
        )?;
        for (sc_idx, sc) in spec.scenarios.iter().enumerate() {
            let sc_label = sc.label.trim();
            let stressed_configs = sc.apply_to_configs(&pw.eval_configs)?;
            let ablation = run_ablation_matrix_from_loaded_manifest_with_cache(
                &format!("{}_{}", pw.calib_label, sc_label),
                &pw.eval_manifest,
                pw.eval_manifest_path.parent(),
                &stressed_configs,
                arms,
                tol,
                preloaded_frames.as_ref(),
                0,
            )?;
            per_scenario_windows[sc_idx].push(WalkForwardWindowReport {
                window_label: pw.window_label.clone(),
                eval_start_ms: pw.eval_start_ms,
                eval_end_ms: pw.eval_end_ms,
                drain_end_ms: pw.drain_end_ms,
                calibration: calibration.clone(),
                risk_cap_binding: risk_cap_binding.clone(),
                ablation,
            });
        }
    }

    let mut scenario_wf_reports = Vec::with_capacity(spec.scenarios.len());
    for (sc, window_reports) in spec.scenarios.iter().zip(per_scenario_windows) {
        let sc_label = sc.label.trim();
        let sc_cohort = format!("{cohort_label}__{sc_label}");
        let agg_arms = aggregate_arms_across_windows(&window_reports)?;
        let all_parity = window_reports.iter().all(|w| w.ablation.all_parity_passed);
        let all_cons = window_reports
            .iter()
            .all(|w| w.ablation.all_conservation_passed);
        let mut wf_rep = WalkForwardReport {
            cohort_label: sc_cohort,
            calibration_mode: wf.calibration_mode,
            window_count: window_reports.len(),
            all_parity_passed: all_parity,
            all_conservation_passed: all_cons,
            promotion_audit: None,
            arms: agg_arms,
            windows: window_reports,
        };
        if let Some(policy) = effective_policy {
            wf_rep.promotion_audit = Some(evaluate_walkforward_promotion(
                &wf_rep,
                effective_trials,
                &policy,
            )?);
        }
        scenario_wf_reports.push((sc.clone(), wf_rep));
    }

    // (4) Resolve the SINGLE consistent target arm audited across ALL scenarios.
    let baseline_wf = &scenario_wf_reports[0].1;
    let evaluated_target_arm = if let Some(explicit) = &spec.target_arm {
        let name = explicit.trim();
        ensure!(
            baseline_wf.arms.iter().any(|a| a.name == name),
            "stress spec target_arm '{name}' not found in walk-forward arms"
        );
        name.to_owned()
    } else {
        select_default_target_arm(baseline_wf)
    };

    // (5) Compute per-scenario and cross-scenario Attack-5 survival envelope on the target arm.
    let mut scenario_reports = Vec::with_capacity(scenario_wf_reports.len());
    let mut worst_idx = 0_usize;
    let mut worst_survived = true;
    let mut worst_eq = f64::INFINITY;
    let mut worst_dd = 0.0_f64;

    for (idx, (sc, wf_rep)) in scenario_wf_reports.into_iter().enumerate() {
        let target = wf_rep
            .arms
            .iter()
            .find(|a| a.name == evaluated_target_arm)
            .with_context(|| {
                format!(
                    "target arm '{evaluated_target_arm}' missing in scenario '{}'",
                    sc.label
                )
            })?;
        let best_arm =
            pick_best_arm_index(&wf_rep.arms).map_or(&wf_rep.arms[0], |b_idx| &wf_rep.arms[b_idx]);

        let mut failures = Vec::new();
        if !wf_rep.all_parity_passed || !wf_rep.all_conservation_passed {
            failures.push("scenario_dual_kernel_parity_or_conservation_failed".to_owned());
        }
        if !target.all_windows_parity_passed || !target.all_windows_conservation_passed {
            failures.push("target_arm_parity_or_conservation_failed".to_owned());
        }
        if !target.cumulative_terminal_equity_usd.is_finite()
            || target.cumulative_terminal_equity_usd <= sc.min_survival_equity_usd
        {
            failures.push(format!(
                "target_equity_below_survival_floor({:+.4}<={:+.4})",
                target.cumulative_terminal_equity_usd, sc.min_survival_equity_usd
            ));
        }
        if target.total_single_leg_orphans > sc.max_survival_orphans {
            failures.push(format!(
                "target_orphans_exceeded({}>{})",
                target.total_single_leg_orphans, sc.max_survival_orphans
            ));
        }

        let target_eq = target.cumulative_terminal_equity_usd;
        let target_dd = target.stitched_close_max_drawdown_usd;
        let scenario_survived = failures.is_empty();
        if idx == 0
            || is_worse_scenario_outcome(scenario_survived, target_eq, worst_survived, worst_eq)
        {
            worst_idx = idx;
            worst_survived = scenario_survived;
            worst_eq = target_eq;
        }
        if target_dd.is_finite() {
            worst_dd = worst_dd.max(target_dd);
        }

        scenario_reports.push(WalkForwardStressScenarioReport {
            scenario: sc,
            target_arm_name: evaluated_target_arm.clone(),
            target_cum_equity_usd: target_eq,
            target_stitched_drawdown_usd: target_dd,
            target_worst_window_drawdown_usd: target.worst_window_drawdown_usd,
            target_aggregate_breakeven_extra_bps: target.aggregate_breakeven_extra_bps,
            target_total_orphans: target.total_single_leg_orphans,
            target_parity_passed: target.all_windows_parity_passed,
            target_conservation_passed: target.all_windows_conservation_passed,
            best_arm_name: best_arm.name.clone(),
            best_arm_cum_equity_usd: best_arm.cumulative_terminal_equity_usd,
            scenario_survived,
            survival_failure_reasons: failures,
            walkforward: wf_rep,
        });
    }

    let all_scenarios_parity_passed = scenario_reports
        .iter()
        .all(|s| s.walkforward.all_parity_passed);
    let all_scenarios_conservation_passed = scenario_reports
        .iter()
        .all(|s| s.walkforward.all_conservation_passed);
    let sensitivity_audit =
        compute_stress_sensitivity_audit(&scenario_reports, effective_elasticity)?;
    let survived_all_scenarios = scenario_reports.iter().all(|s| s.scenario_survived)
        && sensitivity_audit.elasticity_gate_failures.is_empty();
    let worst_scenario_label = scenario_reports[worst_idx].scenario.label.trim().to_owned();
    ensure!(
        worst_eq.is_finite() && worst_dd.is_finite(),
        "non-finite worst-scenario target metric on '{}' (eq={worst_eq}, dd={worst_dd})",
        worst_scenario_label
    );

    Ok((
        WalkForwardStressReport {
            cohort_label: cohort_label.to_owned(),
            evaluated_target_arm,
            scenario_count: scenario_reports.len(),
            all_scenarios_parity_passed,
            all_scenarios_conservation_passed,
            survived_all_scenarios,
            worst_scenario_label,
            worst_target_cum_equity_usd: worst_eq,
            worst_target_stitched_drawdown_usd: worst_dd,
            sensitivity_audit: Some(sensitivity_audit),
            scenarios: scenario_reports,
        },
        max_min_m_cum_trials,
    ))
}

/// Convenience wrapper for [`run_walkforward_stress_from_spec_file_with_options`].
pub fn run_walkforward_stress_from_spec_file(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    tol: ParityTolerance,
) -> Result<(WalkForwardStressReport, Option<u64>)> {
    run_walkforward_stress_from_spec_file_with_options(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        WalkForwardPromotionOverrides::default(),
        None,
        tol,
    )
}
