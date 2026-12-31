//! Tamper-evident multi-cohort offline promotion ledger auditor (`Milestone 38B`).
//!
//! Verifies an ordered sequence of serialized [`WalkForwardPromotionDossier`] artifacts via
//! [`verify_dossier_digest`], enforces cross-cohort uniqueness (`cohort_label`, `dossier_sha256`,
//! `inputs_bundle_sha256`), detects overlapping OOS evaluation/drain intervals and duplicate
//! window labels across cohorts, checks non-decreasing cumulative trial accounting
//! (`effective_trials_count` & `m_cum_trials_applied`), links entries via a SHA-256 hash chain,
//! and emits a strictly offline [`PromotionLedgerReport`] (`live_authorized: false`).

#[path = "basis_replay_ledger_cli.rs"]
mod cli;
#[path = "basis_replay_ledger_verify.rs"]
mod verify;

use super::ablation::guard::validate_unsealed_identifier;
use super::dossier::{
    WalkForwardPromotionDossier, hex_lower, load_and_verify_dossier_with_options,
    stabilize_json_value_floats, verify_dossier_digest,
};
use super::promotion::PromotionVerdict;
use super::*;
pub use cli::run_portfolio_audit_ledger_cli_args;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
pub use verify::verify_promotion_ledger_digest;
use verify::{
    ChainEntryInput, LedgerGateInputs, compute_entry_chain_sha256, compute_non_decreasing_trials,
    compute_window_overlaps, evaluate_ledger_gates,
};

/// Schema version tag embedded in every serialized [`PromotionLedgerReport`].
pub const PROMOTION_LEDGER_SCHEMA_VERSION: &str = "alephtx_promotion_ledger_v1";

fn is_false(v: &bool) -> bool {
    !*v
}

/// Governance policy governing [`audit_verified_dossiers_ledger`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromotionLedgerPolicy {
    /// Optional minimum number of verified distinct cohorts required (`>= 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cohorts: Option<usize>,
    /// Optional minimum number of cohorts achieving `joint_verdict == RETAIN` (`>= 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_retain_cohorts: Option<usize>,
    /// Optional floor in `(0, 1]` on fraction of cohorts achieving `RETAIN`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_retain_rate: Option<f64>,
    /// Forbid any cross-cohort overlapping `[eval_start_ms, drain_end_ms]` window intervals or
    /// duplicate case-insensitive window labels across cohorts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub forbid_overlapping_windows: bool,
    /// Require monotonically non-decreasing `effective_trials_count` and `m_cum_trials_applied`
    /// across sequential cohorts (detects trial-budget amnesia / reset).
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_non_decreasing_trials: bool,
    /// Require every cohort in the ledger to survive all Attack-5 stress scenarios.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_all_stress_survived: bool,
    /// Optional upper bound on total single-leg orphans summed across all cohorts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_orphans: Option<u64>,
    /// Optional floor on aggregate baseline cumulative terminal equity summed across cohorts (USD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_aggregate_equity_usd: Option<f64>,
    /// Optional required `evaluated_target_arm` enforced identically across every cohort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_target_arm: Option<String>,
}

impl PromotionLedgerPolicy {
    /// Returns `true` when at least one explicit cross-cohort governance gate is configured.
    #[must_use]
    pub fn has_active_gates(&self) -> bool {
        self.min_cohorts.is_some()
            || self.min_retain_cohorts.is_some()
            || self.min_retain_rate.is_some()
            || self.forbid_overlapping_windows
            || self.require_non_decreasing_trials
            || self.require_all_stress_survived
            || self.max_total_orphans.is_some()
            || self.min_aggregate_equity_usd.is_some()
            || self.required_target_arm.is_some()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(mc) = self.min_cohorts {
            ensure!(mc >= 1, "ledger policy min_cohorts must be >= 1");
        }
        if let Some(mr) = self.min_retain_cohorts {
            ensure!(mr >= 1, "ledger policy min_retain_cohorts must be >= 1");
        }
        if let Some(rate) = self.min_retain_rate {
            ensure!(
                rate.is_finite() && rate > 0.0 && rate <= 1.0,
                "ledger policy min_retain_rate must be finite and in (0, 1]"
            );
        }
        if let Some(eq) = self.min_aggregate_equity_usd {
            ensure!(
                eq.is_finite(),
                "ledger policy min_aggregate_equity_usd must be finite"
            );
        }
        if let Some(arm) = &self.required_target_arm {
            let trimmed = arm.trim();
            ensure!(
                !trimmed.is_empty(),
                "ledger policy required_target_arm cannot be blank"
            );
            validate_unsealed_identifier("ledger.policy.required_target_arm", trimmed)?;
        }
        Ok(())
    }
}

