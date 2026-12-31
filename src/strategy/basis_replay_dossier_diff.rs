//! Cryptographic Champion-vs-Challenger offline promotion dossier comparator and paired
//! circular-block-bootstrap anti-regression gate (`Milestone 37B`).
//!
//! Verifies both serialized [`WalkForwardPromotionDossier`] inputs via [`verify_dossier_digest`],
//! checks exact input-bundle provenance identity (`inputs_bundle_sha256` + `input_digests`),
//! pairs matched baseline windows by `(label, eval_start_ms, eval_end_ms, drain_end_ms)` for
//! deterministic paired bootstrap `P(challenger > champion)`, compares matched Attack-5 stress
//! scenarios, and emits a tamper-evident [`DossierComparisonReport`] (`live_authorized: false`).

#[path = "basis_replay_dossier_diff_cli.rs"]
mod cli;
#[path = "basis_replay_dossier_diff_verify.rs"]
mod verify;

use super::dossier::{
    WalkForwardPromotionDossier, hex_lower, load_and_verify_dossier_with_options,
    stabilize_json_value_floats, verify_dossier_digest,
};
use super::promotion::PromotionVerdict;
use super::stats_math::{SplitMix64, quantile_sorted};
use super::stress::WalkForwardStressScenario;
use super::*;
pub use cli::run_portfolio_compare_dossiers_cli_args;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
pub use verify::verify_dossier_comparison_digest;
use verify::{ComparisonGateInputs, evaluate_comparison_regressions, f64_close};

/// Schema version tag embedded in every serialized [`DossierComparisonReport`].
pub const DOSSIER_COMPARISON_SCHEMA_VERSION: &str = "alephtx_dossier_comparison_v1";

const DEFAULT_COMPARE_BOOTSTRAP_SEED: u64 = 0x414C_4550_4833_3742;
const MIN_COMPARE_BOOTSTRAP_SAMPLES: usize = 100;
const MAX_COMPARE_BOOTSTRAP_SAMPLES: usize = 50_000;

fn is_false(v: &bool) -> bool {
    !*v
}

/// Returns `true` iff `chal` tests the exact same additive cost/latency shock as `champ` and
/// enforces survival thresholds at least as strict as `champ` (preventing label-matching bypasses
/// via watered-down shock or survival parameters).
fn stress_scenario_compatible(
    champ: &WalkForwardStressScenario,
    chal: &WalkForwardStressScenario,
) -> bool {
    let min_eq_tol = 1e-12_f64.max(
        1e-12
            * champ
                .min_survival_equity_usd
                .abs()
                .max(chal.min_survival_equity_usd.abs()),
    );
    f64_close(champ.extra_fee_bps_per_leg, chal.extra_fee_bps_per_leg)
        && champ.add_primary_order_delay_ms == chal.add_primary_order_delay_ms
        && champ.add_hedge_order_delay_ms == chal.add_hedge_order_delay_ms
        && champ.add_primary_feed_delay_ms == chal.add_primary_feed_delay_ms
        && champ.add_hedge_feed_delay_ms == chal.add_hedge_feed_delay_ms
        && chal.min_survival_equity_usd + min_eq_tol >= champ.min_survival_equity_usd
        && chal.max_survival_orphans <= champ.max_survival_orphans
}

