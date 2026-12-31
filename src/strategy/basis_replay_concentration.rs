//! Pure-Rust zero-dependency Attack-2 (Single-Symbol / LOSO) and Attack-3 (Single-Window / LOWO)
//! concentration & leave-one-out fragility audits for walk-forward portfolio studies
//! (`Milestone 33A`).
//!
//! Strictly offline, zero external dependencies, zero I/O, zero `HashMap`s (deterministic JSON),
//! zero `.unwrap()`/`.expect()`, and fail-closed on partial symbol attribution, sum-conservation
//! drift between per-symbol and portfolio totals, or non-finite inputs.

use super::promotion::{ArmPromotionAudit, WalkForwardPromotionPolicy};
use super::walkforward::WalkForwardWindowReport;
use crate::strategy::portfolio_risk_apply::canonical_risk_base_symbol;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Leave-One-Window-Out (Attack-3) and Leave-One-Symbol-Out (Attack-2) concentration diagnostics
/// for one walk-forward ablation arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmConcentrationAudit {
    pub window_count: usize,
    pub best_window_label: String,
    pub best_window_equity_usd: f64,
    pub ex_best_window_equity_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ex_best_window_breakeven_extra_bps: Option<f64>,
    /// Share of positive-equity windows contributed by `best_window_label` in `(0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_window_positive_share: Option<f64>,
    /// Herfindahl-Hirschman Index over positive-equity window shares in `(0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_positive_hhi: Option<f64>,
    pub symbol_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_symbol_equity_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ex_best_symbol_equity_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ex_best_symbol_breakeven_extra_bps: Option<f64>,
    /// Share of positive-equity canonical symbols contributed by `best_symbol` in `(0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_symbol_positive_share: Option<f64>,
    /// Herfindahl-Hirschman Index over positive-equity canonical symbol shares in `(0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_positive_hhi: Option<f64>,
}

fn positive_share_and_hhi(values: &[f64], best_val: f64) -> (Option<f64>, Option<f64>) {
    let pos_sum: f64 = values.iter().copied().filter(|&v| v > 0.0).sum();
    if !pos_sum.is_finite() || pos_sum <= 0.0 || !best_val.is_finite() || best_val <= 0.0 {
        return (None, None);
    }
    let top_share = (best_val / pos_sum).clamp(0.0, 1.0);
    let hhi: f64 = values
        .iter()
        .copied()
        .filter(|&v| v > 0.0)
        .map(|v| {
            let s = v / pos_sum;
            s * s
        })
        .sum();
    (
        top_share.is_finite().then_some(top_share),
        hhi.is_finite().then(|| hhi.clamp(0.0, 1.0)),
    )
}

fn breakeven_bps(eq: f64, notional: f64) -> Option<f64> {
    (eq.is_finite() && notional.is_finite() && notional > 0.0)
        .then(|| (eq / notional) * 10_000.0)
        .filter(|v| v.is_finite())
}

