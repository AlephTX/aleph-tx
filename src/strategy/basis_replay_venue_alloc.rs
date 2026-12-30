//! Venue-aware `EdgePerQuotaAllocator` admission for multi-symbol `research-replay`
//! portfolios (`Pillar 17A + Pillar 17B`), eliminating multi-sibling shared-venue
//! double-counting while preserving bit-identical legacy allocation when `venue_risk_caps`
//! is `None`.

use super::venue_caps::{ActiveSymbolOverride, VenueCapsView, VenueHeadroom};
use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;
use crate::strategy::track02_allocator::{
    EdgePerQuotaAllocator, PairOpportunity, QuotaAllocationContext,
};
use std::cmp::Ordering;

pub(super) struct ActiveAllocInput {
    pub(super) net_edge_bp: f64,
    pub(super) requested_usd: f64,
    pub(super) min_usd: f64,
}

#[derive(Clone)]
struct VenueAllocCandidate {
    sym_idx: usize,
    is_active: bool,
    symbol: String,
    efficiency: f64,
    eff_imr: f64,
    requested_usd: f64,
    min_usd: f64,
    existing_symbol_margin_usd: f64,
}

/// Enforce `EdgePerQuotaAllocator` (with optional post-downsize crossing-VWAP + carry floor
/// re-verification) inside `evaluate_portfolio_entry_gate`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_allocator_entry_gate(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: &PortfolioEntryCandidate<'_>,
    alloc_cfg: EdgePerQuotaConfig,
    observed_frames: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    capped_qty: Option<Decimal>,
    active_full_usd: f64,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    eff_cap: &mut f64,
    downsized: &mut bool,
) -> Option<PortfolioEntryGateDecision> {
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
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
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
        ctx.allocator_blocked_entries
            .set(ctx.allocator_blocked_entries.get() + 1);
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
        ctx.allocator_blocked_entries
            .set(ctx.allocator_blocked_entries.get() + 1);
        return Some(PortfolioEntryGateDecision::Block);
    }

    let Some(allocated_notional_usd) = resolve_allocator_notional(
        ctx,
        alloc_cfg,
        observed_frames,
        ActiveAllocInput {
            net_edge_bp: adj_active_edge,
            requested_usd: active_req_usd,
            min_usd: active_min_usd,
        },
        active_override,
        port_rem_one_side,
        downsizing,
    ) else {
        ctx.allocator_blocked_entries
            .set(ctx.allocator_blocked_entries.get() + 1);
        return Some(PortfolioEntryGateDecision::Block);
    };
    if !downsizing {
        if allocated_notional_usd + 1e-6 < active_req_usd {
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
            return Some(PortfolioEntryGateDecision::Block);
        }
    } else {
        if allocated_notional_usd + 1e-6 < active_min_usd {
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
            return Some(PortfolioEntryGateDecision::Block);
        }
        if allocated_notional_usd + 1e-6 < *eff_cap {
            *eff_cap = allocated_notional_usd;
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
                ctx.allocator_blocked_entries
                    .set(ctx.allocator_blocked_entries.get() + 1);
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
                let (adj, carry_ok) =
                    crate::strategy::basis_funding_ranking::apply_funding_carry_to_edge(
                        &ctx.manifest.funding_carry_ranking,
                        net,
                        ctx.frame.funding_clock,
                        ctx.frame.now_ms,
                        cand.direction_primary_buy,
                        active_ppd,
                    );
                carry_ok && adj >= alloc_cfg.min_net_edge_bps
            });
            if !ok_edge {
                ctx.allocator_blocked_entries
                    .set(ctx.allocator_blocked_entries.get() + 1);
                return Some(PortfolioEntryGateDecision::Block);
            }
        }
    }
    None
}