/// Anti-regression and paired-bootstrap policy governing [`compare_verified_dossiers`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DossierComparisonPolicy {
    /// Require identical `inputs_bundle_sha256`, `input_digests`, paired baseline windows, and
    /// full champion stress-scenario coverage.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_identical_inputs: bool,
    /// Require challenger `joint_verdict == RETAIN` and `stress_survived_all == true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_challenger_retain: bool,
    /// Forbid any increase in baseline or matched stress-scenario single-leg orphan counts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub forbid_orphan_regression: bool,
    /// Optional lower bound on `challenger - champion` baseline cumulative terminal equity (USD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_equity_delta_usd: Option<f64>,
    /// Optional upper bound (`>= 0`) on baseline stitched drawdown increase (USD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drawdown_regression_usd: Option<f64>,
    /// Optional floor in `[0.5, 1.0)` on paired circular block bootstrap `P(challenger > champion)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_prob_beat_champion: Option<f64>,
    /// Number of deterministic paired circular block bootstrap resamples (`100..=50_000`).
    pub bootstrap_samples: usize,
    /// Circular block length in windows (`>= 1`, clamped at runtime to `1..=K`).
    pub bootstrap_block_len: usize,
    /// Deterministic `SplitMix64` seed for paired bootstrap resampling.
    pub bootstrap_seed: u64,
}

impl Default for DossierComparisonPolicy {
    fn default() -> Self {
        Self {
            require_identical_inputs: false,
            require_challenger_retain: false,
            forbid_orphan_regression: false,
            min_equity_delta_usd: None,
            max_drawdown_regression_usd: None,
            min_prob_beat_champion: None,
            bootstrap_samples: 2_000,
            bootstrap_block_len: 2,
            bootstrap_seed: DEFAULT_COMPARE_BOOTSTRAP_SEED,
        }
    }
}

impl DossierComparisonPolicy {
    /// Returns `true` when at least one explicit anti-regression gate was requested.
    #[must_use]
    pub const fn has_active_gates(&self) -> bool {
        self.require_identical_inputs
            || self.require_challenger_retain
            || self.forbid_orphan_regression
            || self.min_equity_delta_usd.is_some()
            || self.max_drawdown_regression_usd.is_some()
            || self.min_prob_beat_champion.is_some()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (MIN_COMPARE_BOOTSTRAP_SAMPLES..=MAX_COMPARE_BOOTSTRAP_SAMPLES)
                .contains(&self.bootstrap_samples),
            "comparison policy bootstrap_samples must be in {MIN_COMPARE_BOOTSTRAP_SAMPLES}..={MAX_COMPARE_BOOTSTRAP_SAMPLES}"
        );
        ensure!(
            self.bootstrap_block_len >= 1,
            "comparison policy bootstrap_block_len must be >= 1"
        );
        if let Some(min_eq) = self.min_equity_delta_usd {
            ensure!(
                min_eq.is_finite(),
                "comparison policy min_equity_delta_usd must be finite"
            );
        }
        if let Some(max_dd) = self.max_drawdown_regression_usd {
            ensure!(
                max_dd.is_finite() && max_dd >= 0.0,
                "comparison policy max_drawdown_regression_usd must be finite and >= 0"
            );
        }
        if let Some(min_p) = self.min_prob_beat_champion {
            ensure!(
                min_p.is_finite() && (0.5..1.0).contains(&min_p),
                "comparison policy min_prob_beat_champion must be finite and in [0.5, 1)"
            );
        }
        Ok(())
    }
}

/// Matched Attack-5 stress-scenario comparison between champion and challenger dossiers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioComparisonDiff {
    pub label: String,
    pub champion_survived: bool,
    pub challenger_survived: bool,
    pub survival_regressed: bool,
    pub champion_cum_equity_usd: f64,
    pub challenger_cum_equity_usd: f64,
    pub delta_cum_equity_usd: f64,
    pub champion_stitched_drawdown_usd: f64,
    pub challenger_stitched_drawdown_usd: f64,
    pub delta_stitched_drawdown_usd: f64,
    pub champion_orphans: u64,
    pub challenger_orphans: u64,
    pub delta_orphans: i64,
}

