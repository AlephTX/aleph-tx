use crate::{order_tracker::OrderSide, shm_reader::ShmBboMessage};

pub(super) fn local_reference_mid(
    bbo: &ShmBboMessage,
    tick_size: f64,
    fallback_spread_ticks: f64,
) -> f64 {
    if bbo.bid_price > 0.0 && bbo.ask_price > 0.0 {
        bbo.bid_price * 0.5 + bbo.ask_price * 0.5
    } else if bbo.bid_price > 0.0 {
        bbo.bid_price + (tick_size * fallback_spread_ticks)
    } else if bbo.ask_price > 0.0 {
        bbo.ask_price - (tick_size * fallback_spread_ticks)
    } else {
        0.0
    }
}

pub(super) fn cleanup_reference_mid(
    bbo: &ShmBboMessage,
    tick_size: f64,
    fallback_spread_ticks: f64,
) -> Option<f64> {
    let mid = local_reference_mid(bbo, tick_size, fallback_spread_ticks);
    if mid.is_finite() && mid > 0.0 {
        Some(mid)
    } else {
        None
    }
}

pub(super) fn fallback_bbo_prices(mid: f64, bbo: &ShmBboMessage, tick_size: f64) -> (f64, f64) {
    let bid_price = if bbo.bid_price > 0.0 {
        bbo.bid_price
    } else {
        mid - tick_size
    };
    let ask_price = if bbo.ask_price > 0.0 {
        bbo.ask_price
    } else {
        mid + tick_size
    };
    (bid_price, ask_price)
}

pub(super) fn effective_penny_ticks(
    base_penny_ticks: f64,
    as_score: f64,
    as_threshold: f64,
    inventory_urgency_ratio: f64,
) -> f64 {
    let mut extra_ticks = 0.0;
    if as_threshold > 0.0 && as_score > as_threshold {
        extra_ticks += ((as_score / as_threshold) - 1.0).clamp(0.0, 1.0);
    }
    extra_ticks += inventory_urgency_ratio.abs().clamp(0.0, 1.0) * 0.5;
    (base_penny_ticks + extra_ticks).clamp(1.0, base_penny_ticks.max(1.0) + 1.5)
}

pub(super) struct AnchorParams {
    pub raw_bid: f64,
    pub raw_ask: f64,
    pub bid_touch: f64,
    pub ask_touch: f64,
    pub tick_size: f64,
    pub penny_ticks: f64,
    pub inventory_urgency_ratio: f64,
}

pub(super) fn anchor_quotes_to_touch(params: &AnchorParams) -> (f64, f64) {
    const TICK_EPS: f64 = 1e-9;
    let tick = if params.tick_size.is_finite() && params.tick_size > 0.0 {
        params.tick_size
    } else {
        return (params.raw_bid, params.raw_ask);
    };
    let floor_tick = |px: f64| ((px / tick) + TICK_EPS).floor().max(1.0) * tick;
    let ceil_tick = |px: f64| ((px / tick) - TICK_EPS).ceil().max(1.0) * tick;

    if !params.raw_bid.is_finite()
        || !params.raw_ask.is_finite()
        || !params.bid_touch.is_finite()
        || !params.ask_touch.is_finite()
        || params.bid_touch <= 0.0
        || params.ask_touch <= params.bid_touch
    {
        return (params.raw_bid, params.raw_ask);
    }

    let penny = if params.penny_ticks.is_finite() {
        params.penny_ticks.max(1.0)
    } else {
        1.0
    };
    let urgency = if params.inventory_urgency_ratio.is_finite() {
        params.inventory_urgency_ratio
    } else {
        0.0
    };
    let join_buffer = (penny * tick).max(tick);
    let flatten_bias = urgency.abs().clamp(0.0, 1.0) * tick;
    let bid_join_buffer = if urgency > 0.0 {
        join_buffer + flatten_bias
    } else {
        (join_buffer - flatten_bias).max(tick)
    };
    let ask_join_buffer = if urgency < 0.0 {
        join_buffer + flatten_bias
    } else {
        (join_buffer - flatten_bias).max(tick)
    };
    let join_bid = if params.ask_touch - params.bid_touch > bid_join_buffer {
        params.ask_touch - bid_join_buffer
    } else {
        params.bid_touch
    };
    let join_ask = if params.ask_touch - params.bid_touch > ask_join_buffer {
        params.bid_touch + ask_join_buffer
    } else {
        params.ask_touch
    };
    // Touch limits may make a quote less aggressive, never more aggressive
    // than its fair-value/fee-aware model price. Pulling distant quotes toward
    // the local book can erase edge when the venue dislocates from the anchor.
    let mut bid = floor_tick(
        params
            .raw_bid
            .min(join_bid)
            .min(params.ask_touch - tick)
            .max(tick),
    );
    let mut ask = ceil_tick(
        params
            .raw_ask
            .max(join_ask)
            .max(params.bid_touch + tick)
            .max(tick),
    );

    if bid >= ask {
        bid = floor_tick(bid.min(params.bid_touch).max(tick));
        ask = ceil_tick(ask.max(params.ask_touch).max(tick));
    }
    (bid, ask)
}

