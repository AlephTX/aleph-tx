//! Pre-leg-1 economics only. Once inventory exists, the hedge and recovery must remain available.
use super::{LegRole, PairBasisConfig, PairLimitContext};
use crate::strategy::basis_core::exit_sizing::l2::book_crossing_vwap_within_limit;
use crate::strategy::basis_core::{NormalizedLegBook, quantize_shared_step_qty, shared_step_lcm};
use crate::strategy::oneleg::MAX_EDGE_BOUNDED_LEG1_SLIP_BPS;
use rust_decimal::{Decimal, prelude::FromPrimitive};

const BPS: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);

/// Cash per native price unit, in a common quote currency and scaled by 10,000.
/// For equal paired quantity, Q cancels. Reserve two taker fees per leg at that leg's
/// entry notional. This does not promise an exit price or cover funding and orphan risk.
struct EntryFactors {
    buy: Decimal,
    sell: Decimal,
}

impl EntryFactors {
    fn from_params(
        cfg: &PairBasisConfig,
        direction_primary_buy: bool,
        primary_price_scale: Decimal,
    ) -> Option<Self> {
        let fx = primary_price_scale;
        let floor = Decimal::from_f64(cfg.leg1_edge_bounded_min_net_bps?)?;
        let primary = Decimal::from_f64(cfg.primary.taker_fee_bps)?;
        let hedge = Decimal::from_f64(cfg.hedge.taker_fee_bps)?;
        if fx <= Decimal::ZERO || primary.is_sign_negative() || hedge.is_sign_negative() {
            return None;
        }
        let (buy_fee, sell_fee, buy_fx, sell_fx) = if direction_primary_buy {
            (primary, hedge, fx, Decimal::ONE)
        } else {
            (hedge, primary, Decimal::ONE, fx)
        };
        let sell = BPS.checked_sub(sell_fee.checked_mul(Decimal::TWO)?)?;
        // Preserve the old non-negative gross hurdle even if the configured floor is negative.
        let buy = BPS
            .checked_add(buy_fee.checked_mul(Decimal::TWO)?)?
            .checked_add(floor)?
            .max(sell);
        let buy = buy.checked_mul(buy_fx)?;
        let sell = sell.checked_mul(sell_fx)?;
        (buy > Decimal::ZERO && sell > Decimal::ZERO).then_some(Self { buy, sell })
    }

    fn new(cfg: &PairBasisConfig, ctx: PairLimitContext<'_>) -> Option<Self> {
        Self::from_params(cfg, ctx.direction_primary_buy, ctx.primary_price_scale)
    }

    fn covers(&self, first_buy: bool, first: Decimal, second: Decimal) -> Option<bool> {
        let (buy, sell) = if first_buy {
            (first, second)
        } else {
            (second, first)
        };
        let debit = buy.checked_mul(self.buy)?;
        let credit = sell.checked_mul(self.sell)?;
        Some(debit > Decimal::ZERO && credit >= debit)
    }
}

fn tighter(buy: bool, x: Decimal, y: Decimal) -> Decimal {
    if buy { x.min(y) } else { x.max(y) }
}

fn compute_second_ref(
    cfg: &PairBasisConfig,
    raw_second_book: Option<&NormalizedLegBook>,
    second_buy: bool,
    second_px: Decimal,
    planned_qty: Option<Decimal>,
) -> Option<Decimal> {
    let Some(reserve_bps) = cfg.leg2_entry_slip_reserve_bps else {
        return Some(second_px);
    };
    let book = raw_second_book?;
    let anchor = if let Some(q) = planned_qty.filter(|q| *q > Decimal::ZERO) {
        book_crossing_vwap_within_limit(book, second_buy, Some(second_px), q)?
    } else {
        if book.bid_px <= Decimal::ZERO || book.ask_px <= book.bid_px {
            return None;
        }
        let touch = if second_buy { book.ask_px } else { book.bid_px };
        if touch <= Decimal::ZERO || tighter(second_buy, touch, second_px) != touch {
            return None;
        }
        touch
    };
    let res = Decimal::from_f64(reserve_bps)?.checked_div(BPS)?;
    let mult = if second_buy {
        Decimal::ONE + res
    } else {
        Decimal::ONE - res
    };
    let raw_ref = anchor.checked_mul(mult)?;
    (raw_ref > Decimal::ZERO).then_some(tighter(second_buy, raw_ref, second_px))
}

