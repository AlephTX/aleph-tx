//! Opt-in bounded two-incumbent split-release rotation solver (`Milestone 26A`).
//!
//! Invoked strictly as a fallback when `CapRotationConfig::max_incumbents_per_rotation >= 2`
//! and no single incumbent qualifies. Restricts legs to disjoint non-resting balanced incumbents,
//! enforces non-redundancy (both legs strictly expand unlocked challenger notional), excludes
//! monotone natural-exit prefixes, and allocates half of the joint USD-bp gain surplus to each
//! leg's `target_exit_bp` so simultaneous worst-case slippage on both legs still clears
//! `min_net_rotation_gain_bps` and `exit_edge_floor_bps`.

use super::cosize::{partial_unit_bounds, qty_and_frac};
use super::{
    CapRotationConfig, RotationChallengerCandidate, RotationDecision, RotationIncumbentCandidate,
    RotationIncumbentPartialSpec, RotationPlan, UnlockedChallengerAllocation,
};
use rust_decimal::Decimal;
use std::collections::BTreeSet;

/// Per-leg cost & slippage bounds retained inside [`PairReleaseHurdle`] (`Milestone 26A`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PairLegHurdle {
    pub(crate) slot_idx: usize,
    pub(crate) tranche_usd: f64,
    pub(crate) planned_cost_bps: f64,
    pub(crate) worst_cost_bps: f64,
    pub(crate) ref_exit_bp: f64,
    pub(crate) carry_bps: f64,
}

/// Shared two-incumbent hurdle retained on [`RotationPlan`] after Leg 1 fires so pre-Leg-2
/// revalidation re-tightens `leg_b.target_exit_bp` against fresh challenger credit (and Leg 1's
/// settled realized sacrifice when available) instead of falsely aborting on fee/micro-tick drift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PairReleaseHurdle {
    pub(crate) legs: [PairLegHurdle; 2],
    pub(crate) min_net_rotation_gain_bps: f64,
    pub(crate) exit_floor_bps: f64,
    pub(crate) exit_edge_floor_bps: f64,
}

impl PairReleaseHurdle {
    #[must_use]
    pub(crate) fn first_slot_for_second(&self, second_slot: usize) -> Option<usize> {
        if self.legs[0].slot_idx == second_slot {
            Some(self.legs[1].slot_idx)
        } else if self.legs[1].slot_idx == second_slot {
            Some(self.legs[0].slot_idx)
        } else {
            None
        }
    }

    /// Revalidate fresh challenger `(executable_usd, net_bps)` before firing `leg_b` and return
    /// the tightened `target_exit_bp` (`Some(target)`), or `None` to abort Leg 2.
    #[must_use]
    pub(crate) fn tighten_second_leg_target(
        &self,
        leg_b: RotationDecision,
        first_realized_sacrifice_bps: Option<f64>,
        executable_usd: f64,
        net_bps: f64,
    ) -> Option<f64> {
        let (first, second) = if self.legs[0].slot_idx == leg_b.incumbent_slot_idx {
            (self.legs[1], self.legs[0])
        } else if self.legs[1].slot_idx == leg_b.incumbent_slot_idx {
            (self.legs[0], self.legs[1])
        } else {
            return None;
        };
        let (n_1, n_2) = (first.tranche_usd, second.tranche_usd);
        let n_tot = n_1 + n_2;
        if !(executable_usd.is_finite()
            && executable_usd > 0.0
            && net_bps.is_finite()
            && n_1.is_finite()
            && n_1 > 0.0
            && n_2.is_finite()
            && n_2 > 0.0
            && n_tot.is_finite()
            && n_tot > 0.0
            && self.min_net_rotation_gain_bps.is_finite()
            && self.exit_floor_bps.is_finite()
            && self.exit_edge_floor_bps.is_finite()
            && leg_b.target_exit_bp.is_finite())
        {
            return None;
        }
        let round_trip = net_bps + self.exit_floor_bps;
        if !round_trip.is_finite() || round_trip <= 0.0 {
            return None;
        }
        let credit = round_trip * (executable_usd / n_tot).min(1.0);
        if !credit.is_finite() {
            return None;
        }
        let planned_joint_cost =
            (n_1 * first.planned_cost_bps + n_2 * second.planned_cost_bps) / n_tot;
        if !planned_joint_cost.is_finite()
            || credit + 1e-9 < planned_joint_cost + self.min_net_rotation_gain_bps
        {
            return None;
        }
        let committed_cost_1 = match first_realized_sacrifice_bps {
            Some(sac) if sac.is_finite() => sac.max(0.0) + first.carry_bps,
            _ => first.worst_cost_bps,
        };
        if !committed_cost_1.is_finite() {
            return None;
        }
        let max_worst_cost_2 =
            ((credit - self.min_net_rotation_gain_bps) * n_tot - n_1 * committed_cost_1) / n_2;
        if !max_worst_cost_2.is_finite() || max_worst_cost_2 + 1e-9 < second.planned_cost_bps {
            return None;
        }
        let slack_2 = (max_worst_cost_2 - second.planned_cost_bps).max(0.0);
        let tightened = (second.ref_exit_bp - slack_2)
            .max(self.exit_edge_floor_bps)
            .max(leg_b.target_exit_bp);
        tightened.is_finite().then_some(tightened)
    }
}