/// Resolve the active symbol's allocated one-side notional (USD) under `EdgePerQuotaAllocator`.
///
/// When `ctx.venue_caps` is `None`, delegates directly to [`EdgePerQuotaAllocator::allocate_with_context`].
/// When `ctx.venue_caps` is `Some`, enforces cumulative per-venue leverage & margin-utilization
/// budgets in exact greedy `(efficiency desc, symbol asc)` order so multiple siblings sharing a
/// constrained venue cannot collectively claim `> 100%` of that venue's cap and starve peers on
/// unrelated uncapped venues.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_allocator_notional(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    alloc_cfg: EdgePerQuotaConfig,
    observed_frames: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    active: ActiveAllocInput,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    downsizing: bool,
) -> Option<f64> {
    let allocator = EdgePerQuotaAllocator::new(alloc_cfg);
    let norm_cfg = allocator.config();
    let n = ctx.manifest.entries.len();
    let gross_cap = ctx.manifest.portfolio_max_gross_notional_usd;
    let active_gross = active_override.reserved_by_leg.0 + active_override.reserved_by_leg.1;
    let sym_gross_at = |i: usize| {
        if i == active_override.sym_idx {
            active_gross
        } else {
            ctx.sym_reserved_gross[i]
        }
    };
    let sym_existing_margin = |i: usize| {
        let mult = if ctx.sym_off_hours[i] {
            norm_cfg.off_hours_imr_multiplier
        } else {
            1.0
        };
        0.5 * sym_gross_at(i) * ctx.sym_imrs[i] * mult
    };
    let used_margin: f64 = (0..n).map(sym_existing_margin).sum();
    let cap_margin = gross_cap.map_or(ctx.total_capital_usd * 0.20, |cap| 0.5 * cap * 0.20);
    let avail_margin = (cap_margin - used_margin).max(0.0);
    if !avail_margin.is_finite() || avail_margin <= 0.0 {
        return None;
    }

    let Some(vc_view) = &ctx.venue_caps else {
        return resolve_without_venue_caps(
            ctx,
            allocator,
            observed_frames,
            active,
            port_rem_one_side,
            downsizing,
            avail_margin,
            cap_margin,
            &sym_gross_at,
            &sym_existing_margin,
        );
    };

    resolve_with_venue_caps(
        ctx,
        norm_cfg,
        vc_view,
        observed_frames,
        active,
        active_override,
        port_rem_one_side,
        downsizing,
        avail_margin,
        cap_margin,
        &sym_gross_at,
        &sym_existing_margin,
    )
}

fn sibling_alloc_eligible<'a>(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    observed_frames: &'a [Option<(NormalizedLegBook, NormalizedLegBook)>],
    i: usize,
) -> Option<(
    &'a NormalizedLegBook,
    &'a NormalizedLegBook,
    same_kernel_portfolio::ReplayCompetitorState,
    Option<crate::strategy::pair_basis::FxScaleTriple>,
)> {
    if ctx
        .sym_rotation_reentry_until_ms
        .get(i)
        .is_some_and(|&until| ctx.frame.now_ms < until)
    {
        return None;
    }
    let (vp, vh) = observed_frames[i].as_ref()?;
    if ctx
        .sym_last_declined_books
        .get(i)
        .copied()
        .flatten()
        .is_some_and(|(pr, hr)| pr == vp.receipt_ms && hr == vh.receipt_ms)
    {
        return None;
    }
    let comp_state = ctx.competitor_states.get(i).copied().flatten()?;
    let sibling_fx = replay_fx::resolve_sibling_fx_scales(
        &ctx.configs[i],
        ctx.observed_fx.get(i).copied().flatten(),
        ctx.frame.now_ms,
    )
    .ok()?;
    if !flat_ranking::sibling_lease_and_oracle_ok(
        &ctx.configs[i],
        vp,
        sibling_fx,
        ctx.observed_primary_lease_ok
            .get(i)
            .copied()
            .unwrap_or(true),
        ctx.observed_reference_oracle_px.get(i).copied().flatten(),
    ) {
        return None;
    }
    Some((vp, vh, comp_state, sibling_fx))
}

