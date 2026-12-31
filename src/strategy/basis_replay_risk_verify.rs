//! Standalone cryptographic verifier and strictly read-only dry-run clamping preview CLI for
//! serialized [`VerifiedRiskCapPatch`] artifacts (`Milestone 35A`).
//!
//! Verifies patch digest + offline-only invariants (`live_authorized == false`), optionally
//! re-binds the patch bit-identically against its source [`WalkForwardPromotionDossier`] and
//! preregistered [`WalkForwardStressSpec`], and optionally previews tighten-only per-symbol cap
//! clamping against an offline [`PortfolioReplayManifest`] without mutating any file on disk.

use super::ablation::guard::{validate_unsealed_path, write_artifact_file};
use super::dossier::{
    MAX_DOSSIER_JSON_BYTES, WalkForwardPromotionDossier, load_and_verify_dossier_with_options,
    reject_symlink_and_check_regular_file, validate_optional_sha256_hex,
};
use super::promotion::PromotionVerdict;
use super::risk_export::{
    VerifiedRiskCapPatch, export_verified_risk_cap_patch, plans_match, verify_risk_cap_patch_digest,
};
use super::stability::sanitize_md_cell;
use super::walkforward::load_manifest_and_configs;
use super::*;
use crate::strategy::portfolio_risk_apply::{
    ResolvedSlotRiskCap, RiskCapBindingSummary, RiskCapSlotMatchKey, canonical_risk_base_symbol,
    clamp_basis_core_caps, resolve_risk_cap_allocations, summarize_risk_cap_binding,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

const VERIFY_RISK_CAPS_CLI_USAGE: &str = "Usage: cross_venue basis-portfolio-verify-risk-caps [--expected-patch-sha256 <HEX64>] [--verify-dossier <DOSSIER_JSON>] [--verify-spec-inputs <STRESS_SPEC>] [--require-retain] [--preview-manifest <MANIFEST_JSON>] [--use-conservative-envelope] [--markdown-out <PATH>] <PATCH_JSON>";

/// Cap source applied in memory during read-only dry-run manifest clamping preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskCapPreviewMode {
    LatestWindowPlan,
    ConservativeEnvelope,
}

/// Per-symbol read-only before/after clamping diff emitted by [`preview_risk_cap_patch_on_manifest_file`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolRiskCapDiff {
    pub symbol: String,
    pub venue_pair: String,
    pub matched_cap_key: String,
    pub pre_max_notional_usd: f64,
    pub post_max_notional_usd: f64,
    pub pre_max_total_notional_usd: f64,
    pub post_max_total_notional_usd: f64,
    pub pre_clip_usd: f64,
    pub post_clip_usd: f64,
    pub pre_max_order_usd: f64,
    pub post_max_order_usd: f64,
    pub notional_reduction_pct: f64,
    pub clip_reduction_pct: f64,
}

/// Strictly read-only in-memory dry-run clamping preview (`live_applied` is always `false`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskCapDryRunPreview {
    pub mode: RiskCapPreviewMode,
    /// Permanently `false` (strictly offline read-only preview; never mutates configs or deploys).
    pub live_applied: bool,
    pub manifest_symbol_count: usize,
    /// Pre-clamp `manifest.portfolio_max_gross_notional_usd` when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_portfolio_max_gross_notional_usd: Option<f64>,
    /// Unclamped portfolio cap proposed by the patch (`latest` or `conservative`).
    pub patch_portfolio_cap_usd: f64,
    /// Effective tighten-only portfolio cap (`min(pre_portfolio_max_gross_notional_usd, patch_portfolio_cap_usd)`).
    pub portfolio_cap_usd: f64,
    pub binding_summary: RiskCapBindingSummary,
    pub per_symbol_diffs: Vec<SymbolRiskCapDiff>,
}

