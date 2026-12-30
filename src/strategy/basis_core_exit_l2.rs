//! Multi-level L2 crossing-VWAP helpers and decision-time voluntary-exit prefix clipping.
//!
//! Mandatory risk exits (`timed_out`, `forced_residual_exit`, and Priority 0 single-leg
//! reductions) NEVER invoke [`clip_voluntary_exit_l2_vwap`] and remain 100% exempt.

use super::{
    Decimal, NormalizedLegBook, ToPrimitive, conservative_exit_notional_px,
    quantize_shared_step_qty,
};
use crate::strategy::basis_core::shared_step_lcm;
use rust_decimal::RoundingStrategy;

/// Compute the size-weighted crossing VWAP for `qty` across displayed L2 levels on `book`
/// (`asks` when `is_buy`, `bids` when `!is_buy`), optionally bounded by `limit_price`.
/// Fails closed (`None`) on non-positive/crossed BBO, insufficient cumulative depth, out-of-order
/// or BBO-violating L2 levels, or decimal overflow.
pub(crate) fn book_crossing_vwap_within_limit(
    book: &NormalizedLegBook,
    is_buy: bool,
    limit_price: Option<Decimal>,
    qty: Decimal,
) -> Option<Decimal> {
    if qty <= Decimal::ZERO || book.bid_px <= Decimal::ZERO || book.ask_px <= book.bid_px {
        return None;
    }
    let within_limit = |px: Decimal| -> bool {
        limit_price.is_none_or(|lim| if is_buy { px <= lim } else { px >= lim })
    };
    let levels = if is_buy { &book.asks } else { &book.bids };
    if levels.is_empty() {
        let (touch_px, touch_sz) = if is_buy {
            (book.ask_px, book.ask_sz)
        } else {
            (book.bid_px, book.bid_sz)
        };
        return (touch_px > Decimal::ZERO && touch_sz >= qty && within_limit(touch_px))
            .then_some(touch_px);
    }
    let mut remaining = qty;
    let mut notional = Decimal::ZERO;
    let mut consumed = 0usize;
    let mut prev_px: Option<Decimal> = None;
    for &(px, sz) in levels {
        if px <= Decimal::ZERO || sz <= Decimal::ZERO {
            continue;
        }
        if is_buy {
            if px < book.ask_px || prev_px.is_some_and(|prev| px < prev) {
                return None;
            }
        } else if px > book.bid_px || prev_px.is_some_and(|prev| px > prev) {
            return None;
        }
        if !within_limit(px) {
            break;
        }
        prev_px = Some(px);
        let take = remaining.min(sz);
        consumed += 1;
        if consumed == 1 && take == qty {
            return Some(px);
        }
        notional = notional.checked_add(take.checked_mul(px)?)?;
        remaining -= take;
        if remaining.is_zero() {
            return notional.checked_div(qty);
        }
    }
    None
}

/// Verify displayed L2 levels do not violate BBO ordering or monotonicity on either side.
pub(crate) fn book_l2_order_valid(book: &NormalizedLegBook) -> bool {
    let mut prev_bid: Option<Decimal> = None;
    for &(px, sz) in &book.bids {
        if px <= Decimal::ZERO || sz <= Decimal::ZERO {
            continue;
        }
        if px > book.bid_px || prev_bid.is_some_and(|prev| px > prev) {
            return false;
        }
        prev_bid = Some(px);
    }
    let mut prev_ask: Option<Decimal> = None;
    for &(px, sz) in &book.asks {
        if px <= Decimal::ZERO || sz <= Decimal::ZERO {
            continue;
        }
        if px < book.ask_px || prev_ask.is_some_and(|prev| px < prev) {
            return false;
        }
        prev_ask = Some(px);
    }
    true
}

/// Compute the paired L2 crossing VWAP edge (bps) after validating full-book L2 monotonicity on
/// both legs (`bids` and `asks`).
pub(crate) fn pair_crossing_vwap_edge_bps_checked(
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    qty: Decimal,
) -> Option<f64> {
    if !book_l2_order_valid(primary) || !book_l2_order_valid(hedge) {
        return None;
    }
    pair_crossing_vwap_edge_bps(
        primary,
        hedge,
        direction_primary_buy,
        primary_limit_px,
        hedge_limit_px,
        qty,
    )
}

