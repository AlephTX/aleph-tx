//! Zero-I/O size-aware L2 crossing-VWAP and sided-FX candidate ranking for multi-pair
//! `PairBasisCoordinator` portfolio dispatch.
//!
//! Eliminates L1-dust-stub and mid-FX "ghost winner" starvation by evaluating each flat slot
//! against its true executable clip size, venue minimums, optional `leg2_liquidity_guard`
//! coverage ratio, and sided `FxScaleTriple` (`buy_primary` / `sell_primary`) before ranking.

use super::SiblingBudgetSnapshot;
use super::budget::{PortfolioRankingBudget, slot_effective_imr, uses_per_leg_venue_open};
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::PortfolioLoopPolicy;
use crate::runtime::pair_basis_portfolio::config::PortfolioFlatRankingMode;
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::exit_sizing::entry_meets_venue_mins;
use crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps;
use crate::strategy::basis_core::{NormalizedLegBook, plan_arb, quantize_shared_step_qty};
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, apply_funding_carry_to_edge, funding_direction_blackout_blocked,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, effective_equity_after_reserve,
    protective_unwind_price, scale_book_prices_sided,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FastEntryScore {
    /// True iff `plan_arb` yields an executable clip clearing `entry_bp` + fees + venue minimums.
    pub(super) actionable: bool,
    /// Executable L2 crossing-VWAP net entry edge (bps, after 4-leg taker fees & spread surcharge).
    pub(super) net_edge_bp: f64,
    /// Executable one-side clip notional (`USD`) corresponding to `net_edge_bp`.
    pub(super) executable_notional_usd: f64,
    /// Exact shared-grid minimum executable one-side notional (`USD`).
    pub(super) min_executable_notional_usd: f64,
}

pub(super) fn book_l2_order_valid(book: &NormalizedLegBook) -> bool {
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
#[cfg(test)]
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
    estimate_fast_net_entry_edge_bp_with_headroom(coord, now_ms, fx_provider, None)
}

#[cfg(test)]
pub(super) fn estimate_fast_net_entry_edge_bp_with_headroom<P, H, F>(
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
    headroom_cap_usd: Option<f64>,
) -> Option<FastEntryScore>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    estimate_fast_net_entry_edge_bp_with_policy(
        coord,
        now_ms,
        fx_provider,
        headroom_cap_usd,
        FundingCarryRankingConfig::default(),
    )
}