/// Structured output emitted by `cross_venue basis-portfolio-verify-risk-caps`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiskCapPatchVerificationReport {
    pub verified: bool,
    pub live_authorized: bool,
    pub schema_version: String,
    pub promotion_status: String,
    pub source_cohort_label: String,
    pub evaluated_target_arm: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_calibrated_arm: Option<String>,
    pub joint_verdict: PromotionVerdict,
    pub effective_trials_count: u64,
    pub window_count: usize,
    pub latest_window_label: String,
    pub patch_sha256: String,
    pub source_dossier_sha256: String,
    pub source_inputs_bundle_sha256: String,
    pub dossier_reverified: bool,
    pub spec_inputs_reverified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run_preview: Option<RiskCapDryRunPreview>,
}

pub(super) fn validate_canonical_output_path(label: &str, out_path: &Path) -> Result<()> {
    validate_unsealed_path(label, out_path)?;
    if let Ok(meta) = fs::symlink_metadata(out_path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing symlinked {label} '{}'",
            out_path.display()
        );
    }
    let mut ancestor = out_path.parent();
    while let Some(dir) = ancestor {
        if dir.as_os_str().is_empty() {
            break;
        }
        if fs::symlink_metadata(dir).is_ok() {
            let canon = fs::canonicalize(dir)
                .with_context(|| format!("canonicalize {label} ancestor '{}'", dir.display()))?;
            validate_unsealed_path(&format!("{label}_canonical_parent"), &canon)?;
            break;
        }
        ancestor = dir.parent();
    }
    Ok(())
}

impl RiskCapPatchVerificationReport {
    /// Render a concise Markdown operator review summary (permanently stamped `live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# AlephTX Offline Risk-Cap Patch Verification\n");
        let _ = writeln!(out, "| Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(out, "| Verified | **{}** |", self.verified);
        let _ = writeln!(
            out,
            "| Live Authorized | `{}` (offline review only) |",
            self.live_authorized
        );
        let _ = writeln!(
            out,
            "| Promotion Status | `{}` |",
            sanitize_md_cell(&self.promotion_status)
        );
        let _ = writeln!(
            out,
            "| Source Cohort | `{}` |",
            sanitize_md_cell(&self.source_cohort_label)
        );
        let _ = writeln!(
            out,
            "| Evaluated Target Arm | `{}` |",
            sanitize_md_cell(&self.evaluated_target_arm)
        );
        if let Some(arm) = &self.verified_calibrated_arm {
            let _ = writeln!(
                out,
                "| Verified Calibrated Arm | `{}` |",
                sanitize_md_cell(arm)
            );
        }
        let _ = writeln!(
            out,
            "| Latest Window | `{}` ({} windows) |",
            sanitize_md_cell(&self.latest_window_label),
            self.window_count
        );
        let _ = writeln!(
            out,
            "| Dossier Reverified | `{}` |",
            self.dossier_reverified
        );
        let _ = writeln!(
            out,
            "| Spec Inputs Reverified | `{}` |",
            self.spec_inputs_reverified
        );
        let _ = writeln!(
            out,
            "| Patch SHA-256 | `{}` |",
            sanitize_md_cell(&self.patch_sha256)
        );
        let _ = writeln!(
            out,
            "| Source Dossier SHA-256 | `{}` |",
            sanitize_md_cell(&self.source_dossier_sha256)
        );
        if let Some(prev) = &self.dry_run_preview {
            let mode_s = match prev.mode {
                RiskCapPreviewMode::LatestWindowPlan => "latest_window_plan",
                RiskCapPreviewMode::ConservativeEnvelope => "conservative_envelope",
            };
            let pre_port_s = prev
                .pre_portfolio_max_gross_notional_usd
                .map_or_else(|| "unbounded".to_owned(), |v| format!("{v:.2}"));
            let _ = writeln!(
                out,
                "\n## Read-Only Dry-Run Clamping Preview (`{mode_s}`, `live_applied=false`, PortfolioCap: `{pre_port_s}` -> `{:.2}`)\n",
                prev.portfolio_cap_usd
            );
            let _ = writeln!(
                out,
                "| Symbol | VenuePair | CapKey | EffMaxNtl(\\$) Pre -> Post | EffClip(\\$) Pre -> Post | NtlRed(%) | ClipRed(%) |"
            );
            let _ = writeln!(out, "| --- | --- | --- | --- | --- | ---: | ---: |");
            for d in &prev.per_symbol_diffs {
                let pre_ntl = d.pre_max_notional_usd.max(d.pre_max_total_notional_usd);
                let post_ntl = d.post_max_notional_usd.max(d.post_max_total_notional_usd);
                let pre_clip = d.pre_clip_usd.max(d.pre_max_order_usd);
                let post_clip = d.post_clip_usd.max(d.post_max_order_usd);
                let _ = writeln!(
                    out,
                    "| `{}` | `{}` | `{}` | {:.2} -> {:.2} | {:.2} -> {:.2} | {:.1}% | {:.1}% |",
                    sanitize_md_cell(&d.symbol),
                    sanitize_md_cell(&d.venue_pair),
                    sanitize_md_cell(&d.matched_cap_key),
                    pre_ntl,
                    post_ntl,
                    pre_clip,
                    post_clip,
                    d.notional_reduction_pct,
                    d.clip_reduction_pct,
                );
            }
        }
        out
    }
}

