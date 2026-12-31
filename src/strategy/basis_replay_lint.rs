//! Pure-Rust offline zero-replay preregistration & institutional stress-spec linter
//! (`Milestone 40A`).
//!
//! Validates a [`WalkForwardStressSpec`] and its entire nested dependency graph
//! (`windows -> manifests -> configs -> tapes` + `PriorWindow` calibration manifests) WITHOUT
//! executing any replay: enforces `lstat` no-symlink & size guards, canonical sealed-holdout
//! rejection (`W22`, `W28`, `W41–W46`), chronological non-overlap, causal `PriorWindow`
//! separation, dual-kernel compatibility across all stressed scenarios, declared SHA-256 pin
//! integrity, exact `inputs_bundle_sha256` parity with `basis-portfolio-dossier`, and optional
//! institutional preregistration readiness gates (`--strict`).

#[path = "basis_replay_lint_cli.rs"]
mod cli;
#[path = "basis_replay_lint_verify.rs"]
mod verify;

use super::ablation::ensure_dual_kernel_compatible;
use super::ablation::guard::{validate_unsealed_identifier, validate_unsealed_path};
use super::dossier::{
    InputFileDigest, MAX_DOSSIER_JSON_BYTES, compute_file_sha256, compute_inputs_bundle_sha256,
    hex_lower, reject_symlink_and_check_regular_file, stabilize_json_value_floats,
    verify_optional_file_sha256,
};
use super::stress::{WalkForwardStressScenario, WalkForwardStressSpec};
use super::walkforward::{WalkForwardCalibrationMode, load_manifest_and_configs};
use super::*;
pub use cli::run_portfolio_lint_spec_cli_args;
use sha2::{Digest, Sha256};
pub use verify::verify_spec_lint_digest;
pub(super) use verify::{
    evaluate_lint_blocking_reasons, normalized_lint_report_for_live_compare,
    validate_canonical_lower_sha256,
};

/// Schema version tag embedded in every serialized [`StressSpecLintReport`].
pub const STRESS_SPEC_LINT_SCHEMA_VERSION: &str = "alephtx_stress_spec_lint_v1";

pub(super) const DEFAULT_LINT_COHORT_LABEL: &str = "preflight_lint";

fn is_false(b: &bool) -> bool {
    !*b
}

/// Institutional preregistration policy evaluated by [`lint_stress_spec_file`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StressSpecLintPolicy {
    /// Fail readiness if any nested manifest, calibration manifest, config, or tape omits its
    /// declared `*_sha256` digest pin.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_all_sha256_pins: bool,
    /// Fail readiness if top-level `spec.evaluator_sha256` is omitted.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_evaluator_sha256: bool,
    /// Require top-level `spec.min_m_cum_trials >= min_trials` AND `effective_min_m_cum_trials >= min_trials`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trials: Option<u64>,
    /// Require at least `min_windows` non-overlapping walk-forward windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_windows: Option<usize>,
    /// Require canonical Attack-5 coverage: zero-stress baseline + at least one fee-only (`>=0.50bp`),
    /// latency-only (`>=200ms`), and combined fee+latency scenario with zero redundant zero-shock extras.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_attack5_coverage: bool,
    /// Require explicit `walkforward.promotion_policy` with institutional DSR/orphan/PBO/Attack-2/3/FDR-FWER gates.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_promotion_gates: bool,
    /// Require explicit `elasticity_policy` with both equity-retention and drawdown-amplification gates.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_elasticity_gates: bool,
}

