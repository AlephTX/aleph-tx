//! M12–M14 live-aligned competitor scoring for multi-symbol portfolio `research-replay`
//! (`EdgePerQuotaAllocator` gating in `basis_replay_same_kernel_portfolio.rs`).
//!
//! Replaces naive L1-touch competitor scoring with executable L2 crossing-VWAP, monotonic L2
//! validation, `session_bands`, `spread_cost_entry_coeff`, `toxicity_guard`, `l2_depth_clip`,
//! `entry_meets_venue_mins`, per-symbol & portfolio `TwoLegGross` remaining headroom checks,
//! and optional sided cross-stablecoin `FxScaleTriple` normalization.

use super::super::{BasisReplayConfig, PortfolioEntryCandidate, same_kernel_orders};
use crate::strategy::basis_core::exit_sizing::entry_meets_venue_mins;
use crate::strategy::basis_core::exit_sizing::l2::{
    book_l2_order_valid, pair_crossing_vwap_edge_bps,
};
use crate::strategy::basis_core::{
    BasisCoreConfig, NormalizedLegBook, plan_arb, quantize_shared_step_qty, session_regime_at,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    FxScaleTriple, protective_unwind_price, scale_book_prices_sided,
};
use crate::strategy::track02_allocator::{DepthLevel, cap_paired_clip_notional};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ReplayCompetitorScore {
    /// Executable L2 crossing-VWAP net entry edge (bps, after roundtrip fees, spread surcharge,
    /// and laddering penalty).
    pub(super) net_edge_bp: f64,
    /// Natural atomic one-side clip notional (`plan_qty * max(p_lim, h_lim)`), matching
    /// `PortfolioEntryCandidate::candidate_usd`.
    pub(super) executable_notional_usd: f64,
}

/// Read-only execution/inventory snapshot of an eligible sibling replay symbol at `now_ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::strategy::basis_replay) struct ReplayCompetitorState {
    pub(in crate::strategy::basis_replay) inv_primary: Decimal,
    pub(in crate::strategy::basis_replay) dust_qty: Decimal,
    pub(in crate::strategy::basis_replay) entry_open_ms: Option<u64>,
    pub(in crate::strategy::basis_replay) brake_scale: f64,
    pub(in crate::strategy::basis_replay) regime: SessionRegime,
}

impl ReplayCompetitorState {
    #[cfg(test)]
    pub(super) fn flat(cfg: &BasisReplayConfig, now_ms: u64) -> Self {
        let regime = if cfg.use_dynamic_session_regime {
            session_regime_at(now_ms)
        } else {
            cfg.tape_session_regime
        };
        let dust_qty = cfg
            .constraints
            .primary_step_size
            .min(cfg.constraints.hedge_step_size)
            * Decimal::new(5, 1);
        Self {
            inv_primary: Decimal::ZERO,
            dust_qty,
            entry_open_ms: None,
            brake_scale: 1.0,
            regime,
        }
    }
}

/// Resolve effective session regime for same-kernel active candidate scoring.
pub(in crate::strategy::basis_replay) fn same_kernel_regime(
    cfg: &BasisReplayConfig,
    now_ms: u64,
    frame_regime: SessionRegime,
) -> SessionRegime {
    if cfg.use_dynamic_session_regime {
        session_regime_at(now_ms)
    } else {
        frame_regime
    }
}

/// Build an active [`PortfolioEntryCandidate`] using the post-clip executable L2 crossing-VWAP
/// net edge aligned with the active `session_bands` hurdle and `max_entry_bp` cap.
pub(in crate::strategy::basis_replay) fn make_entry_candidate(
    cfg: &BasisReplayConfig,
    regime: SessionRegime,
    candidate_usd: f64,
    raw_edge_bp: f64,
    req_edge_bp: f64,
    vwap_raw_edge_bp: Option<f64>,
) -> PortfolioEntryCandidate {
    let (eff_entry_bp, eff_max_entry_bp) = match cfg.core.session_bands {
        Some(bands) if bands.enabled => {
            let b = bands.active_band(regime);
            (b.entry_bp, b.max_entry_bp)
        }
        _ => (cfg.core.entry_bp, cfg.core.max_entry_bp),
    };
    let vwap_net_edge_bp = vwap_raw_edge_bp.and_then(|vwap| {
        (vwap.is_finite()
            && req_edge_bp.is_finite()
            && eff_entry_bp.is_finite()
            && eff_max_entry_bp.is_finite()
            && vwap >= req_edge_bp
            && vwap <= eff_max_entry_bp)
            .then(|| (vwap - req_edge_bp + eff_entry_bp).max(0.0))
            .filter(|net| net.is_finite())
    });
    PortfolioEntryCandidate {
        candidate_usd,
        raw_edge_bp,
        req_edge_bp,
        vwap_net_edge_bp,
    }
}

