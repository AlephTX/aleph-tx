//! Opt-in no-allocator sibling flat-entry ranking (`NetEdgeBps` / `MarginEfficiency`) and
//! `FundingCarryRankingConfig` headroom arbitration for multi-symbol `research-replay`
//! portfolios (Milestone 20 Pillar 20B), mirroring live/shadow `PortfolioFlatRankingMode`
//! across both [`ReplaySession`] and [`same_kernel::SameKernelSession`].

use super::venue_caps::{ActiveSymbolOverride, VenueCapsView, VenueHeadroom};
use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;
use std::cmp::Ordering;

fn default_replay_off_hours_imr_multiplier() -> f64 {
    1.5
}

/// Opt-in sibling flat-entry ranking mode used when `PortfolioReplayManifest::track02_allocator`
/// is `None`, mirroring live/shadow `PortfolioFlatRankingMode`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ReplayFlatRankingMode {
    /// Rank flat candidates by descending carry-adjusted executable L2 net entry edge (bps).
    NetEdgeBps,
    /// Rank flat candidates by descending margin efficiency (`carry_adj_net_edge_bp / eff_imr`),
    /// scaling per-symbol `base_imr_fraction` outside US RTH.
    MarginEfficiency {
        #[serde(default = "default_replay_off_hours_imr_multiplier")]
        default_off_hours_imr_multiplier: f64,
    },
}

impl ReplayFlatRankingMode {
    pub fn validate(self) -> Result<()> {
        if let Self::MarginEfficiency {
            default_off_hours_imr_multiplier,
        } = self
        {
            ensure!(
                default_off_hours_imr_multiplier.is_finite()
                    && default_off_hours_imr_multiplier >= 1.0,
                "flat_ranking_mode.default_off_hours_imr_multiplier must be finite and >= 1.0"
            );
        }
        Ok(())
    }
}

pub(super) fn validate_symbol_off_hours_mult(symbol: &str, mult: Option<f64>) -> Result<()> {
    if let Some(m) = mult {
        ensure!(
            m.is_finite() && m >= 1.0,
            "portfolio manifest entry '{symbol}' off_hours_imr_multiplier must be finite and >= 1.0"
        );
    }
    Ok(())
}

pub(super) fn validate_manifest_flat_ranking(
    mode: Option<ReplayFlatRankingMode>,
    has_allocator: bool,
) -> Result<()> {
    if let Some(m) = mode {
        m.validate()?;
        ensure!(
            !has_allocator,
            "flat_ranking_mode cannot be combined with track02_allocator"
        );
    }
    Ok(())
}

pub(super) fn effective_flat_imr(
    manifest: &PortfolioReplayManifest,
    sym_idx: usize,
    is_off_hours: bool,
    vc_view: Option<&VenueCapsView<'_>>,
    mode: ReplayFlatRankingMode,
) -> f64 {
    if let Some(vc) = vc_view
        && let Some(imr) = vc.effective_imr_for_symbol(sym_idx)
    {
        return imr;
    }
    let entry = &manifest.entries[sym_idx];
    let base = entry.base_imr_fraction.unwrap_or(0.20);
    let mult = if is_off_hours {
        let mode_default = match mode {
            ReplayFlatRankingMode::NetEdgeBps => 1.0,
            ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier,
            } => default_off_hours_imr_multiplier,
        };
        entry
            .off_hours_imr_multiplier
            .unwrap_or(mode_default)
            .max(1.0)
    } else {
        1.0
    };
    (base * mult).max(1e-4)
}

#[inline]
pub(super) fn flat_rank_score(mode: ReplayFlatRankingMode, adj_edge_bp: f64, eff_imr: f64) -> f64 {
    match mode {
        ReplayFlatRankingMode::NetEdgeBps => adj_edge_bp,
        ReplayFlatRankingMode::MarginEfficiency { .. } => {
            if adj_edge_bp > 0.0 {
                adj_edge_bp / eff_imr.max(1e-4)
            } else {
                adj_edge_bp
            }
        }
    }
}

