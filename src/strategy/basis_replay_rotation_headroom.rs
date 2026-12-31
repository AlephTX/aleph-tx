//! Post-release headroom & second-leg revalidation helpers for multi-incumbent replay
//! opportunity-cost rotation (`Milestone 22A + Milestone 26A`).

use super::super::venue_caps::{ActiveSymbolOverride, VenueCapsView, VenueHeadroom};
use super::super::*;
use super::{ReplayRotationInputs, select_replay_cap_rotation_plan};
use crate::strategy::basis_rotation::{RotationDecision, RotationPlan};
use crate::strategy::track02_allocator::EdgePerQuotaAllocator;
use std::collections::BTreeMap;

/// Compute post-release challenger one-side headroom (`USD`) across portfolio gross cap,
/// per-venue leverage/margin caps, and optional `EdgePerQuotaAllocator` after releasing
/// `excludes: &[(inc_idx, release_frac)]` (`Milestone 22A + 26A`).
#[allow(clippy::too_many_arguments)]
pub(in crate::strategy::basis_replay) fn challenger_headroom_usd(
    manifest: &PortfolioReplayManifest,
    sym_reserved_gross: &[f64],
    sym_off_hours: &[bool],
    sym_imrs: &[f64],
    total_capital_usd: f64,
    vc_view: Option<&VenueCapsView<'_>>,
    chal_idx: usize,
    excludes: &[(usize, f64)],
) -> Option<f64> {
    let gross_cap = manifest.portfolio_max_gross_notional_usd;
    let alloc_norm = manifest
        .track02_allocator
        .map(|ac| EdgePerQuotaAllocator::new(ac).config());
    if gross_cap.is_none() && vc_view.is_none() && alloc_norm.is_none() {
        return None;
    }

    let mut limit: Option<f64> = None;
    let mut tighten = |val: f64| -> bool {
        if !val.is_finite() || val <= 1e-9 {
            return false;
        }
        limit = Some(limit.map_or(val, |cur| cur.min(val)));
        true
    };

    let sym_gross_eff = |i: usize| match excludes.iter().find(|&&(inc, _)| inc == i) {
        Some(&(_, frac)) => sym_reserved_gross[i] * (1.0 - frac.clamp(0.0, 1.0)).max(0.0),
        None => sym_reserved_gross[i],
    };
    let total_reserved: f64 = (0..sym_reserved_gross.len()).map(sym_gross_eff).sum();
    if let Some(cap) = gross_cap {
        let port_rem = 0.5 * (cap - total_reserved).max(0.0);
        if !tighten(port_rem) {
            return Some(0.0);
        }
    }

    if let Some(vc) = vc_view {
        let empty = BTreeMap::new();
        let overrides: Vec<ActiveSymbolOverride> = if excludes.is_empty() {
            vec![ActiveSymbolOverride {
                sym_idx: chal_idx,
                reserved_by_leg: (
                    vc.sym_reserved_primary[chal_idx],
                    vc.sym_reserved_hedge[chal_idx],
                ),
                eq_delta_by_leg: (
                    vc.sym_eq_delta_primary[chal_idx],
                    vc.sym_eq_delta_hedge[chal_idx],
                ),
            }]
        } else {
            excludes
                .iter()
                .map(|&(inc, frac)| {
                    let keep = (1.0 - frac.clamp(0.0, 1.0)).max(0.0);
                    ActiveSymbolOverride {
                        sym_idx: inc,
                        reserved_by_leg: (
                            vc.sym_reserved_primary[inc] * keep,
                            vc.sym_reserved_hedge[inc] * keep,
                        ),
                        eq_delta_by_leg: (vc.sym_eq_delta_primary[inc], vc.sym_eq_delta_hedge[inc]),
                    }
                })
                .collect()
        };
        match vc.symbol_headroom_with_overrides(chal_idx, &overrides, &empty, &empty) {
            VenueHeadroom::Blocked => return Some(0.0),
            VenueHeadroom::Capped(v_rem) => {
                if !tighten(v_rem) {
                    return Some(0.0);
                }
            }
            VenueHeadroom::Unbounded => {}
        }
    }

    if let Some(ac) = alloc_norm {
        let sym_margin = |i: usize| {
            let mult = if sym_off_hours[i] {
                ac.off_hours_imr_multiplier
            } else {
                1.0
            };
            0.5 * sym_gross_eff(i) * sym_imrs[i] * mult
        };
        let used_margin: f64 = (0..sym_reserved_gross.len()).map(sym_margin).sum();
        let cap_margin = gross_cap.map_or(total_capital_usd * 0.20, |cap| 0.5 * cap * 0.20);
        let avail_margin = (cap_margin - used_margin).max(0.0);
        let chal_mult = if sym_off_hours[chal_idx] {
            ac.off_hours_imr_multiplier
        } else {
            1.0
        };
        let chal_imr = (sym_imrs[chal_idx] * chal_mult).max(1e-4);
        let sym_cap_rem = (cap_margin * ac.max_single_symbol_quota_share - sym_margin(chal_idx))
            .max(0.0)
            .min(avail_margin);
        let alloc_rem = sym_cap_rem / chal_imr;
        if !tighten(alloc_rem) {
            return Some(0.0);
        }
    }

    limit
}

