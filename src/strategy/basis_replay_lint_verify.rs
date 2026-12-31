//! Cryptographic & semantic verifier, institutional policy evaluator, and sanitized Markdown
//! renderer for [`super::StressSpecLintReport`] (`Milestone 40A`).

use super::super::ablation::guard::validate_unsealed_identifier;
use super::super::dossier::compute_inputs_bundle_sha256;
use super::super::promotion::WalkForwardPromotionPolicy;
use super::super::stability::sanitize_md_cell;
use super::super::walkforward::WalkForwardCalibrationMode;
use super::{
    STRESS_SPEC_LINT_SCHEMA_VERSION, StressSpecLintReport, compute_canonical_spec_lint_sha256,
};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// Return a normalized copy of [`StressSpecLintReport`] clearing only binary-check metadata and
/// `spec_lint_sha256`, for complete live-vs-saved report equality checks (`P1-1`).
pub(in super::super) fn normalized_lint_report_for_live_compare(
    report: &StressSpecLintReport,
) -> StressSpecLintReport {
    let mut norm = report.clone();
    norm.verified_evaluator_binary_sha256 = None;
    norm.evaluator_binary_verified = false;
    norm.spec_lint_sha256.clear();
    norm
}

pub(in super::super) fn validate_canonical_lower_sha256(field: &str, value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{field} must be a canonical 64-character lowercase hex SHA-256 digest"
    );
    Ok(())
}

/// Deterministically evaluate all preregistration readiness blocking reasons directly from a
/// [`StressSpecLintReport`]'s policy and audited metrics (re-verified by [`verify_spec_lint_digest`]).
#[must_use]
pub(in super::super) fn evaluate_lint_blocking_reasons(
    report: &StressSpecLintReport,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let p = &report.policy;

    if !report.baseline_is_zero_stress {
        reasons.push("baseline_scenario_not_zero_stress".to_owned());
    }
    if p.require_all_sha256_pins && report.unpinned_slot_count > 0 {
        reasons.push(format!(
            "unpinned_sha256_inputs({})",
            report.unpinned_slot_count
        ));
    }
    if p.require_evaluator_sha256 && report.declared_evaluator_sha256.is_none() {
        reasons.push("missing_top_level_evaluator_sha256".to_owned());
    }
    if let Some(req_trials) = p.min_trials {
        let top_ok = report
            .top_level_min_m_cum_trials
            .is_some_and(|m| m >= req_trials);
        let eff_ok = report
            .effective_min_m_cum_trials
            .is_some_and(|m| m >= req_trials);
        if !top_ok || !eff_ok {
            reasons.push(format!(
                "insufficient_min_m_cum_trials(top={:?},eff={:?}<{req_trials})",
                report.top_level_min_m_cum_trials, report.effective_min_m_cum_trials
            ));
        }
    }
    if let Some(req_win) = p.min_windows
        && report.window_count < req_win
    {
        reasons.push(format!(
            "insufficient_windows({}<{req_win})",
            report.window_count
        ));
    }
    if p.require_attack5_coverage {
        if report.fee_only_scenario_count == 0 {
            reasons.push("attack5_missing_fee_only_scenario".to_owned());
        }
        if report.latency_only_scenario_count == 0 {
            reasons.push("attack5_missing_latency_only_scenario".to_owned());
        }
        if report.combined_scenario_count == 0 {
            reasons.push("attack5_missing_combined_scenario".to_owned());
        }
        if !report.max_extra_fee_bps.is_finite() || report.max_extra_fee_bps + 1e-12 < 0.50 {
            reasons.push(format!(
                "attack5_max_fee_stress_below_050bp({:.3})",
                report.max_extra_fee_bps
            ));
        }
        if report.max_total_delay_ms < 200 {
            reasons.push(format!(
                "attack5_max_delay_below_200ms({})",
                report.max_total_delay_ms
            ));
        }
        if report.zero_shock_extra_scenario_count > 0 {
            reasons.push(format!(
                "attack5_redundant_zero_shock_scenarios({})",
                report.zero_shock_extra_scenario_count
            ));
        }
    }
    if p.require_promotion_gates {
        let ps = &report.promotion_summary;
        if !ps.explicitly_configured {
            reasons.push("promotion_policy_not_explicitly_configured".to_owned());
        }
        if ps.min_windows < 5 {
            reasons.push(format!("promotion_min_windows_below_5({})", ps.min_windows));
        }
        if !ps.min_dsr_prob.is_finite() || ps.min_dsr_prob + 1e-12 < 0.95 {
            reasons.push(format!(
                "promotion_min_dsr_prob_below_095({:.4})",
                ps.min_dsr_prob
            ));
        }
        if !ps.min_breakeven_extra_bps.is_finite() || ps.min_breakeven_extra_bps + 1e-12 < 0.25 {
            reasons.push(format!(
                "promotion_min_breakeven_below_025bp({:.4})",
                ps.min_breakeven_extra_bps
            ));
        }
        if ps.max_total_orphans > 0 {
            reasons.push(format!(
                "promotion_max_total_orphans_nonzero({})",
                ps.max_total_orphans
            ));
        }
        if !ps.has_pbo_gate {
            reasons.push("promotion_missing_pbo_gate".to_owned());
        }
        if !ps.has_window_concentration_gate || !ps.has_symbol_concentration_gate {
            reasons.push("promotion_missing_concentration_gates".to_owned());
        }
        if !ps.has_fdr_or_fwer_gate {
            reasons.push("promotion_missing_fdr_or_fwer_gate".to_owned());
        }
    }
    if p.require_elasticity_gates {
        let es = &report.elasticity_summary;
        if !es.explicitly_configured {
            reasons.push("elasticity_policy_not_explicitly_configured".to_owned());
        }
        if !es.has_equity_retention_gate {
            reasons.push("elasticity_missing_equity_retention_gate".to_owned());
        }
        if !es.has_drawdown_amplification_gate {
            reasons.push("elasticity_missing_drawdown_amplification_gate".to_owned());
        }
    }
    reasons
}

