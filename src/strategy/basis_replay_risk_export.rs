//! Verified dossier-to-offline risk-cap patch exporter (`Milestone 34B`).
//!
//! Bridges a cryptographically and semantically verified [`WalkForwardPromotionDossier`] to an
//! auditable, tamper-evident offline [`VerifiedRiskCapPatch`] JSON artifact combining:
//! - the chronologically latest baseline walk-forward window's verified [`BasisPortfolioCapRequest`]
//!   & [`BasisPortfolioCapPlan`] (re-solved from `request` and verified against `plan`), and
//! - a conservative cross-window risk-cap envelope (per-symbol minimum notional cap, minimum clip,
//!   maximum sigma, and dispersion stability ratio across all `K` walk-forward windows).
//!
//! Strictly offline: EVERY exported patch permanently stamps `live_authorized: false` and
//! `requires_explicit_operator_review: true`, never deploys, never touches sealed holdouts
//! (`W22`, `W28`, `W41–W46`), and fails closed unless `joint_verdict == RETAIN` (or the caller
//! explicitly requests a diagnostic non-retain export via `--allow-non-retain`).

use super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::dossier::{
    WalkForwardPromotionDossier, hex_lower, load_and_verify_dossier_with_options,
    stabilize_json_value_floats, validate_optional_sha256_hex, verify_dossier_digest,
};
use super::promotion::PromotionVerdict;
use super::walkforward::WalkForwardCalibrationMode;
use super::*;
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapPlan, BasisPortfolioCapRequest, allocate_basis_portfolio_caps,
};
use crate::strategy::portfolio_risk_apply::canonical_risk_base_symbol;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Schema version tag embedded in every serialized [`VerifiedRiskCapPatch`].
pub const RISK_CAP_PATCH_SCHEMA_VERSION: &str = "alephtx_risk_cap_patch_v1";

const EXPORT_RISK_CAPS_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-export-risk-caps [--expected-dossier-sha256 <HEX64>] [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--allow-non-retain] [--out <PATCH_JSON>] <DOSSIER_JSON>";

/// Per-symbol cross-window conservative risk-cap summary aggregated across all baseline
/// walk-forward calibration windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConservativeSymbolRiskCap {
    pub symbol: String,
    pub windows_present: usize,
    pub min_max_notional_usd: f64,
    pub max_max_notional_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_max_notional_usd: Option<f64>,
    pub min_clip_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_clip_usd: Option<f64>,
    pub max_sigma_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_sigma_bps: Option<f64>,
    /// Ratio `max_max_notional_usd / min_max_notional_usd` (`>= 1.0`) quantifying cap stability
    /// across walk-forward calibration windows.
    pub notional_cap_dispersion_ratio: f64,
}

/// Tamper-evident, strictly offline risk-cap review patch exported from a verified
/// [`WalkForwardPromotionDossier`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedRiskCapPatch {
    pub schema_version: String,
    /// Permanently `false` (strictly offline review artifact; live deployment requires explicit
    /// operator authorization and change control).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    /// `"RETAIN_VERIFIED"` or `"DIAGNOSTIC_NON_RETAIN"`.
    pub promotion_status: String,
    pub source_cohort_label: String,
    pub evaluated_target_arm: String,
    pub joint_verdict: PromotionVerdict,
    pub effective_trials_count: u64,
    pub calibration_mode: WalkForwardCalibrationMode,
    pub source_dossier_sha256: String,
    pub source_inputs_bundle_sha256: String,
    pub spec_inputs_reverified: bool,
    pub window_count: usize,
    pub latest_window_label: String,
    pub latest_calibration_start_ms: u64,
    pub latest_calibration_end_ms: u64,
    pub latest_window_cap_request: BasisPortfolioCapRequest,
    pub latest_window_cap_plan: BasisPortfolioCapPlan,
    pub conservative_total_cap_usd: f64,
    pub conservative_allocated_total_usd: f64,
    pub symbols_consistent_across_all_windows: bool,
    pub conservative_symbol_caps: Vec<ConservativeSymbolRiskCap>,
    pub patch_sha256: String,
}

fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn verify_plan_matches_request(
    label: &str,
    request: &BasisPortfolioCapRequest,
    plan: &BasisPortfolioCapPlan,
) -> Result<()> {
    let solved = allocate_basis_portfolio_caps(request)
        .map_err(|e| anyhow::anyhow!("{label}: invalid BasisPortfolioCapRequest: {e}"))?;
    ensure!(
        f64_close(plan.total_cap_usd, solved.total_cap_usd)
            && f64_close(plan.allocated_total_usd, solved.allocated_total_usd)
            && f64_close(plan.stress_rho_floor, solved.stress_rho_floor)
            && f64_close(plan.base_portfolio_vol_bps, solved.base_portfolio_vol_bps)
            && f64_close(
                plan.stressed_portfolio_vol_bps,
                solved.stressed_portfolio_vol_bps
            )
            && f64_close(plan.vol_stress_multiplier, solved.vol_stress_multiplier)
            && f64_close(
                plan.max_stressed_risk_contribution,
                solved.max_stressed_risk_contribution
            )
            && plan.stressed_corr.len() == solved.stressed_corr.len()
            && plan
                .stressed_corr
                .iter()
                .zip(solved.stressed_corr.iter())
                .all(|(r1, r2)| {
                    r1.len() == r2.len() && r1.iter().zip(r2.iter()).all(|(&x, &y)| f64_close(x, y))
                })
            && plan.allocations.len() == solved.allocations.len()
            && plan
                .allocations
                .iter()
                .zip(solved.allocations.iter())
                .all(|(a, b)| {
                    a.symbol == b.symbol
                        && f64_close(a.sigma_bps, b.sigma_bps)
                        && f64_close(a.inverse_vol_weight, b.inverse_vol_weight)
                        && f64_close(a.weight, b.weight)
                        && f64_close(a.max_notional_usd, b.max_notional_usd)
                        && f64_close(a.clip_usd, b.clip_usd)
                        && f64_close(a.base_risk_contribution, b.base_risk_contribution)
                        && f64_close(a.stressed_risk_contribution, b.stressed_risk_contribution)
                }),
        "{label}: stored BasisPortfolioCapPlan is inconsistent with BasisPortfolioCapRequest"
    );
    Ok(())
}

