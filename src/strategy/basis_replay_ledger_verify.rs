//! Cryptographic chain hashing, cross-cohort overlap & trial-monotonicity checks, full semantic
//! digest verification, and sanitized Markdown rendering for [`super::PromotionLedgerReport`]
//! (`Milestone 38B`).

use super::super::ablation::guard::validate_unsealed_identifier;
use super::super::dossier::{hex_lower, validate_optional_sha256_hex};
use super::super::promotion::PromotionVerdict;
use super::super::stability::sanitize_md_cell;
use super::{
    PROMOTION_LEDGER_SCHEMA_VERSION, PromotionLedgerEntry, PromotionLedgerPolicy,
    PromotionLedgerReport, compute_canonical_ledger_sha256,
};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;

const LEDGER_CHAIN_DOMAIN: &[u8] = b"alephtx_promotion_ledger_chain_v1\0";

fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// Deterministically advance the tamper-evident SHA-256 chain for one ledger cohort entry.
pub(super) fn compute_entry_chain_sha256(
    prev_chain: &[u8; 32],
    cohort_index: usize,
    cohort_label: &str,
    dossier_sha256: &str,
    inputs_bundle_sha256: &str,
    effective_trials_count: u64,
) -> ([u8; 32], String) {
    let mut hasher = Sha256::new();
    hasher.update(LEDGER_CHAIN_DOMAIN);
    hasher.update(prev_chain);
    hasher.update((cohort_index as u64).to_be_bytes());
    update_len_prefixed(&mut hasher, cohort_label.as_bytes());
    update_len_prefixed(&mut hasher, dossier_sha256.as_bytes());
    update_len_prefixed(&mut hasher, inputs_bundle_sha256.as_bytes());
    hasher.update(effective_trials_count.to_be_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 32];
    bytes.copy_from_slice(&digest);
    (bytes, hex_lower(&bytes))
}

/// Count cross-cohort evaluation/drain timestamp overlaps (`eval_start < other.drain_end &&
/// other.eval_start < drain_end`) and cross-cohort duplicate case-insensitive window labels.
pub(super) fn compute_cross_cohort_overlaps(entries: &[PromotionLedgerEntry]) -> (usize, usize) {
    let mut overlap_pairs = 0_usize;
    let mut dup_labels = 0_usize;
    for i in 0..entries.len() {
        for j in (i + 1)..entries.len() {
            for wa in &entries[i].window_spans {
                for wb in &entries[j].window_spans {
                    if wa.eval_start_ms < wb.drain_end_ms && wb.eval_start_ms < wa.drain_end_ms {
                        overlap_pairs += 1;
                    }
                    if wa
                        .window_label
                        .trim()
                        .eq_ignore_ascii_case(wb.window_label.trim())
                    {
                        dup_labels += 1;
                    }
                }
            }
        }
    }
    (overlap_pairs, dup_labels)
}

/// Returns `true` iff sequential cohorts keep non-decreasing `effective_trials_count` AND never
/// drop or decrease an already-established `m_cum_trials_applied`.
pub(super) fn compute_non_decreasing_trials(entries: &[PromotionLedgerEntry]) -> bool {
    let mut max_m_applied: Option<u64> = None;
    for (idx, e) in entries.iter().enumerate() {
        if idx > 0 && e.effective_trials_count < entries[idx - 1].effective_trials_count {
            return false;
        }
        if let Some(prev_m) = max_m_applied {
            match e.m_cum_trials_applied {
                Some(cur_m) if cur_m >= prev_m => max_m_applied = Some(cur_m),
                _ => return false,
            }
        } else if let Some(cur_m) = e.m_cum_trials_applied {
            max_m_applied = Some(cur_m);
        }
    }
    true
}

pub(super) struct LedgerGateInputs<'a> {
    pub policy: &'a PromotionLedgerPolicy,
    pub cohort_count: usize,
    pub retain_cohort_count: usize,
    pub retain_rate: f64,
    pub all_cohorts_stress_survived: bool,
    pub all_cohorts_parity_passed: bool,
    pub overlapping_window_pairs: usize,
    pub duplicate_window_labels: usize,
    pub non_decreasing_trials: bool,
    pub aggregate_baseline_cum_equity_usd: f64,
    pub total_baseline_orphans: u64,
    pub entries: &'a [PromotionLedgerEntry],
}

