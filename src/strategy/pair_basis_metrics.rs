//! Pure execution metrics, fee estimation, and passive-exit eligibility helpers for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::PairBasisConfig;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Compute FX-adjusted realized gross edge (bps) strictly from exchange-reported average fill
/// prices on both legs; returns `None` whenever either leg lacks an authoritative fill price.
pub(super) fn compute_realized_pair_edge_bps(
    first_leg: LegRole,
    first_buy: bool,
    first_avg_px: Option<Decimal>,
    second_avg_px: Option<Decimal>,
    primary_price_scale: Decimal,
) -> Option<f64> {
    let p1 = first_avg_px?.to_f64()?;
    let p2 = second_avg_px?.to_f64()?;
    let scale = primary_price_scale.to_f64()?;
    if !(p1.is_finite()
        && p2.is_finite()
        && scale.is_finite()
        && p1 > 0.0
        && p2 > 0.0
        && scale > 0.0)
    {
        return None;
    }
    let (e1, e2) = match first_leg {
        LegRole::Primary => (p1 * scale, p2),
        LegRole::Hedge => (p1, p2 * scale),
    };
    let edge = if first_buy {
        ((e2 - e1) / e1) * 10_000.0
    } else {
        ((e1 - e2) / e2) * 10_000.0
    };
    edge.is_finite().then_some(edge)
}

/// Estimate 2-leg execution fees (`est_cycle_fee_bps`, `est_fee_usd`) distinguishing passive
/// `PostOnly` Leg-1 fills (`maker_fee_bps`) from IOC taker fills (`taker_fee_bps`), plus any
/// taker orphan-unwind on `first_leg` (`qtys.2`, which is `0` when an exit recovery closes
/// `second_leg` and is already included in `qtys.1`).
pub(super) fn estimate_cycle_fees(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_leg_passive: bool,
    qtys: (Decimal, Decimal, Decimal),
    pxs: (Option<Decimal>, Option<Decimal>, f64),
) -> (f64, f64) {
    let (first_spec, second_spec) = match first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary),
    };
    let l1_bps = if first_leg_passive {
        first_spec.maker_fee_bps
    } else {
        first_spec.taker_fee_bps
    };
    let l2_bps = second_spec.taker_fee_bps;
    let cycle_bps = l1_bps + l2_bps;
    let fallback = if pxs.2.is_finite() && pxs.2 > 0.0 {
        pxs.2
    } else {
        0.0
    };
    let p1 = pxs
        .0
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let p2 = pxs
        .1
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let q1 = qtys.0.abs().to_f64().unwrap_or(0.0);
    let q2 = qtys.1.abs().to_f64().unwrap_or(0.0);
    let qu = qtys.2.abs().to_f64().unwrap_or(0.0);
    let fee_usd =
        (q1 * p1 * l1_bps + q2 * p2 * l2_bps + qu * p1 * first_spec.taker_fee_bps) / 10_000.0;
    (
        if cycle_bps.is_finite() {
            cycle_bps
        } else {
            0.0
        },
        if fee_usd.is_finite() { fee_usd } else { 0.0 },
    )
}

/// Combine two fill slices on the same leg into an authoritative VWAP, returning `None` if any
/// positive-quantity slice lacks a fill price (never fabricating partial averages).
pub(super) fn combine_fill_vwap(
    q1: Decimal,
    px1: Option<Decimal>,
    q2: Decimal,
    px2: Option<Decimal>,
) -> Option<Decimal> {
    if q2 <= Decimal::ZERO {
        return px1;
    }
    if q1 <= Decimal::ZERO {
        return px2;
    }
    let (Some(p1), Some(p2)) = (px1, px2) else {
        return None;
    };
    let total = q1 + q2;
    if total <= Decimal::ZERO {
        return None;
    }
    Some((q1 * p1 + q2 * p2) / total)
}

/// Decide whether a paired order should rest a passive `PostOnly` Leg-1 exit quote instead of
/// crossing immediately via IOC.
///
/// Always returns `false` for entries, timed-out exits, or when `passive_exit_wait_ms == 0`.
/// When `passive_exit_ioc_bypass_edge_bp` is configured and the live FX-normalized crossing exit
/// edge is `>= threshold`, returns `false` so deep convergence exits immediately take IOC to bank
/// realized cash profit and recycle capital instead of idling passively on the book.
#[must_use]
pub(super) fn should_use_passive_leg1_exit(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_buy: bool,
    reduce_only: bool,
    timed_out: bool,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
) -> bool {
    if !reduce_only || timed_out || cfg.passive_exit_wait_ms == 0 {
        return false;
    }
    let Some(bypass_bp) = cfg
        .passive_exit_ioc_bypass_edge_bp
        .filter(|v| v.is_finite())
    else {
        return true;
    };
    let (first_eval, second_eval) = match first_leg {
        LegRole::Primary => (eval_primary, hedge_book),
        LegRole::Hedge => (hedge_book, eval_primary),
    };
    let crossing_px = if first_buy {
        first_eval.ask_px
    } else {
        first_eval.bid_px
    };
    let ioc_edge_bp = passive_leg1_net_edge_bps(first_buy, crossing_px, second_eval, 0.0);
    !ioc_edge_bp.is_some_and(|edge| edge.is_finite() && edge >= bypass_bp)
}