/// Re-verify before firing leg 2 of a two-incumbent replay split-release plan (`M26A + R3`)
/// that `chal` is still flat, uncooled, actionable, strictly requires leg 2's planned release
/// beyond any prior in-flight leg 1 release, and clears [`PairReleaseHurdle`] — returning the
/// tightened `target_exit_bp` (`Some(target)`), or `None` to abort Leg 2.
pub(in crate::strategy::basis_replay) fn is_replay_second_leg_still_needed<
    'a,
    K: portfolio::PortfolioKernel<'a>,
>(
    inp: &ReplayRotationInputs<'_>,
    sessions: &[K],
    leg_b: RotationDecision,
    hurdle: crate::strategy::basis_rotation::PairReleaseHurdle,
    prior_in_flight: &[(usize, f64)],
    first_settled_sac: Option<f64>,
) -> Option<f64> {
    let (inc_idx, chal_idx) = (leg_b.incumbent_slot_idx, leg_b.challenger_slot_idx);
    if sessions[chal_idx].is_open_or_active()
        || inp
            .sym_rotation_reentry_until_ms
            .get(chal_idx)
            .is_some_and(|&u| inp.batch_ms < u)
    {
        return None;
    }
    let (vp, vh) = inp.observed_books.get(chal_idx)?.as_ref()?;
    if inp
        .sym_last_declined_books
        .get(chal_idx)
        .copied()
        .flatten()
        .is_some_and(|(pr, hr)| pr == vp.receipt_ms && hr == vh.receipt_ms)
    {
        return None;
    }
    let eff_reg = if inp.configs[chal_idx].use_dynamic_session_regime {
        session_regime_at(inp.batch_ms)
    } else {
        inp.sym_last_regime[chal_idx].unwrap_or(inp.configs[chal_idx].tape_session_regime)
    };
    let comp_state = sessions[chal_idx].competitor_state(inp.batch_ms, vp, vh, eff_reg)?;
    let sibling_fx = replay_fx::resolve_sibling_fx_scales(
        &inp.configs[chal_idx],
        inp.observed_fx.get(chal_idx).copied().flatten(),
        inp.batch_ms,
    )
    .ok()?;
    if !flat_ranking::sibling_lease_and_oracle_ok(
        &inp.configs[chal_idx],
        vp,
        sibling_fx,
        inp.observed_primary_lease_ok
            .get(chal_idx)
            .copied()
            .unwrap_or(true),
        inp.observed_reference_oracle_px
            .get(chal_idx)
            .copied()
            .flatten(),
    ) {
        return None;
    }
    let downsizing = inp.manifest.allow_remaining_headroom_downsizing;
    let use_conservative = downsizing || inp.vc_view.is_some();
    let alloc_min_edge = inp
        .manifest
        .track02_allocator
        .map(|ac| EdgePerQuotaAllocator::new(ac).config().min_net_edge_bps);
    let full_score = same_kernel_portfolio::score_visible_replay_competitor_with_state(
        &inp.configs[chal_idx],
        inp.batch_ms,
        vp,
        vh,
        inp.sym_reserved_gross[chal_idx],
        None,
        comp_state,
        sibling_fx,
        inp.observed_funding_clock.get(chal_idx).copied().flatten(),
        inp.manifest.funding_carry_ranking,
        downsizing,
        use_conservative,
    )?;
    if !full_score.net_edge_bp.is_finite()
        || full_score.net_edge_bp <= 0.0
        || alloc_min_edge.is_some_and(|m| full_score.net_edge_bp < m)
    {
        return None;
    }
    let min_req = if downsizing {
        full_score.min_executable_notional_usd
    } else {
        full_score.executable_notional_usd
    };
    let cur_rem = challenger_headroom_usd(
        inp.manifest,
        inp.sym_reserved_gross,
        inp.sym_off_hours,
        inp.sym_imrs,
        inp.total_capital_usd,
        inp.vc_view,
        chal_idx,
        prior_in_flight,
    )
    .unwrap_or(0.0);
    if cur_rem + 1e-6 >= full_score.executable_notional_usd {
        return None;
    }
    let inc_one_side = 0.5 * inp.sym_reserved_gross[inc_idx];
    let leg_b_frac = if inc_one_side.is_finite() && inc_one_side > 0.0 {
        (leg_b.planned_tranche_notional_usd / inc_one_side).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let mut with_b = prior_in_flight.to_vec();
    with_b.push((inc_idx, leg_b_frac));
    let post_rem = challenger_headroom_usd(
        inp.manifest,
        inp.sym_reserved_gross,
        inp.sym_off_hours,
        inp.sym_imrs,
        inp.total_capital_usd,
        inp.vc_view,
        chal_idx,
        &with_b,
    )?;
    if !post_rem.is_finite() || post_rem <= cur_rem + 1e-6 || post_rem + 1e-6 < min_req {
        return None;
    }
    if downsizing && post_rem + 1e-6 < full_score.executable_notional_usd {
        let re = same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &inp.configs[chal_idx],
            inp.batch_ms,
            vp,
            vh,
            inp.sym_reserved_gross[chal_idx],
            Some(post_rem),
            comp_state,
            sibling_fx,
            inp.observed_funding_clock.get(chal_idx).copied().flatten(),
            inp.manifest.funding_carry_ranking,
            true,
            use_conservative,
        )?;
        if !(re.net_edge_bp.is_finite()
            && re.net_edge_bp > 0.0
            && re.executable_notional_usd + 1e-6 >= min_req
            && re.executable_notional_usd > cur_rem + 1e-6
            && alloc_min_edge.is_none_or(|m| re.net_edge_bp >= m))
        {
            return None;
        }
        hurdle.tighten_second_leg_target(
            leg_b,
            first_settled_sac,
            re.executable_notional_usd.min(post_rem),
            re.net_edge_bp,
        )
    } else {
        hurdle.tighten_second_leg_target(
            leg_b,
            first_settled_sac,
            full_score.executable_notional_usd.min(post_rem),
            full_score.net_edge_bp,
        )
    }
}

