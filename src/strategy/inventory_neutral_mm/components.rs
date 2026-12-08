use super::ActiveOrder;
use super::execution::InventoryContext;
use super::pricing::MakerPriceBounds;
use crate::config::InventoryNeutralMMConfig;
use crate::exchange::{OrderParams, OrderType, Side};
use crate::order_tracker::{OrderLifecycle, OrderSide};
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
pub(in crate::strategy::inventory_neutral_mm) enum CancelReason {
    #[cfg(feature = "research-replay")]
    EdgeFloorCancelAll,
    #[cfg(feature = "research-replay")]
    RiskOrSpreadCancelAll,
    #[cfg(feature = "research-replay")]
    TimeoutOrShutdownCancelAll,
    SideWithdrawn,
    DepthCapPriceImproved,
    DepthCapDepleted,
    DepthCapL1Unavailable,
    ToxicityWithdrawn,
    BoundBreach,
    AdverseRetreat,
    ReducingCapOrNonRo,
    NormalPriceRequote,
    NormalSizeOrGridRequote,
    #[cfg(feature = "research-replay")]
    Other,
}

#[cfg(feature = "research-replay")]
impl CancelReason {
    pub(in crate::strategy::inventory_neutral_mm) const fn as_str(self) -> &'static str {
        match self {
            Self::EdgeFloorCancelAll => "edge_floor_cancel_all",
            Self::RiskOrSpreadCancelAll => "risk_or_spread_cancel_all",
            Self::TimeoutOrShutdownCancelAll => "timeout_or_shutdown_cancel_all",
            Self::SideWithdrawn => "side_withdrawn",
            Self::DepthCapPriceImproved => "depth_cap_price_improved",
            Self::DepthCapDepleted => "depth_cap_depleted",
            Self::DepthCapL1Unavailable => "depth_cap_l1_unavailable",
            Self::ToxicityWithdrawn => "toxicity_withdrawn",
            Self::BoundBreach => "bound_breach",
            Self::AdverseRetreat => "adverse_retreat",
            Self::ReducingCapOrNonRo => "reducing_cap_or_non_ro",
            Self::NormalPriceRequote => "normal_price_requote",
            Self::NormalSizeOrGridRequote => "normal_size_or_grid_requote",
            Self::Other => "other",
        }
    }
}

pub(super) struct ReconcileSideResult {
    pub to_cancel: Vec<i64>,
    pub cancel_reasons: Vec<(i64, CancelReason)>,
    pub to_place: Vec<OrderParams>,
    pub had_adverse_retreat: bool,
}

pub(super) const FLOAT_EPSILON: f64 = 1e-9;
const CALM_SIDE_REQUOTE_COOLDOWN: Duration = Duration::from_secs(4);
const CALM_REQUOTE_MIN_LIFETIME: Duration = Duration::from_secs(8);
#[derive(Debug, Clone)]
pub(super) struct RiskSnapshot {
    pub raw_available_balance: f64,
    pub position_for_quoting: f64,
    pub worst_case_long: f64,
    pub worst_case_short: f64,
    pub base_order_size: f64,
    pub max_position: f64,
    pub inventory_urgency_threshold: f64,
    pub min_available_balance: f64,
    pub available_balance: f64,
    pub usable_balance: f64,
    pub margin_per_unit: f64,
    pub grid_multiplier: f64,
}

#[derive(Debug, Clone)]
pub(super) struct QuoteTarget {
    pub bid_price: f64,
    pub ask_price: f64,
    pub bid_size: f64,
    pub ask_size: f64,
}

#[derive(Debug, Clone)]
pub(super) struct ExecutionPlan {
    pub requote_threshold: f64,
    pub target: QuoteTarget,
}

#[derive(Debug, Clone)]
pub(super) enum QuoteCycleDecision {
    ClearForLowMargin,
    ClearForRisk,
    FlattenForLowMargin,
    Execute(ExecutionPlan),
}

pub(super) fn round_down_to_step(value: f64, step: f64) -> f64 {
    (((value / step) + FLOAT_EPSILON).floor()) * step
}

pub(super) fn round_nearest_to_step(value: f64, step: f64) -> f64 {
    ((value / step).round()) * step
}

pub(super) fn round_up_to_step(value: f64, step: f64) -> f64 {
    (((value / step) - FLOAT_EPSILON).ceil()) * step
}

