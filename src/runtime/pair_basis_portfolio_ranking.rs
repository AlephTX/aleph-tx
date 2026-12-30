//! Zero-I/O size-aware L2 crossing-VWAP and sided-FX candidate ranking for multi-pair
//! `PairBasisCoordinator` portfolio dispatch.
//!
//! Eliminates L1-dust-stub and mid-FX "ghost winner" starvation by evaluating each flat slot
//! against its true executable clip size, venue minimums, optional `leg2_liquidity_guard`
//! coverage ratio, and sided `FxScaleTriple` (`buy_primary` / `sell_primary`) before ranking.

use super::{PortfolioTelemetry, SiblingBudgetSnapshot};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::PortfolioRiskCaps;
use crate::runtime::pair_basis_portfolio::config::PortfolioNotionalCapBasis;
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::exit_sizing::entry_meets_venue_mins;
use crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps;
use crate::strategy::basis_core::{
    NormalizedLegBook, plan_arb, quantize_shared_step_qty, shared_step_lcm,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, effective_equity_after_reserve,
    protective_unwind_price, scale_book_prices_sided,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Read-only live portfolio headroom and admission view passed into slot ranking so slots
/// blocked by remaining portfolio notional cap, per-venue margin/leverage caps, cooldowns,
/// retry backoffs, or unpriced-reserve daily-loss breaches never preempt executable peers.
#[derive(Clone, Copy)]
pub(in crate::runtime::pair_basis_portfolio) struct PortfolioRankingBudget<'a> {
    pub(in crate::runtime::pair_basis_portfolio) telemetry: &'a PortfolioTelemetry,
    pub(in crate::runtime::pair_basis_portfolio) daily_loss: &'a DailyLossGuard,
    pub(in crate::runtime::pair_basis_portfolio) caps: PortfolioRiskCaps,
    pub(in crate::runtime::pair_basis_portfolio) notional_cap_basis: PortfolioNotionalCapBasis,
    pub(in crate::runtime::pair_basis_portfolio) slot_retry_after_ms: &'a [u64],
    pub(in crate::runtime::pair_basis_portfolio) portfolio_unpriced_reserve_usd: f64,
}

impl PortfolioTelemetry {
    fn venue_leverage_headroom_checked(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        extra_margin_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
    ) -> Option<f64> {
        let &(equity, avail) = self.venue_accounts.get(venue)?;
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
            || !extra_margin_usd.is_finite()
            || !venue_open_notional_usd.is_finite()
            || venue_open_notional_usd < 0.0
            || !max_venue_margin_util.is_finite()
            || !max_venue_leverage.is_finite()
            || max_venue_leverage <= 0.0
        {
            return None;
        }
        let intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            + extra_margin_usd.max(0.0);
        let eff_avail = (avail - intra).max(0.0);
        let util = ((equity - eff_avail).max(0.0)) / equity;
        if util >= max_venue_margin_util {
            return None;
        }
        let rem = (equity * max_venue_leverage - venue_open_notional_usd).max(0.0);
        rem.is_finite().then_some(rem)
    }

