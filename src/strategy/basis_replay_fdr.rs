//! Pure-Rust zero-dependency multiple-hypothesis testing (Holm-Bonferroni FWER, Benjamini-Hochberg
//! FDR, and arbitrary-dependence Benjamini-Yekutieli FDR) for walk-forward portfolio ablation
//! studies (`Milestone 34A`).
//!
//! Hidden-trial & rank-gaming immunity:
//! - Total family size is `M_eff = max(effective_trials_count, arm_count)`. All `M_eff - n_obs`
//!   unobserved historical trials are treated conservatively at `p = 1.0`, which is the exact
//!   worst-case (most conservative) upper bound for step-down Holm-Bonferroni, step-up BH-FDR,
//!   and step-up BY-FDR across every observed arm.
//! - Any arm failing dual-kernel parity or rotation conservation is masked to `None` (`p = 1.0` in
//!   family ordering) so injected broken arms can never improve another arm's BH/BY rank.
//! - Per-arm one-sided null p-values take the conservative envelope
//!   `raw_one_sided_p = max(student_t_upper_tail(sr * sqrt(K), K - 1), norm_upper_tail(z_mertens))`
//!   combining exact small-sample Student-t tails with Mertens skew/kurtosis non-normality penalty.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::stats_math::{
    WindowSeriesStats, harmonic_number, mertens_sharpe_z, norm_upper_tail, student_t_upper_tail,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Multiple-hypothesis adjusted p-value and FDR q-value audit for one walk-forward ablation arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmMultipleTestingAudit {
    /// Exact one-sided Student-t upper-tail p-value `P(T_{K-1} >= SR * sqrt(K))`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub student_t_p: Option<f64>,
    /// One-sided Mertens (2002) skew/kurtosis-adjusted Sharpe null p-value `P(Z >= z_mertens)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mertens_z_p: Option<f64>,
    /// Conservative combined one-sided p-value `max(student_t_p, mertens_z_p)` (fail-closed `None`
    /// if either component is unavailable or if the arm failed parity/conservation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_one_sided_p: Option<f64>,
    /// `M_eff`-aware step-down Holm-Bonferroni family-wise error rate adjusted p-value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holm_fwer_p: Option<f64>,
    /// `M_eff`-aware step-up Benjamini-Hochberg false discovery rate q-value (PRDS assumption).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bh_fdr_q: Option<f64>,
    /// `M_eff`-aware step-up Benjamini-Yekutieli false discovery rate q-value (valid under
    /// arbitrary cross-arm dependence on shared market tapes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_fdr_q: Option<f64>,
    /// Effective family size `M_eff = max(m_cum_trials, arm_count)` used for adjustment.
    pub effective_trials_m: u64,
    /// Benjamini-Yekutieli harmonic dependence multiplier `H(M_eff) = sum_{i=1..M_eff} 1/i`.
    pub by_harmonic_factor: f64,
}

/// Validate optional multiple-hypothesis FWER/FDR policy thresholds on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_fdr_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let Some(q) = policy.max_by_fdr_q {
        ensure!(
            q.is_finite() && q > 0.0 && q < 1.0,
            "promotion_policy.max_by_fdr_q must be finite and in (0, 1)"
        );
    }
    if let Some(p) = policy.max_holm_fwer_p {
        ensure!(
            p.is_finite() && p > 0.0 && p < 1.0,
            "promotion_policy.max_holm_fwer_p must be finite and in (0, 1)"
        );
    }
    Ok(())
}