#[allow(clippy::too_many_arguments)]
fn resolve_without_venue_caps(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    allocator: EdgePerQuotaAllocator,
    observed_frames: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    active: ActiveAllocInput,
    port_rem_one_side: Option<f64>,
    downsizing: bool,
    avail_margin: f64,
    cap_margin: f64,
    sym_gross_at: &dyn Fn(usize) -> f64,
    sym_existing_margin: &dyn Fn(usize) -> f64,
) -> Option<f64> {
    let n = ctx.manifest.entries.len();
    let mut opps = Vec::with_capacity(n);
    for i in 0..n {
        if i == ctx.sym_idx {
            opps.push(PairOpportunity {
                symbol: ctx.manifest.entries[i].symbol.clone(),
                net_expected_edge_bps: active.net_edge_bp,
                requested_notional_usd: active.requested_usd,
                base_imr_fraction: ctx.sym_imrs[i],
                is_off_hours: ctx.sym_off_hours[i],
                actionable: true,
                expected_api_weight: 1.0,
                existing_symbol_margin_usd: sym_existing_margin(i),
                min_executable_notional_usd: active.min_usd,
            });
            continue;
        }
        let Some((vp, vh, comp_state, sibling_fx)) =
            sibling_alloc_eligible(ctx, observed_frames, i)
        else {
            continue;
        };
        let Some(score) = same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &ctx.configs[i],
            ctx.frame.now_ms,
            vp,
            vh,
            sym_gross_at(i),
            port_rem_one_side,
            comp_state,
            sibling_fx,
            ctx.observed_funding_clock.get(i).copied().flatten(),
            ctx.manifest.funding_carry_ranking,
            downsizing,
            downsizing,
        ) else {
            continue;
        };
        opps.push(PairOpportunity {
            symbol: ctx.manifest.entries[i].symbol.clone(),
            net_expected_edge_bps: score.net_edge_bp,
            requested_notional_usd: score.executable_notional_usd,
            base_imr_fraction: ctx.sym_imrs[i],
            is_off_hours: ctx.sym_off_hours[i],
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: sym_existing_margin(i),
            min_executable_notional_usd: score.min_executable_notional_usd,
        });
    }
    let allocs = allocator.allocate_with_context(
        &opps,
        avail_margin,
        QuotaAllocationContext {
            total_margin_budget_usd: Some(cap_margin),
            api_weight_shadow_price_usd: 0.0,
        },
    );
    let target_sym = &ctx.manifest.entries[ctx.sym_idx].symbol;
    allocs
        .iter()
        .find(|a| &a.symbol == target_sym)
        .map(|a| a.allocated_notional_usd)
}