    /// Resolve per-tick portfolio & per-venue entry budget with remaining-headroom clip downsizing.
    ///
    /// Caps the entry clip ceiling to remaining portfolio notional and per-venue leverage headroom
    /// whenever that headroom is `< clip_usd` yet `>= min_entry_usd`, failing closed with the
    /// exact diagnostic reason when below `min_entry_usd`, stale, or margin-utilization capped.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn resolve_entry_budget_with_extra_margin(
        &self,
        siblings: SiblingBudgetSnapshot,
        slot: crate::strategy::pair_basis::SlotValuation,
        ts: u64,
        clip_usd: f64,
        min_entry_usd: f64,
        venues: (&'static str, &'static str),
        extra_venue_margin_usd: (f64, f64),
        caps: PortfolioRiskCaps,
        notional_cap_basis: PortfolioNotionalCapBasis,
    ) -> EntryGateDecision {
        let (window, total_open, p_open, h_open) = siblings.with_slot(slot);
        if ts == 0 || !window.is_some_and(|(lo, hi)| ts >= lo && ts <= hi) {
            return EntryGateDecision::Block("stale_open_position_valuation");
        }
        if !total_open.is_finite()
            || total_open < 0.0
            || !caps.portfolio_max_notional_usd.is_finite()
            || caps.portfolio_max_notional_usd <= 0.0
            || !clip_usd.is_finite()
            || clip_usd <= 0.0
            || !min_entry_usd.is_finite()
            || min_entry_usd < 0.0
        {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let scale = match notional_cap_basis {
            PortfolioNotionalCapBasis::LegacyOneSide => 1.0,
            PortfolioNotionalCapBasis::TwoLegGross => 2.0,
        };
        let port_rem = (caps.portfolio_max_notional_usd / scale - total_open).max(0.0);
        if !port_rem.is_finite() || port_rem <= 1e-9 || port_rem + 1e-6 < min_entry_usd {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let Some(p_rem) = self.venue_leverage_headroom_checked(
            venues.0,
            p_open,
            extra_venue_margin_usd.0,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
        ) else {
            return EntryGateDecision::Block("portfolio_notional_cap");
        };
        let Some(h_rem) = self.venue_leverage_headroom_checked(
            venues.1,
            h_open,
            extra_venue_margin_usd.1,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
        ) else {
            return EntryGateDecision::Block("portfolio_notional_cap");
        };
        if p_rem <= 1e-9
            || p_rem + 1e-6 < min_entry_usd
            || h_rem <= 1e-9
            || h_rem + 1e-6 < min_entry_usd
        {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let eff_clip = clip_usd.min(port_rem).min(p_rem).min(h_rem);
        if eff_clip + 1e-6 >= clip_usd {
            EntryGateDecision::Allow
        } else {
            EntryGateDecision::AllowCapped(eff_clip)
        }
    }

    #[cfg(test)]
    pub(in crate::runtime::pair_basis_portfolio) fn venue_allows_entry_with_extra_margin(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        clip_usd: f64,
        extra_margin_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
    ) -> bool {
        let Some(&(equity, avail)) = self.venue_accounts.get(venue) else {
            return false;
        };
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
            || !extra_margin_usd.is_finite()
        {
            return false;
        }
        let intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            + extra_margin_usd.max(0.0);
        let eff_avail = (avail - intra).max(0.0);
        let util = ((equity - eff_avail).max(0.0)) / equity;
        if util >= max_venue_margin_util {
            return false;
        }
        venue_open_notional_usd + clip_usd <= equity * max_venue_leverage + 1e-6
    }

    pub(in crate::runtime::pair_basis_portfolio) fn effective_equity_usd<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> f64 {
        let reserve: f64 = coords
            .iter()
            .map(PairBasisCoordinator::intra_window_unpriced_reserve_usd)
            .sum();
        effective_equity_after_reserve(self.total_equity_usd(), reserve)
    }

    pub(in crate::runtime::pair_basis_portfolio) fn ranking_budget<
        'a,
        P: VenuePort,
        H: VenuePort,
    >(
        &'a self,
        coords: &[PairBasisCoordinator<P, H>],
        daily_loss: &'a DailyLossGuard,
        caps: PortfolioRiskCaps,
        notional_cap_basis: PortfolioNotionalCapBasis,
        slot_retry_after_ms: &'a [u64],
    ) -> PortfolioRankingBudget<'a> {
        let portfolio_unpriced_reserve_usd = coords
            .iter()
            .map(PairBasisCoordinator::intra_window_unpriced_reserve_usd)
            .sum();
        PortfolioRankingBudget {
            telemetry: self,
            daily_loss,
            caps,
            notional_cap_basis,
            slot_retry_after_ms,
            portfolio_unpriced_reserve_usd,
        }
    }

    /// Clear a portfolio-managed slot's intra-window unpriced loss reserve ONLY once
    /// `PortfolioTelemetry` holds authoritative finite positive equity snapshots for BOTH
    /// venues at `observed_at_ms >= coord.last_unpriced_reserve_ms()`.
    pub(in crate::runtime::pair_basis_portfolio) fn maybe_clear_slot_unpriced_reserve<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coord: &mut PairBasisCoordinator<P, H>,
    ) {
        if coord.intra_window_unpriced_reserve_usd() == 0.0 {
            return;
        }
        let need_ms = coord.last_unpriced_reserve_ms();
        let cfg = coord.config();
        let fresh_obs = |venue: &'static str| {
            self.venue_account_observed_ms
                .get(venue)
                .copied()
                .filter(|&obs| obs > 0 && obs >= need_ms)
        };
        if let (Some(p_obs), Some(h_obs)) = (
            fresh_obs(cfg.primary.venue.as_str()),
            fresh_obs(cfg.hedge.venue.as_str()),
        ) {
            coord.clear_intra_window_unpriced_reserve(p_obs.max(h_obs));
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn clear_reconciled_unpriced_reserves<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &mut [PairBasisCoordinator<P, H>],
    ) {
        for coord in coords {
            self.maybe_clear_slot_unpriced_reserve(coord);
        }
    }
}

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
    let portfolio_loss_blocked = budget.is_some_and(|b| {
        let eff_eq = effective_equity_after_reserve(
            b.telemetry.total_equity_usd(),
            b.portfolio_unpriced_reserve_usd,
        );
        b.daily_loss.would_breach(eff_eq, utc_day_from_ms(now_ms))
    });
    let mut keys: Vec<(u8, u64, bool, f64, usize)> = Vec::with_capacity(coords.len());
    for (idx, coord) in coords.iter().enumerate() {
        if let Some(since_ms) = coord.confirmed_unplanned_residual_since_ms() {
            keys.push((3, since_ms, true, f64::INFINITY, idx));
        } else if coord.has_active_passive_exit() {
            keys.push((2, u64::MAX, true, f64::INFINITY, idx));
        } else if coord.has_open_position() {
            keys.push((1, u64::MAX, true, f64::INFINITY, idx));
        } else {
            let score = score_flat_slot_candidate(
                coords,
                idx,
                coord,
                now_ms,
                fx_provider,
                budget,
                portfolio_loss_blocked,
            );
            let (actionable, net_edge_bp) = score.map_or((false, f64::NEG_INFINITY), |s| {
                (s.actionable, s.net_edge_bp)
            });
            keys.push((0, u64::MAX, actionable, net_edge_bp, idx));
        }
    }
    keys.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| a.4.cmp(&b.4))
    });
    keys.into_iter().map(|(_, _, _, _, idx)| idx).collect()
}