/// Compute the paired L2 crossing VWAP edge (bps) for `qty` across `(primary, hedge)` within
/// `(primary_limit_px, hedge_limit_px)` using the exact `BasisCoreEngine` close-edge formula.
pub(crate) fn pair_crossing_vwap_edge_bps(
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    qty: Decimal,
) -> Option<f64> {
    let p_vwap = book_crossing_vwap_within_limit(
        primary,
        direction_primary_buy,
        Some(primary_limit_px),
        qty,
    )?
    .to_f64()?;
    let h_vwap =
        book_crossing_vwap_within_limit(hedge, !direction_primary_buy, Some(hedge_limit_px), qty)?
            .to_f64()?;
    if !(p_vwap.is_finite() && h_vwap.is_finite() && p_vwap > 0.0 && h_vwap > 0.0) {
        return None;
    }
    let edge = if direction_primary_buy {
        (h_vwap / p_vwap - 1.0) * 1e4
    } else {
        (p_vwap / h_vwap - 1.0) * 1e4
    };
    edge.is_finite().then_some(edge)
}

fn min_notional_qty_ceil(min_notional_usd: f64, cons_px: Decimal, step: Decimal) -> Decimal {
    if !min_notional_usd.is_finite() {
        return Decimal::MAX;
    }
    if min_notional_usd <= 0.0 || step <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    if cons_px <= Decimal::ZERO {
        return Decimal::MAX;
    }
    let Some(min_usd) = Decimal::from_f64_retain(min_notional_usd) else {
        return Decimal::MAX;
    };
    let Some(denom) = cons_px.checked_mul(step) else {
        return Decimal::MAX;
    };
    if denom <= Decimal::ZERO {
        return Decimal::MAX;
    }
    let Some(raw_units) = min_usd.checked_div(denom) else {
        return Decimal::MAX;
    };
    let units = raw_units
        .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
        .max(Decimal::ONE);
    let Some(mut q) = units.checked_mul(step).map(|v| v.normalize()) else {
        return Decimal::MAX;
    };
    if q <= Decimal::ZERO {
        return Decimal::MAX;
    }
    if q.checked_mul(cons_px)
        .and_then(|v| v.to_f64())
        .is_some_and(|ntl| ntl < min_notional_usd)
    {
        q = q.checked_add(step).unwrap_or(Decimal::MAX);
    }
    q
}