/// Fail-closed cryptographic and semantic verification of a [`StressSpecLintReport`].
pub fn verify_spec_lint_digest(report: &StressSpecLintReport) -> Result<()> {
    ensure!(
        report.schema_version == STRESS_SPEC_LINT_SCHEMA_VERSION,
        "unsupported stress spec lint schema_version '{}'",
        report.schema_version
    );
    ensure!(
        !report.live_authorized,
        "stress spec lint report must permanently set live_authorized=false"
    );
    ensure!(
        report.requires_explicit_operator_review,
        "stress spec lint report must permanently set requires_explicit_operator_review=true"
    );
    report.policy.validate()?;
    ensure!(
        !report.cohort_label.trim().is_empty() && report.cohort_label == report.cohort_label.trim(),
        "lint cohort_label must be non-empty and trimmed"
    );
    validate_unsealed_identifier("lint.cohort_label", &report.cohort_label)?;
    if let Some(arm) = &report.target_arm {
        ensure!(
            !arm.trim().is_empty() && arm == arm.trim(),
            "lint target_arm must be non-empty and trimmed when present"
        );
        validate_unsealed_identifier("lint.target_arm", arm)?;
    }

    validate_canonical_lower_sha256("lint.spec_lint_sha256", &report.spec_lint_sha256)?;
    validate_canonical_lower_sha256("lint.spec_sha256", &report.spec_sha256)?;
    validate_canonical_lower_sha256("lint.inputs_bundle_sha256", &report.inputs_bundle_sha256)?;
    if let Some(ev) = &report.declared_evaluator_sha256 {
        validate_canonical_lower_sha256("lint.declared_evaluator_sha256", ev)?;
    }
    if let Some(ver) = &report.verified_evaluator_binary_sha256 {
        validate_canonical_lower_sha256("lint.verified_evaluator_binary_sha256", ver)?;
    }
    if report.evaluator_binary_verified {
        ensure!(
            report.declared_evaluator_sha256.is_some()
                && report.verified_evaluator_binary_sha256 == report.declared_evaluator_sha256,
            "lint evaluator_binary_verified=true requires matching declared and verified evaluator SHA-256"
        );
    } else {
        ensure!(
            report.verified_evaluator_binary_sha256.is_none(),
            "lint verified_evaluator_binary_sha256 set while evaluator_binary_verified=false"
        );
    }

    ensure!(
        report.window_count >= 1 && report.window_count == report.window_summaries.len(),
        "lint window_count ({}) must be >= 1 and match window_summaries.len() ({})",
        report.window_count,
        report.window_summaries.len()
    );
    ensure!(
        report.scenario_count >= 1,
        "lint scenario_count must be >= 1"
    );
    let expected_scenarios = 1_usize
        .saturating_add(report.fee_only_scenario_count)
        .saturating_add(report.latency_only_scenario_count)
        .saturating_add(report.combined_scenario_count)
        .saturating_add(report.zero_shock_extra_scenario_count);
    ensure!(
        report.scenario_count == expected_scenarios,
        "lint scenario_count ({}) does not match breakdown ({expected_scenarios})",
        report.scenario_count
    );
    ensure!(
        report.max_extra_fee_bps.is_finite() && report.max_extra_fee_bps >= 0.0,
        "lint max_extra_fee_bps must be finite and >= 0"
    );
    if !report.baseline_is_zero_stress {
        ensure!(
            report.max_extra_fee_bps > 0.0 || report.max_total_delay_ms > 0,
            "lint baseline_is_zero_stress=false requires max_extra_fee_bps > 0 or max_total_delay_ms > 0"
        );
    }
    if report.fee_only_scenario_count + report.combined_scenario_count > 0 {
        ensure!(
            report.max_extra_fee_bps > 0.0,
            "lint reports fee stress scenarios but max_extra_fee_bps is 0"
        );
    } else if report.baseline_is_zero_stress {
        ensure!(
            report.max_extra_fee_bps == 0.0,
            "lint reports zero fee stress scenarios with zero-stress baseline but max_extra_fee_bps > 0"
        );
    }
    if report.latency_only_scenario_count + report.combined_scenario_count > 0 {
        ensure!(
            report.max_total_delay_ms > 0,
            "lint reports latency stress scenarios but max_total_delay_ms is 0"
        );
    } else if report.baseline_is_zero_stress {
        ensure!(
            report.max_total_delay_ms == 0,
            "lint reports zero latency stress scenarios with zero-stress baseline but max_total_delay_ms > 0"
        );
    }

    let ps = &report.promotion_summary;
    ensure!(
        ps.min_windows >= 1
            && ps.min_breakeven_extra_bps.is_finite()
            && ps.min_breakeven_extra_bps >= 0.0
            && ps.min_dsr_prob.is_finite()
            && ps.min_dsr_prob > 0.0
            && ps.min_dsr_prob < 1.0,
        "lint promotion_summary thresholds out of valid range"
    );
    if !ps.explicitly_configured {
        let def = WalkForwardPromotionPolicy::default();
        ensure!(
            ps.min_windows == def.min_windows
                && (ps.min_breakeven_extra_bps - def.min_breakeven_extra_bps).abs() <= 1e-12
                && ps.max_total_orphans == def.max_total_orphans
                && (ps.min_dsr_prob - def.min_dsr_prob).abs() <= 1e-12
                && !ps.has_pbo_gate
                && !ps.has_window_concentration_gate
                && !ps.has_symbol_concentration_gate
                && !ps.has_fdr_or_fwer_gate,
            "lint promotion_summary diverges from default policy while explicitly_configured=false"
        );
    }
    let es = &report.elasticity_summary;
    if !es.explicitly_configured {
        ensure!(
            !es.has_equity_retention_gate && !es.has_drawdown_amplification_gate,
            "lint elasticity_summary claims active gates while explicitly_configured=false"
        );
    }

    if let Some(top) = report.top_level_min_m_cum_trials {
        ensure!(top >= 1, "lint top_level_min_m_cum_trials must be >= 1");
    }
    if let Some(eff) = report.effective_min_m_cum_trials {
        ensure!(eff >= 1, "lint effective_min_m_cum_trials must be >= 1");
    }

    let mut seen_labels = HashSet::with_capacity(report.window_summaries.len());
    let mut prev_drain_end: Option<u64> = None;
    let mut sum_symbols = 0_usize;
    let mut expected_slots = 0_usize;
    let mut min_pinned_from_windows = 0_usize;
    let mut min_unpinned_from_windows = 0_usize;
    let mut max_window_trials: Option<u64> = report.top_level_min_m_cum_trials;

    for w in &report.window_summaries {
        ensure!(
            !w.window_label.trim().is_empty() && w.window_label == w.window_label.trim(),
            "lint window_label must be non-empty and trimmed"
        );
        validate_unsealed_identifier("lint.window.window_label", &w.window_label)?;
        ensure!(
            seen_labels.insert(w.window_label.trim().to_ascii_uppercase()),
            "lint duplicate case-insensitive window_label '{}'",
            w.window_label
        );
        validate_canonical_lower_sha256("lint.window.manifest_sha256", &w.manifest_sha256)?;
        ensure!(
            w.symbol_count >= 1 && w.symbol_count == w.symbols.len(),
            "lint window '{}' symbol_count mismatch",
            w.window_label
        );
        for sym in &w.symbols {
            ensure!(
                !sym.trim().is_empty() && sym == sym.trim(),
                "lint window '{}' symbol must be non-empty and trimmed",
                w.window_label
            );
            validate_unsealed_identifier("lint.window.symbol", sym)?;
        }
        ensure!(
            w.eval_start_ms < w.eval_end_ms && w.eval_end_ms <= w.drain_end_ms,
            "lint window '{}' invalid time bounds",
            w.window_label
        );
        if let Some(prev) = prev_drain_end {
            ensure!(
                w.eval_start_ms >= prev,
                "lint window '{}' overlaps previous window drain_end_ms",
                w.window_label
            );
        }
        prev_drain_end = Some(w.drain_end_ms);
        sum_symbols = sum_symbols.saturating_add(w.symbol_count);
        expected_slots = expected_slots
            .saturating_add(1)
            .saturating_add(w.symbol_count.saturating_mul(2));
        if w.manifest_pinned {
            min_pinned_from_windows += 1;
        } else {
            min_unpinned_from_windows += 1;
        }
        if let Some(m) = w.eval_manifest_min_m_cum_trials {
            ensure!(m >= 1, "lint eval_manifest_min_m_cum_trials must be >= 1");
            max_window_trials = Some(max_window_trials.map_or(m, |c| c.max(m)));
        }

        match report.calibration_mode {
            WalkForwardCalibrationMode::WarmupSelf => {
                ensure!(
                    w.prior_symbol_count.is_none()
                        && w.prior_drain_end_ms.is_none()
                        && w.calibration_manifest_sha256.is_none()
                        && !w.calibration_manifest_pinned
                        && w.prior_manifest_min_m_cum_trials.is_none(),
                    "lint window '{}' has prior calibration fields under warmup_self mode",
                    w.window_label
                );
            }
            WalkForwardCalibrationMode::PriorWindow => {
                let p_syms = w.prior_symbol_count.filter(|&n| n >= 1).ok_or_else(|| {
                    anyhow::anyhow!(
                        "lint window '{}' missing positive prior_symbol_count under prior_window mode",
                        w.window_label
                    )
                })?;
                let p_drain = w.prior_drain_end_ms.ok_or_else(|| {
                    anyhow::anyhow!(
                        "lint window '{}' missing prior_drain_end_ms under prior_window mode",
                        w.window_label
                    )
                })?;
                ensure!(
                    p_drain <= w.eval_start_ms,
                    "lint window '{}' prior_drain_end_ms ({p_drain}) > eval_start_ms ({})",
                    w.window_label,
                    w.eval_start_ms
                );
                let cp_sha = w.calibration_manifest_sha256.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "lint window '{}' missing calibration_manifest_sha256 under prior_window mode",
                        w.window_label
                    )
                })?;
                validate_canonical_lower_sha256("lint.window.calibration_manifest_sha256", cp_sha)?;
                expected_slots = expected_slots
                    .saturating_add(1)
                    .saturating_add(p_syms.saturating_mul(2));
                if w.calibration_manifest_pinned {
                    min_pinned_from_windows += 1;
                } else {
                    min_unpinned_from_windows += 1;
                }
                if let Some(m) = w.prior_manifest_min_m_cum_trials {
                    ensure!(m >= 1, "lint prior_manifest_min_m_cum_trials must be >= 1");
                    max_window_trials = Some(max_window_trials.map_or(m, |c| c.max(m)));
                }
            }
        }
    }

    ensure!(
        report.total_symbol_entries == sum_symbols,
        "lint total_symbol_entries ({}) != sum of window symbol_counts ({sum_symbols})",
        report.total_symbol_entries
    );
    if let Some(min_req) = max_window_trials {
        ensure!(
            report
                .effective_min_m_cum_trials
                .is_some_and(|eff| eff >= min_req),
            "lint effective_min_m_cum_trials ({:?}) < implied minimum ({min_req})",
            report.effective_min_m_cum_trials
        );
    }

    ensure!(
        report.pin_slot_count == expected_slots,
        "lint pin_slot_count ({}) != expected dependency slots ({expected_slots})",
        report.pin_slot_count
    );
    ensure!(
        report
            .pinned_slot_count
            .saturating_add(report.unpinned_slot_count)
            == report.pin_slot_count,
        "lint pinned_slot_count + unpinned_slot_count != pin_slot_count"
    );
    ensure!(
        report.pinned_slot_count >= min_pinned_from_windows
            && report.unpinned_slot_count >= min_unpinned_from_windows,
        "lint manifest pin counts contradict pinned/unpinned totals"
    );
    ensure!(
        report.input_digests.len() == report.pin_slot_count.saturating_add(1),
        "lint input_digests.len() ({}) != pin_slot_count + 1 ({})",
        report.input_digests.len(),
        report.pin_slot_count.saturating_add(1)
    );
    let first = &report.input_digests[0];
    ensure!(
        first.role == "stress_spec"
            && first.logical_ref == "stress_spec"
            && first.sha256 == report.spec_sha256
            && first.byte_len > 0,
        "lint input_digests[0] must bind stress_spec to spec_sha256"
    );
    let mut digest_byte_lens: HashMap<&str, u64> =
        HashMap::with_capacity(report.input_digests.len());
    for d in &report.input_digests {
        validate_canonical_lower_sha256("lint.input_digest.sha256", &d.sha256)?;
        validate_unsealed_identifier("lint.input_digest.logical_ref", &d.logical_ref)?;
        ensure!(
            !d.role.trim().is_empty() && d.byte_len > 0,
            "lint input_digest '{}' has blank role or 0 byte_len",
            d.logical_ref
        );
        if let Some(&prev_len) = digest_byte_lens.get(d.sha256.as_str()) {
            ensure!(
                prev_len == d.byte_len,
                "lint input_digests share sha256 '{}' with conflicting byte_len ({prev_len} != {})",
                d.sha256,
                d.byte_len
            );
        } else {
            digest_byte_lens.insert(d.sha256.as_str(), d.byte_len);
        }
    }
    type ManifestSlotShape = (usize, u64, Option<u64>, Vec<(String, String, String)>);
    let mut manifest_shapes: HashMap<&str, ManifestSlotShape> = HashMap::new();
    let mut cursor = 1_usize;
    for w in &report.window_summaries {
        let wl = w.window_label.trim();
        let wm = report
            .input_digests
            .get(cursor)
            .ok_or_else(|| anyhow::anyhow!("lint input_digests truncated at window '{wl}'"))?;
        ensure!(
            wm.role == "window_manifest"
                && wm.logical_ref == format!("window[{wl}].manifest")
                && wm.sha256 == w.manifest_sha256,
            "lint input_digests[{cursor}] does not bind window '{wl}' manifest_sha256"
        );
        cursor += 1;
        let mut eval_children = Vec::with_capacity(w.symbol_count);
        for (e_idx, sym) in w.symbols.iter().enumerate() {
            let sym_t = sym.trim();
            let cfg_d = report.input_digests.get(cursor).ok_or_else(|| {
                anyhow::anyhow!("lint input_digests truncated at window '{wl}' config")
            })?;
            let tape_d = report.input_digests.get(cursor + 1).ok_or_else(|| {
                anyhow::anyhow!("lint input_digests truncated at window '{wl}' tape")
            })?;
            ensure!(
                cfg_d.role == "symbol_config"
                    && cfg_d.logical_ref == format!("window[{wl}].entry[{e_idx}:{sym_t}].config")
                    && tape_d.role == "symbol_tape"
                    && tape_d.logical_ref == format!("window[{wl}].entry[{e_idx}:{sym_t}].tape"),
                "lint input_digests mismatch for window '{wl}' entry[{e_idx}:{sym_t}]"
            );
            eval_children.push((
                sym_t.to_owned(),
                cfg_d.sha256.clone(),
                tape_d.sha256.clone(),
            ));
            cursor += 2;
        }
        let eval_shape: ManifestSlotShape = (
            w.symbol_count,
            w.drain_end_ms,
            w.eval_manifest_min_m_cum_trials,
            eval_children,
        );
        if let Some(prev) = manifest_shapes.get(w.manifest_sha256.as_str()) {
            ensure!(
                *prev == eval_shape,
                "lint shared manifest sha256 '{}' has contradicting window metadata/entries",
                w.manifest_sha256
            );
        } else {
            manifest_shapes.insert(w.manifest_sha256.as_str(), eval_shape);
        }
        if report.calibration_mode == WalkForwardCalibrationMode::PriorWindow {
            let cp_sha = w.calibration_manifest_sha256.as_deref().unwrap_or("");
            let p_syms = w.prior_symbol_count.unwrap_or(0);
            let p_drain = w.prior_drain_end_ms.unwrap_or(0);
            let cm = report.input_digests.get(cursor).ok_or_else(|| {
                anyhow::anyhow!(
                    "lint input_digests truncated at window '{wl}' calibration manifest"
                )
            })?;
            ensure!(
                cm.role == "calibration_manifest"
                    && cm.logical_ref == format!("window[{wl}].calibration_manifest")
                    && cm.sha256 == cp_sha,
                "lint input_digests[{cursor}] does not bind window '{wl}' calibration_manifest_sha256"
            );
            cursor += 1;
            let mut prior_children = Vec::with_capacity(p_syms);
            for e_idx in 0..p_syms {
                let cfg_d = report.input_digests.get(cursor).ok_or_else(|| {
                    anyhow::anyhow!("lint input_digests truncated at window '{wl}' prior config")
                })?;
                let tape_d = report.input_digests.get(cursor + 1).ok_or_else(|| {
                    anyhow::anyhow!("lint input_digests truncated at window '{wl}' prior tape")
                })?;
                let prefix = format!("window[{wl}].prior_entry[{e_idx}:");
                let cfg_sym = cfg_d
                    .logical_ref
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix("].config"));
                let tape_sym = tape_d
                    .logical_ref
                    .strip_prefix(&prefix)
                    .and_then(|s| s.strip_suffix("].tape"));
                let (Some(cs), Some(ts)) = (cfg_sym, tape_sym) else {
                    anyhow::bail!(
                        "lint input_digests malformed logical_ref for window '{wl}' prior_entry[{e_idx}]"
                    );
                };
                ensure!(
                    cfg_d.role == "calibration_symbol_config"
                        && tape_d.role == "calibration_symbol_tape"
                        && cs == ts
                        && !cs.trim().is_empty()
                        && cs == cs.trim()
                        && !cs.contains('[')
                        && !cs.contains(']'),
                    "lint input_digests symbol mismatch or blank prior_entry[{e_idx}] in window '{wl}'"
                );
                validate_unsealed_identifier("lint.prior_entry.symbol", cs)?;
                prior_children.push((cs.to_owned(), cfg_d.sha256.clone(), tape_d.sha256.clone()));
                cursor += 2;
            }
            let prior_shape: ManifestSlotShape = (
                p_syms,
                p_drain,
                w.prior_manifest_min_m_cum_trials,
                prior_children,
            );
            if let Some(prev) = manifest_shapes.get(cp_sha) {
                ensure!(
                    *prev == prior_shape,
                    "lint shared calibration manifest sha256 '{cp_sha}' contradicts prior slot metadata/entries"
                );
            } else {
                manifest_shapes.insert(cp_sha, prior_shape);
            }
        }
    }
    ensure!(
        cursor == report.input_digests.len(),
        "lint input_digests has {} unexpected trailing entries",
        report.input_digests.len().saturating_sub(cursor)
    );
    let recomputed_inputs = compute_inputs_bundle_sha256(&report.input_digests);
    ensure!(
        recomputed_inputs == report.inputs_bundle_sha256,
        "lint inputs_bundle_sha256 mismatch: stored={} recomputed={recomputed_inputs}",
        report.inputs_bundle_sha256
    );

    let expected_blocking = evaluate_lint_blocking_reasons(report);
    ensure!(
        report.blocking_reasons == expected_blocking,
        "lint blocking_reasons {:?} do not match recomputed {:?}",
        report.blocking_reasons,
        expected_blocking
    );
    ensure!(
        report.ready_for_replay_execution == expected_blocking.is_empty(),
        "lint ready_for_replay_execution ({}) contradicts blocking_reasons",
        report.ready_for_replay_execution
    );

    let recomputed_sha = compute_canonical_spec_lint_sha256(report)?;
    ensure!(
        recomputed_sha == report.spec_lint_sha256,
        "lint spec_lint_sha256 mismatch: stored={} recomputed={recomputed_sha}",
        report.spec_lint_sha256
    );
    Ok(())
}

