//! Pure step-aligned, position-aware order slicing and venue-legality verification for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

pub(in crate::strategy::pair_basis::exec) const MAX_CAP_COMPLIANT_SLICES: usize = 16;
const MAX_STEP_NUDGE_ITERS: usize = 8;

/// Convert a finite `f64` USD threshold (`max_order_usd`, `min_order_notional_usd`) using shortest
/// decimal representation (`Decimal::try_from`) to avoid binary64 representation noise such as
/// `10.3_f64 -> 10.30000000000000071...` or `19.99_f64 -> 19.98999999999999843...`.
pub(super) fn decimal_from_finite_f64(value: f64) -> Option<Decimal> {
    value
        .is_finite()
        .then(|| Decimal::try_from(value).ok())
        .flatten()
}

#[derive(Debug, Clone, Copy)]
pub(in crate::strategy::pair_basis::exec) struct SlicePlanRequest {
    pub(in crate::strategy::pair_basis::exec) total_qty: Decimal,
    pub(in crate::strategy::pair_basis::exec) leg_pos: Decimal,
    pub(in crate::strategy::pair_basis::exec) is_buy: bool,
    pub(in crate::strategy::pair_basis::exec) reduce_only: bool,
    pub(in crate::strategy::pair_basis::exec) full_close_min_size_exempt: bool,
    pub(in crate::strategy::pair_basis::exec) cap_px_usd: Decimal,
    pub(in crate::strategy::pair_basis::exec) min_notional_px_usd: Decimal,
    pub(in crate::strategy::pair_basis::exec) step_size: Decimal,
    pub(in crate::strategy::pair_basis::exec) min_order_size: Decimal,
    pub(in crate::strategy::pair_basis::exec) min_order_notional_usd: f64,
    pub(in crate::strategy::pair_basis::exec) max_order_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::strategy::pair_basis::exec) struct SlicePlan {
    pub(in crate::strategy::pair_basis::exec) slices: Vec<Decimal>,
    pub(in crate::strategy::pair_basis::exec) complete: bool,
}

pub(super) fn leg_min_step_floors(
    step_size: Decimal,
    min_order_size: Decimal,
    min_order_notional_usd: f64,
    min_notional_px_usd: Decimal,
) -> std::result::Result<(u128, u128), &'static str> {
    if step_size <= Decimal::ZERO
        || min_order_size < Decimal::ZERO
        || min_notional_px_usd <= Decimal::ZERO
        || !min_order_notional_usd.is_finite()
        || min_order_notional_usd < 0.0
    {
        return Err("invalid_cap_slice_inputs");
    }
    let size_steps = if min_order_size > Decimal::ZERO {
        let raw = min_order_size
            .checked_div(step_size)
            .ok_or("min_slice_floor_overflow")?;
        let mut s = raw
            .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
            .to_u128()
            .ok_or("min_slice_floor_overflow")?
            .max(1);
        let mut satisfied = false;
        for _ in 0..MAX_STEP_NUDGE_ITERS {
            let q = Decimal::from(s)
                .checked_mul(step_size)
                .ok_or("min_slice_floor_overflow")?;
            if q >= min_order_size {
                satisfied = true;
                break;
            }
            s = s.checked_add(1).ok_or("min_slice_floor_overflow")?;
        }
        if !satisfied {
            return Err("min_slice_floor_overflow");
        }
        for _ in 0..MAX_STEP_NUDGE_ITERS {
            if s > 1
                && Decimal::from(s - 1)
                    .checked_mul(step_size)
                    .is_some_and(|q| q >= min_order_size)
            {
                s -= 1;
            } else {
                break;
            }
        }
        s
    } else {
        1
    };
    let notional_steps = if min_order_notional_usd > 0.0 {
        let min_ntl =
            decimal_from_finite_f64(min_order_notional_usd).ok_or("invalid_cap_slice_inputs")?;
        let step_ntl = min_notional_px_usd
            .checked_mul(step_size)
            .filter(|v| *v > Decimal::ZERO)
            .ok_or("min_slice_floor_overflow")?;
        let raw = min_ntl
            .checked_div(step_ntl)
            .ok_or("min_slice_floor_overflow")?;
        let mut s = raw
            .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
            .to_u128()
            .ok_or("min_slice_floor_overflow")?
            .max(1);
        let mut satisfied = false;
        for _ in 0..MAX_STEP_NUDGE_ITERS {
            let qty = Decimal::from(s)
                .checked_mul(step_size)
                .ok_or("min_slice_floor_overflow")?;
            let ntl = qty
                .checked_mul(min_notional_px_usd)
                .ok_or("min_slice_floor_overflow")?;
            if ntl >= min_ntl {
                satisfied = true;
                break;
            }
            s = s.checked_add(1).ok_or("min_slice_floor_overflow")?;
        }
        if !satisfied {
            return Err("min_slice_floor_overflow");
        }
        for _ in 0..MAX_STEP_NUDGE_ITERS {
            if s > 1
                && Decimal::from(s - 1)
                    .checked_mul(step_size)
                    .and_then(|qty| qty.checked_mul(min_notional_px_usd))
                    .is_some_and(|ntl| ntl >= min_ntl)
            {
                s -= 1;
            } else {
                break;
            }
        }
        s
    } else {
        1
    };
    Ok((size_steps, size_steps.max(notional_steps).max(1)))
}