/// Find the maximal L2 prefix `<= max_qty` across `(primary, hedge)` within `(primary_limit_px,
/// hedge_limit_px)` whose cumulative crossing VWAP clears `eff_exit_bp`. Fails closed (`0`) on
/// non-positive/crossed BBO or BBO-violating / out-of-order L2 levels.
fn max_profitable_vwap_prefix_raw(
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    max_qty: Decimal,
    eff_exit_bp: f64,
) -> Option<Decimal> {
    if max_qty <= Decimal::ZERO
        || !eff_exit_bp.is_finite()
        || primary.bid_px <= Decimal::ZERO
        || primary.ask_px <= primary.bid_px
        || hedge.bid_px <= Decimal::ZERO
        || hedge.ask_px <= hedge.bid_px
    {
        return None;
    }
    let p_fallback = if direction_primary_buy {
        [(primary.ask_px, primary.ask_sz)]
    } else {
        [(primary.bid_px, primary.bid_sz)]
    };
    let h_fallback = if direction_primary_buy {
        [(hedge.bid_px, hedge.bid_sz)]
    } else {
        [(hedge.ask_px, hedge.ask_sz)]
    };
    let p_levels: &[(Decimal, Decimal)] = if direction_primary_buy {
        if primary.asks.is_empty() {
            &p_fallback
        } else {
            &primary.asks
        }
    } else if primary.bids.is_empty() {
        &p_fallback
    } else {
        &primary.bids
    };
    let h_levels: &[(Decimal, Decimal)] = if direction_primary_buy {
        if hedge.bids.is_empty() {
            &h_fallback
        } else {
            &hedge.bids
        }
    } else if hedge.asks.is_empty() {
        &h_fallback
    } else {
        &hedge.asks
    };

    let ratio = 1.0 + eff_exit_bp / 10_000.0;
    let mut pi = 0usize;
    let mut hi = 0usize;
    let mut p_rem = Decimal::ZERO;
    let mut h_rem = Decimal::ZERO;
    let mut p_px = Decimal::ZERO;
    let mut h_px = Decimal::ZERO;
    let mut prev_p: Option<Decimal> = None;
    let mut prev_h: Option<Decimal> = None;
    let mut cum_qty = Decimal::ZERO;
    let mut cum_p_ntl = 0.0_f64;
    let mut cum_h_ntl = 0.0_f64;

    while cum_qty < max_qty {
        while p_rem <= Decimal::ZERO && pi < p_levels.len() {
            let (px, sz) = p_levels[pi];
            pi += 1;
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                continue;
            }
            if direction_primary_buy {
                if px < primary.ask_px || prev_p.is_some_and(|prev| px < prev) {
                    return None;
                }
                if px > primary_limit_px {
                    pi = p_levels.len();
                    break;
                }
            } else {
                if px > primary.bid_px || prev_p.is_some_and(|prev| px > prev) {
                    return None;
                }
                if px < primary_limit_px {
                    pi = p_levels.len();
                    break;
                }
            }
            prev_p = Some(px);
            p_px = px;
            p_rem = sz;
        }
        while h_rem <= Decimal::ZERO && hi < h_levels.len() {
            let (px, sz) = h_levels[hi];
            hi += 1;
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                continue;
            }
            if direction_primary_buy {
                if px > hedge.bid_px || prev_h.is_some_and(|prev| px > prev) {
                    return None;
                }
                if px < hedge_limit_px {
                    hi = h_levels.len();
                    break;
                }
            } else {
                if px < hedge.ask_px || prev_h.is_some_and(|prev| px < prev) {
                    return None;
                }
                if px > hedge_limit_px {
                    hi = h_levels.len();
                    break;
                }
            }
            prev_h = Some(px);
            h_px = px;
            h_rem = sz;
        }
        if p_rem <= Decimal::ZERO || h_rem <= Decimal::ZERO {
            break;
        }
        let take = p_rem.min(h_rem).min(max_qty - cum_qty);
        let (Some(take_f), Some(p_f), Some(h_f)) = (take.to_f64(), p_px.to_f64(), h_px.to_f64())
        else {
            return None;
        };
        if !(take_f.is_finite()
            && p_f.is_finite()
            && h_f.is_finite()
            && take_f > 0.0
            && p_f > 0.0
            && h_f > 0.0)
        {
            return None;
        }
        if ratio <= 0.0 {
            cum_qty += take;
            cum_p_ntl += take_f * p_f;
            cum_h_ntl += take_f * h_f;
            p_rem -= take;
            h_rem -= take;
            continue;
        }
        let s0 = if direction_primary_buy {
            cum_h_ntl - ratio * cum_p_ntl
        } else {
            cum_p_ntl - ratio * cum_h_ntl
        };
        let delta = if direction_primary_buy {
            h_f - ratio * p_f
        } else {
            p_f - ratio * h_f
        };
        let s1 = s0 + take_f * delta;
        if s1.is_finite() && s1 >= 0.0 {
            cum_qty += take;
            cum_p_ntl += take_f * p_f;
            cum_h_ntl += take_f * h_f;
            p_rem -= take;
            h_rem -= take;
        } else {
            if s0 > 0.0 && delta < 0.0 {
                let x_star = (s0 / (-delta)).clamp(0.0, take_f);
                if let Some(x_dec) = Decimal::from_f64_retain(x_star) {
                    cum_qty = (cum_qty + x_dec).min(max_qty);
                }
            }
            break;
        }
    }
    Some(cum_qty)
}

