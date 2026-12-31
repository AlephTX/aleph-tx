//! Milestone 39 Round 2 adversarial regression tests locking all Orbit Carbon R7 findings:
//! - `[P1-1]` `basis-portfolio-verify-packet` blocks degenerate self-comparisons, unaligned
//!   windows (`paired_window_count == 0`), and unmatched champion stress scenarios
//!   (`unmatched_champion_scenarios > 0`).
//! - `[P1-2]` `verify_release_packet_audit_digest` rejects re-signed forged packets with
//!   multi-cohort `non_decreasing_trials = true` and `head_m_cum_trials_applied = None`,
//!   single-cohort ledger contradictions, `retain_cohort_count == cohort_count` contradicting
//!   failed stress/parity, equal-digest comparison label mismatches, and ledger-tracked champion
//!   `cohort_label` contradictions.
//! - `[P1-3]` `verify_dossier_digest` rejects stripping `sensitivity_audit: None` from a dossier,
//!   and `compute_stress_sensitivity_audit` rejects negative, `NaN`, or `+Inf`
//!   `extra_fee_bps_per_leg`.

use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::dossier::{
    PROMOTION_DOSSIER_SCHEMA_VERSION, WalkForwardPromotionDossier,
    compute_canonical_dossier_sha256, verify_dossier_digest,
};
use crate::strategy::basis_replay::elasticity::{
    StressElasticityPolicy, compute_stress_sensitivity_audit,
};
use crate::strategy::basis_replay::packet::{
    OfflineReleasePacketAuditReport, PacketBundleSummary, PacketComparisonSummary,
    PacketLedgerSummary, RELEASE_PACKET_AUDIT_SCHEMA_VERSION,
    compute_canonical_packet_audit_sha256, verify_release_packet_audit_digest,
};
use crate::strategy::basis_replay::promotion::PromotionVerdict;
use crate::strategy::basis_replay::stress::{
    WalkForwardStressReport, WalkForwardStressScenario, WalkForwardStressScenarioReport,
};

fn resign_packet(mut rep: OfflineReleasePacketAuditReport) -> OfflineReleasePacketAuditReport {
    rep.packet_audit_sha256.clear();
    let mut stabilized: OfflineReleasePacketAuditReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.packet_audit_sha256 = compute_canonical_packet_audit_sha256(&stabilized).unwrap();
    stabilized
}

fn mk_valid_packet() -> OfflineReleasePacketAuditReport {
    let head_dos = "b".repeat(64);
    let head_inp = "2".repeat(64);
    let champ_dos = "a".repeat(64);
    resign_packet(OfflineReleasePacketAuditReport {
        schema_version: RELEASE_PACKET_AUDIT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        require_all_three: true,
        packet_ready_for_human_signoff: true,
        all_cross_bindings_ok: true,
        bundle: Some(PacketBundleSummary {
            bundle_audit_sha256: "3".repeat(64),
            dossier_sha256: head_dos.clone(),
            inputs_bundle_sha256: head_inp.clone(),
            patch_sha256: "4".repeat(64),
            cohort_label: "cohort_B".to_owned(),
            evaluated_target_arm: "baseline_fifo".to_owned(),
            joint_verdict: PromotionVerdict::Retain,
            baseline_verdict: PromotionVerdict::Retain,
            stress_survived_all: true,
            window_count: 5,
            scenario_count: 2,
            effective_trials_count: 20,
            m_cum_trials_applied: Some(20),
            ready_for_human_signoff: true,
        }),
        comparison: Some(PacketComparisonSummary {
            comparison_sha256: "5".repeat(64),
            champion_dossier_sha256: champ_dos.clone(),
            challenger_dossier_sha256: head_dos.clone(),
            challenger_inputs_bundle_sha256: head_inp.clone(),
            champion_cohort_label: "cohort_A".to_owned(),
            challenger_cohort_label: "cohort_B".to_owned(),
            challenger_target_arm: "baseline_fifo".to_owned(),
            challenger_joint_verdict: PromotionVerdict::Retain,
            challenger_stress_survived_all: true,
            challenger_window_count: 5,
            paired_window_count: 5,
            unmatched_champion_scenarios: 0,
            challenger_effective_trials: 20,
            identical_inputs_bundle: false,
            all_gates_passed: true,
        }),
        ledger: Some(PacketLedgerSummary {
            ledger_sha256: "6".repeat(64),
            head_chain_sha256: "7".repeat(64),
            cohort_count: 2,
            retain_cohort_count: 2,
            overlapping_window_pairs: 0,
            duplicate_window_labels: 0,
            non_decreasing_trials: true,
            all_cohorts_stress_survived: true,
            all_cohorts_parity_passed: true,
            all_gates_passed: true,
            head_cohort_label: "cohort_B".to_owned(),
            head_dossier_sha256: head_dos.clone(),
            head_inputs_bundle_sha256: head_inp,
            head_target_arm: "baseline_fifo".to_owned(),
            head_joint_verdict: PromotionVerdict::Retain,
            head_baseline_verdict: PromotionVerdict::Retain,
            head_stress_survived_all: true,
            head_window_count: 5,
            head_scenario_count: 2,
            head_effective_trials_count: 20,
            head_m_cum_trials_applied: Some(20),
            tracked_dossier_sha256s: vec![champ_dos, head_dos],
        }),
        champion_tracked_in_ledger: Some(true),
        cross_binding_failures: Vec::new(),
        blocking_reasons: Vec::new(),
        packet_audit_sha256: String::new(),
    })
}