impl StressSpecLintPolicy {
    /// Strict institutional preregistration preset (`--strict`).
    #[must_use]
    pub const fn institutional_strict() -> Self {
        Self {
            require_all_sha256_pins: true,
            require_evaluator_sha256: true,
            min_trials: Some(1),
            min_windows: Some(5),
            require_attack5_coverage: true,
            require_promotion_gates: true,
            require_elasticity_gates: true,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(m) = self.min_trials {
            ensure!(m >= 1, "lint policy min_trials must be >= 1 when set");
        }
        if let Some(w) = self.min_windows {
            ensure!(w >= 1, "lint policy min_windows must be >= 1 when set");
        }
        Ok(())
    }

    /// Merge two policies by taking the stricter requirement on every field.
    pub fn tighten_with(self, other: Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        Ok(Self {
            require_all_sha256_pins: self.require_all_sha256_pins || other.require_all_sha256_pins,
            require_evaluator_sha256: self.require_evaluator_sha256
                || other.require_evaluator_sha256,
            min_trials: match (self.min_trials, other.min_trials) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
            min_windows: match (self.min_windows, other.min_windows) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
            require_attack5_coverage: self.require_attack5_coverage
                || other.require_attack5_coverage,
            require_promotion_gates: self.require_promotion_gates || other.require_promotion_gates,
            require_elasticity_gates: self.require_elasticity_gates
                || other.require_elasticity_gates,
        })
    }
}

/// Verified per-window structural, temporal, and SHA-256 pinning summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintWindowSummary {
    pub window_label: String,
    pub symbol_count: usize,
    pub symbols: Vec<String>,
    pub eval_start_ms: u64,
    pub eval_end_ms: u64,
    pub drain_end_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_symbol_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_drain_end_ms: Option<u64>,
    pub manifest_sha256: String,
    pub manifest_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_manifest_sha256: Option<String>,
    pub calibration_manifest_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_manifest_min_m_cum_trials: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_manifest_min_m_cum_trials: Option<u64>,
}

/// Verified summary of preregistered promotion-policy gates in the spec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintPromotionPolicySummary {
    pub explicitly_configured: bool,
    pub min_windows: usize,
    pub min_breakeven_extra_bps: f64,
    pub max_total_orphans: u64,
    pub min_dsr_prob: f64,
    pub has_pbo_gate: bool,
    pub has_window_concentration_gate: bool,
    pub has_symbol_concentration_gate: bool,
    pub has_fdr_or_fwer_gate: bool,
}

/// Verified summary of preregistered Attack-5 stress-elasticity gates in the spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LintElasticityPolicySummary {
    pub explicitly_configured: bool,
    pub has_equity_retention_gate: bool,
    pub has_drawdown_amplification_gate: bool,
}

/// Tamper-evident offline zero-replay preregistration audit report (`Milestone 40A`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StressSpecLintReport {
    pub schema_version: String,
    /// Permanently `false` (strictly offline preflight receipt; never authorizes live execution).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    pub cohort_label: String,
    pub calibration_mode: WalkForwardCalibrationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_arm: Option<String>,
    pub policy: StressSpecLintPolicy,
    pub ready_for_replay_execution: bool,
    pub blocking_reasons: Vec<String>,
    pub spec_sha256: String,
    pub inputs_bundle_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_evaluator_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_evaluator_binary_sha256: Option<String>,
    pub evaluator_binary_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_level_min_m_cum_trials: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_min_m_cum_trials: Option<u64>,
    pub window_count: usize,
    pub total_symbol_entries: usize,
    pub scenario_count: usize,
    pub baseline_is_zero_stress: bool,
    pub fee_only_scenario_count: usize,
    pub latency_only_scenario_count: usize,
    pub combined_scenario_count: usize,
    pub zero_shock_extra_scenario_count: usize,
    pub max_extra_fee_bps: f64,
    pub max_total_delay_ms: u64,
    pub pin_slot_count: usize,
    pub pinned_slot_count: usize,
    pub unpinned_slot_count: usize,
    pub promotion_summary: LintPromotionPolicySummary,
    pub elasticity_summary: LintElasticityPolicySummary,
    pub window_summaries: Vec<LintWindowSummary>,
    pub input_digests: Vec<InputFileDigest>,
    pub spec_lint_sha256: String,
}

pub(super) fn check_regular_non_symlink_input(
    path: &Path,
    label: &str,
    max_bytes: Option<u64>,
) -> Result<PathBuf> {
    validate_unsealed_path(label, path)?;
    let byte_len = reject_symlink_and_check_regular_file(path, label)?;
    if let Some(cap) = max_bytes {
        ensure!(
            byte_len <= cap,
            "{label} '{}' exceeds maximum allowed size ({byte_len} > {cap} bytes)",
            path.display()
        );
    }
    let canon = fs::canonicalize(path)
        .with_context(|| format!("canonicalize {label} '{}'", path.display()))?;
    validate_unsealed_path(&format!("{label}_canonical"), &canon)?;
    Ok(canon)
}

