//! Pure-Rust offline deterministic bottom-up preregistration spec freezer (`Milestone 40B`).
//!
//! Converts an unsealed draft [`WalkForwardStressSpec`] and its nested manifests/configs/tapes
//! into a self-contained, cryptographically SHA-256-pinned preregistration bundle inside a fresh
//! empty output directory (`NEVER` mutating source files in place):
//! - Preserves valid `PriorWindow` DAG sharing by deduplicating unique canonical manifests and
//!   configs into `manifests/` and `configs/`, while referencing large immutable tapes via
//!   portable relative paths (zero tape copying, zero host-specific absolute prefix leakage).
//! - Pins every `config_sha256`, `tape_sha256`, `manifest_sha256`, `calibration_manifest_sha256`,
//!   optional `evaluator_sha256`, and non-loosening top-level `min_m_cum_trials`.
//! - Immediately self-lints the frozen spec via [`super::lint::lint_stress_spec_file`] to prove
//!   `unpinned_slot_count == 0`, and emits a tamper-evident [`FrozenPreregistrationReceipt`].

#[path = "basis_replay_freeze_cli.rs"]
mod cli;

use super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::dossier::{
    MAX_DOSSIER_JSON_BYTES, compute_file_sha256, hex_lower, stabilize_json_value_floats,
};
use super::lint::{
    StressSpecLintPolicy, StressSpecLintReport, check_regular_non_symlink_input,
    evaluate_lint_blocking_reasons, lint_stress_spec_file, preguard_and_load_manifest_and_configs,
    reconcile_evaluator_sha256, validate_canonical_lower_sha256, verify_spec_lint_digest,
};
use super::risk_verify::validate_canonical_output_path;
use super::stability::sanitize_md_cell;
use super::stress::WalkForwardStressSpec;
use super::walkforward::WalkForwardCalibrationMode;
use super::*;
pub use cli::run_portfolio_freeze_spec_cli_args;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::Component;

/// Schema version tag embedded in every serialized [`FrozenPreregistrationReceipt`].
pub const FROZEN_PREREG_SCHEMA_VERSION: &str = "alephtx_frozen_prereg_v1";

pub const FROZEN_SPEC_FILENAME: &str = "stress_spec.frozen.json";
pub const FROZEN_LINT_FILENAME: &str = "lint_report.json";
pub const FROZEN_RECEIPT_FILENAME: &str = "freeze_receipt.json";

/// Tamper-evident offline receipt binding a draft spec to its fully SHA-256-pinned frozen bundle
/// and embedded post-freeze [`StressSpecLintReport`] (`Milestone 40B`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenPreregistrationReceipt {
    pub schema_version: String,
    /// Permanently `false` (strictly offline preregistration receipt; never authorizes live use).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    pub cohort_label: String,
    pub source_spec_sha256: String,
    pub source_inputs_bundle_sha256: String,
    pub frozen_spec_rel_path: String,
    pub frozen_spec_sha256: String,
    pub frozen_inputs_bundle_sha256: String,
    pub lint_sha256: String,
    pub unique_frozen_manifest_count: usize,
    pub unique_frozen_config_count: usize,
    pub unique_pinned_tape_count: usize,
    pub total_pinned_slots: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_evaluator_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_min_m_cum_trials: Option<u64>,
    pub ready_for_replay_execution: bool,
    pub blocking_reasons: Vec<String>,
    pub lint_report: StressSpecLintReport,
    pub receipt_sha256: String,
}

/// Compute the canonical lowercase hex SHA-256 over a [`FrozenPreregistrationReceipt`] with
/// `receipt_sha256` cleared.
pub fn compute_canonical_frozen_prereg_sha256(
    receipt: &FrozenPreregistrationReceipt,
) -> Result<String> {
    let mut canonical = receipt.clone();
    canonical.receipt_sha256.clear();
    let bytes =
        serde_json::to_vec(&canonical).context("serialize canonical frozen prereg receipt")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn sanitize_filename_stem(path: &Path, fallback: &str) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback);
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
            out.push(ch);
            if out.len() >= 32 {
                break;
            }
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() || validate_unsealed_identifier("stem", trimmed).is_err() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn relative_path_between(from_dir: &Path, target_file: &Path) -> Result<PathBuf> {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let target_comps: Vec<Component<'_>> = target_file.components().collect();
    let mut common = 0_usize;
    while common < from_comps.len()
        && common < target_comps.len()
        && from_comps[common] == target_comps[common]
    {
        common += 1;
    }
    ensure!(
        common > 0,
        "cannot construct portable relative path from '{}' to '{}'",
        from_dir.display(),
        target_file.display()
    );
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &target_comps[common..] {
        rel.push(comp.as_os_str());
    }
    ensure!(
        !rel.is_absolute(),
        "computed relative tape path '{}' must not be absolute",
        rel.display()
    );
    Ok(rel)
}

