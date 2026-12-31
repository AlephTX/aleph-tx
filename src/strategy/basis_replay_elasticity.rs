//! Pure-Rust Attack-5 stress-sensitivity elasticity, fee/latency slope, implied fee-cliff,
//! equity-retention, drawdown-amplification, and fee-monotonicity audit (`Milestone 39A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `.unwrap()`/`.expect()`, scale-safe
//! across extreme magnitudes, and fail-closed on missing stressed scenarios or unbounded drawdown
//! amplification when elasticity gates are enabled.

use super::stability::sanitize_md_cell;
use super::stress::{WalkForwardStressScenario, WalkForwardStressScenarioReport};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Optional Attack-5 stress-elasticity survival policy attached to [`super::stress::WalkForwardStressSpec`]
/// or overridden via CLI flags (`Milestone 39A`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StressElasticityPolicy {
    /// Optional minimum equity retention ratio (`worst_stressed_eq / baseline_eq`) in `(0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_stress_equity_retention: Option<f64>,
    /// Optional maximum drawdown amplification ratio (`max_stressed_dd / baseline_dd`, `>= 1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stress_drawdown_amplification: Option<f64>,
}

impl StressElasticityPolicy {
    /// Returns `true` when at least one elasticity gate threshold is configured.
    #[must_use]
    pub const fn has_active_gates(&self) -> bool {
        self.min_stress_equity_retention.is_some()
            || self.max_stress_drawdown_amplification.is_some()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(ret) = self.min_stress_equity_retention {
            ensure!(
                ret.is_finite() && ret > 0.0 && ret <= 1.0,
                "elasticity_policy.min_stress_equity_retention must be finite and in (0, 1]"
            );
        }
        if let Some(amp) = self.max_stress_drawdown_amplification {
            ensure!(
                amp.is_finite() && amp >= 1.0,
                "elasticity_policy.max_stress_drawdown_amplification must be finite and >= 1.0"
            );
        }
        Ok(())
    }

    /// Merge CLI overrides onto an optional spec policy without loosening existing spec bounds.
    pub fn resolve(self, spec_policy: Option<Self>) -> Result<Self> {
        self.validate()?;
        let mut out = spec_policy.unwrap_or_default();
        out.validate()?;
        if let Some(ret) = self.min_stress_equity_retention {
            if let Some(sf) = out.min_stress_equity_retention {
                ensure!(
                    ret + 1e-12 >= sf,
                    "--min-stress-equity-retention ({ret}) cannot loosen preregistered spec floor ({sf})"
                );
            }
            out.min_stress_equity_retention = Some(ret);
        }
        if let Some(amp) = self.max_stress_drawdown_amplification {
            if let Some(sc) = out.max_stress_drawdown_amplification {
                ensure!(
                    amp <= sc + 1e-12,
                    "--max-stress-drawdown-amplification ({amp}) cannot loosen preregistered spec cap ({sc})"
                );
            }
            out.max_stress_drawdown_amplification = Some(amp);
        }
        out.validate()?;
        Ok(out)
    }