/// Independent legality check for a single step-aligned order slice against venue minimums,
/// `max_order_usd`, `reduce_only` direction/bounds, and exact full-close exemptions.
pub(in crate::strategy::pair_basis::exec) fn is_slice_venue_legal(
    slice_qty: Decimal,
    remaining_leg_pos: Decimal,
    req: &SlicePlanRequest,
) -> bool {
    if slice_qty <= Decimal::ZERO
        || req.cap_px_usd <= Decimal::ZERO
        || req.min_notional_px_usd <= Decimal::ZERO
        || req.step_size <= Decimal::ZERO
        || req.min_order_size < Decimal::ZERO
        || !req.max_order_usd.is_finite()
        || req.max_order_usd <= 0.0
        || !req.min_order_notional_usd.is_finite()
        || req.min_order_notional_usd < 0.0
        || slice_qty.checked_rem(req.step_size) != Some(Decimal::ZERO)
    {
        return false;
    }
    let Some(cap) = decimal_from_finite_f64(req.max_order_usd).filter(|c| *c > Decimal::ZERO)
    else {
        return false;
    };
    if slice_qty
        .checked_mul(req.cap_px_usd)
        .is_none_or(|notional| notional > cap)
    {
        return false;
    }
    let reduces_leg = req.reduce_only
        && ((req.is_buy
            && remaining_leg_pos < Decimal::ZERO
            && slice_qty <= remaining_leg_pos.abs())
            || (!req.is_buy
                && remaining_leg_pos > Decimal::ZERO
                && slice_qty <= remaining_leg_pos));
    if req.reduce_only && !reduces_leg {
        return false;
    }
    let is_full_close = reduces_leg && slice_qty == remaining_leg_pos.abs();
    if (!is_full_close || !req.full_close_min_size_exempt) && slice_qty < req.min_order_size {
        return false;
    }
    if !is_full_close && req.min_order_notional_usd > 0.0 {
        let Some(min_ntl) = decimal_from_finite_f64(req.min_order_notional_usd) else {
            return false;
        };
        if slice_qty
            .checked_mul(req.min_notional_px_usd)
            .is_none_or(|notional| notional < min_ntl)
        {
            return false;
        }
    }
    true
}