/// Compute exact LOWO (window) and LOSO (canonical symbol) concentration metrics for `arm_idx`
/// across all walk-forward windows, enforcing per-window symbol-sum conservation whenever symbol
/// attribution is present.
pub fn compute_arm_concentration_audit(
    windows: &[WalkForwardWindowReport],
    arm_idx: usize,
) -> Result<ArmConcentrationAudit> {
    ensure!(
        !windows.is_empty(),
        "concentration audit requires at least one walk-forward window"
    );
    for w in windows {
        ensure!(
            arm_idx < w.ablation.arms.len(),
            "concentration audit arm_idx ({arm_idx}) out of bounds for window '{}' (arms.len()={})",
            w.window_label,
            w.ablation.arms.len()
        );
    }
    let k = windows.len();
    let mut win_eqs = Vec::with_capacity(k);
    let mut win_notionals = Vec::with_capacity(k);
    let mut best_w_idx = 0_usize;

    let any_syms = windows.iter().any(|w| {
        !w.ablation.arms[arm_idx]
            .same_kernel
            .symbol_equity_deltas
            .is_empty()
    });
    let all_syms = windows.iter().all(|w| {
        !w.ablation.arms[arm_idx]
            .same_kernel
            .symbol_equity_deltas
            .is_empty()
    });
    ensure!(
        !any_syms || all_syms,
        "partial per-symbol equity breakdown across walk-forward windows for arm '{}'",
        windows[0].ablation.arms[arm_idx].name
    );

    let mut sym_totals: BTreeMap<String, (f64, f64)> = BTreeMap::new();

    for (w_idx, w) in windows.iter().enumerate() {
        let arm = &w.ablation.arms[arm_idx];
        let sk = &arm.same_kernel;
        let eq = sk.portfolio_terminal_net_equity_delta_usd;
        let notional = sk.portfolio_traded_notional_usd;
        ensure!(
            eq.is_finite() && notional.is_finite() && notional >= 0.0,
            "non-finite or negative window metric on '{}' arm '{}'",
            w.window_label,
            arm.name
        );
        win_eqs.push(eq);
        win_notionals.push(notional);
        if w_idx > 0 {
            let cur_best_eq = win_eqs[best_w_idx];
            let cur_best_notional = win_notionals[best_w_idx];
            let better = eq > cur_best_eq + 1e-12
                || ((eq - cur_best_eq).abs() <= 1e-12
                    && (notional > cur_best_notional + 1e-9
                        || ((notional - cur_best_notional).abs() <= 1e-9
                            && w.window_label < windows[best_w_idx].window_label)));
            if better {
                best_w_idx = w_idx;
            }
        }

        if all_syms {
            let mut sum_eq = 0.0_f64;
            let mut sum_abs_eq = 0.0_f64;
            let mut sum_notional = 0.0_f64;
            for sym in &sk.symbol_equity_deltas {
                ensure!(
                    sym.terminal_net_equity_delta_usd.is_finite()
                        && sym.traded_notional_usd.is_finite()
                        && sym.traded_notional_usd >= 0.0,
                    "non-finite symbol equity/notional for '{}' on window '{}' arm '{}'",
                    sym.symbol,
                    w.window_label,
                    arm.name
                );
                sum_eq += sym.terminal_net_equity_delta_usd;
                sum_abs_eq += sym.terminal_net_equity_delta_usd.abs();
                sum_notional += sym.traded_notional_usd;
                let canon = canonical_risk_base_symbol(&sym.symbol);
                let key = if canon.is_empty() {
                    sym.symbol.trim().to_ascii_uppercase()
                } else {
                    canon
                };
                ensure!(
                    !key.is_empty(),
                    "empty symbol name in symbol_equity_deltas on window '{}'",
                    w.window_label
                );
                let entry = sym_totals.entry(key).or_insert((0.0, 0.0));
                entry.0 += sym.terminal_net_equity_delta_usd;
                entry.1 += sym.traded_notional_usd;
            }
            let eq_tol = 1e-4_f64.max(1e-6 * sum_abs_eq.max(eq.abs()));
            let not_tol = 1e-3_f64.max(1e-6 * sum_notional.max(notional));
            ensure!(
                (sum_eq - eq).abs() <= eq_tol && (sum_notional - notional).abs() <= not_tol,
                "symbol_equity_deltas sum mismatch on window '{}' arm '{}' (sym_eq={sum_eq:.6} vs port_eq={eq:.6}, sym_not={sum_notional:.4} vs port_not={notional:.4})",
                w.window_label,
                arm.name
            );
        }
    }

    let best_window_label = windows[best_w_idx].window_label.clone();
    let best_window_equity_usd = win_eqs[best_w_idx];
    let ex_best_window_equity_usd: f64 = win_eqs
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != best_w_idx)
        .map(|(_, &v)| v)
        .sum();
    let ex_best_window_notional: f64 = win_notionals
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != best_w_idx)
        .map(|(_, &v)| v)
        .sum();
    ensure!(
        ex_best_window_equity_usd.is_finite() && ex_best_window_notional.is_finite(),
        "non-finite ex-best-window totals"
    );
    let ex_best_window_breakeven_extra_bps =
        breakeven_bps(ex_best_window_equity_usd, ex_best_window_notional);
    let (top_window_positive_share, window_positive_hhi) =
        positive_share_and_hhi(&win_eqs, best_window_equity_usd);

    let symbol_count = sym_totals.len();
    let (
        best_symbol,
        best_symbol_equity_usd,
        ex_best_symbol_equity_usd,
        ex_best_symbol_breakeven_extra_bps,
        top_symbol_positive_share,
        symbol_positive_hhi,
    ) = if symbol_count > 0 {
        let mut ordered: Vec<(&str, f64, f64)> = sym_totals
            .iter()
            .map(|(k, &(e, n))| (k.as_str(), e, n))
            .collect();
        let mut best_s_idx = 0_usize;
        for s_idx in 1..ordered.len() {
            let (nm, eq, not) = ordered[s_idx];
            let (bnm, beq, bnot) = ordered[best_s_idx];
            let better = eq > beq + 1e-12
                || ((eq - beq).abs() <= 1e-12
                    && (not > bnot + 1e-9 || ((not - bnot).abs() <= 1e-9 && nm < bnm)));
            if better {
                best_s_idx = s_idx;
            }
        }
        let (b_sym, b_eq, _) = ordered[best_s_idx];
        let ex_eq: f64 = ordered
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != best_s_idx)
            .map(|(_, &(_, e, _))| e)
            .sum();
        let ex_not: f64 = ordered
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != best_s_idx)
            .map(|(_, &(_, _, n))| n)
            .sum();
        ensure!(
            b_eq.is_finite() && ex_eq.is_finite() && ex_not.is_finite(),
            "non-finite per-symbol concentration totals"
        );
        let sym_eqs: Vec<f64> = ordered.drain(..).map(|(_, e, _)| e).collect();
        let (top_sh, hhi) = positive_share_and_hhi(&sym_eqs, b_eq);
        (
            Some(b_sym.to_owned()),
            Some(b_eq),
            Some(ex_eq),
            breakeven_bps(ex_eq, ex_not),
            top_sh,
            hhi,
        )
    } else {
        (None, None, None, None, None, None)
    };

    Ok(ArmConcentrationAudit {
        window_count: k,
        best_window_label,
        best_window_equity_usd,
        ex_best_window_equity_usd,
        ex_best_window_breakeven_extra_bps,
        top_window_positive_share,
        window_positive_hhi,
        symbol_count,
        best_symbol,
        best_symbol_equity_usd,
        ex_best_symbol_equity_usd,
        ex_best_symbol_breakeven_extra_bps,
        top_symbol_positive_share,
        symbol_positive_hhi,
    })
}