fn write_artifact_bytes(path: &Path, bytes: &[u8], label: &str) -> Result<()> {
    validate_canonical_output_path(label, path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {label} '{}'", path.display()))?;
        let canon_parent = fs::canonicalize(parent)
            .with_context(|| format!("canonicalize {label} parent '{}'", parent.display()))?;
        validate_unsealed_path(label, &canon_parent)?;
        if let Some(leaf) = path.file_name() {
            validate_unsealed_path(label, &canon_parent.join(leaf))?;
        }
    }
    ensure!(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "refusing to write {label} through symlink '{}'",
        path.display()
    );
    fs::write(path, bytes).with_context(|| format!("write {label} '{}'", path.display()))
}

fn validate_fresh_empty_out_dir(out_dir: &Path) -> Result<()> {
    validate_canonical_output_path("out_dir", out_dir)?;
    if let Ok(meta) = fs::symlink_metadata(out_dir) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing symlinked out_dir '{}'",
            out_dir.display()
        );
        ensure!(
            meta.file_type().is_dir(),
            "out_dir '{}' exists and is not a directory",
            out_dir.display()
        );
        let canon = fs::canonicalize(out_dir)
            .with_context(|| format!("canonicalize out_dir '{}'", out_dir.display()))?;
        validate_unsealed_path("out_dir_canonical", &canon)?;
        let mut entries = fs::read_dir(&canon)
            .with_context(|| format!("read out_dir '{}'", out_dir.display()))?;
        ensure!(
            entries.next().is_none(),
            "refusing to freeze into non-empty out_dir '{}'; provide a fresh empty directory",
            out_dir.display()
        );
    }
    Ok(())
}