/// Tamper-evident, strictly offline Champion-vs-Challenger comparison receipt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DossierComparisonReport {
    pub schema_version: String,
    /// Permanently `false` (strictly offline review receipt).
    pub live_authorized: bool,
    /// Permanently `true`.
    pub requires_explicit_operator_review: bool,
    pub policy: DossierComparisonPolicy,
    pub all_gates_passed: bool,
    pub identical_inputs_bundle: bool,
    pub champion_cohort_label: String,
    pub challenger_cohort_label: String,
    pub champion_target_arm: String,
    pub challenger_target_arm: String,
    pub champion_dossier_sha256: String,
    pub challenger_dossier_sha256: String,
    pub champion_inputs_bundle_sha256: String,
    pub challenger_inputs_bundle_sha256: String,
    pub champion_joint_verdict: PromotionVerdict,
    pub challenger_joint_verdict: PromotionVerdict,
    pub champion_stress_survived_all: bool,
    pub challenger_stress_survived_all: bool,
    pub champion_effective_trials: u64,
    pub challenger_effective_trials: u64,
    pub champion_baseline_cum_equity_usd: f64,
    pub challenger_baseline_cum_equity_usd: f64,
    pub delta_baseline_cum_equity_usd: f64,
    pub champion_baseline_stitched_drawdown_usd: f64,
    pub challenger_baseline_stitched_drawdown_usd: f64,
    pub delta_baseline_stitched_drawdown_usd: f64,
    pub champion_baseline_orphans: u64,
    pub challenger_baseline_orphans: u64,
    pub delta_baseline_orphans: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub champion_baseline_breakeven_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_baseline_breakeven_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub champion_dsr_prob: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_dsr_prob: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub champion_ulcer_index_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_ulcer_index_usd: Option<f64>,
    pub champion_window_count: usize,
    pub challenger_window_count: usize,
    pub paired_window_count: usize,
    pub challenger_win_windows: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prob_challenger_beats_champion: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_delta_ci90_low_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_delta_ci90_high_usd: Option<f64>,
    pub unmatched_champion_scenarios: usize,
    pub scenario_diffs: Vec<ScenarioComparisonDiff>,
    pub regression_reasons: Vec<String>,
    pub comparison_sha256: String,
}

fn checked_i64_diff(challenger: u64, champion: u64) -> Result<i64> {
    let diff = (challenger as i128) - (champion as i128);
    i64::try_from(diff).context("orphan delta overflows i64")
}