pub(super) fn preguard_and_load_manifest_and_configs(
    calib_label: &str,
    manifest_path: &Path,
    role_prefix: &str,
) -> Result<(PortfolioReplayManifest, Vec<BasisReplayConfig>)> {
    let _ = check_regular_non_symlink_input(
        manifest_path,
        &format!("{role_prefix}.manifest_path"),
        Some(MAX_DOSSIER_JSON_BYTES),
    )?;
    let raw = fs::read_to_string(manifest_path)
        .with_context(|| format!("read {role_prefix} manifest '{}'", manifest_path.display()))?;
    let parsed: PortfolioReplayManifest = serde_json::from_str(&raw)
        .with_context(|| format!("parse {role_prefix} manifest '{}'", manifest_path.display()))?;
    parsed.validate()?;
    let m_dir = manifest_path.parent();
    for (e_idx, entry) in parsed.entries.iter().enumerate() {
        let sym = entry.symbol.trim();
        validate_unsealed_identifier("manifest symbol", sym)?;
        let cfg_p = resolve_manifest_path(m_dir, &entry.config_path);
        let tape_p = resolve_manifest_path(m_dir, &entry.tape_path);
        let _ = check_regular_non_symlink_input(
            &cfg_p,
            &format!("{role_prefix}.entry[{e_idx}:{sym}].config_path"),
            Some(MAX_DOSSIER_JSON_BYTES),
        )?;
        let _ = check_regular_non_symlink_input(
            &tape_p,
            &format!("{role_prefix}.entry[{e_idx}:{sym}].tape_path"),
            None,
        )?;
    }
    load_manifest_and_configs(calib_label, manifest_path)
}

pub(super) fn reconcile_evaluator_sha256(
    label: &str,
    current: &mut Option<String>,
    candidate: Option<&str>,
) -> Result<()> {
    let Some(raw) = candidate else {
        return Ok(());
    };
    let norm = raw.trim().to_ascii_lowercase();
    ensure!(
        norm.len() == 64 && norm.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{label} must be a 64-character hex SHA-256 digest"
    );
    if let Some(existing) = current {
        ensure!(
            *existing == norm,
            "conflicting evaluator_sha256 in {label}: '{norm}' != '{existing}'"
        );
    } else {
        *current = Some(norm);
    }
    Ok(())
}

fn total_scenario_delay_ms(sc: &WalkForwardStressScenario) -> u64 {
    sc.add_primary_order_delay_ms
        .saturating_add(sc.add_hedge_order_delay_ms)
        .saturating_add(sc.add_primary_feed_delay_ms)
        .saturating_add(sc.add_hedge_feed_delay_ms)
}

