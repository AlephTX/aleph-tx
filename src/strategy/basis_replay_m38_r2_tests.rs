//! Milestone 38 Round 2 adversarial regression tests locking all Orbit Carbon R5 findings:
//! - `[P1-1]` `--require-non-decreasing-trials` fails closed on reverse-chronological cohort order
//!   (`[cohort_AM, cohort_A]`), `None -> None` cumulative-trial amnesia, and `None (20) -> Some(5)`.
//! - `[P1-2]` `--forbid-overlapping-windows` counts intra-cohort window overlaps, and
//!   `verify_promotion_ledger_digest` rejects uppercase-hex duplicate digests (`aaaa` vs `AAAA`),
//!   forged `worst_stress_cum_equity_usd > baseline_cum_equity_usd`, and unchained mutations of
//!   `evaluated_target_arm` / `m_cum_trials_applied` / `earliest_eval_start_ms`.
//! - `[P1-3]` `validate_regime_audit_invariants` enforces integer win-rate granularity and sign
//!   coherence with cumulative equity, and `verify_bundle_audit_digest` rejects cross-audit
//!   divergence between `target_arm_efficiency` and stratified `target_arm_regime`.

use crate::strategy::basis_replay::bundle_audit::{
    OfflinePromotionBundleAuditReport, PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION,
    compute_canonical_bundle_audit_sha256, verify_bundle_audit_digest,
};
use crate::strategy::basis_replay::efficiency::ArmExecutionEfficiencyAudit;
use crate::strategy::basis_replay::ledger::{
    LedgerWindowSpan, PROMOTION_LEDGER_SCHEMA_VERSION, PromotionLedgerEntry, PromotionLedgerPolicy,
    PromotionLedgerReport, compute_canonical_ledger_sha256, verify_promotion_ledger_digest,
};
use crate::strategy::basis_replay::promotion::PromotionVerdict;
use crate::strategy::basis_replay::regime::{
    ArmRegimeAudit, RegimeStratificationBasis, validate_regime_audit_invariants,
};
use sha2::{Digest, Sha256};

fn resign_ledger(mut rep: PromotionLedgerReport) -> PromotionLedgerReport {
    rep.ledger_sha256.clear();
    let mut stabilized: PromotionLedgerReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.ledger_sha256 = compute_canonical_ledger_sha256(&stabilized).unwrap();
    stabilized
}

fn resign_bundle(mut rep: OfflinePromotionBundleAuditReport) -> OfflinePromotionBundleAuditReport {
    rep.bundle_audit_sha256.clear();
    let mut stabilized: OfflinePromotionBundleAuditReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.bundle_audit_sha256 = compute_canonical_bundle_audit_sha256(&stabilized).unwrap();
    stabilized
}

fn recompute_entry_chain(prev: &[u8; 32], e: &PromotionLedgerEntry) -> ([u8; 32], String) {
    let mut h = Sha256::new();
    h.update(b"alephtx_promotion_ledger_chain_v1\0");
    h.update(prev);
    h.update((e.cohort_index as u64).to_be_bytes());
    for s in [
        e.cohort_label.as_bytes(),
        e.dossier_sha256.as_bytes(),
        e.inputs_bundle_sha256.as_bytes(),
        e.evaluated_target_arm.as_bytes(),
        e.joint_verdict.as_str().as_bytes(),
    ] {
        h.update((s.len() as u64).to_be_bytes());
        h.update(s);
    }
    h.update(e.effective_trials_count.to_be_bytes());
    match e.m_cum_trials_applied {
        None => h.update([0_u8]),
        Some(m) => {
            h.update([1_u8]);
            h.update(m.to_be_bytes());
        }
    }
    h.update(e.earliest_eval_start_ms.to_be_bytes());
    h.update(e.latest_drain_end_ms.to_be_bytes());
    let d = h.finalize();
    let mut bytes = [0_u8; 32];
    bytes.copy_from_slice(&d);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    (bytes, hex)
}