pub(super) fn estimate_fast_net_entry_edge_bp_with_policy<P, H, F>(
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
    headroom_cap_usd: Option<f64>,
    funding_carry_ranking: FundingCarryRankingConfig,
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
    let funding_clock =
        if cfg.market_meta.funding_settlement.enabled || funding_carry_ranking.enabled {
            coord.venue_funding_sample(now_ms)
        } else {
            None
        };
    if cfg.market_meta.funding_settlement.enabled
        && cfg.market_meta.require_fresh_funding_for_entry
        && funding_clock.is_none()
    {
        return None;
    }
    let audit = coord.audit();
    let (fx_scales, eval_p_owned) = if audit.requires_cross_stablecoin_peg {
        let fx = fx_provider(&audit.primary_settlement, &audit.hedge_settlement, now_ms);
        let resolved = cfg.resolve_fx(true, fx, now_ms).ok()?;
        if resolved.entry_block_reason.is_some() || resolved.parity_fallback {
            return None;
        }
        let scaled = scale_book_prices_sided(&p_book, resolved.scales).ok()?;
        if core_cfg.book_problem(now_ms, &scaled, &h_book).is_some() {
            return None;
        }
        (resolved.scales, Some(scaled))
    } else {
        (crate::strategy::pair_basis::FxScaleTriple::PARITY, None)
    };
    let eval_p = eval_p_owned.as_ref().unwrap_or(&p_book);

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

    let regime = cfg.session_regime_at(now_ms);
    let eff_entry_bp = cfg.effective_entry_bp_for_regime(regime);
    let eff_max_entry_bp = cfg.effective_max_entry_bp_for_regime(regime);
    let eff_slippage_bps = cfg.effective_slippage_bps_for_regime(regime);
    let mid_basis_bps = ((0.5 * (p_bid + p_ask)) / (0.5 * (h_bid + h_ask)) - 1.0) * 10_000.0;
    let rt_fee_bps = 2.0 * (cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps);
    let spread_surcharge = cfg.spread_cost_entry_coeff.max(0.0) * spread_bps;
    let req_edge_bp = eff_entry_bp + rt_fee_bps + spread_surcharge;
    let constraints = cfg.to_leg_constraints().ok()?;
    let mut cap_limit_usd = cfg
        .clip_usd
        .min(cfg.max_order_usd)
        .min(cfg.max_notional_usd)
        .min(cfg.max_total_notional_usd);
    if let Some(rem) = headroom_cap_usd {
        if !rem.is_finite() || rem <= 0.0 {
            return None;
        }
        cap_limit_usd = cap_limit_usd.min(rem);
    }
    let cap_usd = decimal_from_pos_f64(cap_limit_usd)?;
    let take_frac_dec = decimal_from_pos_f64(cfg.entry_take_fraction)?;
    let first_leg = coord.resolved_first_leg();
    let second_leg = first_leg.other();
    let mut best: Option<FastEntryScore> = None;
    for dir_buy in [true, false] {
        if funding_direction_blackout_blocked(
            &cfg.market_meta.funding_settlement,
            funding_clock,
            now_ms,
            dir_buy,
        ) {
            continue;
        }
        let raw_l1 = if dir_buy {
            ((h_bid - p_ask) / p_ask) * 10_000.0
        } else {
            ((p_bid - h_ask) / h_ask) * 10_000.0
        };
        if !raw_l1.is_finite() || raw_l1 > eff_max_entry_bp {
            continue;
        }
        let primary_scale = fx_scales.for_primary_side(dir_buy);
        let Ok(p_native_lim) = protective_unwind_price(&p_book, dir_buy, eff_slippage_bps) else {
            continue;
        };
        let Some(p_lim) = p_native_lim.checked_mul(primary_scale) else {
            continue;
        };
        let Ok(h_lim) = protective_unwind_price(&h_book, !dir_buy, eff_slippage_bps) else {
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
        let (raw_sec_book, sec_buy, raw_sec_lim) = match second_leg {
            LegRole::Primary => (&p_book, dir_buy, p_native_lim),
            LegRole::Hedge => (&h_book, !dir_buy, h_lim),
        };
        if cfg.leg2_liquidity_guard.enabled {
            if coord
                .leg2_guard_entry_block_reason(now_ms, raw_sec_book)
                .is_some()
            {
                continue;
            }
            let sec_levels = if sec_buy {
                raw_sec_book.asks.len()
            } else {
                raw_sec_book.bids.len()
            };
            let Some(req_ratio) = cfg
                .leg2_liquidity_guard
                .effective_coverage_ratio(sec_levels)
            else {
                continue;
            };
            let Some(sec_wire_lim) =
                coord.quantize_leg_limit_price(second_leg, raw_sec_lim, sec_buy)
            else {
                continue;
            };
            let sec_vis = raw_sec_book.visible_size_within_limit(sec_buy, sec_wire_lim);
            let safe_qty = cfg.safe_leg2_guarded_qty(sec_vis, req_ratio);
            cap_qty = cap_qty.min(safe_qty);
            if cap_qty <= Decimal::ZERO {
                continue;
            }
        }
        let kalman_ok = crate::strategy::pair_basis::preview_kalman_entry_allowed_for_books(
            coord.core(),
            now_ms,
            eval_p,
            &h_book,
            mid_basis_bps,
            spread_bps,
            regime,
            dir_buy,
        );

        // 1. Prefer the exact profitable executable clip `plan_arb` + `bounded_entry_limits` would submit.
        let mut dir_score: Option<FastEntryScore> = None;
        if let Some(plan) = plan_arb(
            eval_p,
            &h_book,
            dir_buy,
            req_edge_bp,
            p_lim,
            h_lim,
            cfg.entry_take_fraction,
        ) && let Ok(init_qty) = quantize_shared_step_qty(
            plan.scaled_qty.min(cap_qty),
            constraints.primary_step_size,
            constraints.hedge_step_size,
        ) && init_qty > Decimal::ZERO
        {
            let bounded = if cfg.leg1_edge_bounded_min_net_bps.is_some() {
                let ctx = crate::strategy::pair_basis::PairLimitContext {
                    first_leg,
                    direction_primary_buy: dir_buy,
                    reduce_only: false,
                    timed_out: false,
                    effective_exit_bp: cfg.effective_band_exit_bp_for_regime(regime),
                    eval_primary: eval_p,
                    hedge_book: &h_book,
                    primary_price_scale: primary_scale,
                    primary_native_limit: p_native_lim,
                    hedge_native_limit: h_lim,
                };
                cfg.bounded_entry_limits_with_l1_fallback(
                    ctx,
                    raw_sec_book,
                    init_qty,
                    |leg, px, buy| coord.quantize_leg_limit_price(leg, px, buy),
                )
                .and_then(|(bp_nat, bh_nat, bq)| {
                    let bp_eval = bp_nat.checked_mul(primary_scale)?;
                    let plan2 = plan_arb(
                        eval_p,
                        &h_book,
                        dir_buy,
                        req_edge_bp,
                        bp_eval,
                        bh_nat,
                        cfg.entry_take_fraction,
                    )?;
                    let q2 = quantize_shared_step_qty(
                        plan2.scaled_qty.min(bq),
                        constraints.primary_step_size,
                        constraints.hedge_step_size,
                    )
                    .ok()?;
                    (q2 > Decimal::ZERO).then_some((bp_eval, bh_nat, q2))
                })
            } else {
                Some((p_lim, h_lim, init_qty))
            };
            if let Some((eff_p_lim, eff_h_lim, plan_qty)) = bounded
                && entry_meets_venue_mins(
                    plan_qty,
                    eval_p,
                    &h_book,
                    dir_buy,
                    eff_p_lim,
                    eff_h_lim,
                    &constraints,
                )
                && let Some(vwap_raw) = pair_crossing_vwap_edge_bps(
                    eval_p, &h_book, dir_buy, eff_p_lim, eff_h_lim, plan_qty,
                )
                && vwap_raw <= eff_max_entry_bp
                && vwap_raw >= req_edge_bp
            {
                let net_edge_bp = vwap_raw - rt_fee_bps - spread_surcharge;
                let (adj_edge_bp, carry_ok) = apply_funding_carry_to_edge(
                    &funding_carry_ranking,
                    net_edge_bp,
                    funding_clock,
                    now_ms,
                    dir_buy,
                    24.0,
                );
                if adj_edge_bp.is_finite() {
                    let exec_usd = plan_qty
                        .checked_mul(p_touch.max(eff_p_lim).max(h_touch.max(eff_h_lim)))
                        .and_then(|v| v.to_f64())
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(cap_limit_usd);
                    let min_exec_usd = constraints
                        .min_executable_paired_entry_notional_usd(
                            eval_p, &h_book, dir_buy, eff_p_lim, eff_h_lim, None, None,
                        )
                        .unwrap_or(exec_usd)
                        .min(exec_usd);
                    dir_score = Some(FastEntryScore {
                        actionable: carry_ok && kalman_ok,
                        net_edge_bp: adj_edge_bp,
                        executable_notional_usd: exec_usd,
                        min_executable_notional_usd: min_exec_usd,
                    });
                }
            }
        }

        // 2. If below `entry_bp` or floor-rejected, rank deep books as non-actionable (`false`).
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
                    eval_p,
                    &h_book,
                    dir_buy,
                    p_lim,
                    h_lim,
                    &constraints,
                )
                && let Some(vwap_raw) =
                    pair_crossing_vwap_edge_bps(eval_p, &h_book, dir_buy, p_lim, h_lim, clip_qty)
                && vwap_raw <= eff_max_entry_bp
            {
                let net_edge_bp = vwap_raw - rt_fee_bps - spread_surcharge;
                let (adj_edge_bp, _) = apply_funding_carry_to_edge(
                    &funding_carry_ranking,
                    net_edge_bp,
                    funding_clock,
                    now_ms,
                    dir_buy,
                    24.0,
                );
                if adj_edge_bp.is_finite() {
                    let exec_usd = clip_qty
                        .checked_mul(p_touch.max(p_lim).max(h_touch.max(h_lim)))
                        .and_then(|v| v.to_f64())
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(cap_limit_usd);
                    dir_score = Some(FastEntryScore {
                        actionable: false,
                        net_edge_bp: adj_edge_bp,
                        executable_notional_usd: exec_usd,
                        min_executable_notional_usd: exec_usd,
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

pub(super) fn sort_slot_indices_with_budget<P, H, F>(
    indices: &mut [usize],
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: u64,
    fx_provider: &mut F,
    budget: Option<PortfolioRankingBudget<'_>>,
) where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    if indices.len() <= 1 {
        return;
    }
    let portfolio_loss_blocked = budget.is_some_and(|b| {
        let eff_eq = effective_equity_after_reserve(
            b.telemetry.total_equity_usd(),
            b.portfolio_unpriced_reserve_usd,
        );
        b.daily_loss.would_breach(eff_eq, utc_day_from_ms(now_ms))
    });
    let mut keys: Vec<(u8, u64, bool, f64, usize)> = Vec::with_capacity(indices.len());
    for &idx in indices.iter() {
        let coord = &coords[idx];
        if let Some(since_ms) = coord.confirmed_unplanned_residual_since_ms() {
            keys.push((3, since_ms, true, f64::INFINITY, idx));
        } else if coord.has_active_passive_exit() {
            keys.push((2, u64::MAX, true, f64::INFINITY, idx));
        } else if coord.has_open_position() {
            keys.push((1, u64::MAX, true, f64::INFINITY, idx));
        } else {
            let (actionable, rank_score) = score_flat_slot_candidate(
                coords,
                idx,
                coord,
                now_ms,
                fx_provider,
                budget,
                portfolio_loss_blocked,
            )
            .unwrap_or((false, f64::NEG_INFINITY));
            keys.push((0, u64::MAX, actionable, rank_score, idx));
        }
    }
    keys.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| a.4.cmp(&b.4))
    });
    for (slot, (_, _, _, _, idx)) in indices.iter_mut().zip(keys) {
        *slot = idx;
    }
}

#[cfg(test)]
pub(super) fn prioritize_slot_indices_with_budget<P, H, F>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: u64,
    fx_provider: &mut F,
    budget: Option<PortfolioRankingBudget<'_>>,
) -> Vec<usize>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    let mut indices: Vec<usize> = (0..coords.len()).collect();
    sort_slot_indices_with_budget(&mut indices, coords, now_ms, fx_provider, budget);
    indices
}