fn push_even_step_slices(
    out: &mut Vec<Decimal>,
    total_steps: u128,
    count: usize,
    step_size: Decimal,
) {
    let base = total_steps / (count as u128);
    let rem = total_steps % (count as u128);
    for idx in 0..count {
        let steps = base + u128::from((idx as u128) < rem);
        if steps > 0 {
            out.push((Decimal::from(steps) * step_size).normalize());
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SliceBounds {
    total_steps: u128,
    max_steps: u128,
    min_partial_steps: u128,
    min_final_steps: u128,
}

/// Exact `O(1)` multi-batch completability predicate: `true` iff `steps` can be partitioned into
/// `k >= 1` legal slices (without the per-call 16-slice batch cap), with each leading slice in
/// `[min_partial_steps, max_steps]` and the final slice in `[min_final_steps, max_steps]`.
pub(super) fn is_steps_completable(
    steps: u128,
    max_steps: u128,
    min_partial_steps: u128,
    min_final_steps: u128,
) -> bool {
    if steps == 0 || max_steps == 0 {
        return false;
    }
    if steps <= max_steps {
        return steps >= min_final_steps;
    }
    if max_steps < min_partial_steps {
        return false;
    }
    let needed = steps.div_ceil(max_steps);
    needed
        .saturating_sub(1)
        .checked_mul(min_partial_steps)
        .and_then(|lead_min| lead_min.checked_add(min_final_steps))
        .is_some_and(|min_total| min_total <= steps)
}

/// Exact smallest completable step count `>= rem_steps` under `(max_steps, min_partial_steps,
/// min_final_steps)`, or `None` when no completion exists.
pub(super) fn min_completable_steps_at_or_above(
    rem_steps: u128,
    max_steps: u128,
    min_partial_steps: u128,
    min_final_steps: u128,
) -> Option<u128> {
    if max_steps == 0 || min_final_steps > max_steps {
        return None;
    }
    if is_steps_completable(rem_steps, max_steps, min_partial_steps, min_final_steps) {
        return Some(rem_steps);
    }
    if rem_steps <= min_final_steps {
        return Some(min_final_steps);
    }
    if max_steps < min_partial_steps {
        return None;
    }
    let needed = rem_steps.div_ceil(max_steps);
    let target = needed
        .saturating_sub(1)
        .checked_mul(min_partial_steps)?
        .checked_add(min_final_steps)?;
    is_steps_completable(target, max_steps, min_partial_steps, min_final_steps).then_some(target)
}

fn compute_slice_bounds(req: SlicePlanRequest) -> std::result::Result<SliceBounds, &'static str> {
    if req.total_qty <= Decimal::ZERO
        || req.cap_px_usd <= Decimal::ZERO
        || req.min_notional_px_usd <= Decimal::ZERO
        || req.step_size <= Decimal::ZERO
        || req.min_order_size < Decimal::ZERO
        || req.total_qty.checked_rem(req.step_size) != Some(Decimal::ZERO)
    {
        return Err("invalid_cap_slice_inputs");
    }
    let Some(cap) = decimal_from_finite_f64(req.max_order_usd).filter(|c| *c > Decimal::ZERO)
    else {
        return Err("invalid_max_order_usd");
    };
    let reduces_leg = req.reduce_only
        && ((req.is_buy && req.leg_pos < Decimal::ZERO && req.total_qty <= req.leg_pos.abs())
            || (!req.is_buy && req.leg_pos > Decimal::ZERO && req.total_qty <= req.leg_pos));
    if req.reduce_only && !reduces_leg {
        return Err("reduce_only_exceeds_or_opposes_position");
    }
    let Some(total_steps) = req
        .total_qty
        .checked_div(req.step_size)
        .and_then(|q| q.trunc().to_u128())
        .filter(|&s| {
            s > 0
                && Decimal::from(s)
                    .checked_mul(req.step_size)
                    .is_some_and(|q| q == req.total_qty)
        })
    else {
        return Err("invalid_cap_slice_inputs");
    };
    let (min_size_steps, min_partial_steps) = leg_min_step_floors(
        req.step_size,
        req.min_order_size,
        req.min_order_notional_usd,
        req.min_notional_px_usd,
    )?;
    let final_slice_is_full_close = reduces_leg && req.total_qty == req.leg_pos.abs();
    let min_final_steps = if final_slice_is_full_close {
        if req.full_close_min_size_exempt {
            1
        } else {
            min_size_steps
        }
    } else {
        min_partial_steps
    };
    let single_slice_fits = req
        .total_qty
        .checked_mul(req.cap_px_usd)
        .is_some_and(|notional| notional <= cap);
    let max_steps = match cap
        .checked_div(req.cap_px_usd)
        .and_then(|raw_max| raw_max.checked_div(req.step_size))
        .and_then(|u| {
            u.round_dp_with_strategy(0, RoundingStrategy::ToZero)
                .to_u128()
        }) {
        Some(mut ms) => {
            for _ in 0..MAX_STEP_NUDGE_ITERS {
                if ms > 0
                    && Decimal::from(ms)
                        .checked_mul(req.step_size)
                        .and_then(|q| q.checked_mul(req.cap_px_usd))
                        .is_none_or(|notional| notional > cap)
                {
                    ms -= 1;
                } else {
                    break;
                }
            }
            for _ in 0..MAX_STEP_NUDGE_ITERS {
                let Some(next) = ms.checked_add(1) else {
                    break;
                };
                if Decimal::from(next)
                    .checked_mul(req.step_size)
                    .and_then(|q| q.checked_mul(req.cap_px_usd))
                    .is_some_and(|n| n <= cap)
                {
                    ms = next;
                } else {
                    break;
                }
            }
            if ms > 0
                && Decimal::from(ms)
                    .checked_mul(req.step_size)
                    .and_then(|q| q.checked_mul(req.cap_px_usd))
                    .is_none_or(|n| n > cap)
            {
                return Err("invalid_cap_slice_step");
            }
            ms
        }
        None if single_slice_fits => total_steps.max(min_final_steps).max(min_partial_steps),
        None => return Err("invalid_cap_slice_step"),
    };
    if max_steps == 0 {
        return Err("single_step_exceeds_max_order_usd");
    }
    Ok(SliceBounds {
        total_steps,
        max_steps,
        min_partial_steps,
        min_final_steps,
    })
}

/// True iff `req.total_qty` can be completely closed across one or more cap- and venue-legal
/// slices (excluding dead zones where `max_steps < rem < (k - 1) * min_partial + min_final`).
pub(in crate::strategy::pair_basis::exec) fn is_request_completable(req: SlicePlanRequest) -> bool {
    compute_slice_bounds(req).is_ok_and(|b| {
        is_steps_completable(
            b.total_steps,
            b.max_steps,
            b.min_partial_steps,
            b.min_final_steps,
        )
    })
}

/// Compute step-aligned, venue-legal order slices for `req.total_qty` such that EVERY emitted
/// slice obeys `slice_qty * cap_px_usd <= max_order_usd` and venue minimum lot/notional rules
/// under the actual remaining position.
///
/// Full-close exemptions (`min_order_notional_usd`, plus `min_order_size` when
/// `full_close_min_size_exempt` is true) apply ONLY to a final slice that brings `leg_pos` to
/// exact zero (`reduce_only && total_qty == leg_pos.abs()`). Returns `complete = true` iff a
/// complete legal partition exists within [`MAX_CAP_COMPLIANT_SLICES`]; otherwise returns a
/// legal prefix (`complete = false`) that preserves a completable remainder whenever feasible,
/// or `Err` when zero legal slices exist.
pub(in crate::strategy::pair_basis::exec) fn plan_cap_compliant_slices(
    req: SlicePlanRequest,
) -> std::result::Result<SlicePlan, &'static str> {
    let SliceBounds {
        total_steps,
        max_steps,
        min_partial_steps,
        min_final_steps,
    } = compute_slice_bounds(req)?;
    if total_steps <= max_steps {
        if total_steps < min_final_steps {
            return Err("no_feasible_cap_compliant_slice");
        }
        return Ok(SlicePlan {
            slices: vec![req.total_qty.normalize()],
            complete: true,
        });
    }
    if max_steps < min_partial_steps {
        return Err("no_feasible_cap_compliant_slice");
    }
    let needed = total_steps.div_ceil(max_steps);
    let can_complete = needed <= (MAX_CAP_COMPLIANT_SLICES as u128)
        && is_steps_completable(total_steps, max_steps, min_partial_steps, min_final_steps);
    if can_complete {
        let k = usize::try_from(needed).expect("needed <= MAX_CAP_COMPLIANT_SLICES");
        let mut slices = Vec::with_capacity(k);
        let base = total_steps / (k as u128);
        if base >= min_partial_steps {
            push_even_step_slices(&mut slices, total_steps, k, req.step_size);
        } else {
            let lead_count = k - 1;
            let lead_max = (lead_count as u128).saturating_mul(max_steps);
            let final_steps = min_final_steps.max(total_steps.saturating_sub(lead_max));
            let lead_total = total_steps - final_steps;
            push_even_step_slices(&mut slices, lead_total, lead_count, req.step_size);
            slices.push((Decimal::from(final_steps) * req.step_size).normalize());
        }
        return Ok(SlicePlan {
            slices,
            complete: true,
        });
    }
    let mut prefix_count_u128 =
        (total_steps / min_partial_steps).min(MAX_CAP_COMPLIANT_SLICES as u128);
    if prefix_count_u128 == 0 {
        return Err("no_feasible_cap_compliant_slice");
    }
    let mut cover_steps = total_steps.min(prefix_count_u128.saturating_mul(max_steps));
    let rem_after_prefix = total_steps.saturating_sub(cover_steps);
    if rem_after_prefix > 0
        && !is_steps_completable(
            rem_after_prefix,
            max_steps,
            min_partial_steps,
            min_final_steps,
        )
        && let Some(target_rem) = min_completable_steps_at_or_above(
            rem_after_prefix,
            max_steps,
            min_partial_steps,
            min_final_steps,
        )
        && total_steps > target_rem
    {
        let safe_cover = total_steps - target_rem;
        let safe_k = safe_cover.div_ceil(max_steps);
        if safe_k > 0
            && safe_k <= (MAX_CAP_COMPLIANT_SLICES as u128)
            && safe_k
                .checked_mul(min_partial_steps)
                .is_some_and(|min_cov| min_cov <= safe_cover)
        {
            prefix_count_u128 = safe_k;
            cover_steps = safe_cover;
        }
    }
    let prefix_count =
        usize::try_from(prefix_count_u128).expect("prefix_count <= MAX_CAP_COMPLIANT_SLICES");
    let mut slices = Vec::with_capacity(prefix_count);
    push_even_step_slices(&mut slices, cover_steps, prefix_count, req.step_size);
    Ok(SlicePlan {
        slices,
        complete: false,
    })
}

pub(super) fn leg_usd_prices(
    leg: LegRole,
    wire_px: Decimal,
    primary_price_scale: Decimal,
) -> (Decimal, Decimal) {
    if wire_px <= Decimal::ZERO {
        return (Decimal::ZERO, Decimal::ZERO);
    }
    let scale = if leg == LegRole::Primary && primary_price_scale > Decimal::ZERO {
        primary_price_scale
    } else {
        Decimal::ONE
    };
    let Some(cap_px_usd) = wire_px.checked_mul(scale) else {
        return (Decimal::ZERO, Decimal::ZERO);
    };
    let min_notional_px_usd = wire_px.min(cap_px_usd);
    (cap_px_usd, min_notional_px_usd)
}

/// Step down a clipped single-leg emergency reduction (`qty < reducible_abs`) ONLY when the
/// remaining net delta `reducible_abs - qty` is NOT multi-batch completable under wire-price
/// venue minimums and `max_order_usd`. Strictly enforces `stepped < qty` so it can never inflate
/// above visible book depth or burst multiple RTTs inside a single tick.
pub(super) fn adjust_clipped_single_reduce_qty(
    qty: Decimal,
    reducible_abs: Decimal,
    dust_qty: Decimal,
    base_req: SlicePlanRequest,
) -> Decimal {
    use crate::strategy::basis_core::quantize_step_qty;
    let rem_delta_raw = (reducible_abs - qty).max(Decimal::ZERO);
    if rem_delta_raw <= dust_qty {
        return qty;
    }
    let effective_qty = match plan_cap_compliant_slices(base_req) {
        Ok(plan) if !plan.complete => {
            let prefix_sum: Decimal = plan.slices.into_iter().sum();
            if prefix_sum > Decimal::ZERO && prefix_sum < qty {
                prefix_sum.normalize()
            } else {
                qty
            }
        }
        _ => qty,
    };
    let rem_delta = (reducible_abs - effective_qty).max(Decimal::ZERO);
    if rem_delta <= dust_qty {
        return effective_qty;
    }
    let signed_rem_pos = |filled: Decimal| -> Decimal {
        let abs = (base_req.leg_pos.abs() - filled).max(Decimal::ZERO);
        if base_req.leg_pos.is_sign_negative() {
            -abs
        } else {
            abs
        }
    };
    let rem_q = quantize_step_qty(rem_delta, base_req.step_size).unwrap_or(Decimal::ZERO);
    let rem_pos = signed_rem_pos(effective_qty);
    let rem_req = SlicePlanRequest {
        total_qty: rem_q,
        leg_pos: rem_pos,
        ..base_req
    };
    if rem_q > Decimal::ZERO && is_request_completable(rem_req) {
        return effective_qty;
    }
    let Ok(rem_bounds) = compute_slice_bounds(rem_req) else {
        return effective_qty;
    };
    let Some(target_rem_steps) = min_completable_steps_at_or_above(
        rem_bounds.total_steps,
        rem_bounds.max_steps,
        rem_bounds.min_partial_steps,
        rem_bounds.min_final_steps,
    ) else {
        return effective_qty;
    };
    let Some(target_rem) = Decimal::from(target_rem_steps).checked_mul(base_req.step_size) else {
        return effective_qty;
    };
    if reducible_abs <= target_rem {
        return effective_qty;
    }
    let stepped =
        quantize_step_qty(reducible_abs - target_rem, base_req.step_size).unwrap_or(Decimal::ZERO);
    if stepped <= Decimal::ZERO || stepped >= effective_qty {
        return effective_qty;
    }
    let step_req = SlicePlanRequest {
        total_qty: stepped,
        ..base_req
    };
    let new_rem_pos = signed_rem_pos(stepped);
    let new_rem_q = quantize_step_qty(
        (reducible_abs - stepped).max(Decimal::ZERO),
        base_req.step_size,
    )
    .unwrap_or(Decimal::ZERO);
    let new_rem_req = SlicePlanRequest {
        total_qty: new_rem_q,
        leg_pos: new_rem_pos,
        ..base_req
    };
    if plan_cap_compliant_slices(step_req).is_ok_and(|p| p.complete)
        && new_rem_q > Decimal::ZERO
        && is_request_completable(new_rem_req)
    {
        stepped
    } else {
        effective_qty
    }
}

/// Build a bounded descending list of `shared_step`-aligned step-down candidates strictly below
/// `qty`, jumping directly to `cap_bound` (O(1)) and including any remainder-preserving exit
/// target `inv_min - min_rem`.
pub(super) fn build_pair_step_down_candidates(
    qty: Decimal,
    shared_step: Decimal,
    cap_bound: Decimal,
    exit_remainder_target: Option<Decimal>,
) -> Vec<Decimal> {
    let mut candidates = Vec::with_capacity(10);
    for start in [qty - shared_step, cap_bound] {
        let mut c = start;
        for _ in 0..4 {
            if c <= Decimal::ZERO {
                break;
            }
            if c < qty && !candidates.contains(&c) {
                candidates.push(c);
            }
            match c.checked_sub(shared_step) {
                Some(next) => c = next,
                None => break,
            }
        }
    }
    if let Some(stepped) = exit_remainder_target
        && stepped > Decimal::ZERO
        && stepped < qty
        && !candidates.contains(&stepped)
    {
        candidates.push(stepped);
    }
    candidates.sort_by(|a, b| b.cmp(a));
    candidates
}