impl StressSpecLintReport {
    /// Render a sanitized Markdown preflight checklist (`live_authorized: false`).
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# AlephTX Offline Stress-Spec Preregistration Lint\n");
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
            "| Live Authorized | `{}` (offline preflight only) |",
            self.live_authorized
        );
        let _ = writeln!(out, "| Spec SHA-256 | `{}` |", self.spec_sha256);
        let _ = writeln!(
            out,
            "| Inputs Bundle SHA-256 | `{}` |",
            self.inputs_bundle_sha256
        );
        let _ = writeln!(out, "| Lint Report SHA-256 | `{}` |", self.spec_lint_sha256);
        let _ = writeln!(
            out,
            "| Windows / Symbol Entries | `{}` / `{}` |",
            self.window_count, self.total_symbol_entries
        );
        let _ = writeln!(
            out,
            "| Scenarios (Fee / Latency / Combined / Zero-Extra) | `{}` (`{}` / `{}` / `{}` / `{}`) |",
            self.scenario_count,
            self.fee_only_scenario_count,
            self.latency_only_scenario_count,
            self.combined_scenario_count,
            self.zero_shock_extra_scenario_count
        );
        let _ = writeln!(
            out,
            "| SHA-256 Pin Coverage | `{}` / `{}` pinned (`{}` unpinned) |",
            self.pinned_slot_count, self.pin_slot_count, self.unpinned_slot_count
        );
        let _ = writeln!(
            out,
            "| Min Trials Floor (Top / Effective) | `{:?}` / `{:?}` |",
            self.top_level_min_m_cum_trials, self.effective_min_m_cum_trials
        );
        let _ = writeln!(
            out,
            "| Evaluator SHA-256 (Binary Verified) | `{}` (`{}`) |",
            self.declared_evaluator_sha256.as_deref().unwrap_or("none"),
            self.evaluator_binary_verified
        );
        if !self.blocking_reasons.is_empty() {
            let _ = writeln!(out, "\n## Blocking Reasons\n");
            for r in &self.blocking_reasons {
                let _ = writeln!(out, "- `{}`", sanitize_md_cell(r));
            }
        }
        let _ = writeln!(out, "\n## Windows\n");
        let _ = writeln!(
            out,
            "| Window | Symbols | Eval Window (ms) | Drain End (ms) | Prior Drain (ms) | Manifest Pinned |"
        );
        let _ = writeln!(out, "| --- | ---: | --- | ---: | ---: | --- |");
        for w in &self.window_summaries {
            let prior_str = w
                .prior_drain_end_ms
                .map_or_else(|| "warmup_self".to_owned(), |ms| ms.to_string());
            let _ = writeln!(
                out,
                "| `{}` | `{}` | `{}..{}` | `{}` | `{}` | `{}` |",
                sanitize_md_cell(&w.window_label),
                w.symbol_count,
                w.eval_start_ms,
                w.eval_end_ms,
                w.drain_end_ms,
                prior_str,
                w.manifest_pinned
            );
        }
        out
    }
}