fn mk_entry(
    idx: usize,
    label: &str,
    d_hex: char,
    i_hex: char,
    eff_trials: u64,
    m_applied: Option<u64>,
    spans: Vec<LedgerWindowSpan>,
) -> PromotionLedgerEntry {
    let earliest = spans.iter().map(|s| s.eval_start_ms).min().unwrap();
    let latest = spans.iter().map(|s| s.drain_end_ms).max().unwrap();
    PromotionLedgerEntry {
        cohort_index: idx,
        cohort_label: label.to_owned(),
        dossier_sha256: d_hex.to_string().repeat(64),
        inputs_bundle_sha256: i_hex.to_string().repeat(64),
        evaluated_target_arm: "baseline_fifo".to_owned(),
        joint_verdict: PromotionVerdict::Retain,
        baseline_verdict: PromotionVerdict::Retain,
        stress_survived_all: true,
        all_scenarios_parity_passed: true,
        all_scenarios_conservation_passed: true,
        window_count: spans.len(),
        scenario_count: 2,
        effective_trials_count: eff_trials,
        m_cum_trials_applied: m_applied,
        earliest_eval_start_ms: earliest,
        latest_drain_end_ms: latest,
        baseline_cum_equity_usd: 10.0,
        baseline_stitched_drawdown_usd: 1.0,
        baseline_orphans: 0,
        worst_stress_cum_equity_usd: 8.0,
        window_spans: spans,
        chain_sha256: String::new(),
    }
}

fn mk_chained_ledger(
    mut entries: Vec<PromotionLedgerEntry>,
    policy: PromotionLedgerPolicy,
    overlaps: usize,
    non_dec_trials: bool,
    blocking_reasons: Vec<String>,
) -> PromotionLedgerReport {
    let mut prev = [0_u8; 32];
    for e in &mut entries {
        let (next, hex) = recompute_entry_chain(&prev, e);
        e.chain_sha256 = hex;
        prev = next;
    }
    let head = entries.last().unwrap().chain_sha256.clone();
    let n = entries.len();
    resign_ledger(PromotionLedgerReport {
        schema_version: PROMOTION_LEDGER_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        policy,
        all_gates_passed: blocking_reasons.is_empty(),
        cohort_count: n,
        retain_cohort_count: n,
        hold_cohort_count: 0,
        eliminate_cohort_count: 0,
        retain_rate: 1.0,
        all_cohorts_stress_survived: true,
        all_cohorts_parity_passed: true,
        overlapping_window_pairs: overlaps,
        duplicate_window_labels: 0,
        non_decreasing_trials: non_dec_trials,
        aggregate_baseline_cum_equity_usd: 10.0 * (n as f64),
        max_cohort_stitched_drawdown_usd: 1.0,
        total_baseline_orphans: 0,
        entries,
        blocking_reasons,
        head_chain_sha256: head,
        ledger_sha256: String::new(),
    })
}

