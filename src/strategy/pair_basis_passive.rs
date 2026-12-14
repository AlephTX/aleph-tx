//! Exchange-agnostic Post-Only (`Alo`) passive exit pricing and resting-order supervision
//! for [`super::PairBasisCoordinator`].
//!
//! Operates strictly over [`VenuePort`] with zero exchange-specific imports so any venue pair
//! supporting `PostOnly` (e.g., `TradeXYZ <-> Entropy`, `Arcus <-> TradeXYZ`, `BULK <-> TradeXYZ`)
//! can capture spread + maker fees on normal convergence exits while fast-canceling on live
//! hedge-leg edge degradation and fail-closing if post-cancel terminal state cannot be verified.

use super::{PairBasisCoordinator, scale_book_prices};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use anyhow::Result;
use rust_decimal::{Decimal, RoundingStrategy};
use std::time::{Duration, Instant};

const POST_CANCEL_POLL_BACKOFF_MS: [u64; 6] = [0, 50, 100, 200, 300, 400];

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_passive_leg1_exit(
        &mut self,
        first_leg: LegRole,
        first_buy: bool,
        qty: Decimal,
        reduce_only: bool,
        first_book: &NormalizedLegBook,
        second_book: &NormalizedLegBook,
        primary_price_scale: Decimal,
        now_ms: u64,
    ) -> Result<VenueOrderResult> {
        let first_ref = if first_buy {
            first_book.ask_px
        } else {
            first_book.bid_px
        };
        let tick = match first_leg {
            LegRole::Primary => self.primary.price_tick_at(first_ref),
            LegRole::Hedge => self.hedge.price_tick_at(first_ref),
        };
        let passive_px = prepare_passive_leg1_price(PassivePriceInputs {
            first_leg,
            first_buy,
            first_book,
            second_book,
            primary_price_scale,
            tick,
            improve_inside_spread: self.cfg.passive_exit_improve_inside_spread,
            exit_bp: self.cfg.exit_bp,
        });
        let initial = self
            .dispatch_leg(
                first_leg,
                first_buy,
                qty,
                passive_px,
                OrderTimeInForce::PostOnly,
                reduce_only,
                now_ms,
            )
            .await?;
        let was_resting = initial.status == VenueOrderStatus::Resting;
        let settled = settle_resting_passive_leg1(
            &self.primary,
            &self.hedge,
            first_leg,
            initial,
            first_buy,
            qty,
            passive_px,
            reduce_only,
            primary_price_scale,
            self.cfg.passive_exit_wait_ms,
            self.cfg.exit_bp,
            self.cfg.passive_exit_cancel_edge_floor_bps,
            now_ms,
        )
        .await?;
        if was_resting
            && !matches!(
                settled.status,
                VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
            )
        {
            self.journal_terminal(&settled, now_ms)?;
        }
        Ok(settled)
    }
}

/// Inputs for [`prepare_passive_leg1_price`].
pub(crate) struct PassivePriceInputs<'a> {
    pub(crate) first_leg: LegRole,
    pub(crate) first_buy: bool,
    pub(crate) first_book: &'a NormalizedLegBook,
    pub(crate) second_book: &'a NormalizedLegBook,
    pub(crate) primary_price_scale: Decimal,
    pub(crate) tick: Option<Decimal>,
    pub(crate) improve_inside_spread: bool,
    pub(crate) exit_bp: f64,
}

#[must_use]
pub(crate) fn prepare_passive_leg1_price(inp: PassivePriceInputs<'_>) -> Decimal {
    let scale = if inp.primary_price_scale > Decimal::ZERO {
        inp.primary_price_scale
    } else {
        Decimal::ONE
    };
    let sec_touch_raw = if inp.first_buy {
        inp.second_book.bid_px
    } else {
        inp.second_book.ask_px
    };
    let sec_touch_in_first = match inp.first_leg {
        LegRole::Primary => sec_touch_raw / scale,
        LegRole::Hedge => sec_touch_raw * scale,
    };
    compute_passive_post_only_price(
        inp.first_buy,
        inp.first_book,
        sec_touch_in_first,
        inp.tick,
        inp.improve_inside_spread,
        inp.exit_bp,
    )
}

/// Dispatch the resting supervision helper across `(Primary, Hedge)` generic ports.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_resting_passive_leg1<P: VenuePort, H: VenuePort>(
    primary: &P,
    hedge: &H,
    first_leg: LegRole,
    initial: VenueOrderResult,
    first_buy: bool,
    qty: Decimal,
    passive_px: Decimal,
    reduce_only: bool,
    primary_price_scale: Decimal,
    wait_ms: u64,
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
) -> Result<VenueOrderResult> {
    if initial.status != VenueOrderStatus::Resting {
        return Ok(initial);
    }
    let req = VenueOrderReq {
        client_order_id: initial.client_order_id.clone(),
        is_buy: first_buy,
        qty,
        limit_price: passive_px,
        tif: OrderTimeInForce::PostOnly,
        reduce_only,
    };
    match first_leg {
        LegRole::Primary => {
            supervise_resting_passive_leg1(
                primary,
                hedge,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
            )
            .await
        }
        LegRole::Hedge => {
            supervise_resting_passive_leg1(
                hedge,
                primary,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
            )
            .await
        }
    }
}