impl PairBasisConfig {
    /// Quantize the second leg first. Only tighten the first leg, preserving both original
    /// protective limits. A non-crossing order is not an admissible opening IOC.
    pub(super) fn bounded_entry_limits(
        &self,
        ctx: PairLimitContext<'_>,
        quantize: impl Fn(LegRole, Decimal, bool) -> Option<Decimal>,
    ) -> Option<(Decimal, Decimal)> {
        self.bounded_entry_limits_inner(ctx, None, None, quantize)
    }

    /// Quantize Leg-2 at its emergency protective limit, anchor Leg-1's economic bound against
    /// `L2_VWAP(raw_second_book, planned_qty) ± leg2_entry_slip_reserve_bps` (or full `second_px`
    /// when `leg2_entry_slip_reserve_bps` is `None`), and verify both legs stay marketable.
    pub(crate) fn bounded_entry_limits_for_qty(
        &self,
        ctx: PairLimitContext<'_>,
        raw_second_book: &NormalizedLegBook,
        planned_qty: Option<Decimal>,
        quantize: impl Fn(LegRole, Decimal, bool) -> Option<Decimal>,
    ) -> Option<(Decimal, Decimal)> {
        self.bounded_entry_limits_inner(ctx, Some(raw_second_book), planned_qty, quantize)
    }

    /// Zero-alloc O(1) bounded entry pricing with a 1-step Leg-2 L1 size fallback: when wide
    /// multi-level `plan_qty` walks Leg-2 L2 and trips the entry floor, retries once at
    /// `quantize_shared_step(plan_qty.min(second_l1_sz))` so profitable L1 fills are not dropped.
    pub(crate) fn bounded_entry_limits_with_l1_fallback(
        &self,
        ctx: PairLimitContext<'_>,
        raw_second_book: &NormalizedLegBook,
        plan_qty: Decimal,
        quantize: impl Fn(LegRole, Decimal, bool) -> Option<Decimal>,
    ) -> Option<(Decimal, Decimal, Decimal)> {
        if let Some((p, h)) =
            self.bounded_entry_limits_for_qty(ctx, raw_second_book, Some(plan_qty), &quantize)
        {
            return Some((p, h, plan_qty));
        }
        if self.leg2_entry_slip_reserve_bps.is_none() || plan_qty <= Decimal::ZERO {
            return None;
        }
        let primary_first = ctx.first_leg == LegRole::Primary;
        let second_buy = !(primary_first == ctx.direction_primary_buy);
        let l1_sz = if second_buy {
            raw_second_book.ask_sz
        } else {
            raw_second_book.bid_sz
        };
        if l1_sz <= Decimal::ZERO || l1_sz >= plan_qty {
            return None;
        }
        let l1_qty =
            quantize_shared_step_qty(l1_sz, self.primary.step_size, self.hedge.step_size).ok()?;
        if l1_qty <= Decimal::ZERO || l1_qty >= plan_qty {
            return None;
        }
        let (p, h) =
            self.bounded_entry_limits_for_qty(ctx, raw_second_book, Some(l1_qty), quantize)?;
        Some((p, h, l1_qty))
    }