fn score_flat_slot_candidate<P, H, F>(
    coords: &[PairBasisCoordinator<P, H>],
    idx: usize,
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
    budget: Option<PortfolioRankingBudget<'_>>,
    portfolio_loss_blocked: bool,
) -> Option<(bool, f64)>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    if coord.is_halted()
        || coord.has_pending_position_confirmation()
        || coord.entry_cooldown_active(now_ms)
        || coord
            .incomplete_cash_or_reserve_entry_block(now_ms, None)
            .is_some()
    {
        return None;
    }
    let cfg = coord.config();
    let (headroom_cap_usd, rank_mode, eff_imr, carry_cfg) = if let Some(b) = budget {
        if portfolio_loss_blocked
            || b.slot_retry_after_ms.get(idx).copied().unwrap_or(0) > now_ms
            || b.rotation_reentry_until_ms
                .and_then(|s| s.get(idx).copied())
                .is_some_and(|until| now_ms < until)
        {
            return None;
        }
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if b.telemetry.venue_in_cooldown(p_venue, now_ms)
            || b.telemetry.venue_in_cooldown(h_venue, now_ms)
        {
            return None;
        }
        let per_leg = uses_per_leg_venue_open(b.flat_ranking_mode);
        let mut siblings =
            SiblingBudgetSnapshot::capture_with_mode(coords, idx, p_venue, h_venue, per_leg);
        let venue_deductions = b
            .telemetry
            .venue_equity_deductions_for_pair(coords, p_venue, h_venue);
        let extra_margin = b.virtual_overlay.map_or((0.0, 0.0), |ov| {
            siblings.apply_virtual_overlay(ov, p_venue, h_venue)
        });
        if siblings.pending_position_confirmation || siblings.confirmed_unplanned_residual {
            return None;
        }
        let slot_val = coord.slot_valuation();
        let min_entry_usd = cfg
            .primary
            .min_order_notional_usd
            .max(cfg.hedge.min_order_notional_usd);
        let eff_imr =
            slot_effective_imr(cfg, b.caps.max_venue_leverage, b.flat_ranking_mode, now_ms);
        let policy = PortfolioLoopPolicy {
            notional_cap_basis: b.notional_cap_basis,
            flat_ranking_mode: b.flat_ranking_mode,
            funding_carry_ranking: b.funding_carry_ranking,
            slot_caps: b.slot_caps,
            ..PortfolioLoopPolicy::default()
        };
        let cap = match b.telemetry.resolve_entry_budget_with_policy_and_deductions(
            siblings,
            slot_val,
            now_ms,
            cfg.clip_usd,
            min_entry_usd,
            (p_venue, h_venue),
            extra_margin,
            venue_deductions,
            b.caps,
            policy,
            Some(eff_imr),
        ) {
            EntryGateDecision::Block(_) => return None,
            EntryGateDecision::Allow => Some(cfg.clip_usd),
            EntryGateDecision::AllowCapped(c) => Some(c + 1e-6),
        };
        (cap, b.flat_ranking_mode, eff_imr, b.funding_carry_ranking)
    } else {
        (
            None,
            PortfolioFlatRankingMode::NetEdgeBps,
            0.20,
            FundingCarryRankingConfig::default(),
        )
    };
    let s = estimate_fast_net_entry_edge_bp_with_policy(
        coord,
        now_ms,
        fx_provider,
        headroom_cap_usd,
        carry_cfg,
    )?;
    let rank_score = match rank_mode {
        PortfolioFlatRankingMode::NetEdgeBps => s.net_edge_bp,
        PortfolioFlatRankingMode::MarginEfficiency { .. } => {
            if s.net_edge_bp > 0.0 {
                s.net_edge_bp / eff_imr
            } else {
                s.net_edge_bp
            }
        }
    };
    rank_score.is_finite().then_some((s.actionable, rank_score))
}

#[cfg(test)]
#[path = "pair_basis_portfolio_ranking_tests.rs"]
mod ranking_tests;