pub(super) fn min_quotable_size(config: &InventoryNeutralMMConfig, price: f64) -> f64 {
    // Live Lighter rejects some edge-case orders right at the theoretical notional floor.
    // Keep a small safety buffer above the exchange threshold.
    round_up_to_step(12.5 / price.max(config.tick_size), config.step_size).max(config.step_size)
}

pub(super) fn safe_available_balance(
    available_balance: f64,
    portfolio_value: f64,
    margin_usage: f64,
    max_leverage: f64,
) -> f64 {
    if margin_usage > 0.01 && portfolio_value > 0.0 && max_leverage > 0.0 {
        let true_free = portfolio_value * (1.0 - margin_usage / max_leverage);
        available_balance.min(true_free).max(0.0)
    } else {
        available_balance.max(0.0)
    }
}

pub(super) fn residual_exposure_abs(exchange_position: f64, effective_position: f64) -> f64 {
    exchange_position.abs().max(effective_position.abs())
}

pub(super) fn inventory_deadband_size(
    config: &InventoryNeutralMMConfig,
    base_order_size: f64,
    urgency_threshold: f64,
    mid: f64,
) -> f64 {
    let min_deadband_from_notional = if mid > 0.0 && config.min_inventory_notional_usd > 0.0 {
        config.min_inventory_notional_usd / mid
    } else {
        0.0
    };
    min_deadband_from_notional
        .max(config.step_size)
        .max(base_order_size * 0.35)
        .min(urgency_threshold * 0.5)
}

pub(super) fn portfolio_scale(config: &InventoryNeutralMMConfig, portfolio_value: f64) -> f64 {
    let reference = config.reference_portfolio_value.max(1.0);
    let raw = if portfolio_value.is_finite() && portfolio_value > 0.0 {
        portfolio_value / reference
    } else {
        1.0
    };
    raw.clamp(
        config.min_portfolio_scale.max(FLOAT_EPSILON),
        config
            .max_portfolio_scale
            .max(config.min_portfolio_scale.max(FLOAT_EPSILON)),
    )
}

pub(super) fn scaled_base_order_size(
    config: &InventoryNeutralMMConfig,
    portfolio_value: f64,
    mid: f64,
) -> f64 {
    if mid <= 0.0 {
        return config.base_order_size;
    }
    if config.base_order_notional_usd > 0.0 {
        return (config.base_order_notional_usd * portfolio_scale(config, portfolio_value)) / mid;
    }
    config.base_order_size * portfolio_scale(config, portfolio_value)
}

pub(super) fn scaled_max_position(
    config: &InventoryNeutralMMConfig,
    portfolio_value: f64,
    mid: f64,
) -> f64 {
    if mid <= 0.0 {
        return config.max_position;
    }
    if config.max_position_notional_usd > 0.0 {
        return (config.max_position_notional_usd * portfolio_scale(config, portfolio_value)) / mid;
    }
    config.max_position * portfolio_scale(config, portfolio_value)
}

pub(super) fn scaled_inventory_urgency_threshold(
    config: &InventoryNeutralMMConfig,
    portfolio_value: f64,
    mid: f64,
    max_position: f64,
) -> f64 {
    if mid > 0.0 && config.inventory_urgency_notional_usd > 0.0 {
        return ((config.inventory_urgency_notional_usd
            * portfolio_scale(config, portfolio_value))
            / mid)
            .min(max_position)
            .max(config.step_size);
    }

    (config.inventory_urgency_threshold * portfolio_scale(config, portfolio_value))
        .min(max_position)
        .max(config.step_size)
}

pub(super) fn scaled_min_available_balance(
    config: &InventoryNeutralMMConfig,
    portfolio_value: f64,
) -> f64 {
    config.min_available_balance * portfolio_scale(config, portfolio_value)
}

pub(super) fn utilization_floor_base_order_size(
    config: &InventoryNeutralMMConfig,
    base_order_size: f64,
    usable_balance: f64,
    grid_multiplier: f64,
    mid: f64,
) -> f64 {
    if config.cap_utilization_floor_to_base_notional
        || usable_balance <= 0.0
        || mid <= 0.0
        || config.max_leverage <= 0.0
    {
        return base_order_size;
    }

    let top_level_notional_floor =
        usable_balance * config.max_leverage * config.target_resting_margin_utilization
            / (2.0 * grid_multiplier.max(1.0));
    base_order_size.max(top_level_notional_floor / mid)
}

pub(super) fn usable_balance_fraction(position_ratio: f64, margin_usage: f64) -> f64 {
    let inventory_penalty = 0.20 * position_ratio.abs().clamp(0.0, 1.0);
    let margin_penalty = 0.15 * margin_usage.clamp(0.0, 1.0);
    (0.90 - inventory_penalty - margin_penalty).clamp(0.55, 0.90)
}