/// Causal sibling lease & reference-oracle admission check matching `BasisCoreEngine` (`P1-3`),
/// preventing delayed-feed or same-batch siblings with diverged/missing oracles or dropped leases
/// from phantom-blocking executable peers.
pub(super) fn sibling_lease_and_oracle_ok(
    cfg: &BasisReplayConfig,
    vp: &NormalizedLegBook,
    fx_scales: Option<crate::strategy::pair_basis::FxScaleTriple>,
    lease_ok: bool,
    oracle_px: Option<Decimal>,
) -> bool {
    if !lease_ok {
        return false;
    }
    if cfg.core.multi_oracle.is_some() {
        return true;
    }
    match oracle_px {
        Some(o_px) => {
            let pair_ref = if let Some(scales) = fx_scales {
                let Ok(scaled) = crate::strategy::pair_basis::scale_book_prices_sided(vp, scales)
                else {
                    return false;
                };
                (scaled.bid_px + scaled.ask_px) * Decimal::new(5, 1)
            } else {
                (vp.bid_px + vp.ask_px) * Decimal::new(5, 1)
            };
            matches!(
                crate::strategy::venue_guards::evaluate_reference_oracle_divergence_bps(
                    pair_ref,
                    o_px,
                    cfg.core.max_oracle_divergence_bps,
                ),
                Ok((_, crate::strategy::tail_risk::TailRiskAction::Normal))
            )
        }
        None if cfg.core.require_reference_oracle_for_entry => false,
        None => true,
    }
}

/// Strictly causal visible books at `frame.now_ms` for a symbol in the current same-timestamp
/// batch (never exposing `frame` legs whose configured feed delay is `> 0`).
pub(super) fn causal_batch_visible_books(
    cfg: &BasisReplayConfig,
    frame: &BasisReplayFrame,
    delayed: Option<(NormalizedLegBook, NormalizedLegBook)>,
) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
    match (
        cfg.execution_latency.primary_feed_delay_ms == 0,
        cfg.execution_latency.hedge_feed_delay_ms == 0,
    ) {
        (true, true) => Some((frame.primary.clone(), frame.hedge.clone())),
        (true, false) => delayed.map(|(_, h)| (frame.primary.clone(), h)),
        (false, true) => delayed.map(|(p, _)| (p, frame.hedge.clone())),
        (false, false) => delayed,
    }
}

#[derive(Clone, Copy)]
struct FlatRankCandidate {
    sym_idx: usize,
    is_active: bool,
    is_priority_challenger: bool,
    rank_score: f64,
    requested_usd: f64,
    min_usd: f64,
}