/// Fail-closed cryptographic & semantic verification of a [`FrozenPreregistrationReceipt`].
pub fn verify_frozen_prereg_receipt_digest(receipt: &FrozenPreregistrationReceipt) -> Result<()> {
    ensure!(
        receipt.schema_version == FROZEN_PREREG_SCHEMA_VERSION,
        "unsupported frozen prereg receipt schema_version '{}'",
        receipt.schema_version
    );
    ensure!(
        !receipt.live_authorized,
        "frozen prereg receipt must permanently set live_authorized=false"
    );
    ensure!(
        receipt.requires_explicit_operator_review,
        "frozen prereg receipt must permanently set requires_explicit_operator_review=true"
    );
    ensure!(
        !receipt.cohort_label.trim().is_empty()
            && receipt.cohort_label == receipt.cohort_label.trim(),
        "frozen prereg receipt cohort_label must be non-empty and trimmed"
    );
    validate_unsealed_identifier("freeze.cohort_label", &receipt.cohort_label)?;
    ensure!(
        receipt.frozen_spec_rel_path == FROZEN_SPEC_FILENAME,
        "frozen prereg receipt frozen_spec_rel_path '{}' must equal '{FROZEN_SPEC_FILENAME}'",
        receipt.frozen_spec_rel_path
    );

    validate_canonical_lower_sha256("freeze.receipt_sha256", &receipt.receipt_sha256)?;
    validate_canonical_lower_sha256("freeze.source_spec_sha256", &receipt.source_spec_sha256)?;
    validate_canonical_lower_sha256(
        "freeze.source_inputs_bundle_sha256",
        &receipt.source_inputs_bundle_sha256,
    )?;
    validate_canonical_lower_sha256("freeze.frozen_spec_sha256", &receipt.frozen_spec_sha256)?;
    validate_canonical_lower_sha256(
        "freeze.frozen_inputs_bundle_sha256",
        &receipt.frozen_inputs_bundle_sha256,
    )?;
    validate_canonical_lower_sha256("freeze.lint_sha256", &receipt.lint_sha256)?;
    if let Some(ev) = &receipt.declared_evaluator_sha256 {
        validate_canonical_lower_sha256("freeze.declared_evaluator_sha256", ev)?;
    }

    verify_spec_lint_digest(&receipt.lint_report)?;
    let lr = &receipt.lint_report;
    ensure!(
        lr.policy.require_all_sha256_pins,
        "frozen prereg embedded lint_report must enforce require_all_sha256_pins=true"
    );
    ensure!(
        lr.unpinned_slot_count == 0 && lr.pinned_slot_count == lr.pin_slot_count,
        "frozen prereg embedded lint_report must have zero unpinned SHA-256 slots"
    );
    ensure!(
        lr.baseline_is_zero_stress,
        "frozen prereg embedded lint_report must have zero-stress baseline scenario"
    );
    ensure!(
        receipt.cohort_label == lr.cohort_label
            && receipt.frozen_spec_sha256 == lr.spec_sha256
            && receipt.frozen_inputs_bundle_sha256 == lr.inputs_bundle_sha256
            && receipt.lint_sha256 == lr.spec_lint_sha256
            && receipt.total_pinned_slots == lr.pinned_slot_count
            && receipt.declared_evaluator_sha256 == lr.declared_evaluator_sha256
            && receipt.effective_min_m_cum_trials == lr.effective_min_m_cum_trials
            && receipt.effective_min_m_cum_trials == lr.top_level_min_m_cum_trials
            && receipt.ready_for_replay_execution == lr.ready_for_replay_execution
            && receipt.blocking_reasons == lr.blocking_reasons,
        "frozen prereg receipt summary fields contradict embedded lint_report"
    );

    let mut manifest_slots = 0_usize;
    let mut config_slots = 0_usize;
    let mut tape_slots = 0_usize;
    let mut distinct_manifest_shas = HashSet::new();
    let mut distinct_config_shas = HashSet::new();
    let mut distinct_tape_shas = HashSet::new();
    for d in &lr.input_digests {
        match d.role.as_str() {
            "window_manifest" | "calibration_manifest" => {
                manifest_slots += 1;
                distinct_manifest_shas.insert(d.sha256.as_str());
            }
            "symbol_config" | "calibration_symbol_config" => {
                config_slots += 1;
                distinct_config_shas.insert(d.sha256.as_str());
            }
            "symbol_tape" | "calibration_symbol_tape" => {
                tape_slots += 1;
                distinct_tape_shas.insert(d.sha256.as_str());
            }
            _ => {}
        }
    }
    ensure!(
        receipt.unique_frozen_manifest_count >= distinct_manifest_shas.len().max(1)
            && receipt.unique_frozen_manifest_count <= manifest_slots,
        "frozen prereg unique_frozen_manifest_count ({}) out of bounds [{}..={manifest_slots}]",
        receipt.unique_frozen_manifest_count,
        distinct_manifest_shas.len().max(1)
    );
    ensure!(
        receipt.unique_frozen_config_count >= distinct_config_shas.len().max(1)
            && receipt.unique_frozen_config_count <= config_slots,
        "frozen prereg unique_frozen_config_count ({}) out of bounds [{}..={config_slots}]",
        receipt.unique_frozen_config_count,
        distinct_config_shas.len().max(1)
    );
    ensure!(
        receipt.unique_pinned_tape_count >= distinct_tape_shas.len().max(1)
            && receipt.unique_pinned_tape_count <= tape_slots,
        "frozen prereg unique_pinned_tape_count ({}) out of bounds [{}..={tape_slots}]",
        receipt.unique_pinned_tape_count,
        distinct_tape_shas.len().max(1)
    );

    let recomputed = compute_canonical_frozen_prereg_sha256(receipt)?;
    ensure!(
        recomputed == receipt.receipt_sha256,
        "frozen prereg receipt_sha256 mismatch: stored={} recomputed={recomputed}",
        receipt.receipt_sha256
    );
    Ok(())
}