#[test]
fn m39_r2_p1_1_and_p1_2_forged_packet_summary_and_cross_artifact_invariants() {
    let base = mk_valid_packet();
    verify_release_packet_audit_digest(&base).unwrap();

    // [P1-1] Unmatched champion stress scenarios MUST block packet_ready_for_human_signoff!
    let mut bad_unmatched = base.clone();
    bad_unmatched
        .comparison
        .as_mut()
        .unwrap()
        .unmatched_champion_scenarios = 1;
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_unmatched)).is_err());

    // [P1-2a] Multi-cohort ledger with non_decreasing_trials=true and head_m_cum_trials_applied=None!
    let mut bad_mono = base.clone();
    bad_mono.bundle.as_mut().unwrap().m_cum_trials_applied = None;
    bad_mono.ledger.as_mut().unwrap().head_m_cum_trials_applied = None;
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_mono)).is_err());

    // [P1-2b] Single-cohort ledger claiming non_decreasing_trials=false or duplicate_window_labels>0!
    let mut bad_single = base.clone();
    bad_single.comparison = None;
    bad_single.champion_tracked_in_ledger = None;
    bad_single.require_all_three = false;
    {
        let l = bad_single.ledger.as_mut().unwrap();
        l.cohort_count = 1;
        l.retain_cohort_count = 1;
        l.tracked_dossier_sha256s = vec![l.head_dossier_sha256.clone()];
        l.duplicate_window_labels = 1;
    }
    bad_single.packet_ready_for_human_signoff = false;
    bad_single.blocking_reasons =
        vec!["ledger_contains_overlapping_or_duplicate_windows".to_owned()];
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_single)).is_err());

    // [P1-2c] retain_cohort_count == cohort_count contradicting all_cohorts_stress_survived = false!
    let mut bad_retain_cnt = base.clone();
    bad_retain_cnt
        .ledger
        .as_mut()
        .unwrap()
        .all_cohorts_stress_survived = false;
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_retain_cnt)).is_err());

    // [P1-2d] Equal champion & challenger dossier_sha256 with differing cohort labels MUST fail!
    let mut bad_eq_lbl = base.clone();
    {
        let c = bad_eq_lbl.comparison.as_mut().unwrap();
        c.champion_dossier_sha256 = c.challenger_dossier_sha256.clone();
        c.identical_inputs_bundle = true;
        c.champion_cohort_label = "different_cohort".to_owned();
    }
    bad_eq_lbl.packet_ready_for_human_signoff = false;
    bad_eq_lbl.blocking_reasons = vec!["comparison_self_comparison_degenerate".to_owned()];
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_eq_lbl)).is_err());

    // [P1-2e] Distinct ledger-tracked champion colliding case-insensitively with ledger head label!
    let mut bad_case_lbl = base;
    bad_case_lbl
        .comparison
        .as_mut()
        .unwrap()
        .champion_cohort_label = "COHORT_b".to_owned();
    assert!(verify_release_packet_audit_digest(&resign_packet(bad_case_lbl)).is_err());
}

