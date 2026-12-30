//! Pre-leg-1 economics only. Once inventory exists, the hedge and recovery must remain available.
use super::{LegRole, PairBasisConfig, PairLimitContext};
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

impl PairBasisConfig {
    /// Quantize the second leg first. Only tighten the first leg, preserving both original
    /// protective limits. A non-crossing order is not an admissible opening IOC.
    pub(super) fn bounded_entry_limits(
        &self,
        ctx: PairLimitContext<'_>,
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
        let mut bound = second_px.checked_mul(numerator)?.checked_div(denominator)?;
        // A repeating decimal quotient may round in the adverse direction on a venue
        // without a price grid. Move one representable unit inward before quantization.
        if !factors.covers(first_buy, bound, second_px)? {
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
            || second_px <= Decimal::ZERO
            || tighter(first_buy, first_px, limit) != first_px
            || tighter(!first_buy, second_px, second_static) != second_px
            || !factors.covers(first_buy, first_px, second_px)?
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