fn ladder_add_penalty_bp(core: &BasisCoreConfig, abs_pos_usd: f64) -> f64 {
    if core.ladder_scale_bps <= 0.0 || core.max_notional_usd <= 0.0 {
        return 0.0;
    }
    let u = (abs_pos_usd / core.max_notional_usd).clamp(0.0, 1.0);
    if u <= core.ladder_floor_frac {
        return 0.0;
    }
    let frac = (u - core.ladder_floor_frac) / (1.0 - core.ladder_floor_frac).max(1e-9);
    core.ladder_scale_bps * frac.powf(core.ladder_convex_power)
}

fn decimal_from_pos_f64(val: f64) -> Option<Decimal> {
    (val.is_finite() && val > 0.0)
        .then(|| Decimal::from_f64_retain(val))
        .flatten()
        .filter(|d| *d > Decimal::ZERO)
}

fn to_depth_levels(levels: &[(Decimal, Decimal)]) -> Vec<DepthLevel> {
    levels
        .iter()
        .filter_map(|(p, s)| {
            Some(DepthLevel {
                price: p.to_f64()?,
                base_size: s.to_f64()?,
            })
        })
        .collect()
}

/// Score a flat sibling replay symbol's visible delayed books using M12–M14 live admission rules.
#[cfg(test)]
pub(super) fn score_visible_replay_competitor(
    cfg: &BasisReplayConfig,
    now_ms: u64,
    vis_p: &NormalizedLegBook,
    vis_h: &NormalizedLegBook,
    sym_reserved_gross_usd: f64,
    port_remaining_one_side_usd: Option<f64>,
) -> Option<ReplayCompetitorScore> {
    score_visible_replay_competitor_with_state(
        cfg,
        now_ms,
        vis_p,
        vis_h,
        sym_reserved_gross_usd,
        port_remaining_one_side_usd,
        ReplayCompetitorState::flat(cfg, now_ms),
        None,
    )
}

/// Score a flat sibling replay symbol with optional sided cross-stablecoin [`FxScaleTriple`].
#[cfg(test)]
pub(super) fn score_visible_replay_competitor_with_fx(
    cfg: &BasisReplayConfig,
    now_ms: u64,
    vis_p: &NormalizedLegBook,
    vis_h: &NormalizedLegBook,
    sym_reserved_gross_usd: f64,
    port_remaining_one_side_usd: Option<f64>,
    fx_scales: Option<FxScaleTriple>,
) -> Option<ReplayCompetitorScore> {
    score_visible_replay_competitor_with_state(
        cfg,
        now_ms,
        vis_p,
        vis_h,
        sym_reserved_gross_usd,
        port_remaining_one_side_usd,
        ReplayCompetitorState::flat(cfg, now_ms),
        fx_scales,
    )
}