/// Compute `M_eff`-aware Holm-Bonferroni FWER, BH-FDR, and BY-FDR audits across all arms of a
/// walk-forward ablation matrix.
pub(super) fn compute_family_multiple_testing_audits(
    series_stats: &[Option<WindowSeriesStats>],
    integrity_ok: &[bool],
    window_count: usize,
    effective_trials_m: u64,
) -> Result<Vec<ArmMultipleTestingAudit>> {
    let n = series_stats.len();
    ensure!(
        n > 0 && n == integrity_ok.len(),
        "multiple-testing audit requires matching non-empty arm stats and integrity slices"
    );
    let m = effective_trials_m.max(n as u64);
    let c_m = harmonic_number(m);
    ensure!(
        c_m.is_finite() && c_m >= 1.0,
        "non-finite Benjamini-Yekutieli harmonic factor for M={m}"
    );

    let mut student_ps: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut mertens_ps: Vec<Option<f64>> = Vec::with_capacity(n);
    let mut raw_ps: Vec<Option<f64>> = Vec::with_capacity(n);

    for i in 0..n {
        if !integrity_ok[i] || window_count < 2 {
            student_ps.push(None);
            mertens_ps.push(None);
            raw_ps.push(None);
            continue;
        }
        let Some(st) = series_stats[i] else {
            student_ps.push(None);
            mertens_ps.push(None);
            raw_ps.push(None);
            continue;
        };
        let t_stat = st.observed_sharpe * (window_count as f64).sqrt();
        let p_t = student_t_upper_tail(t_stat, window_count - 1);
        let p_m = mertens_sharpe_z(&st, window_count, 0.0)
            .map(norm_upper_tail)
            .filter(|v| v.is_finite());
        let p_raw = match (p_t, p_m) {
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() => Some(a.max(b).clamp(0.0, 1.0)),
            _ => None,
        };
        student_ps.push(p_t);
        mertens_ps.push(p_m);
        raw_ps.push(p_raw);
    }

    // Order observed arms by effective p-value (missing/integrity-failed arms treated as p = 1.0
    // so they can never boost any valid arm's BH/BY rank or shrink its Holm multiplier).
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        let pa = raw_ps[a].unwrap_or(1.0);
        let pb = raw_ps[b].unwrap_or(1.0);
        pa.total_cmp(&pb).then_with(|| a.cmp(&b))
    });

    // Step-down Holm-Bonferroni FWER: p_holm_(k) = min(1, max_{j<=k} (m - j + 1) * p_(j)).
    let mut holm_ps: Vec<Option<f64>> = vec![None; n];
    let mut running_max = 0.0_f64;
    for (rank0, &arm_idx) in order.iter().enumerate() {
        let p_eff = raw_ps[arm_idx].unwrap_or(1.0);
        let mult = (m.saturating_sub(rank0 as u64)) as f64;
        let scaled = (mult * p_eff).clamp(0.0, 1.0);
        running_max = running_max.max(scaled);
        if raw_ps[arm_idx].is_some() {
            holm_ps[arm_idx] = Some(running_max);
        }
    }

    // Step-up Benjamini-Hochberg & Benjamini-Yekutieli FDR:
    // Unobserved m - n trials sit at ranks (n+1)..=m with p = 1.0, where (m / rank) * 1.0 >= 1.0,
    // so initializing running_min = 1.0 yields the exact conservative upper bound.
    let mut bh_qs: Vec<Option<f64>> = vec![None; n];
    let mut by_qs: Vec<Option<f64>> = vec![None; n];
    let mut running_bh_min = 1.0_f64;
    let mut running_by_min = 1.0_f64;
    let mf = m as f64;
    for (rank0, &arm_idx) in order.iter().enumerate().rev() {
        let rank = (rank0 + 1) as f64;
        let p_eff = raw_ps[arm_idx].unwrap_or(1.0);
        let bh_scaled = ((mf / rank) * p_eff).clamp(0.0, 1.0);
        let by_scaled = (((mf * c_m) / rank) * p_eff).clamp(0.0, 1.0);
        running_bh_min = running_bh_min.min(bh_scaled);
        running_by_min = running_by_min.min(by_scaled);
        if raw_ps[arm_idx].is_some() {
            bh_qs[arm_idx] = Some(running_bh_min);
            by_qs[arm_idx] = Some(running_by_min);
        }
    }

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(ArmMultipleTestingAudit {
            student_t_p: student_ps[i],
            mertens_z_p: mertens_ps[i],
            raw_one_sided_p: raw_ps[i],
            holm_fwer_p: holm_ps[i],
            bh_fdr_q: bh_qs[i],
            by_fdr_q: by_qs[i],
            effective_trials_m: m,
            by_harmonic_factor: c_m,
        });
    }
    Ok(out)
}

/// Evaluate optional multiple-hypothesis FWER/FDR promotion gates on one arm. Returns `HOLD`
/// reasons (consistent with DSR and CSCV/PBO statistical significance gates).
pub(super) fn evaluate_fdr_gates(
    audit: &ArmMultipleTestingAudit,
    policy: &WalkForwardPromotionPolicy,
) -> Vec<String> {
    let mut hold = Vec::new();
    if let Some(max_q) = policy.max_by_fdr_q {
        match audit.by_fdr_q {
            None => hold.push("by_fdr_q_unavailable".to_owned()),
            Some(q) if !q.is_finite() || q > max_q => {
                hold.push(format!("by_fdr_q_above_threshold({q:.4}>{max_q:.4})"));
            }
            Some(_) => {}
        }
    }
    if let Some(max_p) = policy.max_holm_fwer_p {
        match audit.holm_fwer_p {
            None => hold.push("holm_fwer_p_unavailable".to_owned()),
            Some(p) if !p.is_finite() || p > max_p => {
                hold.push(format!("holm_fwer_p_above_threshold({p:.4}>{max_p:.4})"));
            }
            Some(_) => {}
        }
    }
    hold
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

/// Deep semantic equality check used by [`super::dossier::verify_dossier_digest`].
pub(super) fn multiple_testing_audits_match(
    a: Option<&ArmMultipleTestingAudit>,
    b: Option<&ArmMultipleTestingAudit>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.effective_trials_m == y.effective_trials_m
                && f64_close(x.by_harmonic_factor, y.by_harmonic_factor)
                && opt_f64_close(x.student_t_p, y.student_t_p)
                && opt_f64_close(x.mertens_z_p, y.mertens_z_p)
                && opt_f64_close(x.raw_one_sided_p, y.raw_one_sided_p)
                && opt_f64_close(x.holm_fwer_p, y.holm_fwer_p)
                && opt_f64_close(x.bh_fdr_q, y.bh_fdr_q)
                && opt_f64_close(x.by_fdr_q, y.by_fdr_q)
        }
        _ => false,
    }
}

/// Render a compact Markdown section summarizing per-arm raw, Holm-Bonferroni FWER, BH-FDR, and
/// arbitrary-dependence BY-FDR adjusted p/q values.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    let Some(first_fdr) = arms.iter().find_map(|a| a.fdr.as_ref()) else {
        return String::new();
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n## Multiple-Hypothesis Testing Audit (M_eff={}, H(M)={:.3})\n",
        first_fdr.effective_trials_m, first_fdr.by_harmonic_factor
    );
    let _ = writeln!(
        out,
        "| Arm | Student-t p | Mertens-z p | Raw p | Holm FWER p | BH FDR q | BY FDR q |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    let fmt_p = |opt: Option<f64>| opt.map_or_else(|| "-".to_owned(), |v| format!("{v:.4}"));
    for arm in arms {
        if let Some(f) = &arm.fdr {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} |",
                super::stability::sanitize_md_cell(&arm.name),
                fmt_p(f.student_t_p),
                fmt_p(f.mertens_z_p),
                fmt_p(f.raw_one_sided_p),
                fmt_p(f.holm_fwer_p),
                fmt_p(f.bh_fdr_q),
                fmt_p(f.by_fdr_q),
            );
        }
    }
    out
}