/// Evaluation/drain span recorded per walk-forward window in a [`PromotionLedgerEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerWindowSpan {
    pub window_label: String,
    pub eval_start_ms: u64,
    pub eval_end_ms: u64,
    pub drain_end_ms: u64,
}

/// One hash-chained verified cohort record inside [`PromotionLedgerReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionLedgerEntry {
    pub cohort_index: usize,
    pub cohort_label: String,
    pub dossier_sha256: String,
    pub inputs_bundle_sha256: String,
    pub evaluated_target_arm: String,
    pub joint_verdict: PromotionVerdict,
    pub baseline_verdict: PromotionVerdict,
    pub stress_survived_all: bool,
    pub all_scenarios_parity_passed: bool,
    pub all_scenarios_conservation_passed: bool,
    pub window_count: usize,
    pub scenario_count: usize,
    pub effective_trials_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m_cum_trials_applied: Option<u64>,
    pub earliest_eval_start_ms: u64,
    pub latest_drain_end_ms: u64,
    pub baseline_cum_equity_usd: f64,
    pub baseline_stitched_drawdown_usd: f64,
    pub baseline_orphans: u64,
    pub worst_stress_cum_equity_usd: f64,
    pub window_spans: Vec<LedgerWindowSpan>,
    pub chain_sha256: String,
}

/// Tamper-evident, strictly offline multi-cohort promotion governance ledger (`Milestone 38B`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromotionLedgerReport {
    pub schema_version: String,
    /// Permanently `false` (strictly offline governance ledger; never authorizes live execution).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    pub policy: PromotionLedgerPolicy,
    pub all_gates_passed: bool,
    pub cohort_count: usize,
    pub retain_cohort_count: usize,
    pub hold_cohort_count: usize,
    pub eliminate_cohort_count: usize,
    pub retain_rate: f64,
    pub all_cohorts_stress_survived: bool,
    pub all_cohorts_parity_passed: bool,
    pub overlapping_window_pairs: usize,
    pub duplicate_window_labels: usize,
    pub non_decreasing_trials: bool,
    pub aggregate_baseline_cum_equity_usd: f64,
    pub max_cohort_stitched_drawdown_usd: f64,
    pub total_baseline_orphans: u64,
    pub entries: Vec<PromotionLedgerEntry>,
    pub blocking_reasons: Vec<String>,
    pub head_chain_sha256: String,
    pub ledger_sha256: String,
}

