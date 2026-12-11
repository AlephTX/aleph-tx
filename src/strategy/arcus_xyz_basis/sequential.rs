use super::{ArcusXyzBasisConfig, SequentialLeg2Decision};
use crate::strategy::oneleg::{
    LegOrderPlan, OneLegRecoveryDecision, OneLegRecoveryInput, evaluate_oneleg_recovery,
};
use rust_decimal::Decimal;

/// The hedge touch is absent when either newly observed leg cannot support a hedge.
/// The verified first-leg BBO still prices the existing reduce-only unwind.
pub(crate) fn plan_sequential_leg2_at_touch(
    cfg: &ArcusXyzBasisConfig,
    leg_plan: &LegOrderPlan,
    leg1_filled_qty: Decimal,
    leg1_fill_px: Decimal,
    (first_bid, first_ask): (Decimal, Decimal),
    hedge_touch: Option<Decimal>,
    elapsed_ms: i64,
) -> SequentialLeg2Decision {
    let decision = evaluate_oneleg_recovery(
        &cfg.oneleg_recovery,
        &OneLegRecoveryInput {
            first_leg_venue: leg_plan.first_leg,
            first_leg_is_buy: leg_plan.first_leg_is_buy,
            first_leg_fill_px: leg1_fill_px,
            first_leg_current_bid: first_bid,
            first_leg_current_ask: first_ask,
            hedge_venue_touch_px: hedge_touch.unwrap_or_default(),
            roundtrip_fee_bps: cfg.total_roundtrip_fee_bps(),
            elapsed_ms,
        },
    );
    match decision {
        OneLegRecoveryDecision::PlaceBoundedHedge {
            hedge_venue,
            hedge_is_buy,
            hedge_limit_px,
            projected_net_bps,
        } => SequentialLeg2Decision::DispatchBoundedHedge {
            hedge_venue,
            hedge_is_buy,
            qty: leg1_filled_qty,
            hedge_limit_px,
            projected_net_bps,
        },
        OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
            first_leg_venue,
            flatten_is_buy,
            flatten_limit_px,
            adverse_move_bps,
            projected_hedge_net_bps,
            reason,
        } => SequentialLeg2Decision::AbortAndFlattenLeg1 {
            flatten_venue: first_leg_venue,
            flatten_is_buy,
            qty: leg1_filled_qty,
            flatten_limit_px,
            adverse_move_bps,
            projected_hedge_net_bps,
            reason,
        },
    }
}