/// Freeze a validated unsealed draft [`WalkForwardStressSpec`] into a fresh empty directory with
/// full bottom-up SHA-256 pinning, DAG manifest/config deduplication, portable relative tape
/// references, and immediate post-freeze self-lint verification.
#[allow(clippy::too_many_arguments)]
pub fn freeze_stress_spec_to_dir(
    cohort_label: &str,
    spec_path: &Path,
    out_dir: &Path,
    base_lint_policy: StressSpecLintPolicy,
    evaluator_binary_path: Option<&Path>,
    min_trials_override: Option<u64>,
    require_ready: bool,
) -> Result<FrozenPreregistrationReceipt> {
    let trimmed_cohort = cohort_label.trim();
    validate_unsealed_identifier("cohort_label", trimmed_cohort)?;
    let lint_policy = base_lint_policy.tighten_with(StressSpecLintPolicy {
        require_all_sha256_pins: true,
        ..StressSpecLintPolicy::default()
    })?;
    if let Some(m) = min_trials_override {
        ensure!(m >= 1, "--min-trials must be >= 1 when set");
    }
    validate_fresh_empty_out_dir(out_dir)?;

    // (1) Full upfront preflight on the draft spec & dependency graph before writing a single byte.
    let source_lint = lint_stress_spec_file(
        trimmed_cohort,
        spec_path,
        StressSpecLintPolicy::default(),
        None,
    )?;
    ensure!(
        source_lint.baseline_is_zero_stress,
        "refusing to freeze stress spec whose scenarios[0] is not a zero-stress baseline"
    );

    let raw = fs::read_to_string(spec_path)
        .with_context(|| format!("read WalkForwardStressSpec '{}'", spec_path.display()))?;
    let mut frozen_spec: WalkForwardStressSpec = serde_json::from_str(&raw)
        .with_context(|| format!("parse WalkForwardStressSpec '{}'", spec_path.display()))?;
    frozen_spec.validate()?;

    // (2) Reconcile evaluator SHA-256 across spec, walkforward, nested manifests, and optional binary.
    let mut unified_eval_sha: Option<String> = None;
    reconcile_evaluator_sha256(
        "stress_spec.evaluator_sha256",
        &mut unified_eval_sha,
        frozen_spec.evaluator_sha256.as_deref(),
    )?;
    reconcile_evaluator_sha256(
        "walkforward.evaluator_sha256",
        &mut unified_eval_sha,
        frozen_spec.walkforward.evaluator_sha256.as_deref(),
    )?;

    let spec_dir = spec_path.parent();
    for w in &frozen_spec.walkforward.windows {
        let w_label = w.window_label.trim();
        let calib_label = format!("{trimmed_cohort}_{w_label}");
        let eval_mp = resolve_manifest_path(spec_dir, &w.manifest_path);
        let (em, _) = preguard_and_load_manifest_and_configs(
            &calib_label,
            &eval_mp,
            &format!("window[{w_label}]"),
        )?;
        reconcile_evaluator_sha256(
            &format!("window[{w_label}].manifest.evaluator_sha256"),
            &mut unified_eval_sha,
            em.evaluator_sha256.as_deref(),
        )?;
        if frozen_spec.walkforward.calibration_mode == WalkForwardCalibrationMode::PriorWindow
            && let Some(raw_cp) = &w.calibration_manifest_path
        {
            let cp = resolve_manifest_path(spec_dir, raw_cp);
            let (pm, _) = preguard_and_load_manifest_and_configs(
                &calib_label,
                &cp,
                &format!("window[{w_label}].prior"),
            )?;
            reconcile_evaluator_sha256(
                &format!("window[{w_label}].calibration_manifest.evaluator_sha256"),
                &mut unified_eval_sha,
                pm.evaluator_sha256.as_deref(),
            )?;
        }
    }

    let final_eval_sha = if let Some(bin_path) = evaluator_binary_path {
        let _ = check_regular_non_symlink_input(bin_path, "evaluator_binary", None)?;
        let (bin_sha, _) = compute_file_sha256(bin_path)?;
        reconcile_evaluator_sha256("evaluator_binary", &mut unified_eval_sha, Some(&bin_sha))?;
        Some(bin_sha)
    } else {
        unified_eval_sha
    };

    // (3) Non-loosening cumulative trial floor reconciliation.
    let existing_trials = source_lint.effective_min_m_cum_trials;
    let final_min_trials = match (existing_trials, min_trials_override) {
        (Some(cur), Some(req)) => {
            ensure!(
                req >= cur,
                "--min-trials ({req}) cannot loosen existing preregistered trial floor ({cur})"
            );
            Some(req)
        }
        (None, Some(req)) => Some(req),
        (existing, None) => existing,
    };

    // (4) If --require-ready is set, pre-evaluate post-freeze readiness BEFORE creating out_dir.
    if require_ready {
        let mut preview = source_lint.clone();
        preview.policy = lint_policy;
        preview.unpinned_slot_count = 0;
        preview.pinned_slot_count = preview.pin_slot_count;
        preview.declared_evaluator_sha256 = final_eval_sha.clone();
        preview.top_level_min_m_cum_trials = final_min_trials;
        preview.effective_min_m_cum_trials = final_min_trials;
        let predicted_blocking = evaluate_lint_blocking_reasons(&preview);
        ensure!(
            predicted_blocking.is_empty(),
            "basis-portfolio-freeze-spec --require-ready failed preflight before writing out_dir: {:?}",
            predicted_blocking
        );
    }

    // (5) Materialize out_dir/{configs,manifests} and freeze unique manifests & configs bottom-up.
    let configs_dir = out_dir.join("configs");
    let manifests_dir = out_dir.join("manifests");
    fs::create_dir_all(&configs_dir)
        .with_context(|| format!("create frozen configs dir '{}'", configs_dir.display()))?;
    fs::create_dir_all(&manifests_dir)
        .with_context(|| format!("create frozen manifests dir '{}'", manifests_dir.display()))?;
    let manifests_dir_canon = fs::canonicalize(&manifests_dir)
        .with_context(|| format!("canonicalize '{}'", manifests_dir.display()))?;
    validate_unsealed_path("frozen_manifests_dir_canonical", &manifests_dir_canon)?;

    let mut frozen_configs: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut frozen_manifests: BTreeMap<PathBuf, (PathBuf, String)> = BTreeMap::new();
    let mut pinned_tapes: BTreeMap<PathBuf, String> = BTreeMap::new();

    let mut freeze_one_manifest = |calib_label: &str,
                                   src_manifest_path: &Path|
     -> Result<(PathBuf, String)> {
        let src_canon = check_regular_non_symlink_input(
            src_manifest_path,
            "source_manifest",
            Some(MAX_DOSSIER_JSON_BYTES),
        )?;
        if let Some(cached) = frozen_manifests.get(&src_canon) {
            return Ok(cached.clone());
        }
        let (mut manifest, _) = preguard_and_load_manifest_and_configs(
            calib_label,
            src_manifest_path,
            "freeze_source",
        )?;
        if manifest.evaluator_sha256.is_some() {
            manifest.evaluator_sha256 = final_eval_sha.clone();
        }
        let src_dir = src_manifest_path.parent();
        for entry in &mut manifest.entries {
            let cfg_src = resolve_manifest_path(src_dir, &entry.config_path);
            let cfg_canon = check_regular_non_symlink_input(
                &cfg_src,
                "source_symbol_config",
                Some(MAX_DOSSIER_JSON_BYTES),
            )?;
            let (cfg_filename, cfg_sha) = if let Some(cached) = frozen_configs.get(&cfg_canon) {
                cached.clone()
            } else {
                let idx = frozen_configs.len();
                let stem = sanitize_filename_stem(&cfg_canon, "cfg");
                let filename = format!("c_{idx:03}_{stem}.json");
                validate_unsealed_identifier("frozen_config_filename", &filename)?;
                let raw_bytes = fs::read(&cfg_canon)
                    .with_context(|| format!("read source config '{}'", cfg_canon.display()))?;
                let (src_sha, _) = compute_file_sha256(&cfg_canon)?;
                let dst_path = configs_dir.join(&filename);
                write_artifact_bytes(&dst_path, &raw_bytes, "frozen_config")?;
                let (dst_sha, _) = compute_file_sha256(&dst_path)?;
                ensure!(
                    dst_sha == src_sha,
                    "frozen config SHA-256 verification failed for '{filename}'"
                );
                let pair = (filename, dst_sha);
                frozen_configs.insert(cfg_canon, pair.clone());
                pair
            };
            entry.config_path = PathBuf::from(format!("../configs/{cfg_filename}"));
            entry.config_sha256 = Some(cfg_sha);

            let tape_src = resolve_manifest_path(src_dir, &entry.tape_path);
            let tape_canon =
                check_regular_non_symlink_input(&tape_src, "source_symbol_tape", None)?;
            let tape_sha = if let Some(cached) = pinned_tapes.get(&tape_canon) {
                cached.clone()
            } else {
                let (t_sha, t_len) = compute_file_sha256(&tape_canon)?;
                ensure!(
                    t_len > 0,
                    "source tape '{}' is empty (0 bytes)",
                    tape_canon.display()
                );
                pinned_tapes.insert(tape_canon.clone(), t_sha.clone());
                t_sha
            };
            let rel_tape = relative_path_between(&manifests_dir_canon, &tape_canon)?;
            let resolved_back = fs::canonicalize(manifests_dir_canon.join(&rel_tape))
                .with_context(|| format!("verify relative tape path '{}'", rel_tape.display()))?;
            ensure!(
                resolved_back == tape_canon,
                "computed relative tape path '{}' does not resolve back to '{}'",
                rel_tape.display(),
                tape_canon.display()
            );
            entry.tape_path = rel_tape;
            entry.tape_sha256 = Some(tape_sha);
        }

        manifest.validate()?;
        let m_idx = frozen_manifests.len();
        let m_stem = sanitize_filename_stem(&src_canon, "manifest");
        let m_filename = format!("m_{m_idx:03}_{m_stem}.json");
        validate_unsealed_identifier("frozen_manifest_filename", &m_filename)?;
        let m_dst = manifests_dir.join(&m_filename);
        let mut pretty = serde_json::to_string_pretty(&manifest)?;
        pretty.push('\n');
        write_artifact_file(&m_dst, &pretty, "frozen_manifest")?;
        let (m_sha, _) = compute_file_sha256(&m_dst)?;
        let rel_manifest = PathBuf::from(format!("manifests/{m_filename}"));
        let pair = (rel_manifest, m_sha);
        frozen_manifests.insert(src_canon, pair.clone());
        Ok(pair)
    };

    let cal_mode = frozen_spec.walkforward.calibration_mode;
    for w in &mut frozen_spec.walkforward.windows {
        let w_label = w.window_label.trim().to_owned();
        let calib_label = format!("{trimmed_cohort}_{w_label}");
        let eval_src = resolve_manifest_path(spec_dir, &w.manifest_path);
        let (rel_eval, eval_sha) = freeze_one_manifest(&calib_label, &eval_src)?;
        w.manifest_path = rel_eval;
        w.manifest_sha256 = Some(eval_sha);

        if cal_mode == WalkForwardCalibrationMode::PriorWindow {
            let raw_cp = w
                .calibration_manifest_path
                .as_ref()
                .context("missing calibration_manifest_path")?;
            let cp_src = resolve_manifest_path(spec_dir, raw_cp);
            let (rel_cp, cp_sha) = freeze_one_manifest(&calib_label, &cp_src)?;
            w.calibration_manifest_path = Some(rel_cp);
            w.calibration_manifest_sha256 = Some(cp_sha);
        }
    }

    frozen_spec.evaluator_sha256 = final_eval_sha.clone();
    frozen_spec.walkforward.evaluator_sha256 = final_eval_sha.clone();
    frozen_spec.min_m_cum_trials = final_min_trials;
    frozen_spec.walkforward.min_m_cum_trials = final_min_trials;
    frozen_spec.validate()?;

    let frozen_spec_path = out_dir.join(FROZEN_SPEC_FILENAME);
    let mut frozen_spec_pretty = serde_json::to_string_pretty(&frozen_spec)?;
    frozen_spec_pretty.push('\n');
    write_artifact_file(&frozen_spec_path, &frozen_spec_pretty, "frozen_stress_spec")?;

    // (6) Immediately self-lint the frozen spec on disk to prove 100% SHA-256 pin integrity.
    let lint_report = lint_stress_spec_file(
        trimmed_cohort,
        &frozen_spec_path,
        lint_policy,
        evaluator_binary_path,
    )?;
    ensure!(
        lint_report.unpinned_slot_count == 0,
        "post-freeze self-lint found {} unpinned SHA-256 slots",
        lint_report.unpinned_slot_count
    );
    let lint_out_path = out_dir.join(FROZEN_LINT_FILENAME);
    let mut lint_pretty = serde_json::to_string_pretty(&lint_report)?;
    lint_pretty.push('\n');
    write_artifact_file(&lint_out_path, &lint_pretty, "frozen_lint_report")?;

    let raw_receipt = FrozenPreregistrationReceipt {
        schema_version: FROZEN_PREREG_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        cohort_label: trimmed_cohort.to_owned(),
        source_spec_sha256: source_lint.spec_sha256,
        source_inputs_bundle_sha256: source_lint.inputs_bundle_sha256,
        frozen_spec_rel_path: FROZEN_SPEC_FILENAME.to_owned(),
        frozen_spec_sha256: lint_report.spec_sha256.clone(),
        frozen_inputs_bundle_sha256: lint_report.inputs_bundle_sha256.clone(),
        lint_sha256: lint_report.spec_lint_sha256.clone(),
        unique_frozen_manifest_count: frozen_manifests.len(),
        unique_frozen_config_count: frozen_configs.len(),
        unique_pinned_tape_count: pinned_tapes.len(),
        total_pinned_slots: lint_report.pinned_slot_count,
        declared_evaluator_sha256: lint_report.declared_evaluator_sha256.clone(),
        effective_min_m_cum_trials: lint_report.effective_min_m_cum_trials,
        ready_for_replay_execution: lint_report.ready_for_replay_execution,
        blocking_reasons: lint_report.blocking_reasons.clone(),
        lint_report,
        receipt_sha256: String::new(),
    };
    let mut val = serde_json::to_value(&raw_receipt)?;
    stabilize_json_value_floats(&mut val);
    let mut receipt: FrozenPreregistrationReceipt =
        serde_json::from_value(val).context("round-trip float-stabilized freeze receipt")?;
    receipt.receipt_sha256 = compute_canonical_frozen_prereg_sha256(&receipt)?;
    verify_frozen_prereg_receipt_digest(&receipt)?;

    let receipt_out_path = out_dir.join(FROZEN_RECEIPT_FILENAME);
    let mut receipt_pretty = serde_json::to_string_pretty(&receipt)?;
    receipt_pretty.push('\n');
    write_artifact_file(&receipt_out_path, &receipt_pretty, "freeze_receipt")?;

    if require_ready {
        ensure!(
            receipt.ready_for_replay_execution,
            "basis-portfolio-freeze-spec --require-ready failed for cohort '{}': {:?}",
            receipt.cohort_label,
            receipt.blocking_reasons
        );
    }
    Ok(receipt)
}