pub(super) fn toxicity_size_scale(as_score: f64, threshold: f64) -> f64 {
    if threshold <= FLOAT_EPSILON || as_score <= threshold {
        return 1.0;
    }

    (threshold / as_score).clamp(0.25, 1.0)
}

pub(super) fn toxicity_spread_multiplier(as_score: f64, threshold: f64) -> f64 {
    if threshold <= FLOAT_EPSILON || as_score <= threshold {
        return 1.0;
    }

    let excess = (as_score / threshold - 1.0).clamp(0.0, 2.0);
    1.0 + 0.75 * excess
}

pub(super) fn position_for_quoting(
    config: &InventoryNeutralMMConfig,
    exchange_position: f64,
    tracker_effective: f64,
) -> f64 {
    let exchange_abs = exchange_position.abs();
    let tracker_abs = tracker_effective.abs();
    let drift = (tracker_effective - exchange_position).abs();

    if exchange_abs < config.step_size && drift <= config.max_position * 0.25 {
        return tracker_effective;
    }

    if exchange_abs >= config.step_size
        && tracker_abs >= config.step_size
        && exchange_position.signum() != tracker_effective.signum()
    {
        return exchange_position;
    }

    if drift <= config.max_position * 0.25 {
        if exchange_position.signum() == tracker_effective.signum() {
            if tracker_abs >= exchange_abs {
                tracker_effective
            } else {
                exchange_position
            }
        } else {
            exchange_position
        }
    } else {
        exchange_position
    }
}

pub(super) fn inventory_skew_ratio(config: &InventoryNeutralMMConfig, position: f64) -> f64 {
    let threshold = config
        .inventory_urgency_threshold
        .max(config.step_size)
        .max(FLOAT_EPSILON);
    (position / threshold).clamp(-1.0, 1.0)
}

/// Unambiguous reducing capacity (`[max_bid_close, max_ask_close]`) from
/// `[account_pos, confirmed_pos]`.
///
/// Accounts for 100ms account-snapshot lag safely: a flat (`|account_pos| < half_step`)
/// snapshot does not block closing an already-confirmed fill, while a genuine opposite-sign
/// conflict forces `[0.0, 0.0]`, and agrees on `min(|account|, |confirmed|)` when both
/// snapshots agree on direction.
pub(super) fn closable_reducing_sizes(positions: [f64; 2], step_size: f64) -> [f64; 2] {
    if !step_size.is_finite()
        || step_size <= 0.0
        || !positions[0].is_finite()
        || !positions[1].is_finite()
    {
        return [0.0, 0.0];
    }
    let half_step = (step_size * 0.5).max(FLOAT_EPSILON);
    let [account_pos, confirmed_pos] = positions;
    let max_bid_close = if confirmed_pos <= -half_step && account_pos < half_step {
        let bound = if account_pos <= -half_step {
            (-account_pos).min(-confirmed_pos)
        } else {
            -confirmed_pos
        };
        round_down_to_step(bound.max(0.0), step_size)
    } else {
        0.0
    };
    let max_ask_close = if confirmed_pos >= half_step && account_pos > -half_step {
        let bound = if account_pos >= half_step {
            account_pos.min(confirmed_pos)
        } else {
            confirmed_pos
        };
        round_down_to_step(bound.max(0.0), step_size)
    } else {
        0.0
    };
    [max_bid_close, max_ask_close]
}