#[allow(clippy::too_many_arguments)]
fn resolve_with_venue_caps(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    norm_cfg: EdgePerQuotaConfig,
    vc_view: &VenueCapsView<'_>,
    observed_frames: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    active: ActiveAllocInput,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    downsizing: bool,
    avail_margin: f64,
    cap_margin: f64,
    sym_gross_at: &dyn Fn(usize) -> f64,
    sym_existing_margin: &dyn Fn(usize) -> f64,
) -> Option<f64> {
    let n = ctx.manifest.entries.len();
    let max_symbol_margin = cap_margin * norm_cfg.max_single_symbol_quota_share;
    let empty_extra = BTreeMap::new();
    let mut cands = Vec::with_capacity(n);

    let push_cand = |out: &mut Vec<VenueAllocCandidate>,
                     sym_idx: usize,
                     is_active: bool,
                     net_edge: f64,
                     req_usd: f64,
                     min_usd: f64| {
        if !net_edge.is_finite()
            || !req_usd.is_finite()
            || !min_usd.is_finite()
            || req_usd <= 0.0
            || min_usd < 0.0
            || min_usd > req_usd + 1e-9
            || net_edge < norm_cfg.min_net_edge_bps
        {
            return;
        }
        let mult = if ctx.sym_off_hours[sym_idx] {
            norm_cfg.off_hours_imr_multiplier
        } else {
            1.0
        };
        let eff_imr = (ctx.sym_imrs[sym_idx] * mult).max(1e-4);
        let efficiency = net_edge / eff_imr;
        if !eff_imr.is_finite() || !efficiency.is_finite() {
            return;
        }
        out.push(VenueAllocCandidate {
            sym_idx,
            is_active,
            symbol: ctx.manifest.entries[sym_idx].symbol.clone(),
            efficiency,
            eff_imr,
            requested_usd: req_usd,
            min_usd,
            existing_symbol_margin_usd: sym_existing_margin(sym_idx).max(0.0),
        });
    };

    for i in 0..n {
        if i == ctx.sym_idx {
            push_cand(
                &mut cands,
                i,
                true,
                active.net_edge_bp,
                active.requested_usd,
                active.min_usd,
            );
            continue;
        }
        let Some((vp, vh, comp_state, sibling_fx)) =
            sibling_alloc_eligible(ctx, observed_frames, i)
        else {
            continue;
        };
        let mut ext_rem = port_rem_one_side;
        match vc_view.symbol_headroom_with_extra(i, active_override, &empty_extra, &empty_extra) {
            VenueHeadroom::Blocked => continue,
            VenueHeadroom::Capped(v_rem) => {
                ext_rem = Some(ext_rem.map_or(v_rem, |p| p.min(v_rem)));
            }
            VenueHeadroom::Unbounded => {}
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
            true,
        ) else {
            continue;
        };
        push_cand(
            &mut cands,
            i,
            false,
            score.net_edge_bp,
            score.executable_notional_usd,
            score.min_executable_notional_usd,
        );
    }

    cands.sort_by(|a, b| {
        b.efficiency
            .partial_cmp(&a.efficiency)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.symbol.cmp(&b.symbol))
    });

    let mut remaining_margin = avail_margin;
    let mut remaining_margin_by_symbol = BTreeMap::<String, f64>::new();
    let mut extra_venue_notional = BTreeMap::<String, f64>::new();
    let mut extra_venue_margin = BTreeMap::<String, f64>::new();

    for cand in cands {
        if remaining_margin <= 1e-9 {
            break;
        }
        let sym_margin = remaining_margin_by_symbol
            .entry(cand.symbol.clone())
            .or_insert_with(|| (max_symbol_margin - cand.existing_symbol_margin_usd).max(0.0));
        if *sym_margin <= 1e-9 {
            continue;
        }

        let venue_rem = match vc_view.symbol_headroom_with_extra(
            cand.sym_idx,
            active_override,
            &extra_venue_notional,
            &extra_venue_margin,
        ) {
            VenueHeadroom::Blocked => continue,
            VenueHeadroom::Unbounded => None,
            VenueHeadroom::Capped(v_rem) => Some(v_rem),
        };

        let (eff_req, eff_min) = if let Some(v_rem) = venue_rem {
            if !downsizing {
                if cand.requested_usd > v_rem + 1e-6 {
                    continue;
                }
                (cand.requested_usd, cand.min_usd)
            } else if v_rem + 1e-6 < cand.min_usd {
                continue;
            } else if v_rem + 1e-6 < cand.requested_usd {
                if cand.is_active {
                    (v_rem, cand.min_usd.min(v_rem))
                } else {
                    let Some((vp, vh)) = observed_frames[cand.sym_idx].as_ref() else {
                        continue;
                    };
                    let Some(comp_state) =
                        ctx.competitor_states.get(cand.sym_idx).copied().flatten()
                    else {
                        continue;
                    };
                    let Ok(sibling_fx) = replay_fx::resolve_sibling_fx_scales(
                        &ctx.configs[cand.sym_idx],
                        ctx.observed_fx.get(cand.sym_idx).copied().flatten(),
                        ctx.frame.now_ms,
                    ) else {
                        continue;
                    };
                    let ext_rem = Some(port_rem_one_side.map_or(v_rem, |p| p.min(v_rem)));
                    let Some(re_score) =
                        same_kernel_portfolio::score_visible_replay_competitor_with_state(
                            &ctx.configs[cand.sym_idx],
                            ctx.frame.now_ms,
                            vp,
                            vh,
                            sym_gross_at(cand.sym_idx),
                            ext_rem,
                            comp_state,
                            sibling_fx,
                            ctx.observed_funding_clock
                                .get(cand.sym_idx)
                                .copied()
                                .flatten(),
                            ctx.manifest.funding_carry_ranking,
                            true,
                            true,
                        )
                    else {
                        continue;
                    };
                    (
                        re_score.executable_notional_usd,
                        re_score.min_executable_notional_usd,
                    )
                }
            } else {
                (cand.requested_usd, cand.min_usd)
            }
        } else {
            (cand.requested_usd, cand.min_usd)
        };

        let desired_margin = eff_req * cand.eff_imr;
        let alloc_margin = desired_margin.min(*sym_margin).min(remaining_margin);
        if alloc_margin <= 1e-9 {
            continue;
        }
        let alloc_notional = alloc_margin / cand.eff_imr;
        if eff_min > 0.0 && alloc_notional + 1e-9 < eff_min {
            continue;
        }
        if cand.is_active {
            return Some(alloc_notional);
        }
        remaining_margin = (remaining_margin - alloc_margin).max(0.0);
        *sym_margin -= alloc_margin;
        vc_view.record_virtual_allocation(
            cand.sym_idx,
            alloc_notional,
            &mut extra_venue_notional,
            &mut extra_venue_margin,
        );
    }
    None
}

impl<'a> ReplayRunner<'a> {
    /// Per-leg equity delta (`leg_net_cash + unrealized_mtm`) at `(p_mid_dec, h_mid_dec)`.
    pub(super) fn mid_equity_delta_by_leg_at(
        &self,
        p_mid_dec: Decimal,
        h_mid_dec: Decimal,
    ) -> (f64, f64) {
        let mtm_p = ((p_mid_dec - self.primary_cost) * self.inv_primary)
            .to_f64()
            .unwrap_or(0.0);
        let mtm_h = ((h_mid_dec - self.hedge_cost) * self.inv_hedge)
            .to_f64()
            .unwrap_or(0.0);
        (
            self.ledger.leg_net_cash_usd[0] + mtm_p,
            self.ledger.leg_net_cash_usd[1] + mtm_h,
        )
    }

