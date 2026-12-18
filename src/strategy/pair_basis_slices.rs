//! Pure step-aligned, position-aware order slicing and venue-legality verification for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::quantize_step_qty;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

pub(in crate::strategy::pair_basis::exec) const MAX_CAP_COMPLIANT_SLICES: usize = 16;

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
        loop {
            let q = Decimal::from(s)
                .checked_mul(step_size)
                .ok_or("min_slice_floor_overflow")?;
            if q >= min_order_size {
                break;
            }
            s = s.checked_add(1).ok_or("min_slice_floor_overflow")?;
        }
        while s > 1
            && Decimal::from(s - 1)
                .checked_mul(step_size)
                .is_some_and(|q| q >= min_order_size)
        {
            s -= 1;
        }
        s
    } else {
        1
    };
    let notional_steps = if min_order_notional_usd > 0.0 {
        let min_ntl =
            Decimal::from_f64_retain(min_order_notional_usd).ok_or("invalid_cap_slice_inputs")?;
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
        loop {
            let qty = Decimal::from(s)
                .checked_mul(step_size)
                .ok_or("min_slice_floor_overflow")?;
            let ntl = qty
                .checked_mul(min_notional_px_usd)
                .ok_or("min_slice_floor_overflow")?;
            if ntl >= min_ntl {
                break;
            }
            s = s.checked_add(1).ok_or("min_slice_floor_overflow")?;
        }
        while s > 1
            && Decimal::from(s - 1)
                .checked_mul(step_size)
                .and_then(|qty| qty.checked_mul(min_notional_px_usd))
                .is_some_and(|ntl| ntl >= min_ntl)
        {
            s -= 1;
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
    let Some(cap) = Decimal::from_f64_retain(req.max_order_usd).filter(|c| *c > Decimal::ZERO)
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
        let Some(min_ntl) = Decimal::from_f64_retain(req.min_order_notional_usd) else {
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

/// Compute step-aligned, venue-legal order slices for `req.total_qty` such that EVERY emitted
/// slice obeys `slice_qty * cap_px_usd <= max_order_usd` and venue minimum lot/notional rules
/// under the actual remaining position.
///
/// Full-close exemptions (`min_order_notional_usd`, plus `min_order_size` when
/// `full_close_min_size_exempt` is true) apply ONLY to a final slice that brings `leg_pos` to
/// exact zero (`reduce_only && total_qty == leg_pos.abs()`). Returns `complete = true` iff a
/// complete legal partition exists within [`MAX_CAP_COMPLIANT_SLICES`]; otherwise returns the
/// maximal legal prefix (`complete = false`) or `Err` when zero legal slices exist.
pub(in crate::strategy::pair_basis::exec) fn plan_cap_compliant_slices(
    req: SlicePlanRequest,
) -> std::result::Result<SlicePlan, &'static str> {
    if req.total_qty <= Decimal::ZERO
        || req.cap_px_usd <= Decimal::ZERO
        || req.min_notional_px_usd <= Decimal::ZERO
        || req.step_size <= Decimal::ZERO
        || req.min_order_size < Decimal::ZERO
        || req.total_qty.checked_rem(req.step_size) != Some(Decimal::ZERO)
    {
        return Err("invalid_cap_slice_inputs");
    }
    let Some(cap) = Decimal::from_f64_retain(req.max_order_usd)
        .filter(|c| req.max_order_usd.is_finite() && *c > Decimal::ZERO)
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
    if req
        .total_qty
        .checked_mul(req.cap_px_usd)
        .is_some_and(|notional| notional <= cap)
    {
        if total_steps < min_final_steps {
            return Err("no_feasible_cap_compliant_slice");
        }
        return Ok(SlicePlan {
            slices: vec![req.total_qty.normalize()],
            complete: true,
        });
    }
    let raw_max = cap
        .checked_div(req.cap_px_usd)
        .ok_or("invalid_cap_slice_inputs")?;
    let mut max_slice =
        quantize_step_qty(raw_max, req.step_size).map_err(|_| "invalid_cap_slice_step")?;
    while max_slice > Decimal::ZERO
        && max_slice
            .checked_mul(req.cap_px_usd)
            .is_none_or(|notional| notional > cap)
    {
        max_slice = (max_slice - req.step_size).max(Decimal::ZERO);
    }
    while let Some(next) = max_slice.checked_add(req.step_size)
        && next.checked_mul(req.cap_px_usd).is_some_and(|n| n <= cap)
    {
        max_slice = next;
    }
    let max_steps = if max_slice > Decimal::ZERO {
        max_slice
            .checked_div(req.step_size)
            .and_then(|q| q.trunc().to_u128())
            .unwrap_or(0)
    } else {
        0
    };
    if max_steps == 0 {
        return Err("single_step_exceeds_max_order_usd");
    }
    if max_steps < min_partial_steps {
        return Err("no_feasible_cap_compliant_slice");
    }
    let needed = total_steps.div_ceil(max_steps);
    let can_complete = needed <= (MAX_CAP_COMPLIANT_SLICES as u128)
        && needed
            .saturating_sub(1)
            .checked_mul(min_partial_steps)
            .and_then(|lead_min| lead_min.checked_add(min_final_steps))
            .is_some_and(|min_total| min_total <= total_steps);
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
    let prefix_count_u128 = (total_steps / min_partial_steps).min(MAX_CAP_COMPLIANT_SLICES as u128);
    if prefix_count_u128 == 0 {
        return Err("no_feasible_cap_compliant_slice");
    }
    let prefix_count =
        usize::try_from(prefix_count_u128).expect("prefix_count <= MAX_CAP_COMPLIANT_SLICES");
    let cover_steps = total_steps.min(prefix_count_u128.saturating_mul(max_steps));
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
    let scale = if leg == LegRole::Primary && primary_price_scale > Decimal::ZERO {
        primary_price_scale
    } else {
        Decimal::ONE
    };
    let cap_px_usd = wire_px * scale;
    let min_notional_px_usd = wire_px.min(cap_px_usd);
    (cap_px_usd, min_notional_px_usd)
}