/// Re-verify that a serialized [`VerifiedRiskCapPatch`] is bit-identically reproduced by
/// [`export_verified_risk_cap_patch`] from its source [`WalkForwardPromotionDossier`].
pub fn verify_patch_against_dossier(
    patch: &VerifiedRiskCapPatch,
    dossier: &WalkForwardPromotionDossier,
    spec_inputs_reverified: bool,
) -> Result<()> {
    verify_risk_cap_patch_digest(patch)?;
    ensure!(
        !patch.spec_inputs_reverified || spec_inputs_reverified,
        "patch claims spec_inputs_reverified=true; pass --verify-spec-inputs <STRESS_SPEC> to corroborate"
    );
    ensure!(
        dossier.dossier_sha256 == patch.source_dossier_sha256,
        "patch source_dossier_sha256 '{}' does not match verified dossier '{}'",
        patch.source_dossier_sha256,
        dossier.dossier_sha256
    );
    ensure!(
        dossier.inputs_bundle_sha256 == patch.source_inputs_bundle_sha256,
        "patch source_inputs_bundle_sha256 '{}' does not match verified dossier '{}'",
        patch.source_inputs_bundle_sha256,
        dossier.inputs_bundle_sha256
    );
    let allow_non_retain = patch.promotion_status != "RETAIN_VERIFIED";
    let rebuilt =
        export_verified_risk_cap_patch(dossier, patch.spec_inputs_reverified, allow_non_retain)?;
    ensure!(
        rebuilt == *patch,
        "serialized VerifiedRiskCapPatch diverges from patch deterministically rebuilt from dossier '{}' (stored_sha={} rebuilt_sha={})",
        dossier.cohort_label,
        patch.patch_sha256,
        rebuilt.patch_sha256
    );
    Ok(())
}