pub(super) fn stabilize_crossed_quotes(
    bid: f64,
    ask: f64,
    bid_touch: f64,
    ask_touch: f64,
    tick_size: f64,
) -> Option<(f64, f64)> {
    if !bid.is_finite()
        || !ask.is_finite()
        || !bid_touch.is_finite()
        || !ask_touch.is_finite()
        || !tick_size.is_finite()
        || tick_size <= 0.0
        || bid <= 0.0
        || ask <= 0.0
        || bid_touch <= 0.0
        || ask_touch <= bid_touch
    {
        return None;
    }

    if bid < ask {
        return Some((bid, ask));
    }

    if ask_touch <= bid_touch {
        return None;
    }

    const TICK_EPS: f64 = 1e-9;
    let touch_bid = (((bid_touch / tick_size) + TICK_EPS).floor().max(1.0)) * tick_size;
    let touch_ask = (((ask_touch / tick_size) - TICK_EPS).ceil().max(1.0)) * tick_size;
    // Never pull either quote more aggressive than the model's already computed price.
    let safe_bid = (((bid.min(touch_bid) / tick_size) + TICK_EPS)
        .floor()
        .max(1.0))
        * tick_size;
    let safe_ask = (((ask.max(touch_ask) / tick_size) - TICK_EPS)
        .ceil()
        .max(1.0))
        * tick_size;

    if safe_bid < safe_ask {
        Some((safe_bid, safe_ask))
    } else {
        None
    }
}

/// Preserve the fee/profit floor even when volatility would prefer a tighter cap.
pub(super) fn fee_aware_half_spread(
    raw: f64,
    mid: f64,
    fee_floor_bps: f64,
    cap_bps: f64,
) -> Option<f64> {
    if !raw.is_finite()
        || !mid.is_finite()
        || mid <= 0.0
        || !fee_floor_bps.is_finite()
        || !cap_bps.is_finite()
        || fee_floor_bps < 0.0
        || cap_bps < fee_floor_bps
    {
        return None;
    }
    Some(raw.clamp(mid * fee_floor_bps / 20000.0, mid * cap_bps / 20000.0))
}

