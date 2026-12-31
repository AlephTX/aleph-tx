//! Unified cryptographically-hashed offline promotion dossier uniting causal multi-window
//! walk-forward calibration (`M28`/`M29`), multiple-testing DSR + paired circular block bootstrap
//! (`M30`), purged CSCV/PBO (`M31A`), and in-memory Attack-5 cost & execution-latency stress
//! survival (`M31B`) into a single tamper-evident audit artifact (`Milestone 32A`).
//!
//! Strictly offline, zero network I/O, zero `.unwrap()`/`.expect()`, fail-closed on sealed
//! holdouts (`W22`, `W28`, `W41–W46`), declared SHA-256 input mismatches, stressed baseline
//! anchors, or tampered dossier receipts.

#[path = "basis_replay_dossier_cli.rs"]
mod cli;
#[path = "basis_replay_dossier_verify.rs"]
mod verify;
use super::ablation::ParityTolerance;
use super::ablation::guard::{validate_unsealed_identifier, validate_unsealed_path};
use super::promotion::{PromotionVerdict, WalkForwardPromotionOverrides};
use super::stress::{
    WalkForwardStressReport, WalkForwardStressSpec,
    run_walkforward_stress_from_spec_file_with_elasticity,
};
use super::walkforward::{WalkForwardCalibrationMode, load_manifest_and_configs};
use super::*;
pub(super) use cli::{
    MAX_DOSSIER_JSON_BYTES, load_and_verify_dossier_with_options,
    reject_symlink_and_check_regular_file,
};
pub use cli::{run_portfolio_dossier_cli_args, run_portfolio_verify_dossier_cli_args};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Read as _;
pub use verify::verify_dossier_digest;

/// Schema version tag embedded in every serialized [`WalkForwardPromotionDossier`].
pub const PROMOTION_DOSSIER_SCHEMA_VERSION: &str = "alephtx_promotion_dossier_v1";

/// Validate that an optional SHA-256 digest field is an exact 64-character ASCII hexadecimal
/// string when present.
pub(super) fn validate_optional_sha256_hex(label: &str, opt: Option<&str>) -> Result<()> {
    let Some(raw) = opt else {
        return Ok(());
    };
    let trimmed = raw.trim();
    ensure!(
        trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
        "{label} must be a 64-character hexadecimal SHA-256 digest, got '{}'",
        trimmed
    );
    Ok(())
}