pub(super) fn compute_canonical_patch_sha256(patch: &VerifiedRiskCapPatch) -> Result<String> {
    let mut canonical = patch.clone();
    canonical.patch_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical risk cap patch")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn stabilize_patch_json_roundtrip(patch: &mut VerifiedRiskCapPatch) -> Result<()> {
    let mut val =
        serde_json::to_value(&*patch).context("serialize risk cap patch for stabilization")?;
    stabilize_json_value_floats(&mut val);
    *patch = serde_json::from_value(val).context("deserialize stabilized risk cap patch")?;
    let bytes = serde_json::to_vec(&*patch).context("re-serialize stabilized risk cap patch")?;
    let reparsed: VerifiedRiskCapPatch =
        serde_json::from_slice(&bytes).context("re-parse stabilized risk cap patch")?;
    ensure!(
        reparsed == *patch,
        "risk cap patch failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

/// Cryptographically and semantically verify a serialized [`VerifiedRiskCapPatch`].
pub fn verify_risk_cap_patch_digest(patch: &VerifiedRiskCapPatch) -> Result<()> {
    ensure!(
        patch.schema_version == RISK_CAP_PATCH_SCHEMA_VERSION,
        "unsupported risk cap patch schema_version '{}'",
        patch.schema_version
    );
    ensure!(
        !patch.live_authorized && patch.requires_explicit_operator_review,
        "risk cap patch must remain offline-only (live_authorized=false, requires_explicit_operator_review=true)"
    );
    let expected_status = if patch.joint_verdict == PromotionVerdict::Retain
        && patch.symbols_consistent_across_all_windows
    {
        "RETAIN_VERIFIED"
    } else {
        "DIAGNOSTIC_NON_RETAIN"
    };
    ensure!(
        patch.promotion_status == expected_status,
        "risk cap patch promotion_status '{}' inconsistent with joint_verdict {} and symbol consistency",
        patch.promotion_status,
        patch.joint_verdict.as_str()
    );
    validate_unsealed_identifier("patch.source_cohort_label", &patch.source_cohort_label)?;
    validate_unsealed_identifier("patch.latest_window_label", &patch.latest_window_label)?;
    validate_optional_sha256_hex(
        "patch.source_dossier_sha256",
        Some(&patch.source_dossier_sha256),
    )?;
    validate_optional_sha256_hex(
        "patch.source_inputs_bundle_sha256",
        Some(&patch.source_inputs_bundle_sha256),
    )?;
    validate_optional_sha256_hex("patch.patch_sha256", Some(&patch.patch_sha256))?;
    ensure!(
        patch.window_count >= 1 && !patch.conservative_symbol_caps.is_empty(),
        "risk cap patch requires >= 1 window and >= 1 conservative symbol cap"
    );
    ensure!(
        patch.latest_calibration_start_ms < patch.latest_calibration_end_ms,
        "risk cap patch latest calibration window bounds are invalid"
    );
    verify_plan_matches_request(
        "risk_cap_patch.latest_window",
        &patch.latest_window_cap_request,
        &patch.latest_window_cap_plan,
    )?;
    ensure!(
        patch.conservative_total_cap_usd.is_finite()
            && patch.conservative_total_cap_usd > 0.0
            && patch.conservative_total_cap_usd
                <= patch.latest_window_cap_plan.total_cap_usd + 1e-6
            && patch.conservative_allocated_total_usd.is_finite()
            && patch.conservative_allocated_total_usd > 0.0
            && patch.conservative_allocated_total_usd <= patch.conservative_total_cap_usd + 1e-6,
        "risk cap patch conservative portfolio totals are invalid"
    );
    let mut latest_by_sym: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
    for alloc in &patch.latest_window_cap_plan.allocations {
        let canon = canonical_risk_base_symbol(&alloc.symbol);
        let key = if canon.is_empty() {
            alloc.symbol.trim().to_ascii_uppercase()
        } else {
            canon
        };
        validate_unsealed_identifier("patch.latest_window_cap_plan.symbol", &key)?;
        ensure!(
            latest_by_sym
                .insert(
                    key.clone(),
                    (alloc.max_notional_usd, alloc.clip_usd, alloc.sigma_bps),
                )
                .is_none(),
            "duplicate canonical symbol '{key}' in latest_window_cap_plan"
        );
    }
    let mut prev_sym: Option<&str> = None;
    let mut sum_min_notional = 0.0_f64;
    let mut all_present = true;
    let mut seen_latest_syms = BTreeSet::new();
    for cap in &patch.conservative_symbol_caps {
        validate_unsealed_identifier("patch.conservative_symbol_caps.symbol", &cap.symbol)?;
        if let Some(prev) = prev_sym {
            ensure!(
                cap.symbol.as_str() > prev,
                "risk cap patch conservative_symbol_caps must be strictly sorted and unique"
            );
        }
        prev_sym = Some(cap.symbol.as_str());
        ensure!(
            cap.windows_present >= 1
                && cap.windows_present <= patch.window_count
                && cap.min_max_notional_usd.is_finite()
                && cap.min_max_notional_usd > 0.0
                && cap.max_max_notional_usd.is_finite()
                && cap.max_max_notional_usd + 1e-9 >= cap.min_max_notional_usd
                && cap.min_clip_usd.is_finite()
                && cap.min_clip_usd > 0.0
                && cap.min_clip_usd <= cap.min_max_notional_usd + 1e-9
                && cap.max_sigma_bps.is_finite()
                && cap.max_sigma_bps > 0.0
                && cap.notional_cap_dispersion_ratio.is_finite()
                && cap.notional_cap_dispersion_ratio >= 1.0 - 1e-9,
            "invalid conservative symbol cap entry for '{}'",
            cap.symbol
        );
        match latest_by_sym.get(&cap.symbol) {
            Some(&(l_not, l_clip, l_sig)) => {
                seen_latest_syms.insert(cap.symbol.clone());
                ensure!(
                    cap.latest_max_notional_usd
                        .is_some_and(|v| f64_close(v, l_not))
                        && cap.latest_clip_usd.is_some_and(|v| f64_close(v, l_clip))
                        && cap.latest_sigma_bps.is_some_and(|v| f64_close(v, l_sig))
                        && cap.min_max_notional_usd <= l_not + 1e-9
                        && l_not <= cap.max_max_notional_usd + 1e-9
                        && cap.min_clip_usd <= l_clip + 1e-9
                        && l_sig <= cap.max_sigma_bps + 1e-9,
                    "conservative_symbol_caps['{}'] latest fields are inconsistent with latest_window_cap_plan",
                    cap.symbol
                );
            }
            None => {
                ensure!(
                    cap.latest_max_notional_usd.is_none()
                        && cap.latest_clip_usd.is_none()
                        && cap.latest_sigma_bps.is_none()
                        && cap.windows_present < patch.window_count,
                    "conservative_symbol_caps['{}'] claims latest values despite absence from latest_window_cap_plan",
                    cap.symbol
                );
            }
        }
        let expected_ratio = cap.max_max_notional_usd / cap.min_max_notional_usd;
        ensure!(
            f64_close(cap.notional_cap_dispersion_ratio, expected_ratio),
            "notional_cap_dispersion_ratio mismatch for '{}'",
            cap.symbol
        );
        if cap.windows_present != patch.window_count {
            all_present = false;
        }
        sum_min_notional += cap.min_max_notional_usd;
    }
    ensure!(
        seen_latest_syms.len() == latest_by_sym.len(),
        "latest_window_cap_plan contains symbol(s) missing from conservative_symbol_caps"
    );
    ensure!(
        patch.symbols_consistent_across_all_windows == all_present,
        "symbols_consistent_across_all_windows flag inconsistent with conservative_symbol_caps"
    );
    if patch.promotion_status == "RETAIN_VERIFIED" {
        ensure!(
            patch.symbols_consistent_across_all_windows,
            "RETAIN_VERIFIED risk cap patch requires consistent symbols across all windows"
        );
    }
    let expected_alloc = sum_min_notional.min(patch.conservative_total_cap_usd);
    ensure!(
        f64_close(patch.conservative_allocated_total_usd, expected_alloc),
        "conservative_allocated_total_usd ({}) does not match expected ({expected_alloc})",
        patch.conservative_allocated_total_usd
    );
    let expected_sha = compute_canonical_patch_sha256(patch)?;
    ensure!(
        patch.patch_sha256 == expected_sha,
        "risk cap patch_sha256 mismatch: stored={} recomputed={expected_sha}",
        patch.patch_sha256
    );
    Ok(())
}

struct SymbolAcc {
    windows_present: usize,
    min_notional: f64,
    max_notional: f64,
    min_clip: f64,
    max_sigma: f64,
}

/// Export a tamper-evident offline [`VerifiedRiskCapPatch`] from a verified
/// [`WalkForwardPromotionDossier`]. Re-runs [`verify_dossier_digest`] and re-solves every
/// baseline walk-forward window's [`BasisPortfolioCapRequest`] against its stored
/// [`BasisPortfolioCapPlan`].
pub fn export_verified_risk_cap_patch(
    dossier: &WalkForwardPromotionDossier,
    spec_inputs_reverified: bool,
    allow_non_retain: bool,
) -> Result<VerifiedRiskCapPatch> {
    verify_dossier_digest(dossier)?;
    ensure!(
        dossier.all_scenarios_parity_passed && dossier.all_scenarios_conservation_passed,
        "cannot export risk caps from dossier '{}' with failed parity or conservation",
        dossier.cohort_label
    );
    if !allow_non_retain {
        ensure!(
            dossier.joint_verdict == PromotionVerdict::Retain && dossier.stress_survived_all,
            "refusing to export risk caps from non-RETAIN dossier '{}' (joint_verdict={}, stress_survived_all={}, blocking_reasons={:?}); pass --allow-non-retain only for offline diagnostics",
            dossier.cohort_label,
            dossier.joint_verdict.as_str(),
            dossier.stress_survived_all,
            dossier.blocking_reasons
        );
    }

    let baseline_wf = &dossier.stress_report.scenarios[0].walkforward;
    let k = baseline_wf.windows.len();
    ensure!(k >= 1, "dossier baseline walkforward contains zero windows");

    let mut prev_eval_end: Option<u64> = None;
    let mut conservative_total_cap_usd = f64::INFINITY;
    let mut by_sym: BTreeMap<String, SymbolAcc> = BTreeMap::new();

    for (w_idx, w) in baseline_wf.windows.iter().enumerate() {
        ensure!(
            w.eval_start_ms < w.eval_end_ms && w.eval_end_ms <= w.drain_end_ms,
            "window '{}' has invalid evaluation/drain bounds",
            w.window_label
        );
        if let Some(prev_end) = prev_eval_end {
            ensure!(
                w.eval_start_ms >= prev_end,
                "baseline walkforward windows are not chronologically non-overlapping at '{}'",
                w.window_label
            );
        }
        prev_eval_end = Some(w.eval_end_ms);
        ensure!(
            w.calibration.calibration_start_ms < w.calibration.calibration_end_ms
                && w.calibration.calibration_end_ms <= w.eval_start_ms,
            "window '{}' calibration cutoff violates causality ({}..{} vs eval_start {})",
            w.window_label,
            w.calibration.calibration_start_ms,
            w.calibration.calibration_end_ms,
            w.eval_start_ms
        );
        verify_plan_matches_request(
            &format!("window[{w_idx}:{}]", w.window_label),
            &w.calibration.request,
            &w.calibration.plan,
        )?;
        conservative_total_cap_usd =
            conservative_total_cap_usd.min(w.calibration.plan.total_cap_usd);

        let mut seen_in_window = BTreeSet::new();
        for alloc in &w.calibration.plan.allocations {
            let canon = canonical_risk_base_symbol(&alloc.symbol);
            let key = if canon.is_empty() {
                alloc.symbol.trim().to_ascii_uppercase()
            } else {
                canon
            };
            validate_unsealed_identifier("calibration.plan.allocation.symbol", &key)?;
            ensure!(
                seen_in_window.insert(key.clone()),
                "duplicate canonical symbol '{key}' in calibration plan for window '{}'",
                w.window_label
            );
            by_sym
                .entry(key)
                .and_modify(|acc| {
                    acc.windows_present += 1;
                    acc.min_notional = acc.min_notional.min(alloc.max_notional_usd);
                    acc.max_notional = acc.max_notional.max(alloc.max_notional_usd);
                    acc.min_clip = acc.min_clip.min(alloc.clip_usd);
                    acc.max_sigma = acc.max_sigma.max(alloc.sigma_bps);
                })
                .or_insert(SymbolAcc {
                    windows_present: 1,
                    min_notional: alloc.max_notional_usd,
                    max_notional: alloc.max_notional_usd,
                    min_clip: alloc.clip_usd,
                    max_sigma: alloc.sigma_bps,
                });
        }
    }

    let latest = baseline_wf
        .windows
        .last()
        .context("missing latest baseline walkforward window")?;
    let mut latest_by_sym: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
    for alloc in &latest.calibration.plan.allocations {
        let canon = canonical_risk_base_symbol(&alloc.symbol);
        let key = if canon.is_empty() {
            alloc.symbol.trim().to_ascii_uppercase()
        } else {
            canon
        };
        latest_by_sym.insert(
            key,
            (alloc.max_notional_usd, alloc.clip_usd, alloc.sigma_bps),
        );
    }

    let symbols_consistent_across_all_windows =
        !by_sym.is_empty() && by_sym.values().all(|acc| acc.windows_present == k);
    if !allow_non_retain {
        ensure!(
            symbols_consistent_across_all_windows,
            "cannot export RETAIN risk cap patch when calibrated symbol universe varies across walk-forward windows"
        );
    }

    let mut conservative_symbol_caps = Vec::with_capacity(by_sym.len());
    let mut sum_min_notional = 0.0_f64;
    for (sym, acc) in by_sym {
        let (latest_not, latest_clip, latest_sig) = match latest_by_sym.get(&sym) {
            Some(&(n, c, s)) => (Some(n), Some(c), Some(s)),
            None => (None, None, None),
        };
        let dispersion = acc.max_notional / acc.min_notional;
        ensure!(
            dispersion.is_finite() && dispersion >= 1.0 - 1e-12,
            "invalid cap dispersion ratio for symbol '{sym}'"
        );
        sum_min_notional += acc.min_notional;
        conservative_symbol_caps.push(ConservativeSymbolRiskCap {
            symbol: sym,
            windows_present: acc.windows_present,
            min_max_notional_usd: acc.min_notional,
            max_max_notional_usd: acc.max_notional,
            latest_max_notional_usd: latest_not,
            min_clip_usd: acc.min_clip,
            latest_clip_usd: latest_clip,
            max_sigma_bps: acc.max_sigma,
            latest_sigma_bps: latest_sig,
            notional_cap_dispersion_ratio: dispersion.max(1.0),
        });
    }

    let promotion_status = if dossier.joint_verdict == PromotionVerdict::Retain
        && symbols_consistent_across_all_windows
    {
        "RETAIN_VERIFIED".to_owned()
    } else {
        "DIAGNOSTIC_NON_RETAIN".to_owned()
    };

    let mut patch = VerifiedRiskCapPatch {
        schema_version: RISK_CAP_PATCH_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        promotion_status,
        source_cohort_label: dossier.cohort_label.clone(),
        evaluated_target_arm: dossier.evaluated_target_arm.clone(),
        joint_verdict: dossier.joint_verdict,
        effective_trials_count: dossier.effective_trials_count,
        calibration_mode: baseline_wf.calibration_mode,
        source_dossier_sha256: dossier.dossier_sha256.clone(),
        source_inputs_bundle_sha256: dossier.inputs_bundle_sha256.clone(),
        spec_inputs_reverified,
        window_count: k,
        latest_window_label: latest.window_label.clone(),
        latest_calibration_start_ms: latest.calibration.calibration_start_ms,
        latest_calibration_end_ms: latest.calibration.calibration_end_ms,
        latest_window_cap_request: latest.calibration.request.clone(),
        latest_window_cap_plan: latest.calibration.plan.clone(),
        conservative_total_cap_usd,
        conservative_allocated_total_usd: sum_min_notional.min(conservative_total_cap_usd),
        symbols_consistent_across_all_windows,
        conservative_symbol_caps,
        patch_sha256: String::new(),
    };
    stabilize_patch_json_roundtrip(&mut patch)?;
    patch.patch_sha256 = compute_canonical_patch_sha256(&patch)?;
    verify_risk_cap_patch_digest(&patch)?;
    Ok(patch)
}

#[derive(Debug, Clone)]
struct ExportRiskCapsCliArgs {
    dossier_json: PathBuf,
    expected_dossier_sha256: Option<String>,
    expected_inputs_sha256: Option<String>,
    verify_spec_inputs: Option<PathBuf>,
    allow_non_retain: bool,
    out: Option<PathBuf>,
}

fn parse_export_risk_caps_cli_args(args: &[String]) -> Result<ExportRiskCapsCliArgs> {
    let mut dossier_json: Option<PathBuf> = None;
    let mut expected_dossier_sha256: Option<String> = None;
    let mut expected_inputs_sha256: Option<String> = None;
    let mut verify_spec_inputs: Option<PathBuf> = None;
    let mut allow_non_retain = false;
    let mut out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--expected-dossier-sha256=") {
            ensure!(
                expected_dossier_sha256.is_none(),
                "duplicate --expected-dossier-sha256 flag"
            );
            expected_dossier_sha256 = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-dossier-sha256" {
            ensure!(
                expected_dossier_sha256.is_none(),
                "duplicate --expected-dossier-sha256 flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!(
                    "--expected-dossier-sha256 requires a hex64 digest; {EXPORT_RISK_CAPS_CLI_USAGE}"
                )
            })?;
            expected_dossier_sha256 = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--expected-inputs-sha256=") {
            ensure!(
                expected_inputs_sha256.is_none(),
                "duplicate --expected-inputs-sha256 flag"
            );
            expected_inputs_sha256 = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-inputs-sha256" {
            ensure!(
                expected_inputs_sha256.is_none(),
                "duplicate --expected-inputs-sha256 flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!(
                    "--expected-inputs-sha256 requires a hex64 digest; {EXPORT_RISK_CAPS_CLI_USAGE}"
                )
            })?;
            expected_inputs_sha256 = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--verify-spec-inputs=") {
            ensure!(
                verify_spec_inputs.is_none(),
                "duplicate --verify-spec-inputs flag"
            );
            ensure!(
                !raw.trim().is_empty(),
                "--verify-spec-inputs path cannot be empty"
            );
            verify_spec_inputs = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--verify-spec-inputs" {
            ensure!(
                verify_spec_inputs.is_none(),
                "duplicate --verify-spec-inputs flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--verify-spec-inputs requires a path; {EXPORT_RISK_CAPS_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--verify-spec-inputs path cannot be empty"
            );
            verify_spec_inputs = Some(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--out=") {
            ensure!(out.is_none(), "duplicate --out flag");
            ensure!(!raw.trim().is_empty(), "--out path cannot be empty");
            out = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--out" {
            ensure!(out.is_none(), "duplicate --out flag");
            let raw = args
                .get(idx + 1)
                .with_context(|| format!("--out requires a path; {EXPORT_RISK_CAPS_CLI_USAGE}"))?;
            ensure!(!raw.trim().is_empty(), "--out path cannot be empty");
            out = Some(PathBuf::from(raw));
            idx += 2;
        } else if arg == "--allow-non-retain" {
            allow_non_retain = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-export-risk-caps flag '{arg}'; {EXPORT_RISK_CAPS_CLI_USAGE}"
            );
        } else {
            ensure!(
                dossier_json.is_none(),
                "unexpected extra positional argument '{arg}'; {EXPORT_RISK_CAPS_CLI_USAGE}"
            );
            dossier_json = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let dossier_json = dossier_json
        .with_context(|| format!("missing DOSSIER_JSON; {EXPORT_RISK_CAPS_CLI_USAGE}"))?;
    validate_optional_sha256_hex(
        "--expected-dossier-sha256",
        expected_dossier_sha256.as_deref(),
    )?;
    validate_optional_sha256_hex(
        "--expected-inputs-sha256",
        expected_inputs_sha256.as_deref(),
    )?;
    Ok(ExportRiskCapsCliArgs {
        dossier_json,
        expected_dossier_sha256,
        expected_inputs_sha256,
        verify_spec_inputs,
        allow_non_retain,
        out,
    })
}