/// Validate the optional Attack-2/3 concentration fields on [`WalkForwardPromotionPolicy`].
pub(super) fn validate_concentration_policy(policy: &WalkForwardPromotionPolicy) -> Result<()> {
    if let Some(w) = policy.max_top_window_share {
        ensure!(
            w.is_finite() && w > 0.0 && w < 1.0,
            "promotion_policy.max_top_window_share must be finite and in (0, 1)"
        );
    }
    if let Some(floor) = policy.min_ex_best_window_equity_usd {
        ensure!(
            floor.is_finite(),
            "promotion_policy.min_ex_best_window_equity_usd must be finite"
        );
    }
    if let Some(s) = policy.max_top_symbol_share {
        ensure!(
            s.is_finite() && s > 0.0 && s < 1.0,
            "promotion_policy.max_top_symbol_share must be finite and in (0, 1)"
        );
    }
    if let Some(floor) = policy.min_ex_best_symbol_equity_usd {
        ensure!(
            floor.is_finite(),
            "promotion_policy.min_ex_best_symbol_equity_usd must be finite"
        );
    }
    Ok(())
}

/// Evaluate opt-in Attack-2 (LOSO) and Attack-3 (LOWO) concentration gates, returning
/// `(elimination_reasons, hold_reasons)`.
pub(super) fn evaluate_concentration_gates(
    audit: &ArmConcentrationAudit,
    policy: &WalkForwardPromotionPolicy,
) -> (Vec<String>, Vec<String>) {
    let mut elim = Vec::new();
    let mut hold = Vec::new();

    if policy.max_top_window_share.is_some() || policy.min_ex_best_window_equity_usd.is_some() {
        if audit.window_count < 2 {
            hold.push("attack3_lowo_requires_at_least_2_windows".to_owned());
        } else {
            if let Some(floor) = policy.min_ex_best_window_equity_usd
                && (!audit.ex_best_window_equity_usd.is_finite()
                    || audit.ex_best_window_equity_usd <= floor)
            {
                elim.push(format!(
                    "attack3_ex_best_window_equity_below_floor({:+.4}<={:+.4})",
                    audit.ex_best_window_equity_usd, floor
                ));
            }
            if let Some(cap) = policy.max_top_window_share {
                let net_win_eq = audit.best_window_equity_usd + audit.ex_best_window_equity_usd;
                if audit
                    .top_window_positive_share
                    .is_none_or(|s| !s.is_finite() || s > cap)
                {
                    elim.push(format!(
                        "attack3_top_window_share_exceeded({}:{:.3}>{:.3})",
                        audit.best_window_label,
                        audit.top_window_positive_share.unwrap_or(1.0),
                        cap
                    ));
                } else if !net_win_eq.is_finite()
                    || net_win_eq <= 0.0
                    || !audit.best_window_equity_usd.is_finite()
                    || audit.best_window_equity_usd > cap * net_win_eq + 1e-12
                {
                    elim.push(format!(
                        "attack3_top_window_net_share_exceeded({}:best={:+.4},net={:+.4},cap={:.3})",
                        audit.best_window_label,
                        audit.best_window_equity_usd,
                        net_win_eq,
                        cap
                    ));
                }
            }
        }
    }

    if policy.max_top_symbol_share.is_some() || policy.min_ex_best_symbol_equity_usd.is_some() {
        if audit.symbol_count < 2 {
            hold.push("attack2_loso_requires_at_least_2_symbols".to_owned());
        } else {
            if let Some(floor) = policy.min_ex_best_symbol_equity_usd
                && audit
                    .ex_best_symbol_equity_usd
                    .is_none_or(|v| !v.is_finite() || v <= floor)
            {
                elim.push(format!(
                    "attack2_ex_best_symbol_equity_below_floor({:+.4}<={:+.4})",
                    audit.ex_best_symbol_equity_usd.unwrap_or(f64::NAN),
                    floor
                ));
            }
            if let Some(cap) = policy.max_top_symbol_share {
                let net_sym_eq = audit
                    .best_symbol_equity_usd
                    .zip(audit.ex_best_symbol_equity_usd)
                    .map(|(b, e)| b + e);
                if audit
                    .top_symbol_positive_share
                    .is_none_or(|s| !s.is_finite() || s > cap)
                {
                    elim.push(format!(
                        "attack2_top_symbol_share_exceeded({}:{:.3}>{:.3})",
                        audit.best_symbol.as_deref().unwrap_or("?"),
                        audit.top_symbol_positive_share.unwrap_or(1.0),
                        cap
                    ));
                } else if net_sym_eq.is_none_or(|n| !n.is_finite() || n <= 0.0)
                    || audit.best_symbol_equity_usd.is_none_or(|b| {
                        !b.is_finite() || b > cap * net_sym_eq.unwrap_or(0.0) + 1e-12
                    })
                {
                    elim.push(format!(
                        "attack2_top_symbol_net_share_exceeded({}:best={:+.4},net={:+.4},cap={:.3})",
                        audit.best_symbol.as_deref().unwrap_or("?"),
                        audit.best_symbol_equity_usd.unwrap_or(f64::NAN),
                        net_sym_eq.unwrap_or(f64::NAN),
                        cap
                    ));
                }
            }
        }
    }

    (elim, hold)
}