#[derive(Debug, Clone, Copy)]
struct IncTrancheOption {
    frac: f64,
    tranche_usd: f64,
    max_close_qty: Option<Decimal>,
    eff_l1: f64,
    eff_l2: f64,
    planned_sacrifice_bps: f64,
}

struct IncumbentLadder {
    inc: RotationIncumbentCandidate,
    partial_search: Option<(RotationIncumbentPartialSpec, u64, u64)>,
    options: Vec<IncTrancheOption>,
}

impl IncumbentLadder {
    fn max_frac(&self) -> f64 {
        self.options.last().map_or(0.0, |o| o.frac)
    }
}

fn build_incumbent_ladder<E>(
    cfg: &CapRotationConfig,
    inc: RotationIncumbentCandidate,
    eval_partial_close_edges: &mut E,
) -> Option<IncumbentLadder>
where
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    if inc.hold_ms < cfg.min_hold_dwell_ms
        || !inc.open_notional_usd.is_finite()
        || inc.open_notional_usd <= 0.0
        || !inc.eff_voluntary_exit_bp.is_finite()
        || !inc.close_l1_edge_bp.is_finite()
        || inc.close_l2_vwap_edge_bp.is_some_and(|l2| !l2.is_finite())
        || !inc.incumbent_carry_bps.is_finite()
        || inc.close_l1_edge_bp < cfg.exit_edge_floor_bps
    {
        return None;
    }
    if !cfg.allow_partial_tranche
        && inc
            .close_l2_vwap_edge_bp
            .is_none_or(|l2| l2 < cfg.exit_edge_floor_bps)
    {
        return None;
    }
    // Exclude incumbents already exiting naturally at full size.
    if inc.close_l1_edge_bp >= inc.eff_voluntary_exit_bp
        && inc
            .close_l2_vwap_edge_bp
            .is_some_and(|l2| l2 >= inc.eff_voluntary_exit_bp)
    {
        return None;
    }
    if cfg
        .max_incumbent_carry_bps
        .is_some_and(|cap| inc.incumbent_carry_bps > cap)
    {
        return None;
    }

    let mut options = Vec::new();
    let mut partial_search = None;

    if let Some((ps, min_u, max_u)) = partial_unit_bounds(cfg, &inc) {
        // Monotone L2 crossing VWAP: find maximal `k_hi_cap` clearing `exit_edge_floor_bps`.
        let (mut lo, mut hi) = (min_u, max_u);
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
                if mid == min_u {
                    break;
                }
                hi = mid - 1;
            }
        }
        if let Some(k_hi) = k_hi_cap {
            // Separate any left-hand natural-exit prefix via monotone crossing VWAP.
            let k_nat = if inc.close_l1_edge_bp >= inc.eff_voluntary_exit_bp {
                let (mut lo, mut hi) = (min_u, k_hi);
                let mut found: Option<u64> = None;
                while lo <= hi {
                    let mid = lo + (hi - lo) / 2;
                    if let Some((qty, _)) = qty_and_frac(ps, mid)
                        && let Some((p_l1, p_l2)) = eval_partial_close_edges(inc.slot_idx, qty)
                        && p_l1.is_finite()
                        && p_l2.is_finite()
                        && p_l1 >= inc.eff_voluntary_exit_bp
                        && p_l2 >= inc.eff_voluntary_exit_bp
                    {
                        found = Some(mid);
                        lo = mid + 1;
                    } else {
                        if mid == min_u {
                            break;
                        }
                        hi = mid - 1;
                    }
                }
                found
            } else {
                None
            };
            let search_lo = k_nat.map_or(min_u, |kn| kn.saturating_add(1));
            if search_lo <= k_hi {
                partial_search = Some((ps, search_lo, k_hi));
                let mut grid = BTreeSet::new();
                grid.insert(search_lo);
                grid.insert(k_hi);
                let span = k_hi - search_lo;
                for num in 1_u64..=6 {
                    grid.insert(search_lo + span.saturating_mul(num) / 7);
                }
                for u in grid {
                    if let Some(opt) =
                        eval_partial_option(cfg, &inc, ps, u, eval_partial_close_edges)
                    {
                        options.push(opt);
                    }
                }
            }
        }
    }

    if let Some(full_l2) = inc.close_l2_vwap_edge_bp
        && full_l2 >= cfg.exit_edge_floor_bps
    {
        options.push(IncTrancheOption {
            frac: 1.0,
            tranche_usd: inc.open_notional_usd,
            max_close_qty: None,
            eff_l1: inc.close_l1_edge_bp,
            eff_l2: full_l2,
            planned_sacrifice_bps: (inc.eff_voluntary_exit_bp - full_l2).max(0.0),
        });
    }

    (!options.is_empty()).then_some(IncumbentLadder {
        inc,
        partial_search,
        options,
    })
}