/// Execute `cross_venue basis-portfolio-export-risk-caps [--expected-dossier-sha256 <HEX64>]
/// [--expected-inputs-sha256 <HEX64>] [--verify-spec-inputs <STRESS_SPEC>] [--allow-non-retain]
/// [--out <PATCH_JSON>] <DOSSIER_JSON>` (`Milestone 34B`).
pub fn run_portfolio_export_risk_caps_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_export_risk_caps_cli_args(args)?;
    if let Some(out_path) = &parsed.out {
        validate_unsealed_path("out", out_path)?;
    }
    let (dossier, spec_inputs_reverified) = load_and_verify_dossier_with_options(
        &parsed.dossier_json,
        parsed.expected_dossier_sha256.as_deref(),
        parsed.expected_inputs_sha256.as_deref(),
        parsed.verify_spec_inputs.as_deref(),
    )?;
    let patch =
        export_verified_risk_cap_patch(&dossier, spec_inputs_reverified, parsed.allow_non_retain)?;
    let out_json = serde_json::to_value(&patch)?;
    if let Some(out_path) = &parsed.out {
        let mut pretty = serde_json::to_string_pretty(&patch)?;
        pretty.push('\n');
        write_artifact_file(out_path, &pretty, "out")?;
    }
    Ok(out_json)
}