/// Compute the canonical SHA-256 hex digest of a [`PromotionLedgerReport`] with `ledger_sha256`
/// cleared.
pub fn compute_canonical_ledger_sha256(report: &PromotionLedgerReport) -> Result<String> {
    let mut canonical = report.clone();
    canonical.ledger_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical promotion ledger")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn stabilize_ledger_json_roundtrip(report: &mut PromotionLedgerReport) -> Result<()> {
    let mut val =
        serde_json::to_value(&*report).context("serialize promotion ledger for stabilization")?;
    stabilize_json_value_floats(&mut val);
    *report = serde_json::from_value(val).context("deserialize stabilized promotion ledger")?;
    let bytes = serde_json::to_vec(&*report).context("re-serialize stabilized promotion ledger")?;
    let reparsed: PromotionLedgerReport =
        serde_json::from_slice(&bytes).context("re-parse stabilized promotion ledger")?;
    ensure!(
        reparsed == *report,
        "promotion ledger failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

/// Audit an ordered sequence of in-memory [`WalkForwardPromotionDossier`] values into a
/// hash-chained tamper-evident [`PromotionLedgerReport`].
pub fn audit_verified_dossiers_ledger(
    dossiers: &[WalkForwardPromotionDossier],
    policy: &PromotionLedgerPolicy,
) -> Result<PromotionLedgerReport> {
    policy.validate()?;
    ensure!(
        !dossiers.is_empty(),
        "promotion ledger requires at least one verified dossier"
    );

    let mut seen_cohorts = BTreeSet::new();
    let mut seen_dossier_shas = BTreeSet::new();
    let mut seen_input_shas = BTreeSet::new();
    let mut entries = Vec::with_capacity(dossiers.len());
    let mut prev_chain = [0_u8; 32];

    let mut retain_cnt = 0_usize;
    let mut hold_cnt = 0_usize;
    let mut elim_cnt = 0_usize;
    let mut agg_eq = 0.0_f64;
    let mut max_dd = 0.0_f64;
    let mut total_orphans = 0_u64;

    for (idx, dossier) in dossiers.iter().enumerate() {
        verify_dossier_digest(dossier)
            .with_context(|| format!("ledger dossier[{idx}] verification failed"))?;

        let cohort_key = dossier.cohort_label.trim().to_ascii_uppercase();
        ensure!(
            seen_cohorts.insert(cohort_key),
            "duplicate cohort_label '{}' in promotion ledger",
            dossier.cohort_label
        );
        ensure!(
            seen_dossier_shas.insert(dossier.dossier_sha256.clone()),
            "duplicate dossier_sha256 '{}' in promotion ledger (replayed cohort evidence)",
            dossier.dossier_sha256
        );
        ensure!(
            seen_input_shas.insert(dossier.inputs_bundle_sha256.clone()),
            "duplicate inputs_bundle_sha256 '{}' in promotion ledger (double-counted input bundle)",
            dossier.inputs_bundle_sha256
        );

        let base_sc = dossier
            .stress_report
            .scenarios
            .first()
            .context("dossier missing baseline scenario")?;
        let target_arm = base_sc
            .walkforward
            .arms
            .iter()
            .find(|a| a.name == dossier.evaluated_target_arm)
            .with_context(|| {
                format!(
                    "cohort '{}' evaluated_target_arm '{}' missing from baseline walkforward",
                    dossier.cohort_label, dossier.evaluated_target_arm
                )
            })?;

        let mut spans = Vec::with_capacity(base_sc.walkforward.windows.len());
        let mut earliest_eval = u64::MAX;
        let mut latest_drain = 0_u64;
        for w in &base_sc.walkforward.windows {
            ensure!(
                w.eval_start_ms < w.eval_end_ms && w.eval_end_ms <= w.drain_end_ms,
                "cohort '{}' window '{}' has invalid eval/drain bounds ({}..={}..={})",
                dossier.cohort_label,
                w.window_label,
                w.eval_start_ms,
                w.eval_end_ms,
                w.drain_end_ms
            );
            earliest_eval = earliest_eval.min(w.eval_start_ms);
            latest_drain = latest_drain.max(w.drain_end_ms);
            spans.push(LedgerWindowSpan {
                window_label: w.window_label.trim().to_owned(),
                eval_start_ms: w.eval_start_ms,
                eval_end_ms: w.eval_end_ms,
                drain_end_ms: w.drain_end_ms,
            });
        }
        ensure!(
            !spans.is_empty() && earliest_eval < latest_drain,
            "cohort '{}' produced invalid window span envelope",
            dossier.cohort_label
        );

        let worst_stress_eq = dossier
            .stress_report
            .scenarios
            .iter()
            .map(|sc| sc.target_cum_equity_usd)
            .min_by(f64::total_cmp)
            .unwrap_or(target_arm.cumulative_terminal_equity_usd);
        ensure!(
            worst_stress_eq.is_finite()
                && target_arm.cumulative_terminal_equity_usd.is_finite()
                && target_arm.stitched_close_max_drawdown_usd.is_finite()
                && target_arm.stitched_close_max_drawdown_usd >= 0.0,
            "cohort '{}' contains non-finite baseline or stress equity/drawdown",
            dossier.cohort_label
        );

        let (chain_bytes, chain_hex) = compute_entry_chain_sha256(&ChainEntryInput {
            prev_chain: &prev_chain,
            cohort_index: idx,
            cohort_label: &dossier.cohort_label,
            dossier_sha256: &dossier.dossier_sha256,
            inputs_bundle_sha256: &dossier.inputs_bundle_sha256,
            evaluated_target_arm: &dossier.evaluated_target_arm,
            joint_verdict: dossier.joint_verdict,
            effective_trials_count: dossier.effective_trials_count,
            m_cum_trials_applied: dossier.m_cum_trials_applied,
            earliest_eval_start_ms: earliest_eval,
            latest_drain_end_ms: latest_drain,
        });
        prev_chain = chain_bytes;

        match dossier.joint_verdict {
            PromotionVerdict::Retain => retain_cnt += 1,
            PromotionVerdict::Hold => hold_cnt += 1,
            PromotionVerdict::Eliminate => elim_cnt += 1,
        }
        agg_eq += target_arm.cumulative_terminal_equity_usd;
        ensure!(
            agg_eq.is_finite(),
            "non-finite aggregate baseline equity across ledger cohorts"
        );
        max_dd = max_dd.max(target_arm.stitched_close_max_drawdown_usd);
        total_orphans = total_orphans.saturating_add(target_arm.total_single_leg_orphans);

        entries.push(PromotionLedgerEntry {
            cohort_index: idx,
            cohort_label: dossier.cohort_label.clone(),
            dossier_sha256: dossier.dossier_sha256.clone(),
            inputs_bundle_sha256: dossier.inputs_bundle_sha256.clone(),
            evaluated_target_arm: dossier.evaluated_target_arm.clone(),
            joint_verdict: dossier.joint_verdict,
            baseline_verdict: dossier.baseline_verdict,
            stress_survived_all: dossier.stress_survived_all,
            all_scenarios_parity_passed: dossier.all_scenarios_parity_passed,
            all_scenarios_conservation_passed: dossier.all_scenarios_conservation_passed,
            window_count: spans.len(),
            scenario_count: dossier.stress_report.scenario_count,
            effective_trials_count: dossier.effective_trials_count,
            m_cum_trials_applied: dossier.m_cum_trials_applied,
            earliest_eval_start_ms: earliest_eval,
            latest_drain_end_ms: latest_drain,
            baseline_cum_equity_usd: target_arm.cumulative_terminal_equity_usd,
            baseline_stitched_drawdown_usd: target_arm.stitched_close_max_drawdown_usd,
            baseline_orphans: target_arm.total_single_leg_orphans,
            worst_stress_cum_equity_usd: worst_stress_eq,
            window_spans: spans,
            chain_sha256: chain_hex,
        });
    }

    let cohort_count = entries.len();
    let retain_rate = (retain_cnt as f64) / (cohort_count as f64);
    let all_cohorts_stress_survived = entries.iter().all(|e| e.stress_survived_all);
    let all_cohorts_parity_passed = entries
        .iter()
        .all(|e| e.all_scenarios_parity_passed && e.all_scenarios_conservation_passed);
    let (overlapping_window_pairs, duplicate_window_labels) = compute_window_overlaps(&entries);
    let non_decreasing_trials = compute_non_decreasing_trials(&entries);
    let head_chain_sha256 = entries
        .last()
        .map(|e| e.chain_sha256.clone())
        .context("empty promotion ledger entries")?;

    let blocking_reasons = evaluate_ledger_gates(&LedgerGateInputs {
        policy,
        cohort_count,
        retain_cohort_count: retain_cnt,
        retain_rate,
        all_cohorts_stress_survived,
        all_cohorts_parity_passed,
        overlapping_window_pairs,
        duplicate_window_labels,
        non_decreasing_trials,
        aggregate_baseline_cum_equity_usd: agg_eq,
        total_baseline_orphans: total_orphans,
        entries: &entries,
    });
    let all_gates_passed = blocking_reasons.is_empty();

    let mut report = PromotionLedgerReport {
        schema_version: PROMOTION_LEDGER_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        policy: policy.clone(),
        all_gates_passed,
        cohort_count,
        retain_cohort_count: retain_cnt,
        hold_cohort_count: hold_cnt,
        eliminate_cohort_count: elim_cnt,
        retain_rate,
        all_cohorts_stress_survived,
        all_cohorts_parity_passed,
        overlapping_window_pairs,
        duplicate_window_labels,
        non_decreasing_trials,
        aggregate_baseline_cum_equity_usd: agg_eq,
        max_cohort_stitched_drawdown_usd: max_dd,
        total_baseline_orphans: total_orphans,
        entries,
        blocking_reasons,
        head_chain_sha256,
        ledger_sha256: String::new(),
    };
    stabilize_ledger_json_roundtrip(&mut report)?;
    report.ledger_sha256 = compute_canonical_ledger_sha256(&report)?;
    verify_promotion_ledger_digest(&report)?;
    Ok(report)
}

/// Options for [`audit_dossier_files_ledger`].
#[derive(Debug, Clone)]
pub struct LedgerAuditFileOptions<'a> {
    pub dossier_paths: &'a [PathBuf],
    pub expected_dossier_sha256s: &'a [String],
    pub policy: PromotionLedgerPolicy,
}

/// Load, cryptographically verify, and audit a sequence of on-disk [`WalkForwardPromotionDossier`]
/// JSON files into a [`PromotionLedgerReport`].
pub fn audit_dossier_files_ledger(
    opts: &LedgerAuditFileOptions<'_>,
) -> Result<PromotionLedgerReport> {
    opts.policy.validate()?;
    ensure!(
        !opts.dossier_paths.is_empty(),
        "promotion ledger requires at least one dossier file"
    );
    ensure!(
        opts.expected_dossier_sha256s.is_empty()
            || opts.expected_dossier_sha256s.len() == opts.dossier_paths.len(),
        "--expected-dossier-sha256 count ({}) must be 0 or match dossier path count ({})",
        opts.expected_dossier_sha256s.len(),
        opts.dossier_paths.len()
    );
    let mut dossiers = Vec::with_capacity(opts.dossier_paths.len());
    for (idx, path) in opts.dossier_paths.iter().enumerate() {
        let exp = opts.expected_dossier_sha256s.get(idx).map(String::as_str);
        let (dossier, _) = load_and_verify_dossier_with_options(path, exp, None, None)
            .with_context(|| {
                format!(
                    "ledger dossier[{idx}] '{}' failed verification",
                    path.display()
                )
            })?;
        dossiers.push(dossier);
    }
    audit_verified_dossiers_ledger(&dossiers, &opts.policy)
}