fn close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

fn opt_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => close(x, y),
        _ => false,
    }
}

/// Deep verification comparator used by `verify_dossier_digest` so forged concentration metrics
/// inside a re-signed dossier fail closed.
pub(super) fn concentration_audits_match(
    stored: Option<&ArmConcentrationAudit>,
    recomputed: Option<&ArmConcentrationAudit>,
) -> bool {
    match (stored, recomputed) {
        (None, None) => true,
        (Some(s), Some(r)) => {
            s.window_count == r.window_count
                && s.best_window_label == r.best_window_label
                && close(s.best_window_equity_usd, r.best_window_equity_usd)
                && close(s.ex_best_window_equity_usd, r.ex_best_window_equity_usd)
                && opt_close(
                    s.ex_best_window_breakeven_extra_bps,
                    r.ex_best_window_breakeven_extra_bps,
                )
                && opt_close(s.top_window_positive_share, r.top_window_positive_share)
                && opt_close(s.window_positive_hhi, r.window_positive_hhi)
                && s.symbol_count == r.symbol_count
                && s.best_symbol == r.best_symbol
                && opt_close(s.best_symbol_equity_usd, r.best_symbol_equity_usd)
                && opt_close(s.ex_best_symbol_equity_usd, r.ex_best_symbol_equity_usd)
                && opt_close(
                    s.ex_best_symbol_breakeven_extra_bps,
                    r.ex_best_symbol_breakeven_extra_bps,
                )
                && opt_close(s.top_symbol_positive_share, r.top_symbol_positive_share)
                && opt_close(s.symbol_positive_hhi, r.symbol_positive_hhi)
        }
        _ => false,
    }
}