pub(super) fn compute_canonical_comparison_sha256(
    report: &DossierComparisonReport,
) -> Result<String> {
    let mut canonical = report.clone();
    canonical.comparison_sha256.clear();
    let bytes = serde_json::to_vec(&canonical).context("serialize canonical dossier comparison")?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

fn stabilize_comparison_json_roundtrip(report: &mut DossierComparisonReport) -> Result<()> {
    let mut val =
        serde_json::to_value(&*report).context("serialize dossier comparison for stabilization")?;
    stabilize_json_value_floats(&mut val);
    *report = serde_json::from_value(val).context("deserialize stabilized dossier comparison")?;
    let bytes =
        serde_json::to_vec(&*report).context("re-serialize stabilized dossier comparison")?;
    let reparsed: DossierComparisonReport =
        serde_json::from_slice(&bytes).context("re-parse stabilized dossier comparison")?;
    ensure!(
        reparsed == *report,
        "dossier comparison failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

/// Compare two verified [`WalkForwardPromotionDossier`] instances under `policy`.
/// Re-runs [`verify_dossier_digest`] on both inputs before computing deltas and paired bootstrap.
pub fn compare_verified_dossiers(
    champion: &WalkForwardPromotionDossier,
    challenger: &WalkForwardPromotionDossier,
    policy: &DossierComparisonPolicy,
) -> Result<DossierComparisonReport> {
    policy.validate()?;
    verify_dossier_digest(champion).context("champion dossier verification failed")?;
    verify_dossier_digest(challenger).context("challenger dossier verification failed")?;

    let identical_inputs_bundle = champion.inputs_bundle_sha256 == challenger.inputs_bundle_sha256
        && champion.input_digests == challenger.input_digests;

    let champ_base = champion
        .stress_report
        .scenarios
        .first()
        .context("champion missing baseline scenario")?;
    let chal_base = challenger
        .stress_report
        .scenarios
        .first()
        .context("challenger missing baseline scenario")?;

    let champ_arm_idx = champ_base
        .walkforward
        .arms
        .iter()
        .position(|a| a.name == champion.evaluated_target_arm)
        .context("champion evaluated_target_arm missing from baseline walkforward")?;
    let chal_arm_idx = chal_base
        .walkforward
        .arms
        .iter()
        .position(|a| a.name == challenger.evaluated_target_arm)
        .context("challenger evaluated_target_arm missing from baseline walkforward")?;

    let champ_arm = &champ_base.walkforward.arms[champ_arm_idx];
    let chal_arm = &chal_base.walkforward.arms[chal_arm_idx];
    let champ_promo_arm = champ_base
        .walkforward
        .promotion_audit
        .as_ref()
        .and_then(|p| p.arms.get(champ_arm_idx));
    let chal_promo_arm = chal_base
        .walkforward
        .promotion_audit
        .as_ref()
        .and_then(|p| p.arms.get(chal_arm_idx));

    let delta_base_eq =
        chal_arm.cumulative_terminal_equity_usd - champ_arm.cumulative_terminal_equity_usd;
    let delta_base_dd =
        chal_arm.stitched_close_max_drawdown_usd - champ_arm.stitched_close_max_drawdown_usd;
    let delta_base_orph = checked_i64_diff(
        chal_arm.total_single_leg_orphans,
        champ_arm.total_single_leg_orphans,
    )?;
    ensure!(
        delta_base_eq.is_finite() && delta_base_dd.is_finite(),
        "non-finite baseline equity or drawdown delta"
    );

    let champ_wins = &champ_base.walkforward.windows;
    let chal_wins = &chal_base.walkforward.windows;
    let windows_aligned = champ_wins.len() == chal_wins.len()
        && !champ_wins.is_empty()
        && champ_wins.iter().zip(chal_wins.iter()).all(|(cw, nw)| {
            cw.window_label.trim() == nw.window_label.trim()
                && cw.eval_start_ms == nw.eval_start_ms
                && cw.eval_end_ms == nw.eval_end_ms
                && cw.drain_end_ms == nw.drain_end_ms
        });

    let (
        paired_window_count,
        challenger_win_windows,
        prob_challenger_beats_champion,
        paired_delta_ci90_low_usd,
        paired_delta_ci90_high_usd,
    ) = if windows_aligned {
        let k = champ_wins.len();
        let mut deltas = Vec::with_capacity(k);
        let mut win_cnt = 0_usize;
        for (cw, nw) in champ_wins.iter().zip(chal_wins.iter()) {
            let c_eq = cw.ablation.arms[champ_arm_idx]
                .same_kernel
                .portfolio_terminal_net_equity_delta_usd;
            let n_eq = nw.ablation.arms[chal_arm_idx]
                .same_kernel
                .portfolio_terminal_net_equity_delta_usd;
            let d = n_eq - c_eq;
            ensure!(d.is_finite(), "non-finite paired window equity delta");
            if d > 0.0 {
                win_cnt += 1;
            }
            deltas.push(d);
        }
        let block_len = policy.bootstrap_block_len.clamp(1, k);
        let b_draws = policy.bootstrap_samples;
        let mut rng = SplitMix64(policy.bootstrap_seed);
        let mut boot_sums = Vec::with_capacity(b_draws);
        let mut beats = 0_usize;
        for _ in 0..b_draws {
            let mut sum = 0.0_f64;
            let mut filled = 0_usize;
            while filled < k {
                let start = (rng.next_u64() % (k as u64)) as usize;
                let take = block_len.min(k - filled);
                for offset in 0..take {
                    sum += deltas[(start + offset) % k];
                }
                filled += take;
            }
            ensure!(sum.is_finite(), "non-finite paired bootstrap delta sum");
            if sum > 0.0 {
                beats += 1;
            }
            boot_sums.push(sum);
        }
        boot_sums.sort_by(f64::total_cmp);
        let lo = quantile_sorted(&boot_sums, 0.05);
        let hi = quantile_sorted(&boot_sums, 0.95);
        ensure!(
            lo.is_finite() && hi.is_finite(),
            "non-finite paired bootstrap CI90"
        );
        (
            k,
            win_cnt,
            Some((beats as f64) / (b_draws as f64)),
            Some(lo),
            Some(hi),
        )
    } else {
        (0, 0, None, None, None)
    };

    let mut chal_sc_map: BTreeMap<String, &super::stress::WalkForwardStressScenarioReport> =
        BTreeMap::new();
    for sc in &challenger.stress_report.scenarios {
        chal_sc_map.insert(sc.scenario.label.trim().to_owned(), sc);
    }
    let mut scenario_diffs = Vec::new();
    let mut unmatched_champion_scenarios = 0_usize;
    for c_sc in &champion.stress_report.scenarios {
        let lbl = c_sc.scenario.label.trim();
        if let Some(n_sc) = chal_sc_map
            .get(lbl)
            .filter(|n_sc| stress_scenario_compatible(&c_sc.scenario, &n_sc.scenario))
        {
            let d_eq = n_sc.target_cum_equity_usd - c_sc.target_cum_equity_usd;
            let d_dd = n_sc.target_stitched_drawdown_usd - c_sc.target_stitched_drawdown_usd;
            ensure!(
                d_eq.is_finite() && d_dd.is_finite(),
                "non-finite stress scenario comparison delta for '{lbl}'"
            );
            scenario_diffs.push(ScenarioComparisonDiff {
                label: lbl.to_owned(),
                champion_survived: c_sc.scenario_survived,
                challenger_survived: n_sc.scenario_survived,
                survival_regressed: c_sc.scenario_survived && !n_sc.scenario_survived,
                champion_cum_equity_usd: c_sc.target_cum_equity_usd,
                challenger_cum_equity_usd: n_sc.target_cum_equity_usd,
                delta_cum_equity_usd: d_eq,
                champion_stitched_drawdown_usd: c_sc.target_stitched_drawdown_usd,
                challenger_stitched_drawdown_usd: n_sc.target_stitched_drawdown_usd,
                delta_stitched_drawdown_usd: d_dd,
                champion_orphans: c_sc.target_total_orphans,
                challenger_orphans: n_sc.target_total_orphans,
                delta_orphans: checked_i64_diff(
                    n_sc.target_total_orphans,
                    c_sc.target_total_orphans,
                )?,
            });
        } else {
            unmatched_champion_scenarios += 1;
        }
    }

    let regression_reasons = evaluate_comparison_regressions(&ComparisonGateInputs {
        policy,
        identical_inputs_bundle,
        windows_aligned,
        unmatched_champion_scenarios,
        challenger_joint_verdict: challenger.joint_verdict,
        challenger_stress_survived_all: challenger.stress_survived_all,
        delta_base_eq,
        delta_base_dd,
        delta_base_orph,
        prob_challenger_beats_champion,
        scenario_diffs: &scenario_diffs,
    });

    let all_gates_passed = regression_reasons.is_empty();
    let mut report = DossierComparisonReport {
        schema_version: DOSSIER_COMPARISON_SCHEMA_VERSION.to_owned(),
        live_authorized: false,
        requires_explicit_operator_review: true,
        policy: *policy,
        all_gates_passed,
        identical_inputs_bundle,
        champion_cohort_label: champion.cohort_label.clone(),
        challenger_cohort_label: challenger.cohort_label.clone(),
        champion_target_arm: champion.evaluated_target_arm.clone(),
        challenger_target_arm: challenger.evaluated_target_arm.clone(),
        champion_dossier_sha256: champion.dossier_sha256.clone(),
        challenger_dossier_sha256: challenger.dossier_sha256.clone(),
        champion_inputs_bundle_sha256: champion.inputs_bundle_sha256.clone(),
        challenger_inputs_bundle_sha256: challenger.inputs_bundle_sha256.clone(),
        champion_joint_verdict: champion.joint_verdict,
        challenger_joint_verdict: challenger.joint_verdict,
        champion_stress_survived_all: champion.stress_survived_all,
        challenger_stress_survived_all: challenger.stress_survived_all,
        champion_effective_trials: champion.effective_trials_count,
        challenger_effective_trials: challenger.effective_trials_count,
        champion_baseline_cum_equity_usd: champ_arm.cumulative_terminal_equity_usd,
        challenger_baseline_cum_equity_usd: chal_arm.cumulative_terminal_equity_usd,
        delta_baseline_cum_equity_usd: delta_base_eq,
        champion_baseline_stitched_drawdown_usd: champ_arm.stitched_close_max_drawdown_usd,
        challenger_baseline_stitched_drawdown_usd: chal_arm.stitched_close_max_drawdown_usd,
        delta_baseline_stitched_drawdown_usd: delta_base_dd,
        champion_baseline_orphans: champ_arm.total_single_leg_orphans,
        challenger_baseline_orphans: chal_arm.total_single_leg_orphans,
        delta_baseline_orphans: delta_base_orph,
        champion_baseline_breakeven_bps: champ_arm.aggregate_breakeven_extra_bps,
        challenger_baseline_breakeven_bps: chal_arm.aggregate_breakeven_extra_bps,
        champion_dsr_prob: champ_promo_arm.and_then(|a| a.dsr_prob),
        challenger_dsr_prob: chal_promo_arm.and_then(|a| a.dsr_prob),
        champion_ulcer_index_usd: champ_promo_arm
            .and_then(|a| a.tail_risk.as_ref())
            .map(|t| t.ulcer_index_usd),
        challenger_ulcer_index_usd: chal_promo_arm
            .and_then(|a| a.tail_risk.as_ref())
            .map(|t| t.ulcer_index_usd),
        champion_window_count: champ_wins.len(),
        challenger_window_count: chal_wins.len(),
        paired_window_count,
        challenger_win_windows,
        prob_challenger_beats_champion,
        paired_delta_ci90_low_usd,
        paired_delta_ci90_high_usd,
        unmatched_champion_scenarios,
        scenario_diffs,
        regression_reasons,
        comparison_sha256: String::new(),
    };
    stabilize_comparison_json_roundtrip(&mut report)?;
    report.comparison_sha256 = compute_canonical_comparison_sha256(&report)?;
    verify_dossier_comparison_digest(&report)?;
    Ok(report)
}

/// File-based options for [`compare_dossier_files`].
#[derive(Debug, Clone)]
pub struct DossierCompareFileOptions<'a> {
    pub champion_dossier_json: &'a Path,
    pub challenger_dossier_json: &'a Path,
    pub expected_champion_sha256: Option<&'a str>,
    pub expected_challenger_sha256: Option<&'a str>,
    pub policy: DossierComparisonPolicy,
}

/// Load, cryptographically verify, and compare two on-disk [`WalkForwardPromotionDossier`] files.
pub fn compare_dossier_files(
    opts: &DossierCompareFileOptions<'_>,
) -> Result<DossierComparisonReport> {
    let (champion, _) = load_and_verify_dossier_with_options(
        opts.champion_dossier_json,
        opts.expected_champion_sha256,
        None,
        None,
    )
    .context("load/verify champion dossier")?;
    let (challenger, _) = load_and_verify_dossier_with_options(
        opts.challenger_dossier_json,
        opts.expected_challenger_sha256,
        None,
        None,
    )
    .context("load/verify challenger dossier")?;
    compare_verified_dossiers(&champion, &challenger, &opts.policy)
}
