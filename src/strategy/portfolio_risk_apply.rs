//! Shared zero-I/O Live (`PairPortfolioConfig`) & Dual-Kernel Replay (`PortfolioReplayManifest`)
//! application helpers for [`crate::strategy::portfolio_risk::allocate_basis_portfolio_caps`]
//! (`Milestone 27A`).
//!
//! Enforces tighten-only clamping on per-slot notional & clip ceilings, rejects case-insensitive
//! duplicate keys and multi-slot collisions on a single allocation key, and (in Replay) requires
//! an exact 1-to-1 bijection between `risk_cap_plan` symbols and manifest entries.

#[cfg(feature = "legacy-routes")]
use crate::strategy::basis_core::BasisCoreConfig;
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapPlan, BasisPortfolioCapRequest, allocate_basis_portfolio_caps,
};
use anyhow::{Result, ensure};
#[cfg(feature = "legacy-routes")]
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Slot or manifest entry matching descriptor for [`resolve_risk_cap_allocations`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct RiskCapSlotMatchKey<'a> {
    /// Primary exact key (`pair_id` in Live, `entry.symbol` in Replay).
    pub(crate) exact_key: &'a str,
    /// Market/symbol string from which the canonical base ticker is extracted as fallback.
    pub(crate) base_source: &'a str,
    /// Human-readable label for fail-closed diagnostics.
    pub(crate) label: &'a str,
}

/// Extract the canonical uppercase base ticker from a venue market or symbol string
/// (e.g. `"xyz:MU-USD"` -> `"MU"`, `"NVDA-PERP"` -> `"NVDA"`, `"mu"` -> `"MU"`).
#[must_use]
pub(crate) fn canonical_risk_base_symbol(raw: &str) -> String {
    raw.rsplit(':')
        .next()
        .unwrap_or(raw)
        .split('-')
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_uppercase()
}

/// Resolved tighten-only notional and clip ceiling for one matched slot/entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResolvedSlotRiskCap {
    pub(crate) max_notional_usd: f64,
    pub(crate) clip_usd: f64,
}

/// Solve `req` via [`allocate_basis_portfolio_caps`] and match allocations to `slots` using
/// exact-key priority with canonical base-ticker fallback.
///
/// Always fails closed on:
/// - invalid `BasisPortfolioCapRequest` (non-finite/negative vol, non-PSD corr, infeasible bounds),
/// - duplicate normalized uppercase symbols in `req.symbols`,
/// - ambiguous multi-slot collisions where two slots resolve to the same `risk_cap_plan` key.
///
/// When `require_bijection` is `true` (used by Replay), also fails closed if any slot is
/// uncovered or any `risk_cap_plan` symbol matches zero slots (typo protection).
pub(crate) fn resolve_risk_cap_allocations(
    req: &BasisPortfolioCapRequest,
    slots: &[RiskCapSlotMatchKey<'_>],
    require_bijection: bool,
) -> Result<(BasisPortfolioCapPlan, Vec<Option<ResolvedSlotRiskCap>>)> {
    let plan = allocate_basis_portfolio_caps(req)
        .map_err(|err| anyhow::anyhow!("invalid portfolio risk_cap_plan: {err}"))?;

    let mut by_sym: BTreeMap<String, ResolvedSlotRiskCap> = BTreeMap::new();
    for alloc in &plan.allocations {
        let norm_key = alloc.symbol.trim().to_ascii_uppercase();
        ensure!(
            !norm_key.is_empty(),
            "invalid portfolio risk_cap_plan: empty normalized symbol"
        );
        ensure!(
            by_sym
                .insert(
                    norm_key.clone(),
                    ResolvedSlotRiskCap {
                        max_notional_usd: alloc.max_notional_usd,
                        clip_usd: alloc.clip_usd,
                    },
                )
                .is_none(),
            "invalid portfolio risk_cap_plan: duplicate case-insensitive symbol '{}'",
            norm_key
        );
    }

    let mut matched = Vec::with_capacity(slots.len());
    let mut used_keys: BTreeMap<String, String> = BTreeMap::new();
    for slot in slots {
        let exact_key = slot.exact_key.trim().to_ascii_uppercase();
        let base_key = canonical_risk_base_symbol(slot.base_source);
        let resolved = if let Some(&caps) = by_sym.get(&exact_key) {
            Some((exact_key, caps))
        } else if let Some(&caps) = by_sym.get(&base_key) {
            Some((base_key, caps))
        } else {
            None
        };
        if let Some((key, caps)) = resolved {
            if let Some(prev_label) = used_keys.insert(key.clone(), slot.label.to_owned()) {
                anyhow::bail!(
                    "ambiguous risk_cap_plan symbol '{}' matched multiple slots ('{}' and '{}'); disambiguate using exact per-slot keys",
                    key,
                    prev_label,
                    slot.label
                );
            }
            matched.push(Some(caps));
        } else {
            ensure!(
                !require_bijection,
                "portfolio entry '{}' is uncovered by risk_cap_plan",
                slot.label
            );
            matched.push(None);
        }
    }

    if require_bijection {
        for key in by_sym.keys() {
            ensure!(
                used_keys.contains_key(key),
                "risk_cap_plan symbol '{}' matched no portfolio entry",
                key
            );
        }
    }

    Ok((plan, matched))
}

/// Tighten-only clamp of per-symbol notional and clip ceilings matching Live
/// `PairPortfolioConfig::expand_and_validate` identically.
#[cfg(feature = "legacy-routes")]
pub(crate) fn clamp_basis_core_caps(
    core: &mut BasisCoreConfig,
    max_notional_usd: f64,
    clip_usd: f64,
) {
    core.max_notional_usd = core.max_notional_usd.min(max_notional_usd);
    core.max_total_notional_usd = core.max_total_notional_usd.min(max_notional_usd);
    core.clip_usd = core.clip_usd.min(clip_usd).min(core.max_notional_usd);
    core.max_order_usd = core.max_order_usd.min(core.clip_usd);
}

/// Audit summary of how strongly a resolved `risk_cap_plan` tightened static per-symbol caps
/// (`Milestone 29B`).
#[cfg(feature = "legacy-routes")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskCapBindingSummary {
    pub total_symbols: usize,
    pub tightened_notional_symbols: usize,
    pub tightened_clip_symbols: usize,
    pub static_sum_max_notional_usd: f64,
    pub effective_sum_max_notional_usd: f64,
    /// Largest fractional reduction `1 - effective_max_notional / static_max_notional` in `[0, 1]`.
    pub max_single_symbol_tightening_ratio: f64,
}