pub(super) fn evaluate_ledger_gates(inp: &LedgerGateInputs<'_>) -> Vec<String> {
    let p = inp.policy;
    let mut reasons = Vec::new();
    if !inp.all_cohorts_parity_passed {
        reasons.push("cohort_parity_or_conservation_failed".to_owned());
    }
    if let Some(min_c) = p.min_cohorts
        && inp.cohort_count < min_c
    {
        reasons.push(format!(
            "insufficient_cohorts({}<{min_c})",
            inp.cohort_count
        ));
    }
    if let Some(min_r) = p.min_retain_cohorts
        && inp.retain_cohort_count < min_r
    {
        reasons.push(format!(
            "insufficient_retain_cohorts({}<{min_r})",
            inp.retain_cohort_count
        ));
    }
    if let Some(min_rate) = p.min_retain_rate
        && (!inp.retain_rate.is_finite() || inp.retain_rate + 1e-12 < min_rate)
    {
        reasons.push(format!(
            "retain_rate_below_floor({:.3}<{:.3})",
            inp.retain_rate, min_rate
        ));
    }
    if p.forbid_overlapping_windows
        && (inp.overlapping_window_pairs > 0 || inp.duplicate_window_labels > 0)
    {
        reasons.push(format!(
            "overlapping_or_duplicate_windows(overlaps={},dup_labels={})",
            inp.overlapping_window_pairs, inp.duplicate_window_labels
        ));
    }
    if p.require_non_decreasing_trials && !inp.non_decreasing_trials {
        reasons.push("trial_budget_regressed_across_cohorts".to_owned());
    }
    if p.require_all_stress_survived && !inp.all_cohorts_stress_survived {
        reasons.push("cohort_stress_survival_failed".to_owned());
    }
    if let Some(max_orph) = p.max_total_orphans
        && inp.total_baseline_orphans > max_orph
    {
        reasons.push(format!(
            "total_orphans_above_cap({}>{max_orph})",
            inp.total_baseline_orphans
        ));
    }
    if let Some(min_eq) = p.min_aggregate_equity_usd
        && (!inp.aggregate_baseline_cum_equity_usd.is_finite()
            || inp.aggregate_baseline_cum_equity_usd < min_eq)
    {
        reasons.push(format!(
            "aggregate_equity_below_floor({:+.4}<{:+.4})",
            inp.aggregate_baseline_cum_equity_usd, min_eq
        ));
    }
    if let Some(req_arm) = &p.required_target_arm {
        let trimmed = req_arm.trim();
        if inp
            .entries
            .iter()
            .any(|e| e.evaluated_target_arm.trim() != trimmed)
        {
            reasons.push(format!("target_arm_mismatch(required={trimmed})"));
        }
    }
    reasons
}

