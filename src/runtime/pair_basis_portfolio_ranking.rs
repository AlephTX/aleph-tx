//! Zero-I/O size-aware L2 crossing-VWAP and sided-FX candidate ranking for multi-pair
//! `PairBasisCoordinator` portfolio dispatch.
//!
//! Eliminates L1-dust-stub and mid-FX "ghost winner" starvation by evaluating each flat slot
//! against its true executable clip size, venue minimums, optional `leg2_liquidity_guard`
//! coverage ratio, and sided `FxScaleTriple` (`buy_primary` / `sell_primary`) before ranking.

use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::exit_sizing::entry_meets_venue_mins;
use crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps;
use crate::strategy::basis_core::{
    NormalizedLegBook, plan_arb, quantize_shared_step_qty, shared_step_lcm,
};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisCoordinator, protective_unwind_price, scale_book_prices_sided,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FastEntryScore {
    /// True iff `plan_arb` yields an executable clip clearing `entry_bp` + fees + venue minimums.
    pub(super) actionable: bool,
    /// Executable L2 crossing-VWAP net entry edge (bps, after 4-leg taker fees & spread surcharge).
    pub(super) net_edge_bp: f64,
}

fn book_l2_order_valid(book: &NormalizedLegBook) -> bool {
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

fn decimal_from_pos_f64(val: f64) -> Option<Decimal> {
    (val.is_finite() && val > 0.0)
        .then(|| Decimal::from_f64_retain(val))
        .flatten()
        .filter(|d| *d > Decimal::ZERO)
}

fn clip_cap_qty(
    cap_usd: Decimal,
    p_cap_px: Decimal,
    h_cap_px: Decimal,
    p_step: Decimal,
    h_step: Decimal,
) -> Option<Decimal> {
    if cap_usd <= Decimal::ZERO || p_cap_px <= Decimal::ZERO || h_cap_px <= Decimal::ZERO {
        return None;
    }
    let p_cap = cap_usd.checked_div(p_cap_px)?;
    let h_cap = cap_usd.checked_div(h_cap_px)?;
    let q = quantize_shared_step_qty(p_cap.min(h_cap), p_step, h_step).ok()?;
    (q > Decimal::ZERO).then_some(q)
}

/// Zero-network estimate of a flat slot's executable **net** entry edge (bps, after 4-leg
/// roundtrip taker fees, spread surcharge, sided cross-stablecoin FX normalization, and L2
/// crossing VWAP across the slot's real venue-legal clip size).
///
/// Returns `None` when either leg lacks a fresh fast book, cross-stablecoin FX is unavailable or
/// depegged, L2 depth cannot clear venue minimums (dust-L1 stub), L2 levels are corrupt/unsorted,
/// or the spread exceeds `max_entry_bp` / toxicity limits.
pub(super) fn estimate_fast_net_entry_edge_bp<P, H, F>(
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
) -> Option<FastEntryScore>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    if !(coord.primary_port().has_fast_book_feed() && coord.hedge_port().has_fast_book_feed()) {
        return None;
    }
    let p_book = coord.primary_port().try_read_fast_book(now_ms)?;
    let h_book = coord.hedge_port().try_read_fast_book(now_ms)?;
    let core_cfg = coord.core().config();
    if core_cfg.book_problem(now_ms, &p_book, &h_book).is_some()
        || !book_l2_order_valid(&p_book)
        || !book_l2_order_valid(&h_book)
    {
        return None;
    }
    let cfg = coord.config();
    let audit = coord.audit();
    let eval_p = if audit.requires_cross_stablecoin_peg {
        let fx = fx_provider(&audit.primary_settlement, &audit.hedge_settlement, now_ms);
        let resolved = cfg.resolve_fx(true, fx, now_ms).ok()?;
        if resolved.entry_block_reason.is_some() || resolved.parity_fallback {
            return None;
        }
        let scaled = scale_book_prices_sided(&p_book, resolved.scales).ok()?;
        if core_cfg.book_problem(now_ms, &scaled, &h_book).is_some() {
            return None;
        }
        scaled
    } else {
        p_book
    };

    let (p_bid, p_ask, h_bid, h_ask) = (
        eval_p.bid_px.to_f64()?,
        eval_p.ask_px.to_f64()?,
        h_book.bid_px.to_f64()?,
        h_book.ask_px.to_f64()?,
    );
    if !(p_bid.is_finite()
        && p_ask.is_finite()
        && h_bid.is_finite()
        && h_ask.is_finite()
        && p_bid > 0.0
        && p_ask > p_bid
        && h_bid > 0.0
        && h_ask > h_bid)
    {
        return None;
    }
    let spread_bps = (((p_ask - p_bid) / (0.5 * (p_bid + p_ask)))
        + ((h_ask - h_bid) / (0.5 * (h_bid + h_ask))))
        * 10_000.0;
    if !spread_bps.is_finite()
        || (cfg.toxicity_guard.enabled
            && cfg.toxicity_guard.max_entry_combined_spread_bps > 0.0
            && spread_bps > cfg.toxicity_guard.max_entry_combined_spread_bps)
    {
        return None;
    }

    let rt_fee_bps = 2.0 * (cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps);
    let spread_surcharge = cfg.spread_cost_entry_coeff.max(0.0) * spread_bps;
    let req_edge_bp = cfg.entry_bp + rt_fee_bps + spread_surcharge;
    let constraints = cfg.to_leg_constraints().ok()?;
    let cap_usd = decimal_from_pos_f64(
        cfg.clip_usd
            .min(cfg.max_order_usd)
            .min(cfg.max_notional_usd)
            .min(cfg.max_total_notional_usd),
    )?;
    let take_frac_dec = decimal_from_pos_f64(cfg.entry_take_fraction)?;
    let second_leg = coord.resolved_first_leg().other();
    let shared_step =
        shared_step_lcm(constraints.primary_step_size, constraints.hedge_step_size).ok()?;

    let mut best: Option<FastEntryScore> = None;
    for dir_buy in [true, false] {
        let raw_l1 = if dir_buy {
            ((h_bid - p_ask) / p_ask) * 10_000.0
        } else {
            ((p_bid - h_ask) / h_ask) * 10_000.0
        };
        if !raw_l1.is_finite() || raw_l1 > cfg.max_entry_bp {
            continue;
        }
        let Ok(p_lim) = protective_unwind_price(&eval_p, dir_buy, cfg.slippage_bps) else {
            continue;
        };
        let Ok(h_lim) = protective_unwind_price(&h_book, !dir_buy, cfg.slippage_bps) else {
            continue;
        };
        let (p_touch, h_touch) = if dir_buy {
            (eval_p.ask_px, h_book.bid_px)
        } else {
            (eval_p.bid_px, h_book.ask_px)
        };
        let Some(mut cap_qty) = clip_cap_qty(
            cap_usd,
            p_touch.max(p_lim),
            h_touch.max(h_lim),
            constraints.primary_step_size,
            constraints.hedge_step_size,
        ) else {
            continue;
        };
        if cfg.leg2_liquidity_guard.enabled {
            let (sec_book, sec_buy, sec_lim) = match second_leg {
                LegRole::Primary => (&eval_p, dir_buy, p_lim),
                LegRole::Hedge => (&h_book, !dir_buy, h_lim),
            };
            if coord
                .leg2_guard_entry_block_reason(now_ms, sec_book)
                .is_some()
            {
                continue;
            }
            let sec_levels = if sec_buy {
                sec_book.asks.len()
            } else {
                sec_book.bids.len()
            };
            let Some(req_ratio) = cfg
                .leg2_liquidity_guard
                .effective_coverage_ratio(sec_levels)
            else {
                continue;
            };
            let Some(ratio_dec) =
                Decimal::from_f64_retain(req_ratio).filter(|r| *r >= Decimal::ONE)
            else {
                continue;
            };
            let sec_vis = sec_book.visible_size_within_limit(sec_buy, sec_lim);
            let Some(raw_safe) = sec_vis.checked_div(ratio_dec) else {
                continue;
            };
            let Ok(mut safe_qty) = quantize_shared_step_qty(
                raw_safe,
                constraints.primary_step_size,
                constraints.hedge_step_size,
            ) else {
                continue;
            };
            if safe_qty > Decimal::ZERO
                && safe_qty
                    .checked_mul(ratio_dec)
                    .is_none_or(|need| need > sec_vis)
            {
                safe_qty = (safe_qty - shared_step).max(Decimal::ZERO);
            }
            cap_qty = cap_qty.min(safe_qty);
            if cap_qty <= Decimal::ZERO {
                continue;
            }
        }

        // 1. Prefer the exact profitable executable clip `plan_arb` would submit on this tick.
        let mut dir_score: Option<FastEntryScore> = None;
        if let Some(plan) = plan_arb(
            &eval_p,
            &h_book,
            dir_buy,
            req_edge_bp,
            p_lim,
            h_lim,
            cfg.entry_take_fraction,
        ) && let Ok(plan_qty) = quantize_shared_step_qty(
            plan.scaled_qty.min(cap_qty),
            constraints.primary_step_size,
            constraints.hedge_step_size,
        ) && plan_qty > Decimal::ZERO
            && entry_meets_venue_mins(
                plan_qty,
                &eval_p,
                &h_book,
                dir_buy,
                p_lim,
                h_lim,
                &constraints,
            )
            && let Some(vwap_raw) =
                pair_crossing_vwap_edge_bps(&eval_p, &h_book, dir_buy, p_lim, h_lim, plan_qty)
            && vwap_raw <= cfg.max_entry_bp
            && vwap_raw >= req_edge_bp
        {
            let net_edge_bp = vwap_raw - rt_fee_bps - spread_surcharge;
            if net_edge_bp.is_finite() {
                dir_score = Some(FastEntryScore {
                    actionable: true,
                    net_edge_bp,
                });
            }
        }

        // 2. If below `entry_bp`, still rank genuine deep books (meeting venue minimums) by true
        //    clip-level L2 crossing VWAP while rejecting dust-L1 / corrupt-L2 mirages cleanly.
        if dir_score.is_none() {
            let p_vis = eval_p.visible_size_within_limit(dir_buy, p_lim);
            let h_vis = h_book.visible_size_within_limit(!dir_buy, h_lim);
            let avail = p_vis
                .min(h_vis)
                .checked_mul(take_frac_dec)
                .unwrap_or(Decimal::ZERO);
            if let Ok(clip_qty) = quantize_shared_step_qty(
                avail.min(cap_qty),
                constraints.primary_step_size,
                constraints.hedge_step_size,
            ) && clip_qty > Decimal::ZERO
                && entry_meets_venue_mins(
                    clip_qty,
                    &eval_p,
                    &h_book,
                    dir_buy,
                    p_lim,
                    h_lim,
                    &constraints,
                )
                && let Some(vwap_raw) =
                    pair_crossing_vwap_edge_bps(&eval_p, &h_book, dir_buy, p_lim, h_lim, clip_qty)
                && vwap_raw <= cfg.max_entry_bp
            {
                let net_edge_bp = vwap_raw - rt_fee_bps - spread_surcharge;
                if net_edge_bp.is_finite() {
                    dir_score = Some(FastEntryScore {
                        actionable: false,
                        net_edge_bp,
                    });
                }
            }
        }

        if let Some(cand) = dir_score {
            let better = best.is_none_or(|cur| {
                (
                    cand.actionable,
                    cand.net_edge_bp.total_cmp(&cur.net_edge_bp),
                ) > (cur.actionable, std::cmp::Ordering::Equal)
            });
            if better {
                best = Some(cand);
            }
        }
    }
    best
}

#[cfg(test)]
#[path = "pair_basis_portfolio_ranking_tests.rs"]
mod ranking_tests;