fn reduction_pct(pre: f64, post: f64) -> f64 {
    if pre.is_finite() && post.is_finite() && pre > 0.0 {
        ((1.0 - post / pre) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn resolve_conservative_caps_bijection(
    patch: &VerifiedRiskCapPatch,
    slots: &[RiskCapSlotMatchKey<'_>],
) -> Result<Vec<(String, ResolvedSlotRiskCap)>> {
    let mut by_sym: BTreeMap<String, ResolvedSlotRiskCap> = BTreeMap::new();
    for cap in &patch.conservative_symbol_caps {
        let norm = cap.symbol.trim().to_ascii_uppercase();
        ensure!(
            !norm.is_empty(),
            "conservative_symbol_caps contains empty symbol"
        );
        ensure!(
            by_sym
                .insert(
                    norm.clone(),
                    ResolvedSlotRiskCap {
                        max_notional_usd: cap.min_max_notional_usd,
                        clip_usd: cap.min_clip_usd,
                    },
                )
                .is_none(),
            "duplicate normalized symbol '{norm}' in conservative_symbol_caps"
        );
    }

    let mut out = Vec::with_capacity(slots.len());
    let mut used: BTreeMap<String, String> = BTreeMap::new();
    for slot in slots {
        let exact_key = slot.exact_key.trim().to_ascii_uppercase();
        let base_key = canonical_risk_base_symbol(slot.base_source);
        let found = if let Some(&caps) = by_sym.get(&exact_key) {
            Some((exact_key, caps))
        } else if let Some(&caps) = by_sym.get(&base_key) {
            Some((base_key, caps))
        } else {
            None
        };
        let (matched_key, caps) = found.with_context(|| {
            format!(
                "manifest entry '{}' is uncovered by conservative_symbol_caps",
                slot.label
            )
        })?;
        if let Some(prev) = used.insert(matched_key.clone(), slot.label.to_owned()) {
            anyhow::bail!(
                "ambiguous conservative risk cap symbol '{matched_key}' matched multiple manifest entries ('{prev}' and '{}')",
                slot.label
            );
        }
        out.push((matched_key, caps));
    }
    for key in by_sym.keys() {
        ensure!(
            used.contains_key(key),
            "conservative risk cap symbol '{key}' matched no manifest entry"
        );
    }
    Ok(out)
}

/// Run a strictly read-only, in-memory tighten-only clamping preview of a verified
/// [`VerifiedRiskCapPatch`] against an unsealed on-disk [`PortfolioReplayManifest`].
pub fn preview_risk_cap_patch_on_manifest_file(
    patch: &VerifiedRiskCapPatch,
    manifest_path: &Path,
    use_conservative_envelope: bool,
) -> Result<RiskCapDryRunPreview> {
    verify_risk_cap_patch_digest(patch)?;
    validate_unsealed_path("preview_manifest", manifest_path)?;
    let byte_len = reject_symlink_and_check_regular_file(manifest_path, "preview_manifest")?;
    ensure!(
        byte_len <= MAX_DOSSIER_JSON_BYTES,
        "preview_manifest '{}' exceeds maximum allowed size ({byte_len} > {MAX_DOSSIER_JSON_BYTES} bytes)",
        manifest_path.display()
    );
    let manifest_canon = fs::canonicalize(manifest_path).with_context(|| {
        format!(
            "canonicalize preview_manifest '{}'",
            manifest_path.display()
        )
    })?;
    validate_unsealed_path("preview_manifest_canonical", &manifest_canon)?;

    // Pre-screen every nested config_path and tape_path for symlinks, size caps, and canonical
    // sealed-holdout resolution BEFORE load_manifest_and_configs opens any nested file.
    let raw_manifest = fs::read_to_string(manifest_path)
        .with_context(|| format!("read preview_manifest '{}'", manifest_path.display()))?;
    let pre_manifest: PortfolioReplayManifest = serde_json::from_str(&raw_manifest)
        .with_context(|| format!("parse preview_manifest '{}'", manifest_path.display()))?;
    pre_manifest.validate()?;
    let base_dir = manifest_path.parent();
    for entry in &pre_manifest.entries {
        let cfg_p = resolve_manifest_path(base_dir, &entry.config_path);
        validate_unsealed_path("preview_config", &cfg_p)?;
        let cfg_len = reject_symlink_and_check_regular_file(&cfg_p, "preview_config")?;
        ensure!(
            cfg_len <= MAX_DOSSIER_JSON_BYTES,
            "preview_config '{}' exceeds maximum allowed size ({cfg_len} > {MAX_DOSSIER_JSON_BYTES} bytes)",
            cfg_p.display()
        );
        let cfg_canon = fs::canonicalize(&cfg_p)
            .with_context(|| format!("canonicalize preview_config '{}'", cfg_p.display()))?;
        validate_unsealed_path("preview_config_canonical", &cfg_canon)?;

        let tape_p = resolve_manifest_path(base_dir, &entry.tape_path);
        validate_unsealed_path("preview_tape", &tape_p)?;
        if fs::symlink_metadata(&tape_p).is_ok() || entry.tape_sha256.is_some() {
            let _ = reject_symlink_and_check_regular_file(&tape_p, "preview_tape")?;
            let tape_canon = fs::canonicalize(&tape_p)
                .with_context(|| format!("canonicalize preview_tape '{}'", tape_p.display()))?;
            validate_unsealed_path("preview_tape_canonical", &tape_canon)?;
        }
    }

    let (manifest, configs) = load_manifest_and_configs(&patch.source_cohort_label, manifest_path)?;
    let keys: Vec<RiskCapSlotMatchKey<'_>> = manifest
        .entries
        .iter()
        .map(|e| RiskCapSlotMatchKey {
            exact_key: &e.symbol,
            base_source: &e.symbol,
            label: &e.symbol,
        })
        .collect();

    let (mode, portfolio_cap_usd, matched_caps): (
        RiskCapPreviewMode,
        f64,
        Vec<(String, ResolvedSlotRiskCap)>,
    ) = if use_conservative_envelope {
        let resolved = resolve_conservative_caps_bijection(patch, &keys)?;
        (
            RiskCapPreviewMode::ConservativeEnvelope,
            patch.conservative_total_cap_usd,
            resolved,
        )
    } else {
        let (plan, resolved) =
            resolve_risk_cap_allocations(&patch.latest_window_cap_request, &keys, true)?;
        ensure!(
            plans_match(&plan, &patch.latest_window_cap_plan),
            "re-solved latest_window_cap_request diverges from patch.latest_window_cap_plan"
        );
        let plan_keys: BTreeMap<String, String> = plan
            .allocations
            .iter()
            .map(|a| (a.symbol.trim().to_ascii_uppercase(), a.symbol.clone()))
            .collect();
        let mut pairs = Vec::with_capacity(resolved.len());
        for (slot, cap_opt) in keys.iter().zip(resolved) {
            let caps = cap_opt.context("bijection violation: missing resolved cap")?;
            let exact = slot.exact_key.trim().to_ascii_uppercase();
            let base = canonical_risk_base_symbol(slot.base_source);
            let k_label = plan_keys
                .get(&exact)
                .or_else(|| plan_keys.get(&base))
                .cloned()
                .unwrap_or(base);
            pairs.push((k_label, caps));
        }
        (
            RiskCapPreviewMode::LatestWindowPlan,
            patch.latest_window_cap_plan.total_cap_usd,
            pairs,
        )
    };

    let pre_cores: Vec<_> = configs.iter().map(|c| c.core.clone()).collect();
    let mut post_cores = pre_cores.clone();
    for (core, (_, cap)) in post_cores.iter_mut().zip(matched_caps.iter()) {
        clamp_basis_core_caps(core, cap.max_notional_usd, cap.clip_usd);
    }
    let binding_summary = summarize_risk_cap_binding(&pre_cores, &post_cores)?;

    let mut per_symbol_diffs = Vec::with_capacity(manifest.entries.len());
    for (((entry, pre), post), (matched_key, _)) in manifest
        .entries
        .iter()
        .zip(pre_cores.iter())
        .zip(post_cores.iter())
        .zip(matched_caps)
    {
        let pre_ntl = pre.max_notional_usd.max(pre.max_total_notional_usd);
        let post_ntl = post.max_notional_usd.max(post.max_total_notional_usd);
        let pre_clip = pre.clip_usd.max(pre.max_order_usd);
        let post_clip = post.clip_usd.max(post.max_order_usd);
        per_symbol_diffs.push(SymbolRiskCapDiff {
            symbol: entry.symbol.clone(),
            venue_pair: entry.venue_pair.clone(),
            matched_cap_key: matched_key,
            pre_max_notional_usd: pre.max_notional_usd,
            post_max_notional_usd: post.max_notional_usd,
            pre_max_total_notional_usd: pre.max_total_notional_usd,
            post_max_total_notional_usd: post.max_total_notional_usd,
            pre_clip_usd: pre.clip_usd,
            post_clip_usd: post.clip_usd,
            pre_max_order_usd: pre.max_order_usd,
            post_max_order_usd: post.max_order_usd,
            notional_reduction_pct: reduction_pct(pre_ntl, post_ntl),
            clip_reduction_pct: reduction_pct(pre_clip, post_clip),
        });
    }
    per_symbol_diffs.sort_by(|a, b| {
        a.symbol
            .cmp(&b.symbol)
            .then_with(|| a.venue_pair.cmp(&b.venue_pair))
    });

    let pre_portfolio_cap = manifest.portfolio_max_gross_notional_usd;
    let effective_portfolio_cap =
        pre_portfolio_cap.map_or(portfolio_cap_usd, |pre| pre.min(portfolio_cap_usd));

    Ok(RiskCapDryRunPreview {
        mode,
        live_applied: false,
        manifest_symbol_count: manifest.entries.len(),
        pre_portfolio_max_gross_notional_usd: pre_portfolio_cap,
        patch_portfolio_cap_usd: portfolio_cap_usd,
        portfolio_cap_usd: effective_portfolio_cap,
        binding_summary,
        per_symbol_diffs,
    })
}

#[derive(Debug, Clone)]
struct VerifyRiskCapsCliArgs {
    patch_json: PathBuf,
    expected_patch_sha256: Option<String>,
    verify_dossier: Option<PathBuf>,
    verify_spec_inputs: Option<PathBuf>,
    require_retain: bool,
    preview_manifest: Option<PathBuf>,
    use_conservative_envelope: bool,
    markdown_out: Option<PathBuf>,
}

fn parse_verify_risk_caps_cli_args(args: &[String]) -> Result<VerifyRiskCapsCliArgs> {
    let mut patch_json: Option<PathBuf> = None;
    let mut expected_patch_sha256: Option<String> = None;
    let mut verify_dossier: Option<PathBuf> = None;
    let mut verify_spec_inputs: Option<PathBuf> = None;
    let mut require_retain = false;
    let mut preview_manifest: Option<PathBuf> = None;
    let mut use_conservative_envelope = false;
    let mut markdown_out: Option<PathBuf> = None;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--expected-patch-sha256=") {
            ensure!(
                expected_patch_sha256.is_none(),
                "duplicate --expected-patch-sha256 flag"
            );
            expected_patch_sha256 = Some(raw.to_owned());
            idx += 1;
        } else if arg == "--expected-patch-sha256" {
            ensure!(
                expected_patch_sha256.is_none(),
                "duplicate --expected-patch-sha256 flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!(
                    "--expected-patch-sha256 requires a hex64 digest; {VERIFY_RISK_CAPS_CLI_USAGE}"
                )
            })?;
            expected_patch_sha256 = Some(raw.clone());
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--verify-dossier=") {
            ensure!(verify_dossier.is_none(), "duplicate --verify-dossier flag");
            ensure!(
                !raw.trim().is_empty(),
                "--verify-dossier path cannot be empty"
            );
            verify_dossier = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--verify-dossier" {
            ensure!(verify_dossier.is_none(), "duplicate --verify-dossier flag");
            let raw = args.get(idx + 1).with_context(|| {
                format!("--verify-dossier requires a path; {VERIFY_RISK_CAPS_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--verify-dossier path cannot be empty"
            );
            verify_dossier = Some(PathBuf::from(raw));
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
                format!("--verify-spec-inputs requires a path; {VERIFY_RISK_CAPS_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--verify-spec-inputs path cannot be empty"
            );
            verify_spec_inputs = Some(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--preview-manifest=") {
            ensure!(
                preview_manifest.is_none(),
                "duplicate --preview-manifest flag"
            );
            ensure!(
                !raw.trim().is_empty(),
                "--preview-manifest path cannot be empty"
            );
            preview_manifest = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--preview-manifest" {
            ensure!(
                preview_manifest.is_none(),
                "duplicate --preview-manifest flag"
            );
            let raw = args.get(idx + 1).with_context(|| {
                format!("--preview-manifest requires a path; {VERIFY_RISK_CAPS_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--preview-manifest path cannot be empty"
            );
            preview_manifest = Some(PathBuf::from(raw));
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--markdown-out=") {
            ensure!(markdown_out.is_none(), "duplicate --markdown-out flag");
            ensure!(
                !raw.trim().is_empty(),
                "--markdown-out path cannot be empty"
            );
            markdown_out = Some(PathBuf::from(raw));
            idx += 1;
        } else if arg == "--markdown-out" {
            ensure!(markdown_out.is_none(), "duplicate --markdown-out flag");
            let raw = args.get(idx + 1).with_context(|| {
                format!("--markdown-out requires a path; {VERIFY_RISK_CAPS_CLI_USAGE}")
            })?;
            ensure!(
                !raw.trim().is_empty(),
                "--markdown-out path cannot be empty"
            );
            markdown_out = Some(PathBuf::from(raw));
            idx += 2;
        } else if arg == "--require-retain" {
            require_retain = true;
            idx += 1;
        } else if arg == "--use-conservative-envelope" {
            use_conservative_envelope = true;
            idx += 1;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown basis-portfolio-verify-risk-caps flag '{arg}'; {VERIFY_RISK_CAPS_CLI_USAGE}"
            );
        } else {
            ensure!(
                patch_json.is_none(),
                "unexpected extra positional argument '{arg}'; {VERIFY_RISK_CAPS_CLI_USAGE}"
            );
            patch_json = Some(PathBuf::from(arg));
            idx += 1;
        }
    }

    let patch_json =
        patch_json.with_context(|| format!("missing PATCH_JSON; {VERIFY_RISK_CAPS_CLI_USAGE}"))?;
    validate_optional_sha256_hex("--expected-patch-sha256", expected_patch_sha256.as_deref())?;
    ensure!(
        verify_spec_inputs.is_none() || verify_dossier.is_some(),
        "--verify-spec-inputs requires --verify-dossier"
    );
    ensure!(
        !use_conservative_envelope || preview_manifest.is_some(),
        "--use-conservative-envelope requires --preview-manifest"
    );
    Ok(VerifyRiskCapsCliArgs {
        patch_json,
        expected_patch_sha256,
        verify_dossier,
        verify_spec_inputs,
        require_retain,
        preview_manifest,
        use_conservative_envelope,
        markdown_out,
    })
}

/// Fail-closed loader + cryptographic/semantic verifier for a serialized [`VerifiedRiskCapPatch`]
/// file shared by `basis-portfolio-verify-risk-caps` and `basis-portfolio-audit-bundle`.
pub(super) fn load_and_verify_risk_cap_patch_file(
    patch_json: &Path,
    expected_patch_sha256: Option<&str>,
) -> Result<VerifiedRiskCapPatch> {
    validate_unsealed_path("patch_json", patch_json)?;
    validate_optional_sha256_hex("--expected-patch-sha256", expected_patch_sha256)?;
    let byte_len = reject_symlink_and_check_regular_file(patch_json, "patch_json")?;
    ensure!(
        byte_len <= MAX_DOSSIER_JSON_BYTES,
        "patch_json '{}' exceeds maximum allowed size ({byte_len} > {MAX_DOSSIER_JSON_BYTES} bytes)",
        patch_json.display()
    );
    let patch_canon = fs::canonicalize(patch_json)
        .with_context(|| format!("canonicalize patch_json '{}'", patch_json.display()))?;
    validate_unsealed_path("patch_json_canonical", &patch_canon)?;
    let raw = fs::read_to_string(patch_json)
        .with_context(|| format!("read patch_json '{}'", patch_json.display()))?;
    let patch: VerifiedRiskCapPatch = serde_json::from_str(&raw)
        .with_context(|| format!("parse VerifiedRiskCapPatch '{}'", patch_json.display()))?;
    verify_risk_cap_patch_digest(&patch)?;
    if let Some(exp) = expected_patch_sha256 {
        let exp_norm = exp.trim().to_ascii_lowercase();
        ensure!(
            patch.patch_sha256 == exp_norm,
            "patch_sha256 mismatch against --expected-patch-sha256: expected={exp_norm} actual={}",
            patch.patch_sha256
        );
    }
    Ok(patch)
}

/// Execute `cross_venue basis-portfolio-verify-risk-caps [--expected-patch-sha256 <HEX64>]
/// [--verify-dossier <DOSSIER_JSON>] [--verify-spec-inputs <STRESS_SPEC>] [--require-retain]
/// [--preview-manifest <MANIFEST_JSON>] [--use-conservative-envelope] [--markdown-out <PATH>]
/// <PATCH_JSON>` (`Milestone 35A`).
pub fn run_portfolio_verify_risk_caps_cli_args(args: &[String]) -> Result<serde_json::Value> {
    let parsed = parse_verify_risk_caps_cli_args(args)?;
    if let Some(md) = &parsed.markdown_out {
        validate_canonical_output_path("markdown_out", md)?;
    }
    let patch = load_and_verify_risk_cap_patch_file(
        &parsed.patch_json,
        parsed.expected_patch_sha256.as_deref(),
    )?;

    if parsed.require_retain {
        ensure!(
            patch.promotion_status == "RETAIN_VERIFIED"
                && patch.joint_verdict == PromotionVerdict::Retain
                && patch.verified_calibrated_arm.is_some()
                && patch.symbols_consistent_across_all_windows,
            "basis-portfolio-verify-risk-caps --require-retain failed for cohort '{}' (promotion_status={}, joint_verdict={})",
            patch.source_cohort_label,
            patch.promotion_status,
            patch.joint_verdict.as_str()
        );
    }

    let mut dossier_reverified = false;
    let mut spec_inputs_reverified = false;
    if let Some(dossier_path) = &parsed.verify_dossier {
        let (dossier, spec_ok) = load_and_verify_dossier_with_options(
            dossier_path,
            Some(&patch.source_dossier_sha256),
            Some(&patch.source_inputs_bundle_sha256),
            parsed.verify_spec_inputs.as_deref(),
        )?;
        verify_patch_against_dossier(&patch, &dossier, spec_ok)?;
        dossier_reverified = true;
        spec_inputs_reverified = spec_ok;
    }

    let dry_run_preview = if let Some(mp) = &parsed.preview_manifest {
        Some(preview_risk_cap_patch_on_manifest_file(
            &patch,
            mp,
            parsed.use_conservative_envelope,
        )?)
    } else {
        None
    };

    let report = RiskCapPatchVerificationReport {
        verified: true,
        live_authorized: false,
        schema_version: patch.schema_version,
        promotion_status: patch.promotion_status,
        source_cohort_label: patch.source_cohort_label,
        evaluated_target_arm: patch.evaluated_target_arm,
        verified_calibrated_arm: patch.verified_calibrated_arm,
        joint_verdict: patch.joint_verdict,
        effective_trials_count: patch.effective_trials_count,
        window_count: patch.window_count,
        latest_window_label: patch.latest_window_label,
        patch_sha256: patch.patch_sha256,
        source_dossier_sha256: patch.source_dossier_sha256,
        source_inputs_bundle_sha256: patch.source_inputs_bundle_sha256,
        dossier_reverified,
        spec_inputs_reverified,
        dry_run_preview,
    };

    if let Some(md_path) = &parsed.markdown_out {
        write_artifact_file(md_path, &report.summary_markdown(), "markdown_out")?;
    }
    Ok(serde_json::to_value(&report)?)
}