fn eval_partial_option<E>(
    cfg: &CapRotationConfig,
    inc: &RotationIncumbentCandidate,
    ps: RotationIncumbentPartialSpec,
    units: u64,
    eval_partial_close_edges: &mut E,
) -> Option<IncTrancheOption>
where
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    let (qty, frac) = qty_and_frac(ps, units)?;
    let (eff_l1, eff_l2) = eval_partial_close_edges(inc.slot_idx, qty)?;
    if !eff_l1.is_finite()
        || !eff_l2.is_finite()
        || eff_l1 < cfg.exit_edge_floor_bps
        || eff_l2 < cfg.exit_edge_floor_bps
        || (eff_l1 >= inc.eff_voluntary_exit_bp && eff_l2 >= inc.eff_voluntary_exit_bp)
    {
        return None;
    }
    let tranche_usd = inc.open_notional_usd * frac;
    if !tranche_usd.is_finite() || tranche_usd <= 0.0 {
        return None;
    }
    Some(IncTrancheOption {
        frac,
        tranche_usd,
        max_close_qty: Some(qty),
        eff_l1,
        eff_l2,
        planned_sacrifice_bps: (inc.eff_voluntary_exit_bp - eff_l2).max(0.0),
    })
}

#[allow(clippy::too_many_arguments)]
fn evaluate_pair_candidate<F>(
    cfg: &CapRotationConfig,
    inc_a: &RotationIncumbentCandidate,
    tr_a: IncTrancheOption,
    inc_b: &RotationIncumbentCandidate,
    tr_b: IncTrancheOption,
    chal: &RotationChallengerCandidate,
    full_pair_chal_usd: f64,
    post_close_unlocked_releases: &mut F,
) -> Option<(RotationPlan, f64, f64)>
where
    F: FnMut(&[(usize, f64)], usize) -> Option<UnlockedChallengerAllocation>,
{
    let alloc = post_close_unlocked_releases(
        &[(inc_a.slot_idx, tr_a.frac), (inc_b.slot_idx, tr_b.frac)],
        chal.slot_idx,
    )?;
    if !alloc.executable_notional_usd.is_finite()
        || alloc.executable_notional_usd + 1e-6 < chal.min_executable_notional_usd
        || !alloc.net_edge_bp.is_finite()
        || alloc.net_edge_bp <= 0.0
    {
        return None;
    }
    let chal_ntl_usd = chal
        .requested_notional_usd
        .min(alloc.executable_notional_usd);
    if !chal_ntl_usd.is_finite()
        || chal_ntl_usd <= 0.0
        || chal_ntl_usd + 1e-6 < chal.min_executable_notional_usd
    {
        return None;
    }
    let any_partial = tr_a.max_close_qty.is_some() || tr_b.max_close_qty.is_some();
    if any_partial && !cfg.allow_downsized_challenger && chal_ntl_usd + 1e-6 < full_pair_chal_usd {
        return None;
    }
    // Non-redundancy invariant: BOTH incumbents must strictly expand unlocked challenger notional.
    let single_a = post_close_unlocked_releases(&[(inc_a.slot_idx, tr_a.frac)], chal.slot_idx)
        .filter(|u| u.executable_notional_usd.is_finite())
        .map_or(0.0, |u| {
            chal.requested_notional_usd.min(u.executable_notional_usd)
        });
    if chal_ntl_usd <= single_a + 1e-6 {
        return None;
    }
    let single_b = post_close_unlocked_releases(&[(inc_b.slot_idx, tr_b.frac)], chal.slot_idx)
        .filter(|u| u.executable_notional_usd.is_finite())
        .map_or(0.0, |u| {
            chal.requested_notional_usd.min(u.executable_notional_usd)
        });
    if chal_ntl_usd <= single_b + 1e-6 {
        return None;
    }

    let n_a = tr_a.tranche_usd;
    let n_b = tr_b.tranche_usd;
    let n_tot = n_a + n_b;
    if !n_tot.is_finite() || n_tot <= 0.0 {
        return None;
    }
    let exit_floor = chal.expected_exit_bp_floor.min(0.0);
    let chal_rt_edge_bp = alloc.net_edge_bp + exit_floor;
    if !chal_rt_edge_bp.is_finite() || chal_rt_edge_bp <= 0.0 {
        return None;
    }
    let scale_ratio = (chal_ntl_usd / n_tot).min(1.0);
    let chal_effective_bps = chal_rt_edge_bp * scale_ratio;

    let cost_a = tr_a.planned_sacrifice_bps + inc_a.incumbent_carry_bps;
    let cost_b = tr_b.planned_sacrifice_bps + inc_b.incumbent_carry_bps;
    let joint_cost_bps = (n_a * cost_a + n_b * cost_b) / n_tot;
    let joint_net_gain_bps = chal_effective_bps - joint_cost_bps;
    if !joint_net_gain_bps.is_finite() || joint_net_gain_bps < cfg.min_net_rotation_gain_bps {
        return None;
    }

    // Exact half-surplus USD-bp allocation: simultaneous worst-case slippage on both legs
    // to `(target_a, target_b)` still clears `min_net_rotation_gain_bps` and `exit_edge_floor_bps`.
    let surplus_bp = joint_net_gain_bps - cfg.min_net_rotation_gain_bps;
    let slack_a = 0.5 * surplus_bp * (n_tot / n_a);
    let slack_b = 0.5 * surplus_bp * (n_tot / n_b);
    let ref_a = tr_a.eff_l2.min(inc_a.eff_voluntary_exit_bp);
    let ref_b = tr_b.eff_l2.min(inc_b.eff_voluntary_exit_bp);
    let target_a = (ref_a - slack_a).max(cfg.exit_edge_floor_bps);
    let target_b = (ref_b - slack_b).max(cfg.exit_edge_floor_bps);
    if !target_a.is_finite()
        || !target_b.is_finite()
        || tr_a.eff_l1 < target_a
        || tr_a.eff_l2 < target_a
        || tr_b.eff_l1 < target_b
        || tr_b.eff_l2 < target_b
    {
        return None;
    }

    let downsized_challenger = chal_ntl_usd + 1e-6 < chal.requested_notional_usd;
    let leg_a = RotationDecision {
        incumbent_slot_idx: inc_a.slot_idx,
        challenger_slot_idx: chal.slot_idx,
        target_exit_bp: target_a,
        net_rotation_gain_bps: chal_effective_bps - cost_a,
        force_ioc: cfg.force_ioc,
        max_close_qty: tr_a.max_close_qty,
        eff_voluntary_exit_bp: inc_a.eff_voluntary_exit_bp,
        planned_tranche_notional_usd: n_a,
        planned_sacrifice_bps: tr_a.planned_sacrifice_bps,
        expected_exit_bp_floor: exit_floor,
        downsized_challenger,
    };
    let leg_b = RotationDecision {
        incumbent_slot_idx: inc_b.slot_idx,
        challenger_slot_idx: chal.slot_idx,
        target_exit_bp: target_b,
        net_rotation_gain_bps: chal_effective_bps - cost_b,
        force_ioc: cfg.force_ioc,
        max_close_qty: tr_b.max_close_qty,
        eff_voluntary_exit_bp: inc_b.eff_voluntary_exit_bp,
        planned_tranche_notional_usd: n_b,
        planned_sacrifice_bps: tr_b.planned_sacrifice_bps,
        expected_exit_bp_floor: exit_floor,
        downsized_challenger,
    };
    let worst_cost_a =
        (inc_a.eff_voluntary_exit_bp - target_a).max(0.0) + inc_a.incumbent_carry_bps;
    let worst_cost_b =
        (inc_b.eff_voluntary_exit_bp - target_b).max(0.0) + inc_b.incumbent_carry_bps;

    Some((
        RotationPlan {
            legs: vec![leg_a, leg_b],
            release_hurdle: Some(PairReleaseHurdle {
                legs: [
                    PairLegHurdle {
                        slot_idx: inc_a.slot_idx,
                        tranche_usd: n_a,
                        planned_cost_bps: cost_a,
                        worst_cost_bps: worst_cost_a,
                        ref_exit_bp: ref_a,
                        carry_bps: inc_a.incumbent_carry_bps,
                    },
                    PairLegHurdle {
                        slot_idx: inc_b.slot_idx,
                        tranche_usd: n_b,
                        planned_cost_bps: cost_b,
                        worst_cost_bps: worst_cost_b,
                        ref_exit_bp: ref_b,
                        carry_bps: inc_b.incumbent_carry_bps,
                    },
                ],
                min_net_rotation_gain_bps: cfg.min_net_rotation_gain_bps,
                exit_floor_bps: exit_floor,
                exit_edge_floor_bps: cfg.exit_edge_floor_bps,
            }),
            joint_net_rotation_gain_bps: joint_net_gain_bps,
            first_leg_fired: false,
            first_sacrifice_bps: None,
        },
        chal_rt_edge_bp,
        n_tot,
    ))
}

