//! Milestone 36 Round 2 adversarial regression tests locking all Orbit Carbon R1 findings:
//! - `[P1-1]` Scale-invariant `window_profit_factor` fails closed (and never renders `"inf"`)
//!   when `0 < gross_losing_windows_usd <= 1e-12` (`[+3e-13, -5e-13, ...]` -> `PF = 1.20 < 2.0`),
//!   while genuine `$100` win vs `$1e-15` dust loss (`PF = 1e17`) and zero-loss arms pass;
//!   `compute_arm_efficiency_audit` rejects mismatched `w_arm.name != arm.name`.
//! - `[P1-2]` `#[serde(deny_unknown_fields)]` on all nested bundle/audit structs blocks unknown
//!   JSON field smuggling, and `verify_bundle_audit_digest` rejects re-signed contradictory
//!   verdicts, empty `blocking_reasons` on non-ready reports, cap-loosening `dry_run_preview`
//!   (`180 -> 50000`), and out-of-domain `target_arm_efficiency` / `target_arm_stability` values.

use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::bundle_audit::{
    OfflinePromotionBundleAuditReport, PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION,
    compute_canonical_bundle_audit_sha256, verify_bundle_audit_digest,
};
use crate::strategy::basis_replay::efficiency::{
    ArmExecutionEfficiencyAudit, compute_arm_efficiency_audit,
};
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::risk_verify::{
    RiskCapDryRunPreview, RiskCapPreviewMode, SymbolRiskCapDiff,
};
use crate::strategy::basis_replay::stability::ArmChronologicalStabilityAudit;
use crate::strategy::portfolio_risk_apply::RiskCapBindingSummary;

fn resign_bundle(mut rep: OfflinePromotionBundleAuditReport) -> OfflinePromotionBundleAuditReport {
    rep.bundle_audit_sha256.clear();
    let mut stabilized: OfflinePromotionBundleAuditReport =
        serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
    stabilized.bundle_audit_sha256 = compute_canonical_bundle_audit_sha256(&stabilized).unwrap();
    stabilized
}

fn mk_valid_bundle() -> OfflinePromotionBundleAuditReport {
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
        total_capacity_constrained_entries: 1,
    };
    let stab = ArmChronologicalStabilityAudit {
        window_count: 5,
        half_window_count: 2,
        early_half_equity_usd: 40.0,
        late_half_equity_usd: 50.0,
        early_half_mean_usd: Some(20.0),
        late_half_mean_usd: Some(25.0),
        late_to_early_mean_ratio: Some(1.25),
        ols_window_slope_usd: Some(2.0),
        ols_slope_t_stat: Some(3.0),
        max_consecutive_losing_windows: 1,
        trailing_losing_windows: 0,
        ending_underwater_usd: 0.0,
    };
    let preview = RiskCapDryRunPreview {
        mode: RiskCapPreviewMode::ConservativeEnvelope,
        live_applied: false,
        manifest_symbol_count: 1,
        pre_portfolio_max_gross_notional_usd: Some(180.0),
        patch_portfolio_cap_usd: 220.0,
        portfolio_cap_usd: 180.0,
        binding_summary: RiskCapBindingSummary {
            total_symbols: 1,
            tightened_notional_symbols: 1,
            tightened_clip_symbols: 1,
            static_sum_max_notional_usd: 250.0,
            effective_sum_max_notional_usd: 120.0,
            max_single_symbol_tightening_ratio: 0.52,
        },
        per_symbol_diffs: vec![SymbolRiskCapDiff {
            symbol: "NVDA".to_owned(),
            venue_pair: "entropy_lighter".to_owned(),
            matched_cap_key: "NVDA".to_owned(),
            pre_max_notional_usd: 250.0,
            post_max_notional_usd: 120.0,
            pre_max_total_notional_usd: 250.0,
            post_max_total_notional_usd: 120.0,
            pre_clip_usd: 125.0,
            post_clip_usd: 60.0,
            pre_max_order_usd: 125.0,
            post_max_order_usd: 60.0,
            notional_reduction_pct: 52.0,
            clip_reduction_pct: 52.0,
        }],
    };
    resign_bundle(OfflinePromotionBundleAuditReport {
        schema_version: PROMOTION_BUNDLE_AUDIT_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        ready_for_human_signoff: true,
        cohort_label: "W34-W38_r2".to_owned(),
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
        target_arm_stability: Some(stab),
        target_arm_efficiency: Some(eff),
        target_arm_tail_risk: None,
        target_arm_regime: None,
        dry_run_preview: Some(preview),
        blocking_reasons: Vec::new(),
        bundle_audit_sha256: String::new(),
    })
}