/// Sort the remaining unstepped symbols in a same-timestamp batch (`now_ms == batch_ms`),
/// placing the highest-priority next symbol at the **back** of `tail` for O(1) `pop()`:
/// - Tier 1: open positions or active in-flight/resting executions (exits & unwinds run first,
///   freeing gross notional and venue equity/margin for flat entries in the same tick).
/// - Tier 0: flat idle symbols ranked by `(actionable desc, flat_rank_score desc, sym_idx asc)`
///   against live remaining portfolio & per-venue headroom.
#[allow(clippy::too_many_arguments)]
pub(super) fn sort_batch_tail<'a, K: portfolio::PortfolioKernel<'a>>(
    tail: &mut Vec<(usize, BasisReplayFrame)>,
    sessions: &[K],
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    batch_ms: u64,
    sym_reserved_gross: &[f64],
    sym_off_hours: &[bool],
    sym_last_regime: &[Option<SessionRegime>],
    observed_books: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    observed_fx: &[Option<crate::strategy::pair_basis::FxQuote>],
    observed_funding_clock: &[Option<FundingClockSample>],
    observed_primary_lease_ok: &[bool],
    observed_reference_oracle_px: &[Option<Decimal>],
    sym_rotation_reentry_until_ms: &[u64],
    priority_challenger: Option<usize>,
    vc_view: Option<&VenueCapsView<'_>>,
    mode: ReplayFlatRankingMode,
) {
    if tail.len() <= 1 {
        return;
    }
    let downsizing = manifest.allow_remaining_headroom_downsizing;
    let has_venue_caps = vc_view.is_some();
    let total_reserved: f64 = sym_reserved_gross.iter().sum();
    let port_rem_one_side = manifest
        .portfolio_max_gross_notional_usd
        .map(|cap| 0.5 * (cap - total_reserved).max(0.0));
    let empty_extra = BTreeMap::new();

    type BatchSortKey = (u8, bool, bool, f64, usize);
    let mut keyed: Vec<(BatchSortKey, (usize, BasisReplayFrame))> = Vec::with_capacity(tail.len());
    for (sym_idx, frame) in tail.drain(..) {
        let key = if sessions[sym_idx].is_open_or_active() {
            (1_u8, true, false, f64::INFINITY, sym_idx)
        } else {
            let score_opt = (|| {
                if sym_rotation_reentry_until_ms
                    .get(sym_idx)
                    .is_some_and(|&until| batch_ms < until)
                {
                    return None;
                }
                let (vp, vh) = observed_books.get(sym_idx)?.as_ref()?;
                let eff_reg = if configs[sym_idx].use_dynamic_session_regime {
                    session_regime_at(batch_ms)
                } else {
                    sym_last_regime[sym_idx].unwrap_or(configs[sym_idx].tape_session_regime)
                };
                let comp = sessions[sym_idx].competitor_state(batch_ms, vp, vh, eff_reg)?;
                let mut ext_rem = port_rem_one_side;
                if let Some(vc) = vc_view {
                    let ov = ActiveSymbolOverride {
                        sym_idx,
                        reserved_by_leg: (0.0, 0.0),
                        eq_delta_by_leg: (
                            vc.sym_eq_delta_primary[sym_idx],
                            vc.sym_eq_delta_hedge[sym_idx],
                        ),
                    };
                    match vc.symbol_headroom_with_extra(sym_idx, ov, &empty_extra, &empty_extra) {
                        VenueHeadroom::Blocked => return None,
                        VenueHeadroom::Capped(v_rem) => {
                            ext_rem = Some(ext_rem.map_or(v_rem, |p| p.min(v_rem)));
                        }
                        VenueHeadroom::Unbounded => {}
                    }
                }
                let sibling_fx = replay_fx::resolve_sibling_fx_scales(
                    &configs[sym_idx],
                    observed_fx.get(sym_idx).copied().flatten(),
                    batch_ms,
                )
                .ok()?;
                if !sibling_lease_and_oracle_ok(
                    &configs[sym_idx],
                    vp,
                    sibling_fx,
                    observed_primary_lease_ok
                        .get(sym_idx)
                        .copied()
                        .unwrap_or(true),
                    observed_reference_oracle_px.get(sym_idx).copied().flatten(),
                ) {
                    return None;
                }
                let score = same_kernel_portfolio::score_visible_replay_competitor_with_state(
                    &configs[sym_idx],
                    batch_ms,
                    vp,
                    vh,
                    sym_reserved_gross[sym_idx],
                    ext_rem,
                    comp,
                    sibling_fx,
                    observed_funding_clock.get(sym_idx).copied().flatten(),
                    manifest.funding_carry_ranking,
                    downsizing,
                    downsizing || has_venue_caps,
                )?;
                let eff_imr =
                    effective_flat_imr(manifest, sym_idx, sym_off_hours[sym_idx], vc_view, mode);
                let rs = flat_rank_score(mode, score.net_edge_bp, eff_imr);
                rs.is_finite().then_some(rs)
            })();
            let is_prio = priority_challenger == Some(sym_idx);
            match score_opt {
                Some(rs) => (0_u8, true, is_prio, rs, sym_idx),
                None => (0_u8, false, false, f64::NEG_INFINITY, sym_idx),
            }
        };
        keyed.push((key, (sym_idx, frame)));
    }
    keyed.sort_by(|a, b| {
        a.0.0
            .cmp(&b.0.0)
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| a.0.2.cmp(&b.0.2))
            .then_with(|| a.0.3.total_cmp(&b.0.3))
            .then_with(|| b.0.4.cmp(&a.0.4))
    });
    for (_, item) in keyed {
        tail.push(item);
    }
}