/// Render a compact Markdown table summarizing Attack-2 (LOSO) and Attack-3 (LOWO) concentration.
pub(super) fn summary_markdown(arms: &[ArmPromotionAudit]) -> String {
    if !arms.iter().any(|a| a.concentration.is_some()) {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n## Attack-2 / Attack-3 Concentration Audit (LOWO & LOSO)\n"
    );
    let _ = writeln!(
        out,
        "| Arm | TopWin | TopWin% | ExBestWin(\\$) | WinHHI | TopSym | TopSym% | ExBestSym(\\$) | SymHHI |"
    );
    let _ = writeln!(
        out,
        "| --- | --- | ---: | ---: | ---: | --- | ---: | ---: | ---: |"
    );
    for arm in arms {
        let Some(c) = &arm.concentration else {
            continue;
        };
        let pct =
            |opt: Option<f64>| opt.map_or_else(|| "-".into(), |v| format!("{:.1}%", v * 100.0));
        let hhi = |opt: Option<f64>| opt.map_or_else(|| "-".into(), |v| format!("{v:.3}"));
        let usd = |opt: Option<f64>| opt.map_or_else(|| "-".into(), |v| format!("{v:+.4}"));
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {:+.4} | {} | `{}` | {} | {} | {} |",
            super::stability::sanitize_md_cell(&arm.name),
            super::stability::sanitize_md_cell(&c.best_window_label),
            pct(c.top_window_positive_share),
            c.ex_best_window_equity_usd,
            hhi(c.window_positive_hhi),
            super::stability::sanitize_md_cell(c.best_symbol.as_deref().unwrap_or("-")),
            pct(c.top_symbol_positive_share),
            usd(c.ex_best_symbol_equity_usd),
            hhi(c.symbol_positive_hhi),
        );
    }
    out
}