fn score_flat_slot_candidate<P, H, F>(
    coords: &[PairBasisCoordinator<P, H>],
    idx: usize,
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
    budget: Option<PortfolioRankingBudget<'_>>,
    portfolio_loss_blocked: bool,
) -> Option<FastEntryScore>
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
    let headroom_cap_usd = if let Some(b) = budget {
        if portfolio_loss_blocked || b.slot_retry_after_ms.get(idx).copied().unwrap_or(0) > now_ms {
            return None;
        }
        let cfg = coord.config();
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if b.telemetry.venue_in_cooldown(p_venue, now_ms)
            || b.telemetry.venue_in_cooldown(h_venue, now_ms)
        {
            return None;
        }
        let siblings = SiblingBudgetSnapshot::capture(coords, idx, p_venue, h_venue);
        if siblings.pending_position_confirmation || siblings.confirmed_unplanned_residual {
            return None;
        }
        let slot_val = coord.slot_valuation();
        let min_entry_usd = cfg
            .primary
            .min_order_notional_usd
            .max(cfg.hedge.min_order_notional_usd);
        match b.telemetry.resolve_entry_budget_with_extra_margin(
            siblings,
            slot_val,
            now_ms,
            cfg.clip_usd,
            min_entry_usd,
            (p_venue, h_venue),
            (0.0, 0.0),
            b.caps,
            b.notional_cap_basis,
        ) {
            EntryGateDecision::Block(_) => return None,
            EntryGateDecision::Allow => Some(cfg.clip_usd),
            EntryGateDecision::AllowCapped(cap) => Some(cap + 1e-6),
        }
    } else {
        None
    };
    estimate_fast_net_entry_edge_bp_with_headroom(coord, now_ms, fx_provider, headroom_cap_usd)
}

#[cfg(test)]
#[path = "pair_basis_portfolio_ranking_tests.rs"]
mod ranking_tests;