    /// Filled + worst-case in-flight entry & cancel-entry reserved notional at `(pm, hm)`
    /// split by `(primary, hedge)`.
    pub(super) fn reserved_notional_by_leg_at(&self, pm: f64, hm: f64) -> (f64, f64) {
        let p_scale = self.primary_mtm_scale().to_f64().unwrap_or(1.0);
        let scale_px = |leg: PairedLeg, limit: Decimal| {
            limit.to_f64().map_or(
                match leg {
                    PairedLeg::Primary => pm,
                    PairedLeg::Hedge => hm,
                },
                |raw| match leg {
                    PairedLeg::Primary => raw * p_scale,
                    PairedLeg::Hedge => raw,
                },
            )
        };
        let mut primary = self.inv_primary.abs().to_f64().unwrap_or(0.0) * pm;
        let mut hedge = self.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        let add_leg = |leg: PairedLeg, ntl: f64, p: &mut f64, h: &mut f64| match leg {
            PairedLeg::Primary => *p += ntl,
            PairedLeg::Hedge => *h += ntl,
        };
        for pend in &self.pending_legs {
            if !pend.is_entry {
                continue;
            }
            let q = pend.qty.to_f64().unwrap_or(0.0);
            add_leg(
                pend.leg,
                q * scale_px(pend.leg, pend.limit_price),
                &mut primary,
                &mut hedge,
            );
            if !pend.is_sequential_leg2
                && let Some(tpl2) = self.seq_pending_leg2
                && tpl2.is_entry
            {
                add_leg(
                    tpl2.leg,
                    q * scale_px(tpl2.leg, tpl2.limit_price),
                    &mut primary,
                    &mut hedge,
                );
            }
        }
        for pc in &self.pending_cancels {
            if !pc.was_entry {
                continue;
            }
            add_leg(
                pc.leg,
                pc.qty.to_f64().unwrap_or(0.0) * scale_px(pc.leg, pc.limit_price),
                &mut primary,
                &mut hedge,
            );
        }
        (primary, hedge)
    }

    /// Evaluate an optional portfolio entry gate and downsize `qty` in place on `AllowCapped`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_portfolio_entry_gate(
        &self,
        allow_fn: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
        frame: &BasisReplayFrame,
        pm: f64,
        hm: f64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        direction_primary_buy: bool,
        qty: &mut Decimal,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        candidate_usd: f64,
        raw_edge_bp: f64,
        req_edge_bp: f64,
    ) -> std::result::Result<bool, ()> {
        let orig_qty = *qty;
        let vwap_raw =
            crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                vis_p,
                vis_h,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                orig_qty,
            );
        let eff_regime =
            same_kernel_portfolio::same_kernel_regime(self.cfg, frame.now_ms, frame.regime);
        let active_reserved_by_leg = self.reserved_notional_by_leg_at(pm, hm);
        let p_mid_dec = (frame.primary.bid_px + frame.primary.ask_px)
            * Decimal::new(5, 1)
            * self.primary_mtm_scale();
        let h_mid_dec = (frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1);
        let active_equity_delta_by_leg = self.mid_equity_delta_by_leg_at(p_mid_dec, h_mid_dec);
        let decision = allow_fn(same_kernel_portfolio::make_entry_candidate(
            self.cfg,
            eff_regime,
            candidate_usd,
            raw_edge_bp,
            req_edge_bp,
            vwap_raw,
            direction_primary_buy,
            orig_qty,
            primary_limit_px,
            hedge_limit_px,
            vis_p,
            vis_h,
            active_reserved_by_leg,
            active_equity_delta_by_leg,
        ));
        match decision {
            PortfolioEntryGateDecision::Allow => Ok(false),
            PortfolioEntryGateDecision::AllowCapped(cap_usd) => {
                let Some(next_q) = self.cfg.constraints.downsize_paired_entry_qty(
                    orig_qty,
                    vis_p,
                    vis_h,
                    direction_primary_buy,
                    primary_limit_px,
                    hedge_limit_px,
                    None,
                    None,
                    cap_usd,
                ) else {
                    return Err(());
                };
                *qty = next_q;
                Ok(next_q < orig_qty)
            }
            PortfolioEntryGateDecision::Block => Err(()),
        }
    }
}

impl<'a> ReplaySession<'a> {
    /// Filled + worst-case in-flight entry & cancel-entry reserved notional split by `(primary, hedge)`.
    pub(super) fn current_reserved_notional_by_leg(&self) -> (f64, f64) {
        self.runner
            .reserved_notional_by_leg_at(self.last_pm, self.last_hm)
    }
}