/// Compute a strictly non-crossing passive Post-Only quote price in Leg-1's native currency.
///
/// When `improve_inside_spread` is enabled and `tick` is known, steps inside wide spreads up to
/// `1 tick` shy of the opposite Leg-1 touch while preserving `target_edge_bp` against Leg-2's
/// touch (expressed in Leg-1's native currency).
#[must_use]
pub(crate) fn compute_passive_post_only_price(
    is_buy: bool,
    first_book: &NormalizedLegBook,
    second_touch_in_first_ccy: Decimal,
    tick: Option<Decimal>,
    improve_inside_spread: bool,
    target_edge_bp: f64,
) -> Decimal {
    let join_px = if is_buy {
        first_book.bid_px
    } else {
        first_book.ask_px
    };
    if !improve_inside_spread
        || first_book.bid_px <= Decimal::ZERO
        || first_book.ask_px <= first_book.bid_px
        || second_touch_in_first_ccy <= Decimal::ZERO
        || !target_edge_bp.is_finite()
    {
        return join_px;
    }
    let Some(tick) = tick.filter(|t| *t > Decimal::ZERO) else {
        return join_px;
    };
    let Some(edge_frac) = Decimal::from_f64_retain(target_edge_bp / 10_000.0) else {
        return join_px;
    };

    if is_buy {
        let max_non_cross = first_book.ask_px - tick;
        if max_non_cross <= first_book.bid_px {
            return join_px;
        }
        let denom = Decimal::ONE + edge_frac;
        if denom <= Decimal::ZERO {
            return join_px;
        }
        let econ_cap = second_touch_in_first_ccy / denom;
        let raw = max_non_cross.min(econ_cap).max(first_book.bid_px);
        let units = (raw / tick).round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity);
        let q = (units * tick).normalize();
        if q >= first_book.bid_px && q < first_book.ask_px {
            q
        } else {
            join_px
        }
    } else {
        let min_non_cross = first_book.bid_px + tick;
        if min_non_cross >= first_book.ask_px {
            return join_px;
        }
        let factor = Decimal::ONE + edge_frac;
        if factor <= Decimal::ZERO {
            return join_px;
        }
        let econ_floor = second_touch_in_first_ccy * factor;
        let raw = min_non_cross.max(econ_floor).min(first_book.ask_px);
        let units = (raw / tick).round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity);
        let q = (units * tick).normalize();
        if q <= first_book.ask_px && q > first_book.bid_px {
            q
        } else {
            join_px
        }
    }
}

/// Supervise a resting `PostOnly` Leg-1 exit order until it fills passively, gets fast-canceled
/// on hedge-leg edge degradation, or reaches `wait_ms`, then authoritatively verify terminal state.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn supervise_resting_passive_leg1<F: VenuePort, S: VenuePort>(
    first_port: &F,
    second_port: &S,
    initial: VenueOrderResult,
    req: &VenueOrderReq,
    first_leg: LegRole,
    primary_price_scale: Decimal,
    wait_ms: u64,
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
) -> Result<VenueOrderResult> {
    if initial.status != VenueOrderStatus::Resting {
        return Ok(initial);
    }
    let scale = if primary_price_scale > Decimal::ZERO {
        primary_price_scale
    } else {
        Decimal::ONE
    };
    let oid = initial.exchange_order_id.as_deref();
    let threshold_bp = exit_bp - cancel_edge_floor_bps;
    let limit_common = match first_leg {
        LegRole::Primary => req.limit_price * scale,
        LegRole::Hedge => req.limit_price,
    };
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut cancel_reason = "alo_wait_expired";

    loop {
        if let Ok(Some(term)) = first_port
            .query_order_terminal(&req.client_order_id, oid)
            .await
            && term.status != VenueOrderStatus::Resting
        {
            return Ok(term);
        }

        let live_edge_ok = match second_port.fetch_book(now_ms).await {
            Ok(sec_raw) => {
                let sec_common = match first_leg {
                    LegRole::Primary => Ok(sec_raw),
                    LegRole::Hedge => scale_book_prices(&sec_raw, scale),
                };
                match sec_common {
                    Ok(book) => passive_leg1_net_edge_bps(req.is_buy, limit_common, &book, 0.0)
                        .is_some_and(|edge| edge >= threshold_bp),
                    Err(_) => false,
                }
            }
            Err(_) => false,
        };
        if !live_edge_ok {
            cancel_reason = "alo_edge_below_floor";
            break;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(20))).await;
    }

    let cancel_ok = first_port
        .cancel_order(&req.client_order_id, oid)
        .await
        .is_ok();
    for delay_ms in POST_CANCEL_POLL_BACKOFF_MS {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if let Ok(Some(term)) = first_port
            .query_order_terminal(&req.client_order_id, oid)
            .await
            && term.status != VenueOrderStatus::Resting
        {
            return Ok(term);
        }
    }

    Ok(VenueOrderResult {
        client_order_id: req.client_order_id.clone(),
        exchange_order_id: initial.exchange_order_id,
        status: VenueOrderStatus::UncertainTimeout,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some(format!(
            "passive_post_cancel_unverified(reason={cancel_reason},cancel_ok={cancel_ok})"
        )),
    })
}