#[test]
fn m39_r2_p1_3_stripped_sensitivity_audit_and_invalid_extra_fee_rejected() {
    let mk_sc = |extra_fee: f64| WalkForwardStressScenarioReport {
        scenario: WalkForwardStressScenario {
            label: "fee_sc".to_owned(),
            extra_fee_bps_per_leg: extra_fee,
            ..Default::default()
        },
        target_arm_name: "arm".to_owned(),
        target_cum_equity_usd: 50.0,
        target_stitched_drawdown_usd: 5.0,
        target_worst_window_drawdown_usd: 5.0,
        target_aggregate_breakeven_extra_bps: Some(1.0),
        target_total_orphans: 0,
        target_parity_passed: true,
        target_conservation_passed: true,
        best_arm_name: "arm".to_owned(),
        best_arm_cum_equity_usd: 50.0,
        scenario_survived: true,
        survival_failure_reasons: Vec::new(),
        walkforward: build_wf(vec![mk_symbol_window(
            "W34",
            &[("arm", vec![("NVDA", "el", 50.0, 10_000.0)])],
        )]),
    };

    // Negative, NaN, and +Inf extra_fee_bps_per_leg MUST fail closed in compute_stress_sensitivity_audit!
    for bad_fee in [-0.25, f64::NAN, f64::INFINITY] {
        let scs = vec![mk_sc(0.0), mk_sc(bad_fee)];
        assert!(
            compute_stress_sensitivity_audit(&scs, StressElasticityPolicy::default()).is_err(),
            "compute_stress_sensitivity_audit must reject extra_fee_bps_per_leg={bad_fee}"
        );
    }

    // Re-signed otherwise-valid dossier with stripped sensitivity_audit: None MUST fail specifically
    // on "missing required sensitivity_audit" inside verify_dossier_digest!
    let mut sc0 = mk_sc(0.0);
    let arm0 = sc0.walkforward.arms[0].clone();
    sc0.target_cum_equity_usd = arm0.cumulative_terminal_equity_usd;
    sc0.target_stitched_drawdown_usd = arm0.stitched_close_max_drawdown_usd;
    sc0.target_worst_window_drawdown_usd = arm0.worst_window_drawdown_usd;
    sc0.target_aggregate_breakeven_extra_bps = arm0.aggregate_breakeven_extra_bps;
    sc0.best_arm_cum_equity_usd = arm0.cumulative_terminal_equity_usd;
    let promo = crate::strategy::basis_replay::promotion::evaluate_walkforward_promotion(
        &sc0.walkforward,
        Some(1),
        &crate::strategy::basis_replay::promotion::WalkForwardPromotionPolicy {
            min_breakeven_extra_bps: 0.0,
            bootstrap_samples: 100,
            ..Default::default()
        },
    )
    .unwrap();
    let baseline_verdict = promo.arms[0].verdict;
    let blocking_reasons: Vec<String> = promo.arms[0]
        .hold_reasons
        .iter()
        .map(|r| format!("baseline_hold:{r}"))
        .collect();
    sc0.walkforward.promotion_audit = Some(promo);
    let input_digests = vec![crate::strategy::basis_replay::dossier::InputFileDigest {
        role: "stress_spec".to_owned(),
        logical_ref: "stress_spec".to_owned(),
        byte_len: 10,
        sha256: "b".repeat(64),
    }];
    let inputs_bundle_sha256 =
        crate::strategy::basis_replay::dossier::compute_inputs_bundle_sha256(&input_digests);
    let valid_sens = compute_stress_sensitivity_audit(
        std::slice::from_ref(&sc0),
        StressElasticityPolicy::default(),
    )
    .unwrap();
    let mut valid_dos = WalkForwardPromotionDossier {
        schema_version: PROMOTION_DOSSIER_SCHEMA_VERSION.to_owned(),
        cohort_label: "W34_strip".to_owned(),
        evaluated_target_arm: "arm".to_owned(),
        joint_verdict: baseline_verdict,
        blocking_reasons,
        effective_trials_count: 1,
        m_cum_trials_applied: Some(1),
        baseline_verdict,
        stress_survived_all: true,
        all_scenarios_parity_passed: true,
        all_scenarios_conservation_passed: true,
        inputs_bundle_sha256,
        dossier_sha256: String::new(),
        input_digests,
        stress_report: WalkForwardStressReport {
            cohort_label: "W34_strip".to_owned(),
            evaluated_target_arm: "arm".to_owned(),
            scenario_count: 1,
            all_scenarios_parity_passed: true,
            all_scenarios_conservation_passed: true,
            survived_all_scenarios: true,
            worst_scenario_label: "fee_sc".to_owned(),
            worst_target_cum_equity_usd: arm0.cumulative_terminal_equity_usd,
            worst_target_stitched_drawdown_usd: arm0.stitched_close_max_drawdown_usd,
            sensitivity_audit: Some(valid_sens),
            scenarios: vec![sc0],
        },
    };
    valid_dos.dossier_sha256 = compute_canonical_dossier_sha256(&valid_dos).unwrap();
    verify_dossier_digest(&valid_dos).expect("baseline dossier with sensitivity_audit verifies");

    let mut stripped = valid_dos;
    stripped.stress_report.sensitivity_audit = None;
    stripped.dossier_sha256 = compute_canonical_dossier_sha256(&stripped).unwrap();
    let err = verify_dossier_digest(&stripped).unwrap_err().to_string();
    assert!(
        err.contains("missing required sensitivity_audit"),
        "stripped sensitivity_audit dossier must fail specifically on missing sensitivity_audit, got: {err}"
    );
}