/// Pre-step passive-preempt, second-leg, and dirty-batch rotation plan revalidation for
/// `sym_idx` inside [`portfolio::run`]. Returns `Some(fresh_dec)` when `reval_passive`
/// updated a latched passive-preempt target so the caller can update `rot_tracker`.
#[allow(clippy::too_many_arguments)]
pub(in crate::strategy::basis_replay) fn revalidate_symbol_rotation_plan<
    'a,
    K: portfolio::PortfolioKernel<'a>,
>(
    sym_idx: usize,
    remaining_incumbents: &[usize],
    batch_inv_reduced: bool,
    reval_passive: bool,
    rot_inp: ReplayRotationInputs<'_>,
    sessions: &mut [K],
    (prior_in_flight, first_settled_sac): (&[(usize, f64)], Option<f64>),
    batch_rot_plan: &mut Option<RotationPlan>,
) -> Option<Option<RotationDecision>> {
    let second_leg = batch_rot_plan
        .as_ref()
        .filter(|p| p.first_leg_fired)
        .and_then(|p| p.leg_for_slot(sym_idx));
    if let Some(leg_b) = second_leg {
        if let Some(tightened) = batch_rot_plan
            .as_ref()
            .and_then(|p| p.release_hurdle)
            .and_then(|hurdle| {
                is_replay_second_leg_still_needed(
                    &rot_inp,
                    sessions,
                    leg_b,
                    hurdle,
                    prior_in_flight,
                    first_settled_sac,
                )
            })
        {
            if let Some(plan) = batch_rot_plan.as_mut() {
                plan.set_leg_target_exit_bp(sym_idx, tightened);
            }
        } else {
            *batch_rot_plan = None;
        }
        return None;
    }
    let refresh_plan = batch_inv_reduced
        && batch_rot_plan
            .as_ref()
            .is_some_and(|p| !p.first_leg_fired && p.contains_incumbent(sym_idx));
    if !(reval_passive || refresh_plan) {
        return None;
    }
    let scope = if reval_passive {
        std::slice::from_ref(&sym_idx)
    } else {
        remaining_incumbents
    };
    let fresh = select_replay_cap_rotation_plan(rot_inp, sessions, scope);
    if reval_passive {
        let dec = fresh
            .filter(|p| !p.is_pair())
            .and_then(|p| p.leg_for_slot(sym_idx));
        sessions[sym_idx]
            .set_latched_passive_rotation_override(dec.map(RotationDecision::to_exit_override));
        Some(dec)
    } else {
        *batch_rot_plan = fresh.filter(|p| p.contains_incumbent(sym_idx));
        None
    }
}
