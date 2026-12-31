//! Partial-tranche & downsized-challenger co-sizing solver (`Pillar 23A + Pillar 24A`)
//! factored out of [`super`] to keep module size crisp and auditable.

use super::{
    CapRotationConfig, RotationChallengerCandidate, RotationDecision, RotationIncumbentCandidate,
    RotationIncumbentPartialSpec, UnlockedChallengerAllocation,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

#[derive(Debug, Clone, Copy)]
pub(super) struct TrancheEval {
    pub(super) decision: RotationDecision,
    pub(super) chal_rt_edge_bp: f64,
    pub(super) chal_alloc_usd: f64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_tranche_decision(
    cfg: &CapRotationConfig,
    inc: &RotationIncumbentCandidate,
    chal: &RotationChallengerCandidate,
    tranche_usd: f64,
    chal_alloc: UnlockedChallengerAllocation,
    eff_l1: f64,
    eff_l2: f64,
    max_close_qty: Option<Decimal>,
) -> Option<TrancheEval> {
    if !tranche_usd.is_finite()
        || tranche_usd <= 0.0
        || !chal_alloc.executable_notional_usd.is_finite()
        || chal_alloc.executable_notional_usd + 1e-6 < chal.min_executable_notional_usd
        || !chal_alloc.net_edge_bp.is_finite()
        || chal_alloc.net_edge_bp <= 0.0
        || !eff_l1.is_finite()
        || !eff_l2.is_finite()
        || eff_l1 < cfg.exit_edge_floor_bps
        || eff_l2 < cfg.exit_edge_floor_bps
    {
        return None;
    }
    // Never rotate a tranche that would already exit naturally at both L1 and L2.
    if eff_l1 >= inc.eff_voluntary_exit_bp && eff_l2 >= inc.eff_voluntary_exit_bp {
        return None;
    }
    let chal_ntl_usd = chal
        .requested_notional_usd
        .min(chal_alloc.executable_notional_usd);
    if chal_ntl_usd <= 0.0 || chal_ntl_usd + 1e-6 < chal.min_executable_notional_usd {
        return None;
    }
    let chal_rt_edge_bp = chal_alloc.net_edge_bp + chal.expected_exit_bp_floor.min(0.0);
    if !chal_rt_edge_bp.is_finite() || chal_rt_edge_bp <= 0.0 {
        return None;
    }
    let planned_sacrifice_bps = (inc.eff_voluntary_exit_bp - eff_l2).max(0.0);
    let inc_sacrifice_bps = planned_sacrifice_bps + inc.incumbent_carry_bps;
    if !inc_sacrifice_bps.is_finite() {
        return None;
    }
    // Capital-weighted scaling capped at 1.0 over the unwound tranche prevents destroying
    // a large tranche to fund a tiny challenger whose USD gain cannot cover exit cost.
    let scale_ratio = (chal_ntl_usd / tranche_usd).min(1.0);
    let chal_effective_bps = chal_rt_edge_bp * scale_ratio;
    let net_gain_bps = chal_effective_bps - inc_sacrifice_bps;
    if !net_gain_bps.is_finite() || net_gain_bps < cfg.min_net_rotation_gain_bps {
        return None;
    }
    let headroom_bp = chal_effective_bps - inc.incumbent_carry_bps - cfg.min_net_rotation_gain_bps;
    let target_exit_bp = (inc.eff_voluntary_exit_bp - headroom_bp).max(cfg.exit_edge_floor_bps);
    if !target_exit_bp.is_finite() || eff_l1 < target_exit_bp || eff_l2 < target_exit_bp {
        return None;
    }
    Some(TrancheEval {
        decision: RotationDecision {
            incumbent_slot_idx: inc.slot_idx,
            challenger_slot_idx: chal.slot_idx,
            target_exit_bp,
            net_rotation_gain_bps: net_gain_bps,
            force_ioc: cfg.force_ioc,
            max_close_qty,
            eff_voluntary_exit_bp: inc.eff_voluntary_exit_bp,
            planned_tranche_notional_usd: tranche_usd,
            planned_sacrifice_bps,
            expected_exit_bp_floor: chal.expected_exit_bp_floor.min(0.0),
            downsized_challenger: chal_ntl_usd + 1e-6 < chal.requested_notional_usd,
        },
        chal_rt_edge_bp,
        chal_alloc_usd: chal_ntl_usd,
    })
}

pub(super) fn partial_unit_bounds(
    cfg: &CapRotationConfig,
    inc: &RotationIncumbentCandidate,
) -> Option<(RotationIncumbentPartialSpec, u64, u64)> {
    if !cfg.allow_partial_tranche {
        return None;
    }
    let ps = inc.partial?;
    if ps.close_qty <= ps.min_partial_qty || ps.shared_step <= Decimal::ZERO {
        return None;
    }
    let total_units = (ps.close_qty / ps.shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
        .to_u64()
        .unwrap_or(0);
    let min_partial_units = (ps.min_partial_qty / ps.shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
        .to_u64()
        .unwrap_or(u64::MAX)
        .max(1);
    let min_rem_units = (ps.min_remaining_qty / ps.shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
        .to_u64()
        .unwrap_or(u64::MAX);
    let min_dust_units = (ps.dust_qty / ps.shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
        .to_u64()
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let keep_min_units = min_rem_units.max(min_dust_units);
    (total_units > keep_min_units)
        .then(|| (ps, min_partial_units, total_units - keep_min_units))
        .filter(|&(_, lo, hi)| lo <= hi)
}

pub(super) fn qty_and_frac(ps: RotationIncumbentPartialSpec, units: u64) -> Option<(Decimal, f64)> {
    let qty = (Decimal::from(units) * ps.shared_step).normalize();
    let rem = (ps.close_qty - qty).max(Decimal::ZERO);
    if qty < ps.close_qty
        && qty >= ps.min_partial_qty
        && rem > ps.dust_qty
        && rem >= ps.min_remaining_qty
        && let Some(frac) = (qty / ps.close_qty).to_f64()
        && frac.is_finite()
        && frac > 0.0
        && frac < 1.0
    {
        Some((qty, frac))
    } else {
        None
    }
}

/// Solve Stage 1 (full-clip partial tranche or full unwind) and Stage 2 (`Pillar 24A` L2-feasible
/// partial tranche + downsized challenger co-sizing with minimal-tranche tightening).
#[allow(clippy::too_many_arguments)]
pub(super) fn solve_pair_tranche<F, E>(
    cfg: &CapRotationConfig,
    inc: &RotationIncumbentCandidate,
    chal: &RotationChallengerCandidate,
    full_alloc: UnlockedChallengerAllocation,
    full_chal_ntl_usd: f64,
    post_close_unlocked_cap: &mut F,
    eval_partial_close_edges: &mut E,
) -> Option<TrancheEval>
where
    F: FnMut(usize, usize, f64) -> Option<UnlockedChallengerAllocation>,
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    let bounds = partial_unit_bounds(cfg, inc);
    let mut selected: Option<TrancheEval> = None;
    let mut k_full_found: Option<u64> = None;

    // Stage 1 (`Pillar 23A`): minimal stub-safe partial tranche unlocking `full_chal_ntl_usd`,
    // falling back to full unwind when no stub-safe partial tranche unlocks the full clip.
    if let Some((ps, min_u, max_u)) = bounds {
        let (mut lo, mut hi) = (min_u, max_u);
        let mut found: Option<(u64, Decimal, f64, UnlockedChallengerAllocation)> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            if let Some((qty, frac)) = qty_and_frac(ps, mid)
                && let Some(alloc) = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)
                && alloc.executable_notional_usd.is_finite()
                && alloc.executable_notional_usd + 1e-6 >= full_chal_ntl_usd
            {
                found = Some((mid, qty, frac, alloc));
                if mid == min_u {
                    break;
                }
                hi = mid - 1;
            } else {
                lo = mid + 1;
            }
        }
        if let Some((k_u, snapped, actual_frac, alloc)) = found {
            k_full_found = Some(k_u);
            if let Some((p_l1, p_l2)) = eval_partial_close_edges(inc.slot_idx, snapped) {
                if p_l1 >= inc.eff_voluntary_exit_bp && p_l2 >= inc.eff_voluntary_exit_bp {
                    // Natural convergence already exits `>= snapped` and unlocks full challenger.
                    return None;
                }
                selected = evaluate_tranche_decision(
                    cfg,
                    inc,
                    chal,
                    inc.open_notional_usd * actual_frac,
                    alloc,
                    p_l1,
                    p_l2,
                    Some(snapped),
                );
            }
        }
    }
    if selected.is_none()
        && k_full_found.is_none()
        && let Some(full_l2) = inc.close_l2_vwap_edge_bp
    {
        selected = evaluate_tranche_decision(
            cfg,
            inc,
            chal,
            inc.open_notional_usd,
            full_alloc,
            inc.close_l1_edge_bp,
            full_l2,
            None,
        );
    }
    if selected.is_some() || !cfg.allow_partial_tranche || !cfg.allow_downsized_challenger {
        return selected;
    }

    // Stage 2 (`Pillar 24A`): co-size the largest L2- and gain-feasible partial tranche unlocking
    // a downsized challenger `>= min_executable_notional_usd`, then tighten to minimal `k` funding
    // that exact quantized challenger notional.
    let (ps, min_u, max_u) = bounds?;
    let upper_u = k_full_found.map_or(max_u, |k| k.saturating_sub(1));
    if min_u > upper_u {
        return None;
    }

    // 2a. Minimal `k_lo` unlocking `min_executable_notional_usd`.
    let (mut lo, mut hi) = (min_u, upper_u);
    let mut k_lo: Option<u64> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if let Some((_, frac)) = qty_and_frac(ps, mid)
            && let Some(alloc) = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)
            && alloc.executable_notional_usd.is_finite()
            && alloc.executable_notional_usd + 1e-6 >= chal.min_executable_notional_usd
        {
            k_lo = Some(mid);
            if mid == min_u {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    let k_lo = k_lo?;

    // 2b. Maximal `k_hi_cap` clearing `exit_edge_floor_bps` (monotone crossing VWAP).
    let (mut lo, mut hi) = (k_lo, upper_u);
    let mut k_hi_cap: Option<u64> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if let Some((qty, _)) = qty_and_frac(ps, mid)
            && let Some((p_l1, p_l2)) = eval_partial_close_edges(inc.slot_idx, qty)
            && p_l1.is_finite()
            && p_l2.is_finite()
            && p_l1 >= cfg.exit_edge_floor_bps
            && p_l2 >= cfg.exit_edge_floor_bps
        {
            k_hi_cap = Some(mid);
            lo = mid + 1;
        } else {
            if mid == k_lo {
                break;
            }
            hi = mid - 1;
        }
    }
    let k_hi_cap = k_hi_cap?;

    // 2b.5 (`R8 P1-1`): Separate any left-hand natural-exit prefix (`eff_l2 >= eff_voluntary`)
    // via monotone crossing VWAP so binary searches in 2c/2d never confuse natural-exit `None`
    // with right-hand gain/cap infeasibility.
    let k_nat = if inc.close_l1_edge_bp >= inc.eff_voluntary_exit_bp {
        let (mut lo, mut hi) = (k_lo, k_hi_cap);
        let mut found_nat: Option<u64> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            if let Some((qty, _)) = qty_and_frac(ps, mid)
                && let Some((p_l1, p_l2)) = eval_partial_close_edges(inc.slot_idx, qty)
                && p_l1.is_finite()
                && p_l2.is_finite()
                && p_l1 >= inc.eff_voluntary_exit_bp
                && p_l2 >= inc.eff_voluntary_exit_bp
            {
                found_nat = Some(mid);
                lo = mid + 1;
            } else {
                if mid == k_lo {
                    break;
                }
                hi = mid - 1;
            }
        }
        found_nat
    } else {
        None
    };
    let search_lo = k_nat.map_or(k_lo, |kn| kn.saturating_add(1));
    if search_lo > k_hi_cap {
        return None;
    }

    // 2c. Maximal gain-feasible `k_hi` in `[search_lo ..= k_hi_cap]` (strictly free of natural-exit `None`).
    let best_k: Option<(u64, TrancheEval)> = {
        let mut eval_unit = |units: u64| -> Option<TrancheEval> {
            let (qty, frac) = qty_and_frac(ps, units)?;
            let alloc = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)?;
            let (p_l1, p_l2) = eval_partial_close_edges(inc.slot_idx, qty)?;
            evaluate_tranche_decision(
                cfg,
                inc,
                chal,
                inc.open_notional_usd * frac,
                alloc,
                p_l1,
                p_l2,
                Some(qty),
            )
        };
        let mut best_k: Option<(u64, TrancheEval)> = eval_unit(k_hi_cap).map(|ev| (k_hi_cap, ev));
        if best_k.is_none() && k_hi_cap > search_lo {
            if k_hi_cap - search_lo <= 64 {
                for u in (search_lo..k_hi_cap).rev() {
                    if let Some(ev) = eval_unit(u) {
                        best_k = Some((u, ev));
                        break;
                    }
                }
            } else {
                let (mut lo, mut hi) = (search_lo, k_hi_cap - 1);
                while lo <= hi {
                    let mid = lo + (hi - lo) / 2;
                    if let Some(ev) = eval_unit(mid) {
                        best_k = Some((mid, ev));
                        lo = mid + 1;
                    } else {
                        if mid == search_lo {
                            break;
                        }
                        hi = mid - 1;
                    }
                }
                // Fallback coarse scan + refinement for rare interior peaks (e.g. MTM over-cap deficit).
                if best_k.is_none() {
                    let step = ((k_hi_cap - search_lo) / 32).max(1);
                    let mut probe = k_hi_cap - 1;
                    while probe >= search_lo {
                        if let Some(ev) = eval_unit(probe) {
                            best_k = Some((probe, ev));
                            break;
                        }
                        if probe < search_lo + step {
                            break;
                        }
                        probe -= step;
                    }
                    if let Some((hit, _)) = best_k {
                        let (mut lo, mut hi) = (hit + 1, (hit + step).min(k_hi_cap - 1));
                        while lo <= hi {
                            let mid = lo + (hi - lo) / 2;
                            if let Some(ev) = eval_unit(mid) {
                                best_k = Some((mid, ev));
                                lo = mid + 1;
                            } else {
                                if mid == hit + 1 {
                                    break;
                                }
                                hi = mid - 1;
                            }
                        }
                    }
                }
            }
        }
        best_k
    };

    // 2d (`R8 P1-1`). Binary-search `[k_lo ..= k_hi]` directly on raw unlocked cap (without
    // natural-exit suppression) to find minimal `k_min` funding `>= target_chal`. If `k_min <= k_nat`,
    // natural convergence already unlocks `target_chal` without any rotation subsidy -> return `None`.
    let (k_hi, mut tightened) = best_k?;
    let target_chal = tightened.chal_alloc_usd;
    let (mut lo, mut hi) = (k_lo, k_hi);
    let mut k_min = k_hi;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if let Some((_, frac)) = qty_and_frac(ps, mid)
            && let Some(alloc) = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)
            && alloc.executable_notional_usd.is_finite()
            && chal
                .requested_notional_usd
                .min(alloc.executable_notional_usd)
                + 1e-6
                >= target_chal
        {
            k_min = mid;
            if mid == k_lo {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    if k_nat.is_some_and(|kn| k_min <= kn) {
        return None;
    }
    let mut eval_unit = |units: u64| -> Option<TrancheEval> {
        let (qty, frac) = qty_and_frac(ps, units)?;
        let alloc = post_close_unlocked_cap(inc.slot_idx, chal.slot_idx, frac)?;
        let (p_l1, p_l2) = eval_partial_close_edges(inc.slot_idx, qty)?;
        evaluate_tranche_decision(
            cfg,
            inc,
            chal,
            inc.open_notional_usd * frac,
            alloc,
            p_l1,
            p_l2,
            Some(qty),
        )
    };
    if let Some(ev) = eval_unit(k_min)
        && ev.chal_alloc_usd + 1e-6 >= target_chal
    {
        return Some(ev);
    }
    let (mut lo, mut hi) = (k_min.max(search_lo), k_hi);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if let Some(ev) = eval_unit(mid)
            && ev.chal_alloc_usd + 1e-6 >= target_chal
        {
            tightened = ev;
            if mid == k_min.max(search_lo) {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    Some(tightened)
}