/// Compute the canonical lowercase hex SHA-256 over a [`StressSpecLintReport`] with
/// `spec_lint_sha256` cleared.
pub fn compute_canonical_spec_lint_sha256(report: &StressSpecLintReport) -> Result<String> {
    let mut canonical = report.clone();
    canonical.spec_lint_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical stress spec lint")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

/// Run a complete zero-replay offline preflight & preregistration lint over a
/// [`WalkForwardStressSpec`] JSON file and its full nested manifest/config/tape DAG.
pub fn lint_stress_spec_file(
    cohort_label: &str,
    spec_path: &Path,
    policy: StressSpecLintPolicy,
    evaluator_binary_path: Option<&Path>,
) -> Result<StressSpecLintReport> {
    policy.validate()?;
    let trimmed_cohort = cohort_label.trim();
    validate_unsealed_identifier("cohort_label", trimmed_cohort)?;
    let _ =
        check_regular_non_symlink_input(spec_path, "stress_spec", Some(MAX_DOSSIER_JSON_BYTES))?;
    let (spec_sha256, spec_len) = compute_file_sha256(spec_path)?;
    let raw = fs::read_to_string(spec_path)
        .with_context(|| format!("read WalkForwardStressSpec '{}'", spec_path.display()))?;
    let spec: WalkForwardStressSpec = serde_json::from_str(&raw)
        .with_context(|| format!("parse WalkForwardStressSpec '{}'", spec_path.display()))?;
    spec.validate()?;

    if let Some(target) = &spec.target_arm {
        validate_unsealed_identifier("stress_spec.target_arm", target.trim())?;
    }

    let mut consistent_eval_sha: Option<String> = None;
    reconcile_evaluator_sha256(
        "stress_spec.evaluator_sha256",
        &mut consistent_eval_sha,
        spec.evaluator_sha256.as_deref(),
    )?;
    let top_level_eval_sha = consistent_eval_sha.clone();
    reconcile_evaluator_sha256(
        "walkforward.evaluator_sha256",
        &mut consistent_eval_sha,
        spec.walkforward.evaluator_sha256.as_deref(),
    )?;

    let mut input_digests = vec![InputFileDigest {
        role: "stress_spec".to_owned(),
        logical_ref: "stress_spec".to_owned(),
        byte_len: spec_len,
        sha256: spec_sha256.clone(),
    }];
    let mut pinned_slot_count = 0_usize;
    let mut unpinned_slot_count = 0_usize;
    let mut total_symbol_entries = 0_usize;
    let mut window_summaries = Vec::with_capacity(spec.walkforward.windows.len());
    let mut prev_drain_end_ms: Option<u64> = None;
    let mut effective_min_trials: Option<u64> =
        match (spec.min_m_cum_trials, spec.walkforward.min_m_cum_trials) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };

    let spec_dir = spec_path.parent();
    let wf = &spec.walkforward;
    for w in &wf.windows {
        let w_label = w.window_label.trim();
        validate_unsealed_identifier("window_label", w_label)?;
        let calib_label = format!("{trimmed_cohort}_{w_label}");
        let eval_manifest_path = resolve_manifest_path(spec_dir, &w.manifest_path);
        let _ = check_regular_non_symlink_input(
            &eval_manifest_path,
            &format!("window[{w_label}].manifest_path"),
            Some(MAX_DOSSIER_JSON_BYTES),
        )?;
        let (m_sha, m_len) = verify_optional_file_sha256(
            &format!("window[{w_label}].manifest_sha256"),
            &eval_manifest_path,
            w.manifest_sha256.as_deref(),
        )?;
        let manifest_pinned = w.manifest_sha256.is_some();
        if manifest_pinned {
            pinned_slot_count += 1;
        } else {
            unpinned_slot_count += 1;
        }
        input_digests.push(InputFileDigest {
            role: "window_manifest".to_owned(),
            logical_ref: format!("window[{w_label}].manifest"),
            byte_len: m_len,
            sha256: m_sha.clone(),
        });

        let (eval_manifest, eval_configs) = preguard_and_load_manifest_and_configs(
            &calib_label,
            &eval_manifest_path,
            &format!("window[{w_label}]"),
        )?;
        reconcile_evaluator_sha256(
            &format!("window[{w_label}].manifest.evaluator_sha256"),
            &mut consistent_eval_sha,
            eval_manifest.evaluator_sha256.as_deref(),
        )?;
        if let Some(m) = eval_manifest.min_m_cum_trials {
            ensure!(
                m >= 1,
                "window '{w_label}' manifest min_m_cum_trials must be >= 1 when set"
            );
            effective_min_trials = Some(effective_min_trials.map_or(m, |cur| cur.max(m)));
        }

        let eval_dir = eval_manifest_path.parent();
        let mut symbols = Vec::with_capacity(eval_manifest.entries.len());
        for (e_idx, entry) in eval_manifest.entries.iter().enumerate() {
            let sym = entry.symbol.trim();
            validate_unsealed_identifier("manifest symbol", sym)?;
            symbols.push(sym.to_owned());
            let cfg_p = resolve_manifest_path(eval_dir, &entry.config_path);
            let tape_p = resolve_manifest_path(eval_dir, &entry.tape_path);
            let _ = check_regular_non_symlink_input(
                &cfg_p,
                &format!("window[{w_label}].entry[{e_idx}:{sym}].config_path"),
                Some(MAX_DOSSIER_JSON_BYTES),
            )?;
            let _ = check_regular_non_symlink_input(
                &tape_p,
                &format!("window[{w_label}].entry[{e_idx}:{sym}].tape_path"),
                None,
            )?;
            let (c_sha, c_len) = verify_optional_file_sha256(
                &format!("window[{w_label}].entry[{e_idx}:{sym}].config_sha256"),
                &cfg_p,
                entry.config_sha256.as_deref(),
            )?;
            if entry.config_sha256.is_some() {
                pinned_slot_count += 1;
            } else {
                unpinned_slot_count += 1;
            }
            input_digests.push(InputFileDigest {
                role: "symbol_config".to_owned(),
                logical_ref: format!("window[{w_label}].entry[{e_idx}:{sym}].config"),
                byte_len: c_len,
                sha256: c_sha,
            });
            let (t_sha, t_len) = verify_optional_file_sha256(
                &format!("window[{w_label}].entry[{e_idx}:{sym}].tape_sha256"),
                &tape_p,
                entry.tape_sha256.as_deref(),
            )?;
            ensure!(
                t_len > 0,
                "window[{w_label}].entry[{e_idx}:{sym}] tape '{}' is empty (0 bytes)",
                tape_p.display()
            );
            if entry.tape_sha256.is_some() {
                pinned_slot_count += 1;
            } else {
                unpinned_slot_count += 1;
            }
            input_digests.push(InputFileDigest {
                role: "symbol_tape".to_owned(),
                logical_ref: format!("window[{w_label}].entry[{e_idx}:{sym}].tape"),
                byte_len: t_len,
                sha256: t_sha,
            });
        }
        total_symbol_entries = total_symbol_entries.saturating_add(eval_manifest.entries.len());

        for sc in &spec.scenarios {
            let stressed_configs = sc.apply_to_configs(&eval_configs)?;
            ensure_dual_kernel_compatible(&stressed_configs)?;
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

        let (
            prior_symbol_count,
            prior_drain_end_ms,
            calibration_manifest_sha256,
            calibration_manifest_pinned,
            prior_manifest_min_m_cum_trials,
        ) = match wf.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => (None, None, None, false, None),
            WalkForwardCalibrationMode::PriorWindow => {
                let raw_cp = w
                    .calibration_manifest_path
                    .as_ref()
                    .context("missing calibration_manifest_path")?;
                let cp = resolve_manifest_path(spec_dir, raw_cp);
                let _ = check_regular_non_symlink_input(
                    &cp,
                    &format!("window[{w_label}].calibration_manifest_path"),
                    Some(MAX_DOSSIER_JSON_BYTES),
                )?;
                let (cp_sha, cp_len) = verify_optional_file_sha256(
                    &format!("window[{w_label}].calibration_manifest_sha256"),
                    &cp,
                    w.calibration_manifest_sha256.as_deref(),
                )?;
                let cp_pinned = w.calibration_manifest_sha256.is_some();
                if cp_pinned {
                    pinned_slot_count += 1;
                } else {
                    unpinned_slot_count += 1;
                }
                input_digests.push(InputFileDigest {
                    role: "calibration_manifest".to_owned(),
                    logical_ref: format!("window[{w_label}].calibration_manifest"),
                    byte_len: cp_len,
                    sha256: cp_sha.clone(),
                });
                let (prior_manifest, prior_configs) = preguard_and_load_manifest_and_configs(
                    &calib_label,
                    &cp,
                    &format!("window[{w_label}].prior"),
                )?;
                reconcile_evaluator_sha256(
                    &format!("window[{w_label}].calibration_manifest.evaluator_sha256"),
                    &mut consistent_eval_sha,
                    prior_manifest.evaluator_sha256.as_deref(),
                )?;
                if let Some(m) = prior_manifest.min_m_cum_trials {
                    ensure!(
                        m >= 1,
                        "window '{w_label}' prior calibration manifest min_m_cum_trials must be >= 1 when set"
                    );
                    effective_min_trials = Some(effective_min_trials.map_or(m, |cur| cur.max(m)));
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
                let prior_dir = cp.parent();
                for (e_idx, entry) in prior_manifest.entries.iter().enumerate() {
                    let sym = entry.symbol.trim();
                    validate_unsealed_identifier("prior manifest symbol", sym)?;
                    let cfg_p = resolve_manifest_path(prior_dir, &entry.config_path);
                    let tape_p = resolve_manifest_path(prior_dir, &entry.tape_path);
                    let _ = check_regular_non_symlink_input(
                        &cfg_p,
                        &format!("window[{w_label}].prior_entry[{e_idx}:{sym}].config_path"),
                        Some(MAX_DOSSIER_JSON_BYTES),
                    )?;
                    let _ = check_regular_non_symlink_input(
                        &tape_p,
                        &format!("window[{w_label}].prior_entry[{e_idx}:{sym}].tape_path"),
                        None,
                    )?;
                    let (c_sha, c_len) = verify_optional_file_sha256(
                        &format!("window[{w_label}].prior_entry[{e_idx}:{sym}].config_sha256"),
                        &cfg_p,
                        entry.config_sha256.as_deref(),
                    )?;
                    if entry.config_sha256.is_some() {
                        pinned_slot_count += 1;
                    } else {
                        unpinned_slot_count += 1;
                    }
                    input_digests.push(InputFileDigest {
                        role: "calibration_symbol_config".to_owned(),
                        logical_ref: format!("window[{w_label}].prior_entry[{e_idx}:{sym}].config"),
                        byte_len: c_len,
                        sha256: c_sha,
                    });
                    let (t_sha, t_len) = verify_optional_file_sha256(
                        &format!("window[{w_label}].prior_entry[{e_idx}:{sym}].tape_sha256"),
                        &tape_p,
                        entry.tape_sha256.as_deref(),
                    )?;
                    ensure!(
                        t_len > 0,
                        "window[{w_label}].prior_entry[{e_idx}:{sym}] tape '{}' is empty (0 bytes)",
                        tape_p.display()
                    );
                    if entry.tape_sha256.is_some() {
                        pinned_slot_count += 1;
                    } else {
                        unpinned_slot_count += 1;
                    }
                    input_digests.push(InputFileDigest {
                        role: "calibration_symbol_tape".to_owned(),
                        logical_ref: format!("window[{w_label}].prior_entry[{e_idx}:{sym}].tape"),
                        byte_len: t_len,
                        sha256: t_sha,
                    });
                }
                (
                    Some(prior_manifest.entries.len()),
                    Some(max_prior_drain),
                    Some(cp_sha),
                    cp_pinned,
                    prior_manifest.min_m_cum_trials,
                )
            }
        };

        window_summaries.push(LintWindowSummary {
            window_label: w_label.to_owned(),
            symbol_count: eval_manifest.entries.len(),
            symbols,
            eval_start_ms,
            eval_end_ms,
            drain_end_ms,
            prior_symbol_count,
            prior_drain_end_ms,
            manifest_sha256: m_sha,
            manifest_pinned,
            calibration_manifest_sha256,
            calibration_manifest_pinned,
            eval_manifest_min_m_cum_trials: eval_manifest.min_m_cum_trials,
            prior_manifest_min_m_cum_trials,
        });
    }

    let (verified_evaluator_binary_sha256, evaluator_binary_verified) = if let Some(bin_path) =
        evaluator_binary_path
    {
        let _ = check_regular_non_symlink_input(bin_path, "verify_evaluator_binary", None)?;
        let expected_eval = top_level_eval_sha.as_deref().context(
            "--verify-evaluator-binary requires top-level stress_spec.evaluator_sha256 to be set",
        )?;
        let (actual_bin_sha, _) = compute_file_sha256(bin_path)?;
        ensure!(
            actual_bin_sha == expected_eval,
            "evaluator binary '{}' SHA-256 mismatch: expected={expected_eval} actual={actual_bin_sha}",
            bin_path.display()
        );
        (Some(actual_bin_sha), true)
    } else {
        (None, false)
    };

    let baseline_is_zero_stress = spec.scenarios[0].is_zero_stress();
    let mut fee_only_scenario_count = 0_usize;
    let mut latency_only_scenario_count = 0_usize;
    let mut combined_scenario_count = 0_usize;
    let mut zero_shock_extra_scenario_count = 0_usize;
    let mut max_extra_fee_bps = spec.scenarios[0].extra_fee_bps_per_leg;
    let mut max_total_delay_ms = total_scenario_delay_ms(&spec.scenarios[0]);

    for sc in spec.scenarios.iter().skip(1) {
        let fee = sc.extra_fee_bps_per_leg;
        let delay = total_scenario_delay_ms(sc);
        if fee > max_extra_fee_bps {
            max_extra_fee_bps = fee;
        }
        if delay > max_total_delay_ms {
            max_total_delay_ms = delay;
        }
        match (fee > 0.0, delay > 0) {
            (true, false) => fee_only_scenario_count += 1,
            (false, true) => latency_only_scenario_count += 1,
            (true, true) => combined_scenario_count += 1,
            (false, false) => zero_shock_extra_scenario_count += 1,
        }
    }

    let eff_promo = wf.promotion_policy.unwrap_or_default();
    let promotion_summary = LintPromotionPolicySummary {
        explicitly_configured: wf.promotion_policy.is_some(),
        min_windows: eff_promo.min_windows,
        min_breakeven_extra_bps: eff_promo.min_breakeven_extra_bps,
        max_total_orphans: eff_promo.max_total_orphans,
        min_dsr_prob: eff_promo.min_dsr_prob,
        has_pbo_gate: eff_promo.max_pbo.is_some(),
        has_window_concentration_gate: eff_promo.max_top_window_share.is_some(),
        has_symbol_concentration_gate: eff_promo.max_top_symbol_share.is_some(),
        has_fdr_or_fwer_gate: eff_promo.max_by_fdr_q.is_some()
            || eff_promo.max_holm_fwer_p.is_some(),
    };
    let eff_elast = spec.elasticity_policy.unwrap_or_default();
    let elasticity_summary = LintElasticityPolicySummary {
        explicitly_configured: spec.elasticity_policy.is_some(),
        has_equity_retention_gate: eff_elast.min_stress_equity_retention.is_some(),
        has_drawdown_amplification_gate: eff_elast.max_stress_drawdown_amplification.is_some(),
    };

    let inputs_bundle_sha256 = compute_inputs_bundle_sha256(&input_digests);
    let pin_slot_count = pinned_slot_count + unpinned_slot_count;

    let mut report = StressSpecLintReport {
        schema_version: STRESS_SPEC_LINT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        cohort_label: trimmed_cohort.to_owned(),
        calibration_mode: wf.calibration_mode,
        target_arm: spec.target_arm.as_ref().map(|s| s.trim().to_owned()),
        policy,
        ready_for_replay_execution: false,
        blocking_reasons: Vec::new(),
        spec_sha256,
        inputs_bundle_sha256,
        declared_evaluator_sha256: top_level_eval_sha,
        verified_evaluator_binary_sha256,
        evaluator_binary_verified,
        top_level_min_m_cum_trials: spec.min_m_cum_trials,
        effective_min_m_cum_trials: effective_min_trials,
        window_count: window_summaries.len(),
        total_symbol_entries,
        scenario_count: spec.scenarios.len(),
        baseline_is_zero_stress,
        fee_only_scenario_count,
        latency_only_scenario_count,
        combined_scenario_count,
        zero_shock_extra_scenario_count,
        max_extra_fee_bps,
        max_total_delay_ms,
        pin_slot_count,
        pinned_slot_count,
        unpinned_slot_count,
        promotion_summary,
        elasticity_summary,
        window_summaries,
        input_digests,
        spec_lint_sha256: String::new(),
    };
    report.blocking_reasons = evaluate_lint_blocking_reasons(&report);
    report.ready_for_replay_execution = report.blocking_reasons.is_empty();

    let mut val = serde_json::to_value(&report)?;
    stabilize_json_value_floats(&mut val);
    let mut stabilized: StressSpecLintReport =
        serde_json::from_value(val).context("round-trip float-stabilized stress spec lint")?;
    stabilized.blocking_reasons = evaluate_lint_blocking_reasons(&stabilized);
    stabilized.ready_for_replay_execution = stabilized.blocking_reasons.is_empty();
    stabilized.spec_lint_sha256 = compute_canonical_spec_lint_sha256(&stabilized)?;
    verify_spec_lint_digest(&stabilized)?;
    Ok(stabilized)
}