    fn bounded_entry_limits_inner(
        &self,
        ctx: PairLimitContext<'_>,
        raw_second_book: Option<&NormalizedLegBook>,
        planned_qty: Option<Decimal>,
        quantize: impl Fn(LegRole, Decimal, bool) -> Option<Decimal>,
    ) -> Option<(Decimal, Decimal)> {
        let factors = EntryFactors::new(self, ctx)?;
        let first = ctx.first_leg;
        let primary_first = first == LegRole::Primary;
        let first_buy = primary_first == ctx.direction_primary_buy;
        let (first_static, second_static) = if primary_first {
            (ctx.primary_native_limit, ctx.hedge_native_limit)
        } else {
            (ctx.hedge_native_limit, ctx.primary_native_limit)
        };
        let second_px = quantize(first.other(), second_static, !first_buy)?;
        if second_px <= Decimal::ZERO || tighter(!first_buy, second_px, second_static) != second_px
        {
            return None;
        }
        let second_ref =
            compute_second_ref(self, raw_second_book, !first_buy, second_px, planned_qty)?;
        let first_touch = if primary_first {
            if first_buy {
                ctx.eval_primary.ask_px
            } else {
                ctx.eval_primary.bid_px
            }
        } else if first_buy {
            ctx.hedge_book.ask_px
        } else {
            ctx.hedge_book.bid_px
        };
        let first_scale = if primary_first {
            ctx.primary_price_scale
        } else {
            Decimal::ONE
        };
        let cap = Decimal::from_f64(MAX_EDGE_BOUNDED_LEG1_SLIP_BPS)?.checked_div(BPS)?;
        let slip = if first_buy {
            Decimal::ONE + cap
        } else {
            Decimal::ONE - cap
        };
        let max_move = first_touch.checked_mul(slip)?.checked_div(first_scale)?;
        let (numerator, denominator) = if first_buy {
            (factors.sell, factors.buy)
        } else {
            (factors.buy, factors.sell)
        };
        let mut bound = second_ref
            .checked_mul(numerator)?
            .checked_div(denominator)?;
        // A repeating decimal quotient may round in the adverse direction on a venue
        // without a price grid. Move one representable unit inward before quantization.
        if !factors.covers(first_buy, bound, second_ref)? {
            bound.rescale(Decimal::MAX_SCALE);
            let unit = Decimal::new(1, bound.scale());
            bound = if first_buy {
                bound.checked_sub(unit)?
            } else {
                bound.checked_add(unit)?
            };
        }
        let limit = tighter(first_buy, tighter(first_buy, bound, first_static), max_move);
        let first_px = quantize(first, limit, first_buy)?;
        if first_px <= Decimal::ZERO
            || tighter(first_buy, first_px, limit) != first_px
            || !factors.covers(first_buy, first_px, second_ref)?
        {
            return None;
        }
        let (primary, hedge) = if primary_first {
            (first_px, second_px)
        } else {
            (second_px, first_px)
        };
        let common = primary.checked_mul(ctx.primary_price_scale)?;
        let marketable = if ctx.direction_primary_buy {
            common >= ctx.eval_primary.ask_px && hedge <= ctx.hedge_book.bid_px
        } else {
            common <= ctx.eval_primary.bid_px && hedge >= ctx.hedge_book.ask_px
        };
        marketable.then_some((primary, hedge))
    }