/// Score an eligible sibling replay symbol with its read-only [`ReplayCompetitorState`] and
/// optional sided cross-stablecoin [`FxScaleTriple`].
#[allow(clippy::too_many_arguments)]
pub(super) fn score_visible_replay_competitor_with_state(
    cfg: &BasisReplayConfig,
    now_ms: u64,
    vis_p: &NormalizedLegBook,
    vis_h: &NormalizedLegBook,
    sym_reserved_gross_usd: f64,
    port_remaining_one_side_usd: Option<f64>,
    state: ReplayCompetitorState,
    fx_scales: Option<FxScaleTriple>,
) -> Option<ReplayCompetitorScore> {
    if now_ms < cfg.window.eval_start_ms
        || now_ms > cfg.window.eval_end_ms
        || !state.brake_scale.is_finite()
        || state.brake_scale <= 0.0
    {
        return None;
    }
    let effective_core = same_kernel_orders::effective_core_with_roundtrip_fee_gate(cfg);
    if effective_core.book_problem(now_ms, vis_p, vis_h).is_some()
        || !book_l2_order_valid(vis_p)
        || !book_l2_order_valid(vis_h)
    {
        return None;
    }
    let eval_p = if let Some(scales) = fx_scales {
        let scaled = scale_book_prices_sided(vis_p, scales).ok()?;
        if effective_core
            .book_problem(now_ms, &scaled, vis_h)
            .is_some()
        {
            return None;
        }
        scaled
    } else {
        vis_p.clone()
    };

    let (p_bid, p_ask, h_bid, h_ask) = (
        eval_p.bid_px.to_f64()?,
        eval_p.ask_px.to_f64()?,
        vis_h.bid_px.to_f64()?,
        vis_h.ask_px.to_f64()?,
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
    let pm = 0.5 * (p_bid + p_ask);
    let hm = 0.5 * (h_bid + h_ask);
    let spread_bps = (((p_ask - p_bid) / pm) + ((h_ask - h_bid) / hm)) * 10_000.0;
    if !spread_bps.is_finite()
        || (effective_core.toxicity_guard.enabled
            && effective_core.toxicity_guard.max_entry_combined_spread_bps > 0.0
            && spread_bps > effective_core.toxicity_guard.max_entry_combined_spread_bps)
    {
        return None;
    }

    let (eff_entry_bp, eff_exit_bp, eff_max_entry_bp, eff_slippage_bps) =
        match effective_core.session_bands {
            Some(bands) if bands.enabled => {
                let b = bands.active_band(state.regime);
                (b.entry_bp, b.exit_bp, b.max_entry_bp, b.slippage_bps)
            }
            _ => (
                effective_core.entry_bp,
                effective_core.exit_bp,
                effective_core.max_entry_bp,
                effective_core.slippage_bps,
            ),
        };

    // Priority-1 exit preemption & directional restriction on open inventory (matches BasisCore).
    let allowed_dirs: [i8; 2] = if state.inv_primary.abs() > state.dust_qty {
        let pos_sign: i8 = if state.inv_primary > Decimal::ZERO {
            1
        } else {
            -1
        };
        let hold_ms = now_ms.saturating_sub(state.entry_open_ms.unwrap_or(now_ms));
        let cap_ms = effective_core
            .kalman_basis
            .map_or(u64::MAX, |c| c.max_hold_ms_cap);
        let timed_out = hold_ms >= effective_core.max_hold_ms.min(cap_ms);
        let close_edge_bp = if pos_sign > 0 {
            ((p_bid / h_ask) - 1.0) * 10_000.0
        } else {
            ((h_bid / p_ask) - 1.0) * 10_000.0
        };
        if timed_out || !close_edge_bp.is_finite() || close_edge_bp >= eff_exit_bp {
            return None;
        }
        [pos_sign, 0]
    } else {
        [1, -1]
    };

    let pos_usd = state.inv_primary.abs().to_f64().unwrap_or(f64::MAX) * pm;
    if !pos_usd.is_finite() {
        return None;
    }
    let min_entry_usd = cfg.constraints.min_entry_notional_usd();
    let remaining_pos_usd = effective_core.max_notional_usd - pos_usd;
    if remaining_pos_usd < min_entry_usd {
        return None;
    }

    let penalty_bp = ladder_add_penalty_bp(&effective_core, pos_usd);
    let rt_fee_bps = effective_core.total_roundtrip_fee_bps();
    let spread_surcharge = effective_core.spread_cost_entry_coeff.max(0.0) * spread_bps;
    let req_edge_bp = eff_entry_bp + penalty_bp + rt_fee_bps + spread_surcharge;
    if !req_edge_bp.is_finite() || !eff_max_entry_bp.is_finite() {
        return None;
    }

    if let Some(rem) = port_remaining_one_side_usd
        && (!rem.is_finite() || rem <= 0.0)
    {
        return None;
    }
    if !sym_reserved_gross_usd.is_finite() || sym_reserved_gross_usd < 0.0 {
        return None;
    }
    let sym_cap = effective_core
        .max_notional_usd
        .min(effective_core.max_total_notional_usd);
    let sym_rem = (sym_cap - 0.5 * sym_reserved_gross_usd)
        .max(0.0)
        .min(remaining_pos_usd.max(0.0));
    let eff_clip_usd = (effective_core.clip_usd * state.brake_scale).min(remaining_pos_usd);
    let cap_limit_usd = eff_clip_usd.min(effective_core.max_order_usd).min(sym_rem);
    if cap_limit_usd < min_entry_usd {
        return None;
    }
    let cap_usd = decimal_from_pos_f64(cap_limit_usd)?;
    let p_step = cfg.constraints.primary_step_size;
    let h_step = cfg.constraints.hedge_step_size;

    let mut best: Option<ReplayCompetitorScore> = None;
    for &dir in &allowed_dirs {
        if dir == 0 {
            continue;
        }
        let dir_buy = dir > 0;
        let raw_l1 = if dir_buy {
            ((h_bid - p_ask) / p_ask) * 10_000.0
        } else {
            ((p_bid - h_ask) / h_ask) * 10_000.0
        };
        if !raw_l1.is_finite() || raw_l1 > eff_max_entry_bp {
            continue;
        }
        let Ok(p_lim) = protective_unwind_price(&eval_p, dir_buy, eff_slippage_bps) else {
            continue;
        };
        let Ok(h_lim) = protective_unwind_price(vis_h, !dir_buy, eff_slippage_bps) else {
            continue;
        };
        let (p_touch, h_touch) = if dir_buy {
            (eval_p.ask_px, vis_h.bid_px)
        } else {
            (eval_p.bid_px, vis_h.ask_px)
        };
        let p_bound = p_touch.max(p_lim);
        let h_bound = h_touch.max(h_lim).max(vis_h.mid_px_upper());
        let Some(raw_cap_qty) = cap_usd.checked_div(p_bound.max(h_bound)) else {
            continue;
        };
        let Ok(cap_qty) = quantize_shared_step_qty(raw_cap_qty, p_step, h_step) else {
            continue;
        };
        if cap_qty <= Decimal::ZERO {
            continue;
        }
        let Some(plan) = plan_arb(
            &eval_p,
            vis_h,
            dir_buy,
            req_edge_bp,
            p_lim,
            h_lim,
            effective_core.take_fraction,
        ) else {
            continue;
        };
        let Ok(mut plan_qty) =
            quantize_shared_step_qty(plan.scaled_qty.min(cap_qty), p_step, h_step)
        else {
            continue;
        };
        if plan_qty <= Decimal::ZERO {
            continue;
        }
        let ref_px = p_lim.max(h_lim).to_f64().unwrap_or(0.0);
        if !ref_px.is_finite() || ref_px <= 0.0 {
            continue;
        }
        if let Some(depth_cfg) = cfg.track02_extensions.and_then(|e| e.l2_depth_clip) {
            let p_lvls = to_depth_levels(if dir_buy { &eval_p.asks } else { &eval_p.bids });
            let h_lvls = to_depth_levels(if !dir_buy { &vis_h.asks } else { &vis_h.bids });
            let desired_usd = plan_qty.to_f64().unwrap_or(0.0) * ref_px;
            let capped_usd = cap_paired_clip_notional(depth_cfg, desired_usd, &p_lvls, &h_lvls);
            if capped_usd + 1e-9 < desired_usd {
                let capped_dec =
                    Decimal::from_f64_retain(capped_usd / ref_px).unwrap_or(Decimal::ZERO);
                plan_qty = if capped_dec > Decimal::ZERO {
                    quantize_shared_step_qty(capped_dec, p_step, h_step).unwrap_or(Decimal::ZERO)
                } else {
                    Decimal::ZERO
                };
            }
        }
        if plan_qty <= Decimal::ZERO
            || !entry_meets_venue_mins(
                plan_qty,
                &eval_p,
                vis_h,
                dir_buy,
                p_lim,
                h_lim,
                &cfg.constraints,
            )
        {
            continue;
        }
        let exec_notional_usd = plan_qty.to_f64().unwrap_or(0.0) * ref_px;
        if !exec_notional_usd.is_finite() || exec_notional_usd <= 0.0 {
            continue;
        }
        if let Some(port_rem) = port_remaining_one_side_usd
            && exec_notional_usd > port_rem + 1e-6
        {
            continue;
        }
        let Some(vwap_raw) =
            pair_crossing_vwap_edge_bps(&eval_p, vis_h, dir_buy, p_lim, h_lim, plan_qty)
        else {
            continue;
        };
        if !vwap_raw.is_finite() || vwap_raw > eff_max_entry_bp || vwap_raw < req_edge_bp {
            continue;
        }
        let net_edge_bp = (vwap_raw - req_edge_bp + eff_entry_bp).max(0.0);
        if !net_edge_bp.is_finite() {
            continue;
        }
        let cand = ReplayCompetitorScore {
            net_edge_bp,
            executable_notional_usd: exec_notional_usd,
        };
        if best.is_none_or(|cur| cand.net_edge_bp > cur.net_edge_bp) {
            best = Some(cand);
        }
    }
    best
}

#[cfg(test)]
#[path = "basis_replay_portfolio_ranking_tests.rs"]
mod tests;