#[test]
fn m38_r2_p1_1_and_p1_2_reverse_order_none_amnesia_intra_overlap_uppercase_hex_and_worst_stress() {
    let span_early = vec![LedgerWindowSpan {
        window_label: "W34".to_owned(),
        eval_start_ms: 2_600_000,
        eval_end_ms: 2_750_000,
        drain_end_ms: 2_780_000,
    }];
    let span_late = vec![LedgerWindowSpan {
        window_label: "W47".to_owned(),
        eval_start_ms: 12_600_000,
        eval_end_ms: 12_750_000,
        drain_end_ms: 12_780_000,
    }];

    // Baseline valid chronological ledger with monotonic trials passes cleanly.
    let valid_pol = PromotionLedgerPolicy {
        forbid_overlapping_windows: true,
        require_non_decreasing_trials: true,
        ..PromotionLedgerPolicy::default()
    };
    let valid = mk_chained_ledger(
        vec![
            mk_entry(0, "c_early", 'a', '1', 10, Some(10), span_early.clone()),
            mk_entry(1, "c_late", 'b', '2', 20, Some(20), span_late.clone()),
        ],
        valid_pol.clone(),
        0,
        true,
        Vec::new(),
    );
    verify_promotion_ledger_digest(&valid).unwrap();

    // [P1-1a] Reverse-chronological order [c_late (trials=5), c_early (trials=10)] MUST be
    // non_decreasing_trials = false (claiming true MUST be rejected!).
    let rev_bad = mk_chained_ledger(
        vec![
            mk_entry(0, "c_late", 'b', '2', 5, Some(5), span_late.clone()),
            mk_entry(1, "c_early", 'a', '1', 10, Some(10), span_early.clone()),
        ],
        valid_pol.clone(),
        0,
        true,
        Vec::new(),
    );
    assert!(verify_promotion_ledger_digest(&rev_bad).is_err());

    // [P1-1b] None -> None cumulative trial amnesia MUST be non_decreasing_trials = false!
    let none_none_bad = mk_chained_ledger(
        vec![
            mk_entry(0, "c_early", 'a', '1', 4, None, span_early.clone()),
            mk_entry(1, "c_late", 'b', '2', 4, None, span_late.clone()),
        ],
        valid_pol.clone(),
        0,
        true,
        Vec::new(),
    );
    assert!(verify_promotion_ledger_digest(&none_none_bad).is_err());

    // [P1-1c] None (eff=20) -> Some(5) cumulative trial amnesia MUST be non_decreasing_trials = false!
    let none_low_bad = mk_chained_ledger(
        vec![
            mk_entry(0, "c_early", 'a', '1', 20, None, span_early.clone()),
            mk_entry(1, "c_late", 'b', '2', 20, Some(5), span_late.clone()),
        ],
        valid_pol.clone(),
        0,
        true,
        Vec::new(),
    );
    assert!(verify_promotion_ledger_digest(&none_low_bad).is_err());

    // [P1-2a] Intra-cohort overlapping spans (W34 drain overlaps W35 eval) MUST count overlap >= 1!
    let intra_overlap = vec![
        LedgerWindowSpan {
            window_label: "W34".to_owned(),
            eval_start_ms: 2_600_000,
            eval_end_ms: 2_750_000,
            drain_end_ms: 2_850_000,
        },
        LedgerWindowSpan {
            window_label: "W35".to_owned(),
            eval_start_ms: 2_800_000,
            eval_end_ms: 2_950_000,
            drain_end_ms: 2_980_000,
        },
    ];
    let intra_bad = mk_chained_ledger(
        vec![mk_entry(
            0,
            "c_intra",
            'a',
            '1',
            10,
            Some(10),
            intra_overlap,
        )],
        valid_pol.clone(),
        0,
        true,
        Vec::new(),
    );
    assert!(verify_promotion_ledger_digest(&intra_bad).is_err());

    // [P1-2b] Uppercase-hex duplicate dossier/input-bundle bypass ("aaaa..." vs "AAAA...") MUST fail!
    let upper_dup = mk_chained_ledger(
        vec![
            mk_entry(0, "c_early", 'a', 'c', 10, Some(10), span_early.clone()),
            mk_entry(1, "c_late", 'A', 'C', 20, Some(20), span_late.clone()),
        ],
        valid_pol,
        0,
        true,
        Vec::new(),
    );
    assert!(verify_promotion_ledger_digest(&upper_dup).is_err());

    // [P1-2c] Forged worst_stress_cum_equity_usd > baseline_cum_equity_usd MUST fail!
    let mut bad_stress = valid.clone();
    bad_stress.entries[0].worst_stress_cum_equity_usd = 1_000_000.0;
    assert!(verify_promotion_ledger_digest(&resign_ledger(bad_stress)).is_err());

    // [P1-2d] Mutating evaluated_target_arm without updating chain_sha256 MUST fail!
    let mut bad_arm_chain = valid;
    bad_arm_chain.entries[0].evaluated_target_arm = "other_arm".to_owned();
    assert!(verify_promotion_ledger_digest(&resign_ledger(bad_arm_chain)).is_err());
}