/// Cryptographically and semantically verify a serialized [`PromotionLedgerReport`].
pub fn verify_promotion_ledger_digest(report: &PromotionLedgerReport) -> Result<()> {
    ensure!(
        report.schema_version == PROMOTION_LEDGER_SCHEMA_VERSION,
        "unsupported promotion ledger schema_version '{}'",
        report.schema_version
    );
    ensure!(
        !report.live_authorized && report.requires_explicit_operator_review,
        "promotion ledger must remain strictly offline (live_authorized=false, requires_explicit_operator_review=true)"
    );
    report.policy.validate()?;
    ensure!(
        report.cohort_count >= 1 && report.entries.len() == report.cohort_count,
        "promotion ledger cohort_count ({}) does not match entries.len() ({})",
        report.cohort_count,
        report.entries.len()
    );
    validate_optional_sha256_hex("ledger.head_chain_sha256", Some(&report.head_chain_sha256))?;
    validate_optional_sha256_hex("ledger.ledger_sha256", Some(&report.ledger_sha256))?;

    let mut seen_cohorts = BTreeSet::new();
    let mut seen_dossier_shas = BTreeSet::new();
    let mut seen_input_shas = BTreeSet::new();
    let mut prev_chain = [0_u8; 32];

    let mut retain_cnt = 0_usize;
    let mut hold_cnt = 0_usize;
    let mut elim_cnt = 0_usize;
    let mut agg_eq = 0.0_f64;
    let mut max_dd = 0.0_f64;
    let mut total_orphans = 0_u64;

    for (idx, e) in report.entries.iter().enumerate() {
        ensure!(
            e.cohort_index == idx,
            "ledger entry[{idx}] cohort_index ({}) != expected ({idx})",
            e.cohort_index
        );
        ensure!(
            !e.cohort_label.trim().is_empty() && !e.evaluated_target_arm.trim().is_empty(),
            "ledger entry[{idx}] labels cannot be blank"
        );
        validate_unsealed_identifier("ledger.entry.cohort_label", &e.cohort_label)?;
        validate_unsealed_identifier("ledger.entry.evaluated_target_arm", &e.evaluated_target_arm)?;
        validate_optional_sha256_hex("ledger.entry.dossier_sha256", Some(&e.dossier_sha256))?;
        validate_optional_sha256_hex(
            "ledger.entry.inputs_bundle_sha256",
            Some(&e.inputs_bundle_sha256),
        )?;
        validate_optional_sha256_hex("ledger.entry.chain_sha256", Some(&e.chain_sha256))?;
        ensure!(
            seen_cohorts.insert(e.cohort_label.trim().to_ascii_uppercase()),
            "duplicate cohort_label '{}' in promotion ledger",
            e.cohort_label
        );
        ensure!(
            seen_dossier_shas.insert(e.dossier_sha256.clone()),
            "duplicate dossier_sha256 '{}' in promotion ledger",
            e.dossier_sha256
        );
        ensure!(
            seen_input_shas.insert(e.inputs_bundle_sha256.clone()),
            "duplicate inputs_bundle_sha256 '{}' in promotion ledger",
            e.inputs_bundle_sha256
        );
        ensure!(
            e.window_count >= 1
                && e.window_spans.len() == e.window_count
                && e.scenario_count >= 1
                && e.effective_trials_count >= 1,
            "ledger entry[{idx}] counts must be >= 1"
        );
        if let Some(m) = e.m_cum_trials_applied {
            ensure!(
                m >= 1 && m <= e.effective_trials_count,
                "ledger entry[{idx}] m_cum_trials_applied ({m}) invalid for effective_trials_count ({})",
                e.effective_trials_count
            );
        }
        ensure!(
            e.baseline_cum_equity_usd.is_finite()
                && e.baseline_stitched_drawdown_usd.is_finite()
                && e.baseline_stitched_drawdown_usd >= 0.0
                && e.worst_stress_cum_equity_usd.is_finite(),
            "ledger entry[{idx}] contains non-finite equity or invalid drawdown"
        );
        let expected_joint = if !e.all_scenarios_parity_passed
            || !e.all_scenarios_conservation_passed
            || !e.stress_survived_all
            || e.baseline_verdict == PromotionVerdict::Eliminate
        {
            PromotionVerdict::Eliminate
        } else if e.baseline_verdict == PromotionVerdict::Hold {
            PromotionVerdict::Hold
        } else {
            PromotionVerdict::Retain
        };
        ensure!(
            e.joint_verdict == expected_joint,
            "ledger entry[{idx}] joint_verdict={} contradicts baseline/stress/parity/conservation (expected {})",
            e.joint_verdict.as_str(),
            expected_joint.as_str()
        );
        if e.baseline_verdict == PromotionVerdict::Retain {
            ensure!(
                e.baseline_cum_equity_usd > 0.0,
                "ledger entry[{idx}] baseline_verdict=RETAIN requires positive baseline_cum_equity_usd"
            );
        }

        let mut seen_win_labels = BTreeSet::new();
        let mut earliest_eval = u64::MAX;
        let mut latest_drain = 0_u64;
        for w in &e.window_spans {
            let wl = w.window_label.trim();
            ensure!(!wl.is_empty(), "ledger entry[{idx}] window_label blank");
            validate_unsealed_identifier("ledger.entry.window_label", wl)?;
            ensure!(
                seen_win_labels.insert(wl.to_ascii_uppercase()),
                "ledger entry[{idx}] duplicate intra-cohort window_label '{wl}'"
            );
            ensure!(
                w.eval_start_ms < w.eval_end_ms && w.eval_end_ms <= w.drain_end_ms,
                "ledger entry[{idx}] window '{wl}' invalid eval/drain bounds"
            );
            earliest_eval = earliest_eval.min(w.eval_start_ms);
            latest_drain = latest_drain.max(w.drain_end_ms);
        }
        ensure!(
            e.earliest_eval_start_ms == earliest_eval && e.latest_drain_end_ms == latest_drain,
            "ledger entry[{idx}] earliest/latest span envelope inconsistent with window_spans"
        );

        let (chain_bytes, expected_chain) = compute_entry_chain_sha256(
            &prev_chain,
            idx,
            &e.cohort_label,
            &e.dossier_sha256,
            &e.inputs_bundle_sha256,
            e.effective_trials_count,
        );
        ensure!(
            e.chain_sha256 == expected_chain,
            "ledger entry[{idx}] chain_sha256 mismatch"
        );
        prev_chain = chain_bytes;

        match e.joint_verdict {
            PromotionVerdict::Retain => retain_cnt += 1,
            PromotionVerdict::Hold => hold_cnt += 1,
            PromotionVerdict::Eliminate => elim_cnt += 1,
        }
        agg_eq += e.baseline_cum_equity_usd;
        max_dd = max_dd.max(e.baseline_stitched_drawdown_usd);
        total_orphans = total_orphans.saturating_add(e.baseline_orphans);
    }

    let expected_rate = (retain_cnt as f64) / (report.cohort_count as f64);
    let expected_stress = report.entries.iter().all(|e| e.stress_survived_all);
    let expected_parity = report
        .entries
        .iter()
        .all(|e| e.all_scenarios_parity_passed && e.all_scenarios_conservation_passed);
    let (expected_overlaps, expected_dup_labels) = compute_cross_cohort_overlaps(&report.entries);
    let expected_monotonic = compute_non_decreasing_trials(&report.entries);

    ensure!(
        report.retain_cohort_count == retain_cnt
            && report.hold_cohort_count == hold_cnt
            && report.eliminate_cohort_count == elim_cnt
            && f64_close(report.retain_rate, expected_rate)
            && report.all_cohorts_stress_survived == expected_stress
            && report.all_cohorts_parity_passed == expected_parity
            && report.overlapping_window_pairs == expected_overlaps
            && report.duplicate_window_labels == expected_dup_labels
            && report.non_decreasing_trials == expected_monotonic
            && f64_close(report.aggregate_baseline_cum_equity_usd, agg_eq)
            && f64_close(report.max_cohort_stitched_drawdown_usd, max_dd)
            && report.total_baseline_orphans == total_orphans,
        "promotion ledger aggregate summary fields are inconsistent with entries"
    );
    let expected_head = report
        .entries
        .last()
        .map(|e| e.chain_sha256.as_str())
        .unwrap_or("");
    ensure!(
        report.head_chain_sha256 == expected_head,
        "promotion ledger head_chain_sha256 does not match last entry chain_sha256"
    );
    ensure!(
        report.blocking_reasons.iter().all(|r| !r.trim().is_empty()),
        "promotion ledger blocking_reasons cannot contain blank entries"
    );
    let expected_reasons = evaluate_ledger_gates(&LedgerGateInputs {
        policy: &report.policy,
        cohort_count: report.cohort_count,
        retain_cohort_count: report.retain_cohort_count,
        retain_rate: report.retain_rate,
        all_cohorts_stress_survived: report.all_cohorts_stress_survived,
        all_cohorts_parity_passed: report.all_cohorts_parity_passed,
        overlapping_window_pairs: report.overlapping_window_pairs,
        duplicate_window_labels: report.duplicate_window_labels,
        non_decreasing_trials: report.non_decreasing_trials,
        aggregate_baseline_cum_equity_usd: report.aggregate_baseline_cum_equity_usd,
        total_baseline_orphans: report.total_baseline_orphans,
        entries: &report.entries,
    });
    ensure!(
        report.blocking_reasons == expected_reasons,
        "promotion ledger blocking_reasons inconsistent with policy and entries"
    );
    ensure!(
        report.all_gates_passed == report.blocking_reasons.is_empty(),
        "promotion ledger all_gates_passed contradicts blocking_reasons"
    );
    let expected_sha = compute_canonical_ledger_sha256(report)?;
    ensure!(
        report.ledger_sha256 == expected_sha,
        "ledger_sha256 mismatch: stored={} recomputed={expected_sha}",
        report.ledger_sha256
    );
    Ok(())
}