/// Enforce `funding_carry_ranking.min_carry_adjusted_edge_bps` when `track02_allocator` is `None`,
/// keeping carry-floor gating uniform across live, shadow, and replay (`P1-2`).
pub(super) fn no_allocator_entry_passes_carry_floor(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: &PortfolioEntryCandidate<'_>,
    capped_qty: Option<Decimal>,
) -> bool {
    if ctx.allocator_state.is_some()
        || !ctx.manifest.funding_carry_ranking.enabled
        || ctx
            .manifest
            .funding_carry_ranking
            .min_carry_adjusted_edge_bps
            .is_none()
    {
        return true;
    }
    let sym_cfg = &ctx.configs[ctx.sym_idx];
    let active_net = if let Some(cq) = capped_qty {
        let vwap_raw =
            crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                cand.primary_book,
                cand.hedge_book,
                cand.direction_primary_buy,
                cand.primary_limit_px,
                cand.hedge_limit_px,
                cq,
            );
        same_kernel_portfolio::vwap_net_edge_for_regime(
            sym_cfg,
            cand.regime,
            cand.req_edge_bp,
            vwap_raw,
        )
    } else {
        cand.vwap_net_edge_bp
    };
    let active_ppd = sym_cfg
        .track02_extensions
        .map_or(24.0, |e| e.effective_funding_periods_per_day());
    active_net.is_some_and(|net| {
        crate::strategy::basis_funding_ranking::apply_funding_carry_to_edge(
            &ctx.manifest.funding_carry_ranking,
            net,
            ctx.frame.funding_clock,
            ctx.frame.now_ms,
            cand.direction_primary_buy,
            active_ppd,
        )
        .1
    })
}