#[test]
fn m38_r2_p1_3_regime_win_rate_coherence_and_bundle_cross_audit_consistency() {
    let valid_reg = ArmRegimeAudit {
        window_count: 5,
        regime_basis: RegimeStratificationBasis::CausalSigmaBps,
        regime_stratified: true,
        quiet_window_count: 2,
        active_window_count: 3,
        quiet_metric_max: 2.0,
        active_metric_min: 5.0,
        quiet_cum_equity_usd: 30.0,
        active_cum_equity_usd: 60.0,
        quiet_mean_equity_usd: 15.0,
        active_mean_equity_usd: 20.0,
        quiet_win_rate: 1.0,
        active_win_rate: 2.0 / 3.0,
        min_regime_cum_equity_usd: 30.0,
        regime_dominance_share: Some(60.0 / 90.0),
        equity_regime_pearson: Some(0.5),
    };
    validate_regime_audit_invariants(&valid_reg, 5).unwrap();

    // (1) Forged non-integer win_rate (0.33 for 2 windows) MUST fail!
    let mut bad_gran = valid_reg.clone();
    bad_gran.quiet_win_rate = 0.33;
    assert!(validate_regime_audit_invariants(&bad_gran, 5).is_err());

    // (2) Forged win_rate = 0.0 with positive quiet_cum_equity_usd = +30.0 MUST fail!
    let mut bad_zero = valid_reg.clone();
    bad_zero.quiet_win_rate = 0.0;
    assert!(validate_regime_audit_invariants(&bad_zero, 5).is_err());

    // (3) Forged win_rate = 1.0 with negative quiet_cum_equity_usd = -30.0 MUST fail!
    let mut bad_one = valid_reg.clone();
    bad_one.quiet_cum_equity_usd = -30.0;
    bad_one.quiet_mean_equity_usd = -15.0;
    bad_one.min_regime_cum_equity_usd = -30.0;
    bad_one.regime_dominance_share = Some(1.0);
    assert!(validate_regime_audit_invariants(&bad_one, 5).is_err());

    // (4) OfflinePromotionBundleAuditReport cross-audit consistency between target_arm_efficiency
    //     (net = 100 - 10 = 90, pos_rate = 4/5 = 0.8) and target_arm_regime (30 + 60 = 90, 4/5).
    let eff = ArmExecutionEfficiencyAudit {
        window_count: 5,
        gross_edge_before_fees_usd: 100.0,
        fee_to_gross_edge_ratio: Some(0.10),
        net_edge_bps: Some(5.0),
        gross_edge_bps: Some(5.5),
        fee_drag_bps: Some(0.5),
        capital_turnover_multiple: Some(10.0),
        return_on_peak_capital_pct: Some(5.0),
        positive_window_rate: 0.8,
        gross_winning_windows_usd: 100.0,
        gross_losing_windows_usd: 10.0,
        window_profit_factor: Some(10.0),
        win_loss_payoff_ratio: Some(2.5),
        stitched_calmar_ratio: Some(9.0),
        delayed_miss_rate: Some(0.05),
        total_capacity_constrained_entries: 0,
    };
    let base_bundle = resign_bundle(OfflinePromotionBundleAuditReport {
        schema_version: PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        ready_for_human_signoff: true,
        cohort_label: "W34-W38_m38r2".to_owned(),
        evaluated_target_arm: "m27_risk_cap".to_owned(),
        verified_calibrated_arm: Some("m27_risk_cap".to_owned()),
        joint_verdict: PromotionVerdict::Retain,
        baseline_verdict: PromotionVerdict::Retain,
        promotion_status: "RETAIN_VERIFIED".to_owned(),
        stress_survived_all: true,
        all_scenarios_parity_passed: true,
        all_scenarios_conservation_passed: true,
        symbols_consistent_across_all_windows: true,
        window_count: 5,
        scenario_count: 2,
        effective_trials_count: 25,
        m_cum_trials_applied: Some(25),
        min_trials_required: Some(25),
        trials_floor_satisfied: true,
        dossier_sha256: "a".repeat(64),
        inputs_bundle_sha256: "b".repeat(64),
        patch_sha256: "c".repeat(64),
        spec_inputs_reverified: true,
        target_arm_stability: None,
        target_arm_efficiency: Some(eff),
        target_arm_tail_risk: None,
        target_arm_regime: Some(valid_reg),
        dry_run_preview: None,
        blocking_reasons: Vec::new(),
        bundle_audit_sha256: String::new(),
    });
    verify_bundle_audit_digest(&base_bundle).unwrap();

    // Divergent net equity (+10_000 in regime vs +90 in efficiency) MUST fail!
    let mut bad_net = base_bundle.clone();
    if let Some(rg) = &mut bad_net.target_arm_regime {
        rg.active_cum_equity_usd = 9_970.0;
        rg.active_mean_equity_usd = 9_970.0 / 3.0;
        rg.regime_dominance_share = Some(9_970.0 / 10_000.0);
    }
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_net)).is_err());

    // Divergent positive window rate (3/5 in regime vs 4/5 in efficiency) MUST fail!
    let mut bad_rate = base_bundle;
    if let Some(rg) = &mut bad_rate.target_arm_regime {
        rg.quiet_win_rate = 0.5;
    }
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_rate)).is_err());
}