impl PromotionLedgerReport {
    /// Render a sanitized executive Markdown multi-cohort governance ledger scorecard
    /// (permanently stamped `live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# AlephTX Offline Multi-Cohort Promotion Governance Ledger\n"
        );
        let _ = writeln!(out, "| Gate / Metric | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| All Governance Gates Passed | **{}** (`live_authorized={}`) |",
            self.all_gates_passed, self.live_authorized
        );
        let _ = writeln!(
            out,
            "| Cohorts (RETAIN / HOLD / ELIMINATE) | {} ({} / {} / {}, retain_rate={:.1}%) |",
            self.cohort_count,
            self.retain_cohort_count,
            self.hold_cohort_count,
            self.eliminate_cohort_count,
            self.retain_rate * 100.0
        );
        let _ = writeln!(
            out,
            "| Cross-Cohort Hygiene | Overlaps={}, DupWinLabels={}, TrialsNonDecreasing=`{}` |",
            self.overlapping_window_pairs, self.duplicate_window_labels, self.non_decreasing_trials
        );
        let _ = writeln!(
            out,
            "| Stress / Parity Across Cohorts | `{}` / `{}` |",
            self.all_cohorts_stress_survived, self.all_cohorts_parity_passed
        );
        let _ = writeln!(
            out,
            "| Aggregate Baseline Equity / Max Cohort DD / Orphans | {:+.4} USD / {:.4} USD / {} |",
            self.aggregate_baseline_cum_equity_usd,
            self.max_cohort_stitched_drawdown_usd,
            self.total_baseline_orphans
        );
        let _ = writeln!(
            out,
            "| Head Chain SHA-256 | `{}` |",
            sanitize_md_cell(&self.head_chain_sha256)
        );
        let _ = writeln!(
            out,
            "| Ledger SHA-256 | `{}` |",
            sanitize_md_cell(&self.ledger_sha256)
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(
                out,
                "| Blocking Reasons | {} |",
                sanitize_md_cell(&self.blocking_reasons.join(", "))
            );
        }
        let _ = writeln!(out, "\n## Chronological Cohort Chain\n");
        let _ = writeln!(
            out,
            "| # | Cohort | Target Arm | Verdict | Stress | Wins | M_eff (Applied) | BaseEq(\\$) | WorstStress(\\$) | DD(\\$) | Orph |"
        );
        let _ = writeln!(
            out,
            "| ---: | --- | --- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        );
        for e in &self.entries {
            let applied_s = e
                .m_cum_trials_applied
                .map_or_else(|| "-".to_owned(), |v| v.to_string());
            let _ = writeln!(
                out,
                "| {} | `{}` | `{}` | {} | {} | {} | {} ({}) | {:+.4} | {:+.4} | {:.4} | {} |",
                e.cohort_index,
                sanitize_md_cell(&e.cohort_label),
                sanitize_md_cell(&e.evaluated_target_arm),
                e.joint_verdict.as_str(),
                if e.stress_survived_all {
                    "PASS"
                } else {
                    "FAIL"
                },
                e.window_count,
                e.effective_trials_count,
                applied_s,
                e.baseline_cum_equity_usd,
                e.worst_stress_cum_equity_usd,
                e.baseline_stitched_drawdown_usd,
                e.baseline_orphans,
            );
        }
        out
    }
}