#[test]
fn m36_r2_p1_1_tiny_scale_profit_factor_fails_closed_and_name_mismatch_rejected() {
    // Carbon exact counterexample: 6 windows with gross_win = 1.2e-12, gross_loss = 1.0e-12 =>
    // true PF = 1.20 < 2.0 MUST fail closed (NOT fail open or render "inf")!
    let tiny_eqs = [3.0e-13, -5.0e-13, 3.0e-13, 3.0e-13, -5.0e-13, 3.0e-13];
    let wins: Vec<_> = tiny_eqs
        .iter()
        .enumerate()
        .map(|(i, &eq)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[
                    ("tiny_low_pf", vec![("NVDA", "el", eq, 1.0e-10)]),
                    (
                        "real_win_dust_loss",
                        vec![("NVDA", "el", if i == 2 { -1.0e-15 } else { 20.0 }, 10_000.0)],
                    ),
                ],
            )
        })
        .collect();
    let wf = build_wf(wins);

    let eff_tiny = compute_arm_efficiency_audit(&wf.windows, 0, &wf.arms[0]).unwrap();
    assert!(
        eff_tiny
            .window_profit_factor
            .is_some_and(|pf| (pf - 1.20).abs() < 1e-9),
        "expected exact PF=1.20 for tiny-scale arm, got {:?}",
        eff_tiny.window_profit_factor
    );
    assert!(
        eff_tiny
            .win_loss_payoff_ratio
            .is_some_and(|pr| (pr - 0.60).abs() < 1e-9),
        "expected exact payoff ratio 0.60, got {:?}",
        eff_tiny.win_loss_payoff_ratio
    );

    let eff_dust = compute_arm_efficiency_audit(&wf.windows, 1, &wf.arms[1]).unwrap();
    assert!(
        eff_dust.window_profit_factor.is_some_and(|pf| pf > 1e15),
        "real $100 win vs $1e-15 dust loss should yield huge finite PF, got {:?}",
        eff_dust.window_profit_factor
    );

    let policy = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 100,
        min_window_profit_factor: Some(2.0),
        ..WalkForwardPromotionPolicy::default()
    };
    let promo = evaluate_walkforward_promotion(&wf, Some(5), &policy).unwrap();
    assert_eq!(promo.arms[0].verdict, PromotionVerdict::Hold);
    assert!(
        promo.arms[0]
            .hold_reasons
            .iter()
            .any(|r| r.starts_with("window_profit_factor_below_floor(1.200<2.000)")),
        "tiny-scale PF=1.20 arm must fail closed, got {:?}",
        promo.arms[0].hold_reasons
    );
    let md = promo.summary_markdown();
    assert!(!md.contains("| `tiny_low_pf` |") || !md.contains("| inf |"));
    assert!(md.contains("| 1.20 |"));

    // Arm 1 ($100 win vs $1e-15 dust loss) passes min_window_profit_factor cleanly!
    assert!(
        !promo.arms[1]
            .hold_reasons
            .iter()
            .any(|r| r.contains("window_profit_factor"))
    );

    // Mismatched arm name passed to pub fn compute_arm_efficiency_audit MUST fail closed!
    let mut wrong_agg = wf.arms[0].clone();
    wrong_agg.name = "spoofed_arm".to_owned();
    assert!(compute_arm_efficiency_audit(&wf.windows, 0, &wrong_agg).is_err());
}