#[allow(clippy::too_many_arguments)]
fn find_min_complement_unit<F>(
    fixed_slot: usize,
    fixed_frac: f64,
    var_slot: usize,
    ps: RotationIncumbentPartialSpec,
    lo_u: u64,
    hi_u: u64,
    chal: &RotationChallengerCandidate,
    target_chal_usd: f64,
    post_close_unlocked_releases: &mut F,
) -> Option<u64>
where
    F: FnMut(&[(usize, f64)], usize) -> Option<UnlockedChallengerAllocation>,
{
    let (mut lo, mut hi) = (lo_u, hi_u);
    let mut found: Option<u64> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if let Some((_, frac)) = qty_and_frac(ps, mid)
            && let Some(alloc) = post_close_unlocked_releases(
                &[(fixed_slot, fixed_frac), (var_slot, frac)],
                chal.slot_idx,
            )
            && alloc.executable_notional_usd.is_finite()
            && chal
                .requested_notional_usd
                .min(alloc.executable_notional_usd)
                + 1e-6
                >= target_chal_usd
        {
            found = Some(mid);
            if mid == lo_u {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    found
}

#[allow(clippy::too_many_arguments)]
pub(super) fn select_two_incumbent_rotation<F, E>(
    cfg: &CapRotationConfig,
    now_ms: u64,
    last_rotation_ms: Option<u64>,
    incumbents: &[RotationIncumbentCandidate],
    inc_pair_eligible: &[bool],
    challengers: &[RotationChallengerCandidate],
    post_close_unlocked_releases: &mut F,
    eval_partial_close_edges: &mut E,
) -> Option<RotationPlan>
where
    F: FnMut(&[(usize, f64)], usize) -> Option<UnlockedChallengerAllocation>,
    E: FnMut(usize, Decimal) -> Option<(f64, f64)>,
{
    if !cfg.enabled
        || cfg.max_incumbents_per_rotation < 2
        || incumbents.len() < 2
        || challengers.is_empty()
        || !cfg.min_net_rotation_gain_bps.is_finite()
        || cfg.min_net_rotation_gain_bps <= 0.0
        || !cfg.exit_edge_floor_bps.is_finite()
    {
        return None;
    }
    if let Some(prev_ms) = last_rotation_ms
        && now_ms < prev_ms.saturating_add(cfg.cooldown_ms)
    {
        return None;
    }

    let mut ladders: Vec<IncumbentLadder> = incumbents
        .iter()
        .enumerate()
        .filter(|(i, _)| inc_pair_eligible.get(*i).copied().unwrap_or(false))
        .filter_map(|(_, &inc)| build_incumbent_ladder(cfg, inc, eval_partial_close_edges))
        .collect();
    if ladders.len() < 2 {
        return None;
    }
    ladders.sort_by_key(|l| l.inc.slot_idx);

    type RankKey = (f64, f64, f64, usize, usize, usize);
    let mut best: Option<(RankKey, RotationPlan)> = None;
    let consider = |best: &mut Option<(RankKey, RotationPlan)>,
                    cand: Option<(RotationPlan, f64, f64)>,
                    a_slot: usize,
                    b_slot: usize,
                    c_slot: usize| {
        let Some((plan, chal_rt_edge, n_tot)) = cand else {
            return;
        };
        let key: RankKey = (
            plan.joint_net_rotation_gain_bps,
            chal_rt_edge,
            -n_tot,
            a_slot,
            b_slot,
            c_slot,
        );
        let better = best.as_ref().is_none_or(|(cur, _)| {
            key.0
                .total_cmp(&cur.0)
                .then_with(|| key.1.total_cmp(&cur.1))
                .then_with(|| key.2.total_cmp(&cur.2))
                .then_with(|| cur.3.cmp(&key.3))
                .then_with(|| cur.4.cmp(&key.4))
                .then_with(|| cur.5.cmp(&key.5))
                .is_gt()
        });
        if better {
            *best = Some((key, plan));
        }
    };

    for chal in challengers {
        if !chal.net_edge_bp.is_finite()
            || chal.net_edge_bp <= 0.0
            || !chal.expected_exit_bp_floor.is_finite()
            || !chal.requested_notional_usd.is_finite()
            || chal.requested_notional_usd <= 0.0
            || !chal.min_executable_notional_usd.is_finite()
            || chal.min_executable_notional_usd <= 0.0
        {
            continue;
        }
        for i in 0..ladders.len() {
            let la = &ladders[i];
            if la.inc.slot_idx == chal.slot_idx {
                continue;
            }
            for lb in &ladders[(i + 1)..] {
                if lb.inc.slot_idx == chal.slot_idx {
                    continue;
                }
                let Some(full_alloc) = post_close_unlocked_releases(
                    &[(la.inc.slot_idx, 1.0), (lb.inc.slot_idx, 1.0)],
                    chal.slot_idx,
                ) else {
                    continue;
                };
                if !full_alloc.executable_notional_usd.is_finite()
                    || full_alloc.executable_notional_usd + 1e-6 < chal.min_executable_notional_usd
                {
                    continue;
                }
                let full_pair_chal_usd = chal
                    .requested_notional_usd
                    .min(full_alloc.executable_notional_usd);
                let max_l2_alloc = if (la.max_frac() - 1.0).abs() <= 1e-12
                    && (lb.max_frac() - 1.0).abs() <= 1e-12
                {
                    full_alloc
                } else {
                    let Some(m) = post_close_unlocked_releases(
                        &[
                            (la.inc.slot_idx, la.max_frac()),
                            (lb.inc.slot_idx, lb.max_frac()),
                        ],
                        chal.slot_idx,
                    ) else {
                        continue;
                    };
                    m
                };
                let max_l2_chal_usd = chal
                    .requested_notional_usd
                    .min(max_l2_alloc.executable_notional_usd);
                let min_need = if cfg.allow_downsized_challenger {
                    chal.min_executable_notional_usd
                } else {
                    full_pair_chal_usd
                };
                if !max_l2_alloc.executable_notional_usd.is_finite()
                    || max_l2_alloc.executable_notional_usd + 1e-6 < min_need
                {
                    continue;
                }

                let targets = [
                    full_pair_chal_usd,
                    max_l2_chal_usd,
                    chal.min_executable_notional_usd,
                ];
                let n_t = if cfg.allow_downsized_challenger { 3 } else { 1 };
                for &tr_a in &la.options {
                    for &tr_b in &lb.options {
                        let cand = evaluate_pair_candidate(
                            cfg,
                            &la.inc,
                            tr_a,
                            &lb.inc,
                            tr_b,
                            chal,
                            full_pair_chal_usd,
                            post_close_unlocked_releases,
                        );
                        consider(
                            &mut best,
                            cand,
                            la.inc.slot_idx,
                            lb.inc.slot_idx,
                            chal.slot_idx,
                        );
                    }
                    if let Some((ps_b, lo_b, hi_b)) = lb.partial_search {
                        for &tgt in &targets[..n_t] {
                            if let Some(u_b) = find_min_complement_unit(
                                la.inc.slot_idx,
                                tr_a.frac,
                                lb.inc.slot_idx,
                                ps_b,
                                lo_b,
                                hi_b,
                                chal,
                                tgt,
                                post_close_unlocked_releases,
                            ) && let Some(tr_b) = eval_partial_option(
                                cfg,
                                &lb.inc,
                                ps_b,
                                u_b,
                                eval_partial_close_edges,
                            ) {
                                let cand = evaluate_pair_candidate(
                                    cfg,
                                    &la.inc,
                                    tr_a,
                                    &lb.inc,
                                    tr_b,
                                    chal,
                                    full_pair_chal_usd,
                                    post_close_unlocked_releases,
                                );
                                consider(
                                    &mut best,
                                    cand,
                                    la.inc.slot_idx,
                                    lb.inc.slot_idx,
                                    chal.slot_idx,
                                );
                            }
                        }
                    }
                }
                if let Some((ps_a, lo_a, hi_a)) = la.partial_search {
                    for &tr_b in &lb.options {
                        for &tgt in &targets[..n_t] {
                            if let Some(u_a) = find_min_complement_unit(
                                lb.inc.slot_idx,
                                tr_b.frac,
                                la.inc.slot_idx,
                                ps_a,
                                lo_a,
                                hi_a,
                                chal,
                                tgt,
                                post_close_unlocked_releases,
                            ) && let Some(tr_a) = eval_partial_option(
                                cfg,
                                &la.inc,
                                ps_a,
                                u_a,
                                eval_partial_close_edges,
                            ) {
                                let cand = evaluate_pair_candidate(
                                    cfg,
                                    &la.inc,
                                    tr_a,
                                    &lb.inc,
                                    tr_b,
                                    chal,
                                    full_pair_chal_usd,
                                    post_close_unlocked_releases,
                                );
                                consider(
                                    &mut best,
                                    cand,
                                    la.inc.slot_idx,
                                    lb.inc.slot_idx,
                                    chal.slot_idx,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    best.map(|(_, plan)| plan)
}