    /// Parse shared stress-elasticity CLI override flags (`--min-stress-equity-retention`,
    /// `--max-stress-drawdown-amplification`).
    pub(super) fn try_parse_cli_arg(
        &mut self,
        args: &[String],
        idx: &mut usize,
        usage: &str,
    ) -> Result<bool> {
        for (flag, slot) in [
            (
                "--min-stress-equity-retention",
                &mut self.min_stress_equity_retention,
            ),
            (
                "--max-stress-drawdown-amplification",
                &mut self.max_stress_drawdown_amplification,
            ),
        ] {
            let arg = args[*idx].as_str();
            let eq = format!("{flag}=");
            if let Some(raw) = arg.strip_prefix(&eq) {
                ensure!(slot.is_none(), "duplicate {flag} flag");
                *slot = Some(
                    raw.parse::<f64>()
                        .with_context(|| format!("invalid {flag} '{raw}'"))?,
                );
                *idx += 1;
                return Ok(true);
            }
            if arg == flag {
                ensure!(slot.is_none(), "duplicate {flag} flag");
                let raw = args
                    .get(*idx + 1)
                    .with_context(|| format!("{flag} requires a float; {usage}"))?;
                *slot = Some(
                    raw.parse::<f64>()
                        .with_context(|| format!("invalid {flag} '{raw}'"))?,
                );
                *idx += 2;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Quantitative Attack-5 stress-elasticity, retention, drawdown-amplification, and fee-monotonicity
/// audit computed over a [`super::stress::WalkForwardStressReport`] (`Milestone 39A`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StressSensitivityAudit {
    pub policy: StressElasticityPolicy,
    pub scenario_count: usize,
    pub baseline_is_zero_stress: bool,
    pub stressed_scenario_count: usize,
    pub fee_only_scenario_count: usize,
    pub latency_only_scenario_count: usize,
    pub combined_scenario_count: usize,
    pub zero_shock_extra_scenario_count: usize,
    pub baseline_cum_equity_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_stressed_cum_equity_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_equity_retention_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_fee_slope_usd_per_bp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implied_fee_cliff_bps: Option<f64>,
    pub max_survived_extra_fee_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_latency_slope_usd_per_100ms: Option<f64>,
    pub max_survived_delay_ms: u64,
    pub baseline_dd_zero_stressed_dd_positive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drawdown_amplification_ratio: Option<f64>,
    pub worst_stressed_orphan_delta: i64,
    pub non_monotone_fee_cliff_count: usize,
    pub elasticity_gate_failures: Vec<String>,
}

fn total_scenario_delay_ms(s: &WalkForwardStressScenario) -> u64 {
    s.add_primary_order_delay_ms
        .saturating_add(s.add_hedge_order_delay_ms)
        .saturating_add(s.add_primary_feed_delay_ms)
        .saturating_add(s.add_hedge_feed_delay_ms)
}

fn checked_i64_diff(a: u64, b: u64) -> Result<i64> {
    let diff = i128::from(a) - i128::from(b);
    i64::try_from(diff).map_err(|_| anyhow::anyhow!("orphan delta overflows i64: {a} - {b}"))
}

fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn opt_f64_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => f64_close(x, y),
        _ => false,
    }
}

/// Compute [`StressSensitivityAudit`] deterministically from scenario outcomes and an optional
/// [`StressElasticityPolicy`].
pub fn compute_stress_sensitivity_audit(
    scenarios: &[WalkForwardStressScenarioReport],
    policy: StressElasticityPolicy,
) -> Result<StressSensitivityAudit> {
    policy.validate()?;
    ensure!(
        !scenarios.is_empty(),
        "stress sensitivity audit requires >= 1 scenario"
    );

    let base = &scenarios[0];
    let baseline_eq = base.target_cum_equity_usd;
    let baseline_dd = base.target_stitched_drawdown_usd;
    let baseline_orphans = base.target_total_orphans;
    ensure!(
        baseline_eq.is_finite() && baseline_dd.is_finite() && baseline_dd >= 0.0,
        "stress sensitivity audit requires finite baseline equity and non-negative drawdown"
    );

    let mut max_survived_extra_fee_bps = 0.0_f64;
    let mut max_survived_delay_ms = 0_u64;
    for sc in scenarios {
        ensure!(
            sc.scenario.extra_fee_bps_per_leg.is_finite()
                && sc.scenario.extra_fee_bps_per_leg >= 0.0
                && sc.target_cum_equity_usd.is_finite()
                && sc.target_stitched_drawdown_usd.is_finite()
                && sc.target_stitched_drawdown_usd >= 0.0,
            "stress sensitivity audit scenario '{}' has invalid fee, equity, or drawdown",
            sc.scenario.label
        );
        if sc.scenario_survived {
            max_survived_extra_fee_bps =
                max_survived_extra_fee_bps.max(sc.scenario.extra_fee_bps_per_leg);
            max_survived_delay_ms =
                max_survived_delay_ms.max(total_scenario_delay_ms(&sc.scenario));
        }
    }

    let baseline_is_zero_stress = base.scenario.is_zero_stress();
    if !baseline_is_zero_stress {
        let mut failures = Vec::new();
        if policy.has_active_gates() {
            failures.push("baseline_scenario_not_zero_stress".to_owned());
        }
        return Ok(StressSensitivityAudit {
            policy,
            scenario_count: scenarios.len(),
            baseline_is_zero_stress: false,
            stressed_scenario_count: 0,
            fee_only_scenario_count: 0,
            latency_only_scenario_count: 0,
            combined_scenario_count: 0,
            zero_shock_extra_scenario_count: 0,
            baseline_cum_equity_usd: baseline_eq,
            worst_stressed_cum_equity_usd: None,
            min_equity_retention_ratio: None,
            worst_fee_slope_usd_per_bp: None,
            implied_fee_cliff_bps: None,
            max_survived_extra_fee_bps,
            worst_latency_slope_usd_per_100ms: None,
            max_survived_delay_ms,
            baseline_dd_zero_stressed_dd_positive: false,
            max_drawdown_amplification_ratio: None,
            worst_stressed_orphan_delta: 0,
            non_monotone_fee_cliff_count: 0,
            elasticity_gate_failures: failures,
        });
    }

    let mut fee_only_cnt = 0_usize;
    let mut lat_only_cnt = 0_usize;
    let mut combined_cnt = 0_usize;
    let mut zero_extra_cnt = 0_usize;
    let mut worst_stressed_eq: Option<f64> = None;
    let mut worst_fee_slope: Option<f64> = None;
    let mut worst_lat_slope: Option<f64> = None;
    let mut max_stressed_dd = 0.0_f64;
    let mut worst_orphan_delta: Option<i64> = None;
    let mut fee_curve: Vec<(f64, f64)> = vec![(0.0, baseline_eq)];

    for sc in &scenarios[1..] {
        let fee = sc.scenario.extra_fee_bps_per_leg;
        let delay = total_scenario_delay_ms(&sc.scenario);
        let has_fee = fee > 0.0;
        let has_delay = delay > 0;
        if !has_fee && !has_delay {
            zero_extra_cnt += 1;
            continue;
        }
        let eq = sc.target_cum_equity_usd;
        let dd = sc.target_stitched_drawdown_usd;
        worst_stressed_eq = Some(worst_stressed_eq.map_or(eq, |cur| cur.min(eq)));
        max_stressed_dd = max_stressed_dd.max(dd);
        let d_orph = checked_i64_diff(sc.target_total_orphans, baseline_orphans)?;
        worst_orphan_delta = Some(worst_orphan_delta.map_or(d_orph, |cur| cur.max(d_orph)));

        if has_fee && !has_delay {
            fee_only_cnt += 1;
            fee_curve.push((fee, eq));
            let slope = (eq - baseline_eq) / fee;
            if slope.is_finite() {
                worst_fee_slope = Some(worst_fee_slope.map_or(slope, |cur| cur.min(slope)));
            }
        } else if !has_fee && has_delay {
            lat_only_cnt += 1;
            let slope = (eq - baseline_eq) / ((delay as f64) / 100.0);
            if slope.is_finite() {
                worst_lat_slope = Some(worst_lat_slope.map_or(slope, |cur| cur.min(slope)));
            }
        } else {
            combined_cnt += 1;
        }
    }

    let stressed_cnt = fee_only_cnt + lat_only_cnt + combined_cnt;
    let min_equity_retention_ratio = match (baseline_eq > 0.0, worst_stressed_eq) {
        (true, Some(w)) => {
            let r = w / baseline_eq;
            if r.is_finite() { Some(r) } else { None }
        }
        _ => None,
    };
    let implied_fee_cliff_bps = match (baseline_eq > 0.0, worst_fee_slope) {
        (true, Some(s)) if s < 0.0 => {
            let c = -baseline_eq / s;
            if c.is_finite() && c > 0.0 {
                Some(c)
            } else {
                None
            }
        }
        _ => None,
    };

    let (baseline_dd_zero_stressed_dd_positive, max_drawdown_amplification_ratio) =
        if stressed_cnt == 0 {
            (false, None)
        } else if baseline_dd > 0.0 {
            let r = max_stressed_dd / baseline_dd;
            (false, if r.is_finite() { Some(r) } else { None })
        } else if max_stressed_dd > 0.0 {
            (true, None)
        } else {
            (false, Some(1.0))
        };

    let mut non_monotone_fee_cliff_count = 0_usize;
    for i in 0..fee_curve.len() {
        for j in 0..fee_curve.len() {
            let (f1, e1) = fee_curve[i];
            let (f2, e2) = fee_curve[j];
            if f1 + 1e-12 < f2 {
                let tol = 1e-9_f64.max(1e-9 * e1.abs().max(e2.abs()));
                if e2 > e1 + tol {
                    non_monotone_fee_cliff_count += 1;
                }
            }
        }
    }

    let mut failures = Vec::new();
    if policy.has_active_gates() && stressed_cnt == 0 {
        failures.push("no_stressed_scenarios_for_elasticity_gate".to_owned());
    } else {
        if let Some(min_ret) = policy.min_stress_equity_retention {
            match min_equity_retention_ratio {
                None => failures.push("stress_equity_retention_unavailable".to_owned()),
                Some(r) if !r.is_finite() || r < min_ret => {
                    failures.push(format!(
                        "stress_equity_retention_below_floor({:.3}<{:.3})",
                        r, min_ret
                    ));
                }
                Some(_) => {}
            }
        }
        if let Some(max_amp) = policy.max_stress_drawdown_amplification {
            if baseline_dd_zero_stressed_dd_positive {
                failures.push("stress_drawdown_amplification_unbounded".to_owned());
            } else {
                match max_drawdown_amplification_ratio {
                    None => failures.push("stress_drawdown_amplification_unavailable".to_owned()),
                    Some(r) if !r.is_finite() || r > max_amp => {
                        failures.push(format!(
                            "stress_drawdown_amplification_above_cap({:.3}>{:.3})",
                            r, max_amp
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
    }

    Ok(StressSensitivityAudit {
        policy,
        scenario_count: scenarios.len(),
        baseline_is_zero_stress: true,
        stressed_scenario_count: stressed_cnt,
        fee_only_scenario_count: fee_only_cnt,
        latency_only_scenario_count: lat_only_cnt,
        combined_scenario_count: combined_cnt,
        zero_shock_extra_scenario_count: zero_extra_cnt,
        baseline_cum_equity_usd: baseline_eq,
        worst_stressed_cum_equity_usd: worst_stressed_eq,
        min_equity_retention_ratio,
        worst_fee_slope_usd_per_bp: worst_fee_slope,
        implied_fee_cliff_bps,
        max_survived_extra_fee_bps,
        worst_latency_slope_usd_per_100ms: worst_lat_slope,
        max_survived_delay_ms,
        baseline_dd_zero_stressed_dd_positive,
        max_drawdown_amplification_ratio,
        worst_stressed_orphan_delta: worst_orphan_delta.unwrap_or(0),
        non_monotone_fee_cliff_count,
        elasticity_gate_failures: failures,
    })
}

/// Deep semantic equality check used by [`super::dossier::verify_dossier_digest`].
pub(super) fn stress_sensitivity_audits_match(
    a: &StressSensitivityAudit,
    b: &StressSensitivityAudit,
) -> bool {
    opt_f64_close(
        a.policy.min_stress_equity_retention,
        b.policy.min_stress_equity_retention,
    ) && opt_f64_close(
        a.policy.max_stress_drawdown_amplification,
        b.policy.max_stress_drawdown_amplification,
    ) && a.scenario_count == b.scenario_count
        && a.baseline_is_zero_stress == b.baseline_is_zero_stress
        && a.stressed_scenario_count == b.stressed_scenario_count
        && a.fee_only_scenario_count == b.fee_only_scenario_count
        && a.latency_only_scenario_count == b.latency_only_scenario_count
        && a.combined_scenario_count == b.combined_scenario_count
        && a.zero_shock_extra_scenario_count == b.zero_shock_extra_scenario_count
        && f64_close(a.baseline_cum_equity_usd, b.baseline_cum_equity_usd)
        && opt_f64_close(
            a.worst_stressed_cum_equity_usd,
            b.worst_stressed_cum_equity_usd,
        )
        && opt_f64_close(a.min_equity_retention_ratio, b.min_equity_retention_ratio)
        && opt_f64_close(a.worst_fee_slope_usd_per_bp, b.worst_fee_slope_usd_per_bp)
        && opt_f64_close(a.implied_fee_cliff_bps, b.implied_fee_cliff_bps)
        && f64_close(a.max_survived_extra_fee_bps, b.max_survived_extra_fee_bps)
        && opt_f64_close(
            a.worst_latency_slope_usd_per_100ms,
            b.worst_latency_slope_usd_per_100ms,
        )
        && a.max_survived_delay_ms == b.max_survived_delay_ms
        && a.baseline_dd_zero_stressed_dd_positive == b.baseline_dd_zero_stressed_dd_positive
        && opt_f64_close(
            a.max_drawdown_amplification_ratio,
            b.max_drawdown_amplification_ratio,
        )
        && a.worst_stressed_orphan_delta == b.worst_stressed_orphan_delta
        && a.non_monotone_fee_cliff_count == b.non_monotone_fee_cliff_count
        && a.elasticity_gate_failures == b.elasticity_gate_failures
}

/// Ensure a dossier's applied [`StressElasticityPolicy`] is at least as strict as the
/// preregistered stress spec's [`StressElasticityPolicy`].
pub(super) fn verify_elasticity_policy_matches_or_tightens(
    dossier_pol: &StressElasticityPolicy,
    spec_pol: &StressElasticityPolicy,
) -> Result<()> {
    dossier_pol.validate()?;
    spec_pol.validate()?;
    let ret_ok = match spec_pol.min_stress_equity_retention {
        None => true,
        Some(sf) => dossier_pol
            .min_stress_equity_retention
            .is_some_and(|df| df + 1e-12 >= sf),
    };
    let amp_ok = match spec_pol.max_stress_drawdown_amplification {
        None => true,
        Some(sc) => dossier_pol
            .max_stress_drawdown_amplification
            .is_some_and(|dc| dc <= sc + 1e-12),
    };
    ensure!(
        ret_ok && amp_ok,
        "dossier elasticity_policy is weaker than preregistered stress spec"
    );
    Ok(())
}

/// Render a compact sanitized Markdown section summarizing Attack-5 stress elasticity & retention.
pub(super) fn summary_markdown(audit: &StressSensitivityAudit) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n### Attack-5 Stress Elasticity & Retention Diagnostics\n"
    );
    let _ = writeln!(out, "| Metric | Value |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(
        out,
        "| Stressed Scenarios (Fee / Latency / Combined) | {} ({} / {} / {}) |",
        audit.stressed_scenario_count,
        audit.fee_only_scenario_count,
        audit.latency_only_scenario_count,
        audit.combined_scenario_count,
    );
    let ret_s = audit
        .min_equity_retention_ratio
        .map_or_else(|| "-".to_owned(), |v| format!("{:.1}%", v * 100.0));
    let fee_s = audit
        .worst_fee_slope_usd_per_bp
        .map_or_else(|| "-".to_owned(), |v| format!("{v:+.4} USD/bp"));
    let cliff_s = audit
        .implied_fee_cliff_bps
        .map_or_else(|| "-".to_owned(), |v| format!("{v:.3} bp"));
    let lat_s = audit
        .worst_latency_slope_usd_per_100ms
        .map_or_else(|| "-".to_owned(), |v| format!("{v:+.4} USD/100ms"));
    let dd_amp_s = if audit.baseline_dd_zero_stressed_dd_positive {
        "unbounded (0->pos)".to_owned()
    } else {
        audit
            .max_drawdown_amplification_ratio
            .map_or_else(|| "-".to_owned(), |v| format!("{v:.2}x"))
    };
    let _ = writeln!(out, "| Min Equity Retention Under Stress | {ret_s} |");
    let _ = writeln!(
        out,
        "| Worst Fee Slope / Implied Cliff / Max Survived Fee | {fee_s} / {cliff_s} / +{:.2} bp |",
        audit.max_survived_extra_fee_bps
    );
    let _ = writeln!(
        out,
        "| Worst Latency Slope / Max Survived Delay | {lat_s} / +{} ms |",
        audit.max_survived_delay_ms
    );
    let _ = writeln!(
        out,
        "| Max Drawdown Amplification / Worst Orphan Delta | {dd_amp_s} / {:+} |",
        audit.worst_stressed_orphan_delta
    );
    let _ = writeln!(
        out,
        "| Non-Monotone Fee-Cliff Pairs | {} |",
        audit.non_monotone_fee_cliff_count
    );
    if !audit.elasticity_gate_failures.is_empty() {
        let _ = writeln!(
            out,
            "| Elasticity Gate Failures | {} |",
            sanitize_md_cell(&audit.elasticity_gate_failures.join(", "))
        );
    }
    out
}