/// Stream-hash an on-disk regular file using O(1) memory (`64 KiB` buffer) and return
/// `(lowercase_hex_sha256, byte_len)`.
pub(super) fn compute_file_sha256(path: &Path) -> Result<(String, u64)> {
    ensure!(
        path.is_file(),
        "cannot hash '{}' because it does not exist or is not a regular file",
        path.display()
    );
    let file = File::open(path)
        .with_context(|| format!("open '{}' for SHA-256 hashing", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total_bytes = 0_u64;
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("read '{}' for SHA-256 hashing", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_bytes = total_bytes.saturating_add(n as u64);
    }
    Ok((hex_lower(&hasher.finalize()), total_bytes))
}

/// Hash a file and, if an expected SHA-256 hex digest is provided, fail closed on mismatch.
pub(super) fn verify_optional_file_sha256(
    label: &str,
    path: &Path,
    expected: Option<&str>,
) -> Result<(String, u64)> {
    validate_optional_sha256_hex(label, expected)?;
    let (actual, byte_len) = compute_file_sha256(path)?;
    if let Some(exp) = expected {
        let exp_norm = exp.trim().to_ascii_lowercase();
        ensure!(
            actual == exp_norm,
            "{label} SHA-256 mismatch for '{}': expected={exp_norm} actual={actual}",
            path.display()
        );
    }
    Ok((actual, byte_len))
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Cryptographic provenance record for one offline input file consumed by the promotion dossier.
/// Uses portable logical references (never leaks host-specific absolute directory prefixes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputFileDigest {
    pub role: String,
    pub logical_ref: String,
    pub byte_len: u64,
    pub sha256: String,
}

fn hash_len_prefixed(hasher: &mut Sha256, s: &str) {
    hasher.update((s.len() as u64).to_le_bytes());
    hasher.update(s.as_bytes());
}

pub(crate) fn compute_inputs_bundle_sha256(digests: &[InputFileDigest]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((digests.len() as u64).to_le_bytes());
    for d in digests {
        hash_len_prefixed(&mut hasher, &d.role);
        hash_len_prefixed(&mut hasher, &d.logical_ref);
        hasher.update(d.byte_len.to_le_bytes());
        hash_len_prefixed(&mut hasher, &d.sha256);
    }
    hex_lower(&hasher.finalize())
}

fn collect_stress_spec_input_digests(
    cohort_label: &str,
    spec_path: &Path,
    spec: &WalkForwardStressSpec,
) -> Result<Vec<InputFileDigest>> {
    let mut digests = Vec::new();
    let (spec_sha, spec_len) = compute_file_sha256(spec_path)?;
    digests.push(InputFileDigest {
        role: "stress_spec".to_owned(),
        logical_ref: "stress_spec".to_owned(),
        byte_len: spec_len,
        sha256: spec_sha,
    });

    let spec_dir = spec_path.parent();
    let wf = &spec.walkforward;
    for w in &wf.windows {
        let w_label = w.window_label.trim();
        let calib_label = format!("{cohort_label}_{w_label}");
        let eval_manifest_path = resolve_manifest_path(spec_dir, &w.manifest_path);
        validate_unsealed_path("window manifest_path", &eval_manifest_path)?;
        let (m_sha, m_len) = verify_optional_file_sha256(
            &format!("window[{w_label}].manifest_sha256"),
            &eval_manifest_path,
            w.manifest_sha256.as_deref(),
        )?;
        digests.push(InputFileDigest {
            role: "window_manifest".to_owned(),
            logical_ref: format!("window[{w_label}].manifest"),
            byte_len: m_len,
            sha256: m_sha,
        });

        let (eval_manifest, _) = load_manifest_and_configs(&calib_label, &eval_manifest_path)?;
        let eval_dir = eval_manifest_path.parent();
        for (e_idx, entry) in eval_manifest.entries.iter().enumerate() {
            let sym = entry.symbol.trim();
            let cfg_p = resolve_manifest_path(eval_dir, &entry.config_path);
            let tape_p = resolve_manifest_path(eval_dir, &entry.tape_path);
            let (c_sha, c_len) = verify_optional_file_sha256(
                &format!("window[{w_label}].entry[{e_idx}:{sym}].config_sha256"),
                &cfg_p,
                entry.config_sha256.as_deref(),
            )?;
            digests.push(InputFileDigest {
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
            digests.push(InputFileDigest {
                role: "symbol_tape".to_owned(),
                logical_ref: format!("window[{w_label}].entry[{e_idx}:{sym}].tape"),
                byte_len: t_len,
                sha256: t_sha,
            });
        }

        if wf.calibration_mode == WalkForwardCalibrationMode::PriorWindow {
            let raw_cp = w
                .calibration_manifest_path
                .as_ref()
                .context("missing calibration_manifest_path")?;
            let cp = resolve_manifest_path(spec_dir, raw_cp);
            validate_unsealed_path("window calibration_manifest_path", &cp)?;
            let (cp_sha, cp_len) = verify_optional_file_sha256(
                &format!("window[{w_label}].calibration_manifest_sha256"),
                &cp,
                w.calibration_manifest_sha256.as_deref(),
            )?;
            digests.push(InputFileDigest {
                role: "calibration_manifest".to_owned(),
                logical_ref: format!("window[{w_label}].calibration_manifest"),
                byte_len: cp_len,
                sha256: cp_sha,
            });
            let (prior_manifest, _) = load_manifest_and_configs(&calib_label, &cp)?;
            let prior_dir = cp.parent();
            for (e_idx, entry) in prior_manifest.entries.iter().enumerate() {
                let sym = entry.symbol.trim();
                let cfg_p = resolve_manifest_path(prior_dir, &entry.config_path);
                let tape_p = resolve_manifest_path(prior_dir, &entry.tape_path);
                let (c_sha, c_len) = verify_optional_file_sha256(
                    &format!("window[{w_label}].prior_entry[{e_idx}:{sym}].config_sha256"),
                    &cfg_p,
                    entry.config_sha256.as_deref(),
                )?;
                digests.push(InputFileDigest {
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
                digests.push(InputFileDigest {
                    role: "calibration_symbol_tape".to_owned(),
                    logical_ref: format!("window[{w_label}].prior_entry[{e_idx}:{sym}].tape"),
                    byte_len: t_len,
                    sha256: t_sha,
                });
            }
        }
    }
    Ok(digests)
}

/// Tamper-evident offline promotion dossier uniting baseline causal walk-forward DSR/Bootstrap/PBO
/// promotion gating with full Attack-5 cost/latency stress survival and cryptographic input
/// provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalkForwardPromotionDossier {
    pub schema_version: String,
    pub cohort_label: String,
    pub evaluated_target_arm: String,
    pub joint_verdict: PromotionVerdict,
    pub blocking_reasons: Vec<String>,
    pub effective_trials_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m_cum_trials_applied: Option<u64>,
    pub baseline_verdict: PromotionVerdict,
    pub stress_survived_all: bool,
    pub all_scenarios_parity_passed: bool,
    pub all_scenarios_conservation_passed: bool,
    pub inputs_bundle_sha256: String,
    pub dossier_sha256: String,
    pub input_digests: Vec<InputFileDigest>,
    pub stress_report: WalkForwardStressReport,
}

fn evaluate_joint_verdict(
    stress_report: &WalkForwardStressReport,
) -> Result<(PromotionVerdict, PromotionVerdict, u64, Vec<String>)> {
    let baseline_sc = stress_report
        .scenarios
        .first()
        .context("dossier stress_report requires at least one baseline scenario")?;
    ensure!(
        baseline_sc.scenario.is_zero_stress(),
        "dossier scenarios[0] ('{}') must be an unstressed zero-fee/zero-delay baseline",
        baseline_sc.scenario.label.trim()
    );
    let baseline_promo = baseline_sc
        .walkforward
        .promotion_audit
        .as_ref()
        .context("dossier baseline walk-forward report missing required promotion_audit")?;
    let target_promo = baseline_promo
        .arms
        .iter()
        .find(|a| a.name == stress_report.evaluated_target_arm)
        .with_context(|| {
            format!(
                "evaluated_target_arm '{}' missing from baseline promotion_audit",
                stress_report.evaluated_target_arm
            )
        })?;

    let mut elim_reasons = Vec::new();
    let mut hold_reasons = Vec::new();

    if !stress_report.all_scenarios_parity_passed
        || !stress_report.all_scenarios_conservation_passed
    {
        elim_reasons.push("stress_envelope_parity_or_conservation_failed".to_owned());
    }
    if target_promo.verdict == PromotionVerdict::Eliminate {
        for r in &target_promo.elimination_reasons {
            elim_reasons.push(format!("baseline_elim:{r}"));
        }
        if target_promo.elimination_reasons.is_empty() {
            elim_reasons.push("baseline_elim:unspecified".to_owned());
        }
    }
    if !stress_report.survived_all_scenarios {
        elim_reasons.push(format!(
            "attack5_stress_survival_failed({})",
            stress_report.worst_scenario_label
        ));
        if let Some(sens) = &stress_report.sensitivity_audit {
            for r in &sens.elasticity_gate_failures {
                elim_reasons.push(format!("attack5_elasticity:{r}"));
            }
        }
    }
    if target_promo.verdict == PromotionVerdict::Hold {
        for r in &target_promo.hold_reasons {
            hold_reasons.push(format!("baseline_hold:{r}"));
        }
        if target_promo.hold_reasons.is_empty() {
            hold_reasons.push("baseline_hold:unspecified".to_owned());
        }
    }

    let (joint_verdict, blocking_reasons) = if !elim_reasons.is_empty() {
        let mut combined = elim_reasons;
        combined.extend(hold_reasons);
        (PromotionVerdict::Eliminate, combined)
    } else if !hold_reasons.is_empty() {
        (PromotionVerdict::Hold, hold_reasons)
    } else {
        (PromotionVerdict::Retain, Vec::new())
    };

    Ok((
        joint_verdict,
        target_promo.verdict,
        baseline_promo.effective_trials_count,
        blocking_reasons,
    ))
}

pub(super) fn compute_canonical_dossier_sha256(
    dossier: &WalkForwardPromotionDossier,
) -> Result<String> {
    let mut canonical = dossier.clone();
    canonical.dossier_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical promotion dossier")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn is_serde_json_f64_fixed_point(x: f64) -> bool {
    x.is_finite()
        && serde_json::to_string(&x)
            .ok()
            .and_then(|s| serde_json::from_str::<f64>(&s).ok())
            .is_some_and(|y| y.to_bits() == x.to_bits())
}

fn stabilize_f64_for_serde_json(f: f64) -> f64 {
    if !f.is_finite() || f == 0.0 {
        return f;
    }
    let mut cur = f;
    for _ in 0..4 {
        if is_serde_json_f64_fixed_point(cur) {
            return cur;
        }
        let Ok(s) = serde_json::to_string(&cur) else {
            break;
        };
        let Ok(next) = serde_json::from_str::<f64>(&s) else {
            break;
        };
        cur = next;
    }
    for prec in (1..=14).rev() {
        if let Ok(mut cand) = serde_json::from_str::<f64>(&format!("{f:.prec$e}")) {
            for _ in 0..2 {
                if is_serde_json_f64_fixed_point(cand) {
                    return cand;
                }
                if let Ok(s) = serde_json::to_string(&cand)
                    && let Ok(next) = serde_json::from_str::<f64>(&s)
                {
                    cand = next;
                } else {
                    break;
                }
            }
        }
    }
    if f.abs() < 1e-15 {
        return 0.0;
    }
    cur
}

pub(super) fn stabilize_json_value_floats(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                stabilize_json_value_floats(item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                stabilize_json_value_floats(item);
            }
        }
        serde_json::Value::Number(num) => {
            if let Some(f) = num.as_f64()
                && num.as_i64().is_none()
                && num.as_u64().is_none()
                && f.is_finite()
                && let Some(n) = serde_json::Number::from_f64(stabilize_f64_for_serde_json(f))
            {
                *num = n;
            }
        }
        _ => {}
    }
}

fn stabilize_dossier_json_roundtrip(dossier: &mut WalkForwardPromotionDossier) -> Result<()> {
    let mut val =
        serde_json::to_value(&*dossier).context("serialize dossier for JSON stabilization")?;
    stabilize_json_value_floats(&mut val);
    *dossier = serde_json::from_value(val).context("deserialize stabilized promotion dossier")?;
    let bytes = serde_json::to_vec(&*dossier).context("re-serialize stabilized dossier")?;
    let reparsed: WalkForwardPromotionDossier =
        serde_json::from_slice(&bytes).context("re-parse stabilized promotion dossier")?;
    ensure!(
        reparsed == *dossier,
        "promotion dossier failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

impl WalkForwardPromotionDossier {
    /// Render an executive Markdown dossier uniting input SHA-256 provenance, baseline causal
    /// walk-forward + DSR/Bootstrap/PBO audit, Attack-5 stress envelope, and tamper-evident receipt
    /// digest.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Executive Promotion Verdict\n");
        let _ = writeln!(out, "| Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| Cohort | `{}` |",
            super::stability::sanitize_md_cell(&self.cohort_label)
        );
        let _ = writeln!(
            out,
            "| Target Arm | `{}` |",
            super::stability::sanitize_md_cell(&self.evaluated_target_arm)
        );
        let _ = writeln!(
            out,
            "| Joint Verdict | **{}** |",
            self.joint_verdict.as_str()
        );
        let _ = writeln!(
            out,
            "| Baseline DSR/PBO Verdict | {} |",
            self.baseline_verdict.as_str()
        );
        let _ = writeln!(
            out,
            "| Attack-5 Stress Survival | {} ({} scenarios) |",
            if self.stress_survived_all {
                "SURVIVED"
            } else {
                "BREAKER_KILLED"
            },
            self.stress_report.scenario_count
        );
        let _ = writeln!(
            out,
            "| Effective Cumulative Trials | {} |",
            self.effective_trials_count
        );
        let _ = writeln!(
            out,
            "| Inputs Bundle SHA-256 | `{}` |",
            self.inputs_bundle_sha256
        );
        let _ = writeln!(
            out,
            "| Dossier Receipt SHA-256 | `{}` |",
            self.dossier_sha256
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(
                out,
                "| Blocking Reasons | {} |",
                super::stability::sanitize_md_cell(&self.blocking_reasons.join(", "))
            );
        }

        let _ = writeln!(out, "\n## Input File SHA-256 Provenance\n");
        let _ = writeln!(out, "| Role | Reference | Bytes | SHA-256 |");
        let _ = writeln!(out, "| --- | --- | ---: | --- |");
        for d in &self.input_digests {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | `{}` |",
                super::stability::sanitize_md_cell(&d.role),
                super::stability::sanitize_md_cell(&d.logical_ref),
                d.byte_len,
                super::stability::sanitize_md_cell(&d.sha256)
            );
        }

        if let Some(base_sc) = self.stress_report.scenarios.first() {
            let _ = writeln!(out, "\n{}", base_sc.walkforward.summary_markdown());
        }
        let _ = writeln!(out, "\n{}", self.stress_report.summary_markdown());
        out
    }
}

/// Execute a unified offline promotion dossier from an unsealed [`WalkForwardStressSpec`] JSON
/// file (strictly requiring `scenarios[0]` to be an unstressed zero-fee/zero-delay baseline).
pub fn run_promotion_dossier_from_stress_spec_file(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    promotion_overrides: WalkForwardPromotionOverrides,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardPromotionDossier, Option<u64>)> {
    run_promotion_dossier_from_stress_spec_file_with_elasticity(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        promotion_overrides,
        super::elasticity::StressElasticityPolicy::default(),
        m_cum_trials_env,
        tol,
    )
}

/// Execute a unified offline promotion dossier with explicit promotion and stress-elasticity
/// override policies (`Milestone 39A`).
pub fn run_promotion_dossier_from_stress_spec_file_with_elasticity(
    cohort_label: &str,
    spec_path: &Path,
    include_pair_rotation_override: bool,
    mut promotion_overrides: WalkForwardPromotionOverrides,
    elasticity_overrides: super::elasticity::StressElasticityPolicy,
    m_cum_trials_env: Option<u64>,
    tol: ParityTolerance,
) -> Result<(WalkForwardPromotionDossier, Option<u64>)> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    validate_unsealed_path("stress_spec_path", spec_path)?;
    tol.validate()?;
    ensure!(
        spec_path.is_file(),
        "promotion dossier spec '{}' does not exist or is not a file",
        spec_path.display()
    );
    let raw = fs::read_to_string(spec_path)
        .with_context(|| format!("read promotion dossier spec '{}'", spec_path.display()))?;
    let spec: WalkForwardStressSpec = serde_json::from_str(&raw)
        .with_context(|| format!("parse WalkForwardStressSpec '{}'", spec_path.display()))?;
    spec.validate()?;
    ensure!(
        spec.scenarios[0].is_zero_stress(),
        "promotion dossier requires scenarios[0] ('{}') to be an unstressed zero-fee/zero-delay baseline",
        spec.scenarios[0].label.trim()
    );

    // Collect & verify SHA-256 provenance of every input file BEFORE replay.
    let input_digests = collect_stress_spec_input_digests(cohort_label, spec_path, &spec)?;
    let inputs_bundle_sha256 = compute_inputs_bundle_sha256(&input_digests);

    // Promotion dossier ALWAYS evaluates baseline DSR/Bootstrap (+ optional PBO) promotion audit.
    promotion_overrides.evaluate_promotion = true;
    let (stress_report, max_min_trials) = run_walkforward_stress_from_spec_file_with_elasticity(
        cohort_label,
        spec_path,
        include_pair_rotation_override,
        promotion_overrides,
        elasticity_overrides,
        m_cum_trials_env,
        tol,
    )?;

    // Post-replay TOCTOU integrity re-check: guarantee no input spec/manifest/config/tape changed
    // between pre-replay hashing and stress-envelope completion.
    let post_digests = collect_stress_spec_input_digests(cohort_label, spec_path, &spec)?;
    ensure!(
        post_digests == input_digests,
        "TOCTOU input file mutation detected during promotion dossier replay for cohort '{}'",
        cohort_label
    );

    let m_cum_trials_applied = effective_mcum_trials(m_cum_trials_env, max_min_trials);
    let (joint_verdict, baseline_verdict, effective_trials_count, blocking_reasons) =
        evaluate_joint_verdict(&stress_report)?;

    let mut dossier = WalkForwardPromotionDossier {
        schema_version: PROMOTION_DOSSIER_SCHEMA_VERSION.to_owned(),
        cohort_label: cohort_label.to_owned(),
        evaluated_target_arm: stress_report.evaluated_target_arm.clone(),
        joint_verdict,
        blocking_reasons,
        effective_trials_count,
        m_cum_trials_applied,
        baseline_verdict,
        stress_survived_all: stress_report.survived_all_scenarios,
        all_scenarios_parity_passed: stress_report.all_scenarios_parity_passed,
        all_scenarios_conservation_passed: stress_report.all_scenarios_conservation_passed,
        inputs_bundle_sha256,
        dossier_sha256: String::new(),
        input_digests,
        stress_report,
    };
    stabilize_dossier_json_roundtrip(&mut dossier)?;
    dossier.dossier_sha256 = compute_canonical_dossier_sha256(&dossier)?;
    verify_dossier_digest(&dossier)?;
    Ok((dossier, max_min_trials))
}