pub(super) fn momentum_half_spreads(half_spread: f64, momentum_bps: f64, scale: f64) -> (f64, f64) {
    if !half_spread.is_finite() || half_spread <= 0.0 {
        return (0.0, 0.0);
    }
    if !momentum_bps.is_finite() || !scale.is_finite() {
        return (half_spread, half_spread);
    }
    let adjustment = (momentum_bps / 10.0).clamp(-0.5, 0.5) * scale.clamp(0.0, 1.0);
    // Rising fair value exposes the resting ask to informed buyers; widen the
    // ask fully while capping tightening on the trailing bid (at most 50% of `adjustment`)
    // so two-sided spread never shrinks below `2 * half_spread` and one-sided fee edge holds.
    let (bid_mult, ask_mult) = if adjustment >= 0.0 {
        (1.0 - 0.5 * adjustment, 1.0 + adjustment)
    } else {
        (1.0 - adjustment, 1.0 + 0.5 * adjustment)
    };
    (half_spread * bid_mult, half_spread * ask_mult)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MakerPriceBounds {
    pub max_bid: f64,
    pub min_ask: f64,
}

impl MakerPriceBounds {
    #[cfg(test)]
    pub fn new(
        sell_proceeds: f64,
        buy_cost: f64,
        maker_fee_bps: f64,
        min_profit_bps: f64,
        tick: f64,
    ) -> Option<Self> {
        Self::new_asymmetric(
            sell_proceeds,
            buy_cost,
            maker_fee_bps,
            min_profit_bps,
            min_profit_bps,
            tick,
        )
    }

    pub fn new_asymmetric(
        sell_proceeds: f64,
        buy_cost: f64,
        maker_fee_bps: f64,
        bid_min_profit_bps: f64,
        ask_min_profit_bps: f64,
        tick: f64,
    ) -> Option<Self> {
        // The config's profit target is per round trip. Reserve half on
        // each fill, including fees charged on that fill's own notional.
        let bid_reserve = (maker_fee_bps + bid_min_profit_bps / 2.0) / 10_000.0;
        let ask_reserve = (maker_fee_bps + ask_min_profit_bps / 2.0) / 10_000.0;
        if !bid_reserve.is_finite()
            || !ask_reserve.is_finite()
            || !(0.0..1.0).contains(&bid_reserve)
            || !(0.0..1.0).contains(&ask_reserve)
            || !tick.is_finite()
            || tick <= 0.0
        {
            return None;
        }
        let max_bid = (sell_proceeds / (1.0 + bid_reserve) / tick).floor() * tick;
        let min_ask = (buy_cost / (1.0 - ask_reserve) / tick).ceil() * tick;
        (max_bid.is_finite() && min_ask.is_finite() && max_bid > 0.0 && min_ask >= max_bid)
            .then_some(Self { max_bid, min_ask })
    }

    pub fn allows(self, side: OrderSide, price: f64) -> bool {
        match side {
            OrderSide::Buy => price <= self.max_bid,
            OrderSide::Sell => price >= self.min_ask,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_quotes_narrow_spread_never_crosses_and_stabilize_never_pulls_more_aggressive() {
        // 3-tick spread with penny_ticks=1.0 previously allowed join_bid > join_ask (2105.02 > 2105.01).
        let (bid, ask) = anchor_quotes_to_touch(&AnchorParams {
            raw_bid: 2105.05,
            raw_ask: 2105.00,
            bid_touch: 2105.00,
            ask_touch: 2105.03,
            tick_size: 0.01,
            penny_ticks: 1.0,
            inventory_urgency_ratio: 0.0,
        });
        assert!(bid < ask, "anchored quotes crossed: bid={bid}, ask={ask}");
        assert!(bid <= 2105.00 + 1e-9 && ask >= 2105.03 - 1e-9);

        // When crossed quotes are already wider/safer than touch on one side, stabilize_crossed_quotes
        // must never pull that side MORE aggressive than its input price.
        let (sb, sa) = stabilize_crossed_quotes(2180.00, 2179.00, 2188.07, 2188.17, 0.01).unwrap();
        assert!(sb < sa);
        assert!(sb <= 2180.00 + 1e-9, "pulled bid up from 2180.00 to {sb}");
        assert!((sa - 2188.17).abs() < 1e-9);
    }

    #[test]
    fn momentum_half_spreads_guards_nan_and_bounds_trailing_tightening() {
        assert_eq!(momentum_half_spreads(2.0, f64::NAN, 1.0), (2.0, 2.0));
        assert_eq!(momentum_half_spreads(-1.0, 10.0, 1.0), (0.0, 0.0));

        // Extreme upward momentum widens ask +50% (3.0) while capping bid tightening at -25% (1.5),
        // keeping two-sided spread >= 2 * half_spread (4.5 >= 4.0) and never collapsing by 50%.
        let (bid, ask) = momentum_half_spreads(2.0, 50.0, 1.0);
        assert!((ask - 3.0).abs() < 1e-9);
        assert!((bid - 1.5).abs() < 1e-9);
        assert!(bid + ask >= 4.0 - 1e-9);
    }
}