    /// Pre-dispatch guard check for decoupled `leg2_entry_slip_reserve_bps`: verify `first_wire_px`
    /// still covers `leg1_edge_bounded_min_net_bps` against the fresh Leg-2 SHM book & fresh FX.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn entry_wire_covers_second_book_ref(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        primary_price_scale: Decimal,
        first_wire_px: Decimal,
        second_wire_px: Decimal,
        fresh_second_raw: &NormalizedLegBook,
        qty: Decimal,
    ) -> Option<bool> {
        if self.leg1_edge_bounded_min_net_bps.is_none()
            || self.leg2_entry_slip_reserve_bps.is_none()
        {
            return Some(true);
        }
        if first_wire_px <= Decimal::ZERO || second_wire_px <= Decimal::ZERO || qty <= Decimal::ZERO
        {
            return None;
        }
        let direction_primary_buy = (first_leg == LegRole::Primary) == first_buy;
        let factors = EntryFactors::from_params(self, direction_primary_buy, primary_price_scale)?;
        let fresh_ref = compute_second_ref(
            self,
            Some(fresh_second_raw),
            !first_buy,
            second_wire_px,
            Some(qty),
        )?;
        factors.covers(first_buy, first_wire_px, fresh_ref)
    }

    /// Conservative safe entry quantity capped by `leg2_liquidity_guard` coverage ratio.
    pub(crate) fn safe_leg2_guarded_qty(
        &self,
        second_visible_qty: Decimal,
        req_ratio: f64,
    ) -> Decimal {
        let Some(ratio_dec) = Decimal::from_f64_retain(req_ratio).filter(|r| *r >= Decimal::ONE)
        else {
            return Decimal::ZERO;
        };
        let Some(raw_safe) = second_visible_qty.checked_div(ratio_dec) else {
            return Decimal::ZERO;
        };
        if raw_safe <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        let Ok(mut q) =
            quantize_shared_step_qty(raw_safe, self.primary.step_size, self.hedge.step_size)
        else {
            return Decimal::ZERO;
        };
        if q > Decimal::ZERO
            && q.checked_mul(ratio_dec)
                .is_none_or(|need| need > second_visible_qty)
        {
            let Ok(step) = shared_step_lcm(self.primary.step_size, self.hedge.step_size) else {
                return Decimal::ZERO;
            };
            q = (q - step).max(Decimal::ZERO);
        }
        q
    }

    /// Worst Leg-2 native price still satisfying `leg1_edge_bounded_min_net_bps` given a realized
    /// Leg-1 native fill price (`leg1_fill_px`). Returns `None` if unbounded, invalid, or overflow.
    pub(super) fn entry_leg2_adverse_bound(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        primary_price_scale: Decimal,
        leg1_fill_px: Decimal,
    ) -> Option<Decimal> {
        if leg1_fill_px <= Decimal::ZERO {
            return None;
        }
        let direction_primary_buy = (first_leg == LegRole::Primary) == first_buy;
        let factors = EntryFactors::from_params(self, direction_primary_buy, primary_price_scale)?;
        let second_buy = !first_buy;
        // Require `sell_px * factors.sell >= buy_px * factors.buy`:
        // - If `second_buy` (`first_buy == false`): `second_px <= leg1_fill_px * sell / buy`
        // - If `!second_buy` (`first_buy == true`): `second_px >= leg1_fill_px * buy / sell`
        let (num, den) = if second_buy {
            (factors.sell, factors.buy)
        } else {
            (factors.buy, factors.sell)
        };
        let mut bound = leg1_fill_px.checked_mul(num)?.checked_div(den)?;
        if bound <= Decimal::ZERO {
            return None;
        }
        if !factors.covers(first_buy, leg1_fill_px, bound)? {
            bound.rescale(Decimal::MAX_SCALE);
            let unit = Decimal::new(1, bound.scale());
            bound = if second_buy {
                bound.checked_sub(unit)?
            } else {
                bound.checked_add(unit)?
            };
        }
        (bound > Decimal::ZERO && factors.covers(first_buy, leg1_fill_px, bound)?).then_some(bound)
    }

    /// Verify that a quantized Leg-2 wire price still satisfies `leg1_edge_bounded_min_net_bps`
    /// against `leg1_fill_px`.
    pub(super) fn entry_limits_cover_floor(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        primary_price_scale: Decimal,
        leg1_fill_px: Decimal,
        second_wire_px: Decimal,
    ) -> Option<bool> {
        if leg1_fill_px <= Decimal::ZERO || second_wire_px <= Decimal::ZERO {
            return None;
        }
        let direction_primary_buy = (first_leg == LegRole::Primary) == first_buy;
        let factors = EntryFactors::from_params(self, direction_primary_buy, primary_price_scale)?;
        factors.covers(first_buy, leg1_fill_px, second_wire_px)
    }
}