pub(super) fn build_reducing_grid_plan(
    config: &InventoryNeutralMMConfig,
    side: Side,
    order_type: OrderType,
    start_px: f64,
    top_level_sz: f64,
    closable_abs: f64,
) -> Vec<OrderParams> {
    if !start_px.is_finite()
        || start_px <= 0.0
        || !top_level_sz.is_finite()
        || top_level_sz <= 0.0
        || !closable_abs.is_finite()
        || closable_abs <= 0.0
        || !config.tick_size.is_finite()
        || config.tick_size <= 0.0
        || !config.step_size.is_finite()
        || config.step_size <= 0.0
    {
        return Vec::new();
    }
    let mut remaining_budget = round_down_to_step(closable_abs.max(0.0), config.step_size);
    let base_top = top_level_sz.min(remaining_budget);
    if base_top <= 0.0 {
        return Vec::new();
    }
    let mut quotes = Vec::with_capacity(usize::from(config.grid_levels.max(1)));
    let spacing = (config.grid_spacing_bps / 10000.0 * start_px).max(config.tick_size);

    for level in 0..config.grid_levels.max(1) {
        let raw_price = if side == Side::Buy {
            start_px - spacing * f64::from(level)
        } else {
            start_px + spacing * f64::from(level)
        };
        let price = if side == Side::Buy {
            (raw_price / config.tick_size).floor() * config.tick_size
        } else {
            (raw_price / config.tick_size).ceil() * config.tick_size
        };
        if !price.is_finite() || price <= 0.0 {
            break;
        }
        let min_sz = min_quotable_size(config, price);
        if !remaining_budget.is_finite() || remaining_budget + FLOAT_EPSILON < min_sz {
            break;
        }
        let weight = config.grid_size_decay.powi(level as i32);
        let mut level_sz =
            round_down_to_step((base_top * weight).min(remaining_budget), config.step_size);
        if level_sz + FLOAT_EPSILON < min_sz
            || (remaining_budget - level_sz > FLOAT_EPSILON
                && remaining_budget - level_sz + FLOAT_EPSILON < min_sz)
        {
            level_sz = remaining_budget;
        }
        if !level_sz.is_finite() || level_sz + FLOAT_EPSILON < min_sz {
            break;
        }
        quotes.push(OrderParams {
            size: level_sz,
            price,
            side,
            order_type,
            reduce_only: true,
        });
        remaining_budget =
            round_down_to_step((remaining_budget - level_sz).max(0.0), config.step_size);
        if remaining_budget + FLOAT_EPSILON < config.step_size {
            break;
        }
    }

    quotes
}