impl super::BasisCoreEngine {
    /// Clip a voluntary (`!timed_out && !forced_residual_exit`) paired exit `max_close` to the
    /// maximal L2 prefix whose crossing VWAP clears `eff_exit_bp`, ensuring any non-zero leftover
    /// position satisfies both `min_order_size` and `min_order_notional_usd` on both legs.
    ///
    /// Preserves `max_close` bit-for-bit on L1-only books and deep L2 books whose full `max_close`
    /// VWAP already clears `eff_exit_bp`.
    pub(super) fn clip_voluntary_exit_l2_vwap(
        &self,
        max_close: Decimal,
        eff_exit_bp: f64,
        direction_primary_buy: bool,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        limits: (Decimal, Decimal),
    ) -> Decimal {
        let (primary, hedge) = books;
        let (primary_limit_px, hedge_limit_px) = limits;
        let (inv_primary, inv_hedge, dust_qty, constraints) = (
            self.inv_primary,
            self.inv_hedge,
            self.dust_qty,
            &self.constraints,
        );
        if max_close <= Decimal::ZERO || !eff_exit_bp.is_finite() {
            return Decimal::ZERO;
        }
        if pair_crossing_vwap_edge_bps(
            primary,
            hedge,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            max_close,
        )
        .is_some_and(|edge| edge >= eff_exit_bp)
        {
            return max_close;
        }
        let Some(raw_prefix) = max_profitable_vwap_prefix_raw(
            primary,
            hedge,
            direction_primary_buy,
            primary_limit_px,
            hedge_limit_px,
            max_close,
            eff_exit_bp,
        ) else {
            return Decimal::ZERO;
        };
        if raw_prefix <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let Ok(shared_step) =
            shared_step_lcm(constraints.primary_step_size, constraints.hedge_step_size)
        else {
            return Decimal::ZERO;
        };
        let mut cand = quantize_shared_step_qty(
            raw_prefix.min(max_close),
            constraints.primary_step_size,
            constraints.hedge_step_size,
        )
        .unwrap_or(Decimal::ZERO);
        // Exact Decimal VWAP guard against any 1-ULP float boundary round-up on `x_star`.
        while cand > Decimal::ZERO
            && !pair_crossing_vwap_edge_bps(
                primary,
                hedge,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                cand,
            )
            .is_some_and(|edge| edge >= eff_exit_bp)
        {
            cand = (cand - shared_step).max(Decimal::ZERO);
        }
        if cand <= dust_qty {
            return Decimal::ZERO;
        }

        // Remainder protection on L2-VWAP-clipped voluntary exits: when clipping reduces `max_close`
        // to a partial clip, any non-zero leftover must satisfy both `min_order_size` and
        // `min_order_notional_usd` on both legs under conservative exit pricing.
        let rem_p = (inv_primary.abs() - cand).max(Decimal::ZERO);
        let rem_h = (inv_hedge.abs() - cand).max(Decimal::ZERO);
        if rem_p <= dust_qty && rem_h <= dust_qty {
            return cand;
        }
        let (p_touch, h_touch) = if direction_primary_buy {
            (primary.ask_px, hedge.bid_px)
        } else {
            (primary.bid_px, hedge.ask_px)
        };
        let p_cons_px = conservative_exit_notional_px(primary.bid_px, p_touch, primary_limit_px);
        let h_cons_px = conservative_exit_notional_px(hedge.bid_px, h_touch, hedge_limit_px);
        let p_rem_min = constraints
            .primary_min_order_size
            .max(constraints.primary_step_size)
            .max(min_notional_qty_ceil(
                constraints.primary_min_order_notional_usd,
                p_cons_px,
                constraints.primary_step_size,
            ));
        let h_rem_min = constraints
            .hedge_min_order_size
            .max(constraints.hedge_step_size)
            .max(min_notional_qty_ceil(
                constraints.hedge_min_order_notional_usd,
                h_cons_px,
                constraints.hedge_step_size,
            ));

        let bad_p = rem_p > dust_qty && rem_p < p_rem_min;
        let bad_h = rem_h > dust_qty && rem_h < h_rem_min;
        if bad_p || bad_h {
            let mut target = cand;
            for _ in 0..2 {
                for (rem_min, leg_abs) in
                    [(p_rem_min, inv_primary.abs()), (h_rem_min, inv_hedge.abs())]
                {
                    let rem = leg_abs
                        .checked_sub(target)
                        .unwrap_or(Decimal::ZERO)
                        .max(Decimal::ZERO);
                    if rem > dust_qty && rem < rem_min {
                        target = target.min(
                            leg_abs
                                .checked_sub(rem_min)
                                .unwrap_or(Decimal::ZERO)
                                .max(Decimal::ZERO),
                        );
                    }
                }
            }
            if target <= Decimal::ZERO {
                return Decimal::ZERO;
            }
            cand = quantize_shared_step_qty(
                target,
                constraints.primary_step_size,
                constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO);
            if cand <= dust_qty {
                return Decimal::ZERO;
            }
            let final_rem_p = (inv_primary.abs() - cand).max(Decimal::ZERO);
            let final_rem_h = (inv_hedge.abs() - cand).max(Decimal::ZERO);
            if (final_rem_p > dust_qty && final_rem_p < p_rem_min)
                || (final_rem_h > dust_qty && final_rem_h < h_rem_min)
            {
                return Decimal::ZERO;
            }
            if !pair_crossing_vwap_edge_bps(
                primary,
                hedge,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                cand,
            )
            .is_some_and(|edge| edge >= eff_exit_bp)
            {
                return Decimal::ZERO;
            }
        }
        cand
    }
}

#[cfg(test)]
#[path = "basis_core_exit_l2_tests.rs"]
mod tests;