/// Enforce no-allocator sibling flat-entry ranking (`ReplayFlatRankingMode`) headroom arbitration
/// inside `evaluate_portfolio_entry_gate`, reserving portfolio gross notional and per-venue
/// leverage/margin for higher-ranked visible siblings before admitting or downsizing `ctx.sym_idx`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_no_allocator_flat_ranking_gate(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: &PortfolioEntryCandidate<'_>,
    mode: ReplayFlatRankingMode,
    capped_qty: Option<Decimal>,
    active_full_usd: f64,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    eff_cap: &mut f64,
    downsized: &mut bool,
) -> Option<PortfolioEntryGateDecision> {
    if ctx.manifest.portfolio_max_gross_notional_usd.is_none() && ctx.venue_caps.is_none() {
        return None;
    }
    let sym_cfg = &ctx.configs[ctx.sym_idx];
    let downsizing = ctx.manifest.allow_remaining_headroom_downsizing;
    let (active_net_edge, active_req_usd, active_min_usd) = if let Some(cq) = capped_qty {
        let vwap_raw =
            crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                cand.primary_book,
                cand.hedge_book,
                cand.direction_primary_buy,
                cand.primary_limit_px,
                cand.hedge_limit_px,
                cq,
            );
        let net = same_kernel_portfolio::vwap_net_edge_for_regime(
            sym_cfg,
            cand.regime,
            cand.req_edge_bp,
            vwap_raw,
        );
        let cap_px = BasisLegConstraints::paired_entry_cap_px(
            cand.primary_book,
            cand.hedge_book,
            cand.direction_primary_buy,
            cand.primary_limit_px,
            cand.hedge_limit_px,
            cand.extra_px_floor,
        );
        let req = cq
            .checked_mul(cap_px)
            .and_then(|v| v.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map_or(*eff_cap, |v| v.min(*eff_cap));
        let min_u = cand.min_executable_usd.unwrap_or(req).min(req);
        (net, req, min_u)
    } else if downsizing {
        let Some(min_exec) = cand.min_executable_usd else {
            ctx.flat_ranking_blocked_entries
                .set(ctx.flat_ranking_blocked_entries.get() + 1);
            return Some(PortfolioEntryGateDecision::Block);
        };
        (
            cand.vwap_net_edge_bp,
            active_full_usd,
            min_exec.min(active_full_usd),
        )
    } else {
        (cand.vwap_net_edge_bp, active_full_usd, active_full_usd)
    };

    let Some(active_net_edge) = active_net_edge else {
        ctx.flat_ranking_blocked_entries
            .set(ctx.flat_ranking_blocked_entries.get() + 1);
        return Some(PortfolioEntryGateDecision::Block);
    };
    let active_ppd = sym_cfg
        .track02_extensions
        .map_or(24.0, |e| e.effective_funding_periods_per_day());
    let (adj_active_edge, active_carry_ok) =
        crate::strategy::basis_funding_ranking::apply_funding_carry_to_edge(
            &ctx.manifest.funding_carry_ranking,
            active_net_edge,
            ctx.frame.funding_clock,
            ctx.frame.now_ms,
            cand.direction_primary_buy,
            active_ppd,
        );
    if !active_carry_ok || !adj_active_edge.is_finite() {
        ctx.flat_ranking_blocked_entries
            .set(ctx.flat_ranking_blocked_entries.get() + 1);
        return Some(PortfolioEntryGateDecision::Block);
    }

    let Some(avail_for_active) = resolve_flat_ranked_notional(
        ctx,
        mode,
        adj_active_edge,
        active_req_usd,
        active_min_usd,
        active_override,
        port_rem_one_side,
        downsizing,
    ) else {
        ctx.flat_ranking_blocked_entries
            .set(ctx.flat_ranking_blocked_entries.get() + 1);
        return Some(PortfolioEntryGateDecision::Block);
    };

    if !downsizing {
        if avail_for_active + 1e-6 < active_req_usd {
            ctx.flat_ranking_blocked_entries
                .set(ctx.flat_ranking_blocked_entries.get() + 1);
            return Some(PortfolioEntryGateDecision::Block);
        }
    } else {
        if avail_for_active + 1e-6 < active_min_usd {
            ctx.flat_ranking_blocked_entries
                .set(ctx.flat_ranking_blocked_entries.get() + 1);
            return Some(PortfolioEntryGateDecision::Block);
        }
        if avail_for_active + 1e-6 < *eff_cap {
            *eff_cap = avail_for_active;
            *downsized = true;
            let Some(aq) = sym_cfg.constraints.downsize_paired_entry_qty(
                cand.qty,
                cand.primary_book,
                cand.hedge_book,
                cand.direction_primary_buy,
                cand.primary_limit_px,
                cand.hedge_limit_px,
                cand.extra_px_floor,
                cand.passive_primary_limit_px,
                *eff_cap,
            ) else {
                ctx.flat_ranking_blocked_entries
                    .set(ctx.flat_ranking_blocked_entries.get() + 1);
                return Some(PortfolioEntryGateDecision::Block);
            };
            let vwap_raw =
                crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                    cand.primary_book,
                    cand.hedge_book,
                    cand.direction_primary_buy,
                    cand.primary_limit_px,
                    cand.hedge_limit_px,
                    aq,
                );
            let ok_edge = same_kernel_portfolio::vwap_net_edge_for_regime(
                sym_cfg,
                cand.regime,
                cand.req_edge_bp,
                vwap_raw,
            )
            .is_some_and(|net| {
                crate::strategy::basis_funding_ranking::apply_funding_carry_to_edge(
                    &ctx.manifest.funding_carry_ranking,
                    net,
                    ctx.frame.funding_clock,
                    ctx.frame.now_ms,
                    cand.direction_primary_buy,
                    active_ppd,
                )
                .1
            });
            if !ok_edge {
                ctx.flat_ranking_blocked_entries
                    .set(ctx.flat_ranking_blocked_entries.get() + 1);
                return Some(PortfolioEntryGateDecision::Block);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn resolve_flat_ranked_notional(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    mode: ReplayFlatRankingMode,
    adj_active_edge: f64,
    active_req_usd: f64,
    active_min_usd: f64,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    downsizing: bool,
) -> Option<f64> {
    let n = ctx.manifest.entries.len();
    let has_venue_caps = ctx.venue_caps.is_some();
    let vc_ref = ctx.venue_caps.as_ref();
    let empty_extra = BTreeMap::new();
    let active_gross = active_override.reserved_by_leg.0 + active_override.reserved_by_leg.1;
    let sym_gross_at = |i: usize| {
        if i == active_override.sym_idx {
            active_gross
        } else {
            ctx.sym_reserved_gross[i]
        }
    };

    let active_imr = effective_flat_imr(
        ctx.manifest,
        ctx.sym_idx,
        ctx.sym_off_hours[ctx.sym_idx],
        vc_ref,
        mode,
    );
    let active_score = flat_rank_score(mode, adj_active_edge, active_imr);
    if !active_score.is_finite() {
        return None;
    }

    let mut cands = Vec::with_capacity(n);
    cands.push(FlatRankCandidate {
        sym_idx: ctx.sym_idx,
        is_active: true,
        is_priority_challenger: ctx.active_rotation_challenger == Some(ctx.sym_idx),
        rank_score: active_score,
        requested_usd: active_req_usd,
        min_usd: active_min_usd,
    });

    for i in 0..n {
        if i == ctx.sym_idx
            || ctx.batch_stepped.get(i).copied().unwrap_or(false)
            || ctx
                .sym_rotation_reentry_until_ms
                .get(i)
                .is_some_and(|&until| ctx.frame.now_ms < until)
        {
            continue;
        }
        let Some((vp, vh)) = ctx.observed_books.get(i).and_then(|o| o.as_ref()) else {
            continue;
        };
        if ctx
            .sym_last_declined_books
            .get(i)
            .copied()
            .flatten()
            .is_some_and(|(pr, hr)| pr == vp.receipt_ms && hr == vh.receipt_ms)
        {
            continue;
        }
        let Some(comp_state) = ctx.competitor_states.get(i).copied().flatten() else {
            continue;
        };
        let mut ext_rem = port_rem_one_side;
        if let Some(vc) = vc_ref {
            match vc.symbol_headroom_with_extra(i, active_override, &empty_extra, &empty_extra) {
                VenueHeadroom::Blocked => continue,
                VenueHeadroom::Capped(v_rem) => {
                    ext_rem = Some(ext_rem.map_or(v_rem, |p| p.min(v_rem)));
                }
                VenueHeadroom::Unbounded => {}
            }
        }
        let Ok(sibling_fx) = replay_fx::resolve_sibling_fx_scales(
            &ctx.configs[i],
            ctx.observed_fx.get(i).copied().flatten(),
            ctx.frame.now_ms,
        ) else {
            continue;
        };
        if !sibling_lease_and_oracle_ok(
            &ctx.configs[i],
            vp,
            sibling_fx,
            ctx.observed_primary_lease_ok
                .get(i)
                .copied()
                .unwrap_or(true),
            ctx.observed_reference_oracle_px.get(i).copied().flatten(),
        ) {
            continue;
        }
        let Some(score) = same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &ctx.configs[i],
            ctx.frame.now_ms,
            vp,
            vh,
            sym_gross_at(i),
            ext_rem,
            comp_state,
            sibling_fx,
            ctx.observed_funding_clock.get(i).copied().flatten(),
            ctx.manifest.funding_carry_ranking,
            downsizing,
            downsizing || has_venue_caps,
        ) else {
            continue;
        };
        let eff_imr = effective_flat_imr(ctx.manifest, i, ctx.sym_off_hours[i], vc_ref, mode);
        let rs = flat_rank_score(mode, score.net_edge_bp, eff_imr);
        if !rs.is_finite() {
            continue;
        }
        cands.push(FlatRankCandidate {
            sym_idx: i,
            is_active: false,
            is_priority_challenger: ctx.active_rotation_challenger == Some(i),
            rank_score: rs,
            requested_usd: score.executable_notional_usd,
            min_usd: score.min_executable_notional_usd,
        });
    }

    cands.sort_by(|a, b| {
        b.is_priority_challenger
            .cmp(&a.is_priority_challenger)
            .then_with(|| {
                b.rank_score
                    .partial_cmp(&a.rank_score)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| a.sym_idx.cmp(&b.sym_idx))
    });

    let mut rem_port = port_rem_one_side;
    let mut extra_venue_notional = BTreeMap::<String, f64>::new();
    let mut extra_venue_margin = BTreeMap::<String, f64>::new();

    for c in cands {
        let venue_rem = if let Some(vc) = vc_ref {
            match vc.symbol_headroom_with_extra(
                c.sym_idx,
                active_override,
                &extra_venue_notional,
                &extra_venue_margin,
            ) {
                VenueHeadroom::Blocked => {
                    if c.is_active {
                        return None;
                    }
                    continue;
                }
                VenueHeadroom::Unbounded => None,
                VenueHeadroom::Capped(v_rem) => Some(v_rem),
            }
        } else {
            None
        };
        let avail_rem = match (rem_port, venue_rem) {
            (Some(p), Some(v)) => Some(p.min(v)),
            (Some(p), None) => Some(p),
            (None, Some(v)) => Some(v),
            (None, None) => None,
        };
        if c.is_active {
            let cap = avail_rem.unwrap_or(c.requested_usd);
            return (cap.is_finite() && cap > 1e-9).then_some(cap.min(c.requested_usd));
        }

        let claimed = if let Some(avail) = avail_rem {
            if !avail.is_finite() || avail <= 1e-9 {
                continue;
            }
            if !downsizing {
                if c.requested_usd > avail + 1e-6 {
                    continue;
                }
                c.requested_usd
            } else if avail + 1e-6 < c.min_usd {
                continue;
            } else if avail + 1e-6 < c.requested_usd {
                let Some((vp, vh)) = ctx.observed_books.get(c.sym_idx).and_then(|o| o.as_ref())
                else {
                    continue;
                };
                let Some(comp_state) = ctx.competitor_states.get(c.sym_idx).copied().flatten()
                else {
                    continue;
                };
                let Ok(sibling_fx) = replay_fx::resolve_sibling_fx_scales(
                    &ctx.configs[c.sym_idx],
                    ctx.observed_fx.get(c.sym_idx).copied().flatten(),
                    ctx.frame.now_ms,
                ) else {
                    continue;
                };
                let Some(re_score) =
                    same_kernel_portfolio::score_visible_replay_competitor_with_state(
                        &ctx.configs[c.sym_idx],
                        ctx.frame.now_ms,
                        vp,
                        vh,
                        sym_gross_at(c.sym_idx),
                        Some(avail),
                        comp_state,
                        sibling_fx,
                        ctx.observed_funding_clock.get(c.sym_idx).copied().flatten(),
                        ctx.manifest.funding_carry_ranking,
                        true,
                        true,
                    )
                else {
                    continue;
                };
                re_score.executable_notional_usd.min(avail)
            } else {
                c.requested_usd
            }
        } else {
            c.requested_usd
        };

        if let Some(p) = rem_port.as_mut() {
            *p = (*p - claimed).max(0.0);
        }
        if let Some(vc) = vc_ref {
            vc.record_virtual_allocation(
                c.sym_idx,
                claimed,
                &mut extra_venue_notional,
                &mut extra_venue_margin,
            );
        }
    }
    None
}