pub(super) fn build_grid_plan(
    config: &InventoryNeutralMMConfig,
    side: Side,
    order_type: OrderType,
    start_px: f64,
    top_level_sz: f64,
) -> Vec<OrderParams> {
    if !start_px.is_finite()
        || start_px <= 0.0
        || !top_level_sz.is_finite()
        || top_level_sz <= 0.0
        || !config.tick_size.is_finite()
        || config.tick_size <= 0.0
        || !config.step_size.is_finite()
        || config.step_size <= 0.0
    {
        return Vec::new();
    }
    let mut quotes = Vec::with_capacity(usize::from(config.grid_levels.max(1)));
    let spacing = (config.grid_spacing_bps / 10000.0 * start_px).max(config.tick_size);

    for level in 0..config.grid_levels.max(1) {
        let raw_price = if side == Side::Buy {
            start_px - spacing * f64::from(level)
        } else {
            start_px + spacing * f64::from(level)
        };
        let price = if side == Side::Buy {
            (raw_price / config.tick_size).floor() * config.tick_size
        } else {
            (raw_price / config.tick_size).ceil() * config.tick_size
        };
        if !price.is_finite() || price <= 0.0 {
            break;
        }
        let weight = config.grid_size_decay.powi(level as i32);
        let level_sz = round_down_to_step(top_level_sz * weight, config.step_size);
        // A deeper bid has a lower notional for the same size. Check each
        // level's actual tick-rounded price, not only the top-of-book price.
        if !level_sz.is_finite() || level_sz + FLOAT_EPSILON < min_quotable_size(config, price) {
            break;
        }
        quotes.push(OrderParams {
            size: level_sz,
            price,
            side,
            order_type,
            reduce_only: false,
        });
    }

    quotes
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EntryRatchetPolicy {
    pub favorable_hold_threshold: f64,
    pub adverse_retreat_threshold: f64,
}

#[cfg(test)]
pub(super) fn reconcile_side_plan(
    existing_orders: &[ActiveOrder],
    desired_quotes: &[OrderParams],
    threshold: f64,
    step_size: f64,
    size_tolerance_ratio: f64,
    min_lifetime: Duration,
    max_replacements_per_cycle: usize,
) -> (Vec<i64>, Vec<OrderParams>) {
    reconcile_side_plan_with_bounds(
        existing_orders,
        desired_quotes,
        threshold,
        step_size,
        size_tolerance_ratio,
        min_lifetime,
        max_replacements_per_cycle,
        None,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_side_plan_with_bounds(
    existing_orders: &[ActiveOrder],
    desired_quotes: &[OrderParams],
    threshold: f64,
    step_size: f64,
    size_tolerance_ratio: f64,
    min_lifetime: Duration,
    max_replacements_per_cycle: usize,
    cancel_bounds: Option<MakerPriceBounds>,
) -> (Vec<i64>, Vec<OrderParams>) {
    let res = reconcile_side_plan_with_options(
        existing_orders,
        desired_quotes,
        threshold,
        step_size,
        size_tolerance_ratio,
        min_lifetime,
        max_replacements_per_cycle,
        cancel_bounds,
        false,
        None,
        None,
        false,
    );
    (res.to_cancel, res.to_place)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_side_plan_with_options(
    existing_orders: &[ActiveOrder],
    desired_quotes: &[OrderParams],
    threshold: f64,
    step_size: f64,
    size_tolerance_ratio: f64,
    min_lifetime: Duration,
    max_replacements_per_cycle: usize,
    cancel_bounds: Option<MakerPriceBounds>,
    fast_reducing: bool,
    entry_ratchet: Option<EntryRatchetPolicy>,
    reducing_cap: Option<f64>,
    suppress_normal_cancels: bool,
) -> ReconcileSideResult {
    let mut matched_existing = vec![false; existing_orders.len()];
    let mut to_place = Vec::new();
    let calm_mode = !fast_reducing && max_replacements_per_cycle <= 1;
    let mut remaining_match_cap = reducing_cap.unwrap_or(f64::INFINITY);

    let price_matches_desired = |order: &ActiveOrder, level_idx: usize, desired: &OrderParams| {
        // Top-of-book queue is the most expensive to churn away.
        // Keep calm-market levels stickier so small touch drift does not constantly reset queue priority.
        let level_threshold = if fast_reducing {
            threshold
        } else if calm_mode && level_idx < 2 {
            threshold * 2.0
        } else if calm_mode || level_idx < 2 {
            threshold * 1.5
        } else {
            threshold
        };
        if let Some(ratchet) = entry_ratchet.filter(|_| !fast_reducing) {
            let is_adverse_move = match order.side {
                OrderSide::Buy => desired.price < order.price - FLOAT_EPSILON,
                OrderSide::Sell => desired.price > order.price + FLOAT_EPSILON,
            };
            if is_adverse_move {
                (order.price - desired.price).abs() <= ratchet.adverse_retreat_threshold
            } else {
                (desired.price - order.price).abs() <= ratchet.favorable_hold_threshold
            }
        } else {
            (order.price - desired.price).abs() <= level_threshold
        }
    };

    for (level_idx, desired) in desired_quotes.iter().enumerate() {
        if let Some((idx, _)) = existing_orders
            .iter()
            .enumerate()
            .filter(|(idx, _)| !matched_existing[*idx])
            .find(|(_, order)| {
                let within_bounds =
                    cancel_bounds.is_none_or(|bounds| bounds.allows(order.side, order.price));
                let size_tolerance = (desired.size * size_tolerance_ratio).max(step_size);
                let price_ok = price_matches_desired(order, level_idx, desired);
                let reduce_ok = !desired.reduce_only
                    || (order.reduce_only && order.lifecycle != OrderLifecycle::PendingCancel);
                let cap_ok = reducing_cap.is_none_or(|_| {
                    order.size <= desired.size + FLOAT_EPSILON
                        && order.size <= remaining_match_cap + FLOAT_EPSILON
                });
                within_bounds
                    && price_ok
                    && (order.size - desired.size).abs() <= size_tolerance
                    && reduce_ok
                    && cap_ok
            })
        {
            matched_existing[idx] = true;
            if reducing_cap.is_some() {
                remaining_match_cap = (remaining_match_cap - existing_orders[idx].size).max(0.0);
            }
        } else {
            to_place.push(desired.clone());
        }
    }

    let top_desired_px = desired_quotes.first().map(|q| q.price);
    let adverse_retreat_triggered = |idx: usize, order: &ActiveOrder| -> bool {
        if matched_existing[idx] {
            return false;
        }
        let (Some(ratchet), Some(top_px)) =
            (entry_ratchet.filter(|_| !fast_reducing), top_desired_px)
        else {
            return false;
        };
        match order.side {
            OrderSide::Buy => {
                order.price - top_px > ratchet.adverse_retreat_threshold + FLOAT_EPSILON
            }
            OrderSide::Sell => {
                top_px - order.price > ratchet.adverse_retreat_threshold + FLOAT_EPSILON
            }
        }
    };

    let had_adverse_retreat = existing_orders.iter().enumerate().any(|(idx, order)| {
        adverse_retreat_triggered(idx, order)
            && order.order_index.is_some()
            && order.lifecycle != OrderLifecycle::PendingCancel
    });

    let mut forced_cancel_flags = vec![false; existing_orders.len()];
    for (idx, order) in existing_orders.iter().enumerate() {
        let non_reducing_during_close = reducing_cap.is_some() && !order.reduce_only;
        if (cancel_bounds.is_some_and(|bounds| !bounds.allows(order.side, order.price))
            || adverse_retreat_triggered(idx, order)
            || non_reducing_during_close)
            && order.order_index.is_some()
            && order.lifecycle != OrderLifecycle::PendingCancel
        {
            forced_cancel_flags[idx] = true;
        }
    }
    if let Some(cap_abs) = reducing_cap {
        let mut surviving_exposure: f64 = existing_orders
            .iter()
            .enumerate()
            .filter(|(idx, order)| {
                !forced_cancel_flags[*idx] && order.lifecycle != OrderLifecycle::PendingCancel
            })
            .map(|(_, order)| order.size)
            .sum();
        while surviving_exposure > cap_abs + FLOAT_EPSILON {
            let cancel_idx = existing_orders
                .iter()
                .enumerate()
                .find(|(idx, order)| {
                    !matched_existing[*idx]
                        && !forced_cancel_flags[*idx]
                        && order.order_index.is_some()
                        && order.lifecycle != OrderLifecycle::PendingCancel
                })
                .or_else(|| {
                    existing_orders
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(idx, order)| {
                            !forced_cancel_flags[*idx]
                                && order.order_index.is_some()
                                && order.lifecycle != OrderLifecycle::PendingCancel
                        })
                })
                .map(|(idx, _)| idx);
            let Some(cancel_idx) = cancel_idx else {
                break;
            };
            forced_cancel_flags[cancel_idx] = true;
            surviving_exposure = (surviving_exposure - existing_orders[cancel_idx].size).max(0.0);
        }
    }
    let mut forced_cancels = Vec::new();
    let mut forced_reasons = Vec::new();
    for (idx, order) in existing_orders.iter().enumerate() {
        if !forced_cancel_flags[idx] {
            continue;
        }
        let Some(oid) = order.order_index else {
            continue;
        };
        let reason = if cancel_bounds.is_some_and(|bounds| !bounds.allows(order.side, order.price))
        {
            CancelReason::BoundBreach
        } else if adverse_retreat_triggered(idx, order) {
            CancelReason::AdverseRetreat
        } else {
            CancelReason::ReducingCapOrNonRo
        };
        forced_cancels.push(oid);
        forced_reasons.push((oid, reason));
    }

    let recent_same_side_refresh = !fast_reducing
        && max_replacements_per_cycle <= 1
        && existing_orders
            .iter()
            .any(|order| order.placed_at.elapsed() < CALM_SIDE_REQUOTE_COOLDOWN);

    let replacement_min_lifetime = if calm_mode {
        min_lifetime.max(CALM_REQUOTE_MIN_LIFETIME)
    } else {
        min_lifetime
    };

    let mut normal_cancels: Vec<(i64, CancelReason)> = if suppress_normal_cancels {
        Vec::new()
    } else {
        existing_orders
            .iter()
            .enumerate()
            .filter(|(idx, order)| {
                !matched_existing[*idx]
                    && !forced_cancel_flags[*idx]
                    && cancel_bounds.is_none_or(|bounds| bounds.allows(order.side, order.price))
                    && !adverse_retreat_triggered(*idx, order)
                    && order.placed_at.elapsed() >= replacement_min_lifetime
            })
            .filter(|_| !recent_same_side_refresh)
            .filter(|(_, order)| {
                order.order_index.is_some() && order.lifecycle != OrderLifecycle::PendingCancel
            })
            .map(|(_, order)| {
                let oid = order.order_index.expect("checked Some");
                let size_or_grid_only = desired_quotes
                    .iter()
                    .enumerate()
                    .any(|(level_idx, desired)| price_matches_desired(order, level_idx, desired));
                let reason = if size_or_grid_only {
                    CancelReason::NormalSizeOrGridRequote
                } else {
                    CancelReason::NormalPriceRequote
                };
                (oid, reason)
            })
            .collect()
    };
    let remaining_cap = max_replacements_per_cycle.saturating_sub(forced_cancels.len());
    if normal_cancels.len() > remaining_cap {
        normal_cancels.truncate(remaining_cap);
    }
    let mut to_cancel = forced_cancels;
    to_cancel.extend(normal_cancels.iter().map(|(oid, _)| *oid));
    let mut cancel_reasons = forced_reasons;
    cancel_reasons.extend(normal_cancels);

    let remaining_existing = existing_orders.len().saturating_sub(to_cancel.len());
    let placement_capacity = desired_quotes.len().saturating_sub(remaining_existing);
    if to_place.len() > placement_capacity {
        to_place.truncate(placement_capacity);
    }

    ReconcileSideResult {
        to_cancel,
        cancel_reasons,
        to_place,
        had_adverse_retreat,
    }
}

pub(super) fn apply_risk_limits(
    config: &InventoryNeutralMMConfig,
    risk: &RiskSnapshot,
    desired_bid_size: f64,
    desired_ask_size: f64,
    mid: f64,
) -> (f64, f64) {
    if [
        mid,
        config.step_size,
        config.tick_size,
        risk.max_position,
        risk.margin_per_unit,
        risk.grid_multiplier,
    ]
    .iter()
    .any(|value| !value.is_finite() || *value <= 0.0)
        || [
            desired_bid_size,
            desired_ask_size,
            risk.usable_balance,
            risk.base_order_size,
            config.flattening_cap_mult,
            risk.inventory_urgency_threshold,
        ]
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
        || !risk.position_for_quoting.is_finite()
        || !risk.worst_case_long.is_finite()
        || !risk.worst_case_short.is_finite()
    {
        return (0.0, 0.0);
    }
    let min_size = min_quotable_size(config, mid);
    let grid_multiplier = risk.grid_multiplier.max(1.0);

    let bid_headroom = (risk.max_position - risk.worst_case_long).max(0.0);
    let ask_headroom = (risk.worst_case_short + risk.max_position).max(0.0);
    let bid_top_headroom = bid_headroom / grid_multiplier;
    let ask_top_headroom = ask_headroom / grid_multiplier;
    let bid_size = desired_bid_size.min(bid_top_headroom);
    let ask_size = desired_ask_size.min(ask_top_headroom);

    let hard_cap = risk.base_order_size * config.flattening_cap_mult;
    let mut bid_size = bid_size.min(hard_cap);
    let mut ask_size = ask_size.min(hard_cap);

    let inventory_deadband = inventory_deadband_size(
        config,
        risk.base_order_size,
        risk.inventory_urgency_threshold.max(config.step_size),
        mid,
    );
    let urgency_threshold = risk.inventory_urgency_threshold.max(config.step_size);
    let urgency_ratio = (risk.position_for_quoting / urgency_threshold).clamp(-1.0, 1.0);
    let bias_progress = if risk.position_for_quoting.abs() <= inventory_deadband {
        0.0
    } else {
        ((risk.position_for_quoting.abs() - inventory_deadband)
            / (urgency_threshold - inventory_deadband).max(config.step_size))
        .clamp(0.0, 1.0)
    };
    let soft_same_side_floor = round_down_to_step(
        (risk.base_order_size * (1.0 - 0.60 * bias_progress))
            .max(min_size + config.step_size)
            .max(config.step_size),
        config.step_size,
    );
    let flatten_overshoot_allowance = inventory_deadband
        .max(risk.base_order_size * 0.75)
        .min(urgency_threshold);
    let current_pending_buy = (risk.worst_case_long - risk.position_for_quoting).max(0.0);
    let current_pending_sell = (risk.position_for_quoting - risk.worst_case_short).max(0.0);
    // v6.0.3: When position exceeds urgency threshold, ZERO out same-direction orders.
    // Previous behavior kept a "keepalive" size which allowed 167 buys when already long 0.015+.
    // This was the #1 cause of adverse selection losses across v6.0.0-v6.0.2.
    let at_urgency = bias_progress >= 1.0;

    if risk.position_for_quoting.abs() > inventory_deadband && urgency_ratio > 0.0 {
        // Long inventory: bias toward asks (selling to flatten).
        if at_urgency {
            bid_size = 0.0;
            ask_size = (ask_size * 1.5).min(hard_cap).min(ask_top_headroom);
            ask_size = ask_size.max(risk.base_order_size.min(hard_cap).min(ask_top_headroom));
        } else {
            bid_size = bid_size.min(soft_same_side_floor);
            let flatten_boost = 1.0 + 0.35 * bias_progress;
            ask_size = (ask_size * flatten_boost)
                .min(hard_cap)
                .min(ask_top_headroom);
        }
        let severe_sell_overshoot_limit = risk.position_for_quoting.abs()
            + flatten_overshoot_allowance
            + risk.base_order_size * grid_multiplier;
        if current_pending_sell > severe_sell_overshoot_limit {
            ask_size = ask_size.min(risk.base_order_size);
        }
    } else if risk.position_for_quoting.abs() > inventory_deadband && urgency_ratio < 0.0 {
        // Short inventory: bias toward bids (buying to flatten).
        if at_urgency {
            ask_size = 0.0;
            bid_size = (bid_size * 1.5).min(hard_cap).min(bid_top_headroom);
            bid_size = bid_size.max(risk.base_order_size.min(hard_cap).min(bid_top_headroom));
        } else {
            ask_size = ask_size.min(soft_same_side_floor);
            let flatten_boost = 1.0 + 0.35 * bias_progress;
            bid_size = (bid_size * flatten_boost)
                .min(hard_cap)
                .min(bid_top_headroom);
        }
        let severe_buy_overshoot_limit = risk.position_for_quoting.abs()
            + flatten_overshoot_allowance
            + risk.base_order_size * grid_multiplier;
        if current_pending_buy > severe_buy_overshoot_limit {
            bid_size = bid_size.min(risk.base_order_size);
        }
    }

    // Apply hard budgets LAST, after all inventory boosts/floors. No strategy
    // preference is allowed to restore exposure removed by the margin check.
    let bid_size = bid_size.min(bid_top_headroom);
    let ask_size = ask_size.min(ask_top_headroom);
    let bid_margin_required = bid_size * risk.margin_per_unit * grid_multiplier;
    let ask_margin_required = ask_size * risk.margin_per_unit * grid_multiplier;
    let total_margin_required = bid_margin_required + ask_margin_required;

    let (bid_size, ask_size) = if total_margin_required > risk.usable_balance
        && total_margin_required > 0.0
    {
        let scale_factor = (risk.usable_balance / total_margin_required).min(1.0);
        if scale_factor < 0.1 {
            warn!(
                "Insufficient margin: available=${:.2} required=${:.2} (scale={:.1}%), skipping quotes",
                risk.available_balance,
                total_margin_required,
                scale_factor * 100.0
            );
            (0.0, 0.0)
        } else {
            debug!(
                "Margin constraint: scaled orders by {:.1}% (available=${:.2})",
                scale_factor * 100.0,
                risk.available_balance
            );
            (bid_size * scale_factor, ask_size * scale_factor)
        }
    } else {
        (bid_size, ask_size)
    };

    let bid_size = if bid_size + FLOAT_EPSILON < min_size {
        0.0
    } else {
        round_down_to_step(bid_size, config.step_size)
    };
    let ask_size = if ask_size + FLOAT_EPSILON < min_size {
        0.0
    } else {
        round_down_to_step(ask_size, config.step_size)
    };

    (bid_size, ask_size)
}

pub(super) fn build_execution_plan(
    config: &InventoryNeutralMMConfig,
    target: QuoteTarget,
    mid: f64,
    position_for_quoting: f64,
    _base_order_size: f64,
    inventory_urgency_threshold: f64,
) -> ExecutionPlan {
    let base_threshold =
        (mid * config.requote_threshold_bps / 10000.0).max(mid * config.grid_spacing_bps / 20000.0);
    let full_grid_spacing = mid * config.grid_spacing_bps / 10000.0;
    let urgency_threshold = inventory_urgency_threshold.max(config.step_size);
    let requote_threshold = if position_for_quoting.abs() <= urgency_threshold {
        base_threshold.max(full_grid_spacing)
    } else {
        base_threshold
    };
    ExecutionPlan {
        requote_threshold,
        target,
    }
}

pub(super) fn decide_quote_cycle(
    ctx: &InventoryContext,
    target: QuoteTarget,
    available_balance: f64,
    position_abs: f64,
) -> QuoteCycleDecision {
    let min_quotable_size = ctx.config.step_size.max(0.0);
    if target.bid_size < min_quotable_size && target.ask_size < min_quotable_size {
        if available_balance < ctx.config.min_available_balance {
            if position_abs >= ctx.config.step_size {
                QuoteCycleDecision::FlattenForLowMargin
            } else {
                QuoteCycleDecision::ClearForLowMargin
            }
        } else {
            QuoteCycleDecision::ClearForRisk
        }
    } else {
        QuoteCycleDecision::Execute(build_execution_plan(
            ctx.config,
            target,
            ctx.mid,
            ctx.position_for_quoting,
            ctx.base_order_size,
            ctx.inventory_urgency_threshold,
        ))
    }
}
