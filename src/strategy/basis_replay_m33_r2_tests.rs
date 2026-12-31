//! Milestone 33 Round 2 adversarial regression tests locking Orbit Carbon High R5/R6 counterexamples:
//! - `[P1-2]` Net-equity concentration check catching `>100%`-net-concentrated symbols/windows
//!   whose positive-only share is below cap when `min_ex_best_*` is unset.
//! - `[P2-1]` Out-of-bounds `arm_idx` bounds check + `DualKernelParityCheck` sub-boolean consistency.

use super::m33::{build_wf, mk_symbol_window};
use crate::strategy::basis_replay::concentration::compute_arm_concentration_audit;
use crate::strategy::basis_replay::promotion::{
    PromotionVerdict, WalkForwardPromotionPolicy, evaluate_walkforward_promotion,
};
use crate::strategy::basis_replay::walkforward::WalkForwardWindowReport;

#[test]
fn m33_r2_net_share_counterexamples_oob_arm_idx_and_parity_subcheck_guards() {
    // [P1-2] Exact Carbon High counterexample 1: NVDA +60, MU +45, AAPL -95 (net +10, ex_best -50)
    // with min_ex_best_symbol_equity_usd = None and max_top_symbol_share = Some(0.60).
    // pos_share = 60/105 = 0.571 <= 0.60, YET NVDA is 600% of net equity => MUST ELIMINATE!
    let sym_only_pol = WalkForwardPromotionPolicy {
        min_windows: 5,
        min_breakeven_extra_bps: 0.0,
        min_dsr_prob: 0.50,
        min_prob_beat_baseline: 0.50,
        bootstrap_samples: 200,
        bootstrap_block_len: 1,
        bootstrap_seed: 33,
        max_top_symbol_share: Some(0.60),
        min_ex_best_symbol_equity_usd: None,
        ..WalkForwardPromotionPolicy::default()
    };
    let sym_ce_windows: Vec<WalkForwardWindowReport> = (0..5)
        .map(|i| {
            let jitter = (i as f64 - 2.0) * 0.05;
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![
                        ("NVDA", "entropy_lighter", 12.0 + jitter, 10_000.0),
                        ("MU", "entropy_lighter", 9.0, 10_000.0),
                        ("AAPL", "entropy_lighter", -19.0, 10_000.0),
                    ],
                )],
            )
        })
        .collect();
    let wf_sym_ce = build_wf(sym_ce_windows);
    let audit_sym_ce = evaluate_walkforward_promotion(&wf_sym_ce, Some(5), &sym_only_pol).unwrap();
    assert_eq!(audit_sym_ce.arms[0].verdict, PromotionVerdict::Eliminate);
    assert!(
        audit_sym_ce.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack2_top_symbol_net_share_exceeded(NVDA:"))
    );

    // [P1-2] Exact Carbon High counterexample 2: windows [+60, +45, -35, -30, -30] (net +10)
    // with min_ex_best_window_equity_usd = None and max_top_window_share = Some(0.60) => ELIMINATE!
    let win_only_pol = WalkForwardPromotionPolicy {
        max_top_window_share: Some(0.60),
        max_top_symbol_share: None,
        max_stitched_drawdown_usd: 500.0,
        ..sym_only_pol
    };
    let win_ce_eqs = [60.0, 45.0, -35.0, -30.0, -30.0];
    let win_ce_windows: Vec<WalkForwardWindowReport> = win_ce_eqs
        .iter()
        .enumerate()
        .map(|(i, &e)| {
            mk_symbol_window(
                &format!("W{}", 34 + i),
                &[(
                    "base",
                    vec![
                        ("NVDA", "entropy_lighter", e * 0.5, 10_000.0),
                        ("MU", "entropy_lighter", e * 0.5, 10_000.0),
                    ],
                )],
            )
        })
        .collect();
    let wf_win_ce = build_wf(win_ce_windows);
    let audit_win_ce = evaluate_walkforward_promotion(&wf_win_ce, Some(5), &win_only_pol).unwrap();
    assert_eq!(audit_win_ce.arms[0].verdict, PromotionVerdict::Eliminate);
    assert!(
        audit_win_ce.arms[0]
            .elimination_reasons
            .iter()
            .any(|r| r.contains("attack3_top_window_net_share_exceeded(W34:"))
    );

    // [P2-1] Out-of-bounds arm_idx returns Err instead of panicking!
    assert!(compute_arm_concentration_audit(&wf_sym_ce.windows, 99).is_err());

    // [P2-1] Forged DualKernelParityCheck claiming parity_passed=true while sub-boolean is false
    // OR symbol_equity_deltas_match=true while legacy/same_kernel symbol lists differ MUST fail!
    let mut forged_sub = wf_sym_ce.clone();
    forged_sub.windows[0].ablation.arms[0]
        .parity
        .symbol_equity_deltas_match = false;
    assert!(evaluate_walkforward_promotion(&forged_sub, Some(5), &sym_only_pol).is_err());

    let mut forged_syms = wf_sym_ce;
    forged_syms.windows[0].ablation.arms[0]
        .legacy
        .symbol_equity_deltas
        .pop();
    assert!(evaluate_walkforward_promotion(&forged_syms, Some(5), &sym_only_pol).is_err());
}