/// Compare pre-clamp and post-clamp [`BasisCoreConfig`] slices to summarize active cap binding
/// across all four clamped fields (`max_notional_usd`, `max_total_notional_usd`, `clip_usd`,
/// `max_order_usd`), failing closed on non-finite, negative, or cap-relaxing (`post > pre`) inputs.
#[cfg(feature = "legacy-routes")]
pub(crate) fn summarize_risk_cap_binding(
    pre: &[BasisCoreConfig],
    post: &[BasisCoreConfig],
) -> Result<RiskCapBindingSummary> {
    ensure!(
        pre.len() == post.len(),
        "pre/post BasisCoreConfig lengths must match ({} != {})",
        pre.len(),
        post.len()
    );
    let mut tightened_notional_symbols = 0_usize;
    let mut tightened_clip_symbols = 0_usize;
    let mut static_sum = 0.0_f64;
    let mut effective_sum = 0.0_f64;
    let mut max_ratio = 0.0_f64;
    for (idx, (a, b)) in pre.iter().zip(post.iter()).enumerate() {
        for (field, pre_v, post_v) in [
            ("max_notional_usd", a.max_notional_usd, b.max_notional_usd),
            (
                "max_total_notional_usd",
                a.max_total_notional_usd,
                b.max_total_notional_usd,
            ),
            ("clip_usd", a.clip_usd, b.clip_usd),
            ("max_order_usd", a.max_order_usd, b.max_order_usd),
        ] {
            ensure!(
                pre_v.is_finite() && pre_v >= 0.0 && post_v.is_finite() && post_v >= 0.0,
                "non-finite or negative {field} at symbol index {idx}: pre={pre_v}, post={post_v}"
            );
            ensure!(
                post_v <= pre_v + 1e-9,
                "tighten-only violation on {field} at symbol index {idx}: post={post_v} > pre={pre_v}"
            );
        }
        let pre_ntl = a.max_notional_usd.max(a.max_total_notional_usd);
        let post_ntl = b.max_notional_usd.max(b.max_total_notional_usd);
        static_sum += pre_ntl;
        effective_sum += post_ntl;
        let notional_tightened =
            post_ntl + 1e-9 < pre_ntl || b.max_notional_usd + 1e-9 < a.max_notional_usd;
        if notional_tightened {
            tightened_notional_symbols += 1;
            if pre_ntl > 0.0 {
                max_ratio = max_ratio.max((1.0 - post_ntl / pre_ntl).clamp(0.0, 1.0));
            }
            if a.max_notional_usd > 0.0 {
                max_ratio =
                    max_ratio.max((1.0 - b.max_notional_usd / a.max_notional_usd).clamp(0.0, 1.0));
            }
        }
        if b.clip_usd + 1e-9 < a.clip_usd || b.max_order_usd + 1e-9 < a.max_order_usd {
            tightened_clip_symbols += 1;
        }
    }
    ensure!(
        static_sum.is_finite() && effective_sum.is_finite() && max_ratio.is_finite(),
        "risk cap binding summary produced non-finite totals"
    );
    Ok(RiskCapBindingSummary {
        total_symbols: pre.len(),
        tightened_notional_symbols,
        tightened_clip_symbols,
        static_sum_max_notional_usd: static_sum,
        effective_sum_max_notional_usd: effective_sum,
        max_single_symbol_tightening_ratio: max_ratio,
    })
}