impl FrozenPreregistrationReceipt {
    /// Render a sanitized Markdown summary of the frozen preregistration bundle.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# AlephTX Offline Frozen Preregistration Bundle\n");
        let _ = writeln!(out, "| Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| Cohort | `{}` |",
            sanitize_md_cell(&self.cohort_label)
        );
        let _ = writeln!(
            out,
            "| Ready For Replay Execution | **{}** |",
            self.ready_for_replay_execution
        );
        let _ = writeln!(
            out,
            "| Live Authorized | `{}` (offline preregistration only) |",
            self.live_authorized
        );
        let _ = writeln!(
            out,
            "| Source Spec SHA-256 | `{}` |",
            self.source_spec_sha256
        );
        let _ = writeln!(
            out,
            "| Frozen Spec (`{}`) SHA-256 | `{}` |",
            sanitize_md_cell(&self.frozen_spec_rel_path),
            self.frozen_spec_sha256
        );
        let _ = writeln!(
            out,
            "| Frozen Inputs Bundle SHA-256 | `{}` |",
            self.frozen_inputs_bundle_sha256
        );
        let _ = writeln!(out, "| Lint Report SHA-256 | `{}` |", self.lint_sha256);
        let _ = writeln!(
            out,
            "| Freeze Receipt SHA-256 | `{}` |",
            self.receipt_sha256
        );
        let _ = writeln!(
            out,
            "| Unique Frozen Assets (Manifests / Configs / Tapes) | `{}` / `{}` / `{}` (`{}` total slots pinned) |",
            self.unique_frozen_manifest_count,
            self.unique_frozen_config_count,
            self.unique_pinned_tape_count,
            self.total_pinned_slots
        );
        let _ = writeln!(
            out,
            "| Evaluator SHA-256 | `{}` |",
            self.declared_evaluator_sha256.as_deref().unwrap_or("none")
        );
        let _ = writeln!(
            out,
            "| Effective Min Trials Floor | `{:?}` |",
            self.effective_min_m_cum_trials
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(out, "\n## Blocking Reasons\n");
            for r in &self.blocking_reasons {
                let _ = writeln!(out, "- `{}`", sanitize_md_cell(r));
            }
        }
        out
    }
}