#[test]
fn m36_r2_p1_2_deny_unknown_fields_and_forged_resigned_bundle_invariants_rejected() {
    let base = mk_valid_bundle();
    verify_bundle_audit_digest(&base).unwrap();

    // 1. Unknown nested JSON field smuggling MUST fail deserialization (zero silent drops!).
    let mut val = serde_json::to_value(&base).unwrap();
    val["target_arm_efficiency"]["live_authorized"] = serde_json::json!(true);
    assert!(serde_json::from_value::<OfflinePromotionBundleAuditReport>(val).is_err());

    let mut val_stab = serde_json::to_value(&base).unwrap();
    val_stab["target_arm_stability"]["smuggled"] = serde_json::json!(1);
    assert!(serde_json::from_value::<OfflinePromotionBundleAuditReport>(val_stab).is_err());

    let mut val_prev = serde_json::to_value(&base).unwrap();
    val_prev["dry_run_preview"]["override_caps"] = serde_json::json!(true);
    assert!(serde_json::from_value::<OfflinePromotionBundleAuditReport>(val_prev).is_err());

    let mut val_bind = serde_json::to_value(&base).unwrap();
    val_bind["dry_run_preview"]["binding_summary"]["extra"] = serde_json::json!(true);
    assert!(serde_json::from_value::<OfflinePromotionBundleAuditReport>(val_bind).is_err());

    // 2. Contradictory re-signed joint_verdict=RETAIN + RETAIN_VERIFIED with failed baseline/stress
    //    and empty blocking_reasons MUST fail closed!
    let mut bad_verdict = base.clone();
    bad_verdict.baseline_verdict = PromotionVerdict::Eliminate;
    bad_verdict.stress_survived_all = false;
    bad_verdict.all_scenarios_parity_passed = false;
    bad_verdict.all_scenarios_conservation_passed = false;
    bad_verdict.ready_for_human_signoff = false;
    bad_verdict.blocking_reasons.clear();
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_verdict)).is_err());

    // 3. Re-signed non-ready HOLD report with empty blocking_reasons MUST fail closed!
    let mut empty_reasons = base.clone();
    empty_reasons.joint_verdict = PromotionVerdict::Hold;
    empty_reasons.promotion_status = "DIAGNOSTIC_NON_RETAIN".to_owned();
    empty_reasons.ready_for_human_signoff = false;
    empty_reasons.blocking_reasons.clear();
    assert!(verify_bundle_audit_digest(&resign_bundle(empty_reasons)).is_err());

    // 4. Forged cap-loosening dry_run_preview (180 -> 50,000) MUST fail closed!
    let mut loose_cap = base.clone();
    loose_cap
        .dry_run_preview
        .as_mut()
        .unwrap()
        .portfolio_cap_usd = 50_000.0;
    assert!(verify_bundle_audit_digest(&resign_bundle(loose_cap)).is_err());

    // 5. Forged impossible target_arm_efficiency values MUST fail closed!
    let mut bad_rate = base.clone();
    bad_rate
        .target_arm_efficiency
        .as_mut()
        .unwrap()
        .positive_window_rate = 5.0;
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_rate)).is_err());

    let mut bad_rebate = base.clone();
    let ef = bad_rebate.target_arm_efficiency.as_mut().unwrap();
    ef.gross_edge_before_fees_usd = -25.0;
    ef.fee_to_gross_edge_ratio = Some(0.05);
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_rebate)).is_err());

    let mut bad_miss = base.clone();
    bad_miss
        .target_arm_efficiency
        .as_mut()
        .unwrap()
        .delayed_miss_rate = Some(2.0);
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_miss)).is_err());

    // 6. Forged target_arm_stability streak exceeding window_count MUST fail closed!
    let mut bad_stab = base;
    bad_stab
        .target_arm_stability
        .as_mut()
        .unwrap()
        .trailing_losing_windows = 3;
    assert!(verify_bundle_audit_digest(&resign_bundle(bad_stab)).is_err());
}
