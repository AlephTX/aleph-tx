//! Opt-in per-venue leverage & margin-utilization risk caps and remaining-headroom clip
//! downsizing admission gate for multi-symbol `research-replay` portfolios (Milestone 17).
//!
//! Shared identically by both [`same_kernel::SameKernelSession`] and legacy [`ReplaySession`],
//! keeping existing manifests bit-for-bit backward compatible when `venue_risk_caps` is `None`
//! and `allow_remaining_headroom_downsizing` is `false`.

use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;

/// Live decision-time `(primary_reserved_usd, hedge_reserved_usd)` override for `sym_idx`.
pub(super) type ActiveLegOverride = (usize, (f64, f64));

/// Per-venue leverage and margin-utilization hard ceiling inside [`ReplayPortfolioVenueCapsConfig`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayVenueRiskCap {
    /// Venue account equity in USD (must be finite and `> 0`).
    pub equity_usd: f64,
    /// Maximum gross notional / equity leverage allowed on this venue (must be finite and `> 0`).
    pub max_leverage: f64,
    /// Maximum margin utilization fraction allowed on this venue in `(0, 1]`.
    pub max_margin_util: f64,
    /// Optional venue default IMR fraction in `(0, 1]` used when a symbol omits `base_imr_fraction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_imr_fraction: Option<f64>,
    /// Optional off-hours IMR multiplier (`>= 1.0`). Defaults to `track02_allocator`'s multiplier
    /// when configured, otherwise `1.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_hours_imr_multiplier: Option<f64>,
}

impl ReplayVenueRiskCap {
    pub fn validate(&self, venue_key: &str) -> Result<()> {
        ensure!(
            self.equity_usd.is_finite() && self.equity_usd > 0.0,
            "venue_risk_caps.venues['{venue_key}'].equity_usd must be finite and > 0"
        );
        ensure!(
            self.max_leverage.is_finite() && self.max_leverage > 0.0,
            "venue_risk_caps.venues['{venue_key}'].max_leverage must be finite and > 0"
        );
        ensure!(
            self.max_margin_util.is_finite()
                && self.max_margin_util > 0.0
                && self.max_margin_util <= 1.0,
            "venue_risk_caps.venues['{venue_key}'].max_margin_util must be finite and in (0, 1]"
        );
        if let Some(imr) = self.default_imr_fraction {
            ensure!(
                imr.is_finite() && imr > 0.0 && imr <= 1.0,
                "venue_risk_caps.venues['{venue_key}'].default_imr_fraction must be finite and in (0, 1]"
            );
        }
        if let Some(mult) = self.off_hours_imr_multiplier {
            ensure!(
                mult.is_finite() && mult >= 1.0,
                "venue_risk_caps.venues['{venue_key}'].off_hours_imr_multiplier must be finite and >= 1"
            );
        }
        Ok(())
    }
}

/// Opt-in per-venue leverage and margin-utilization cap table for [`PortfolioReplayManifest`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayPortfolioVenueCapsConfig {
    /// Per-venue caps keyed by canonical venue ID (matched case-insensitively after trimming).
    pub venues: BTreeMap<String, ReplayVenueRiskCap>,
    /// When `true` (default `false`), any symbol leg referencing a venue absent from `venues`
    /// fails closed instead of running uncapped on that leg.
    pub fail_closed_unknown_venue: bool,
}

impl ReplayPortfolioVenueCapsConfig {
    pub fn validate(&self) -> Result<()> {
        let mut seen = BTreeMap::<String, &str>::new();
        for (raw_key, cap) in &self.venues {
            let norm = normalize_venue_key(raw_key);
            ensure!(
                !norm.is_empty(),
                "venue_risk_caps.venues keys must be non-empty"
            );
            if let Some(prev) = seen.insert(norm, raw_key.as_str()) {
                anyhow::bail!(
                    "venue_risk_caps.venues contains duplicate normalized venue keys '{prev}' and '{raw_key}'"
                );
            }
            cap.validate(raw_key)?;
        }
        Ok(())
    }

    pub(super) fn normalized_map(&self) -> BTreeMap<String, ReplayVenueRiskCap> {
        self.venues
            .iter()
            .map(|(k, v)| (normalize_venue_key(k), v.clone()))
            .collect()
    }
}

pub(super) fn normalize_venue_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum VenueHeadroom {
    Unbounded,
    Capped(f64),
    Blocked,
}

/// Precomputed normalized venue-cap metadata held for the lifetime of a portfolio replay run.
pub(super) struct VenueCapsRuntime {
    normalized_caps: BTreeMap<String, ReplayVenueRiskCap>,
    fail_closed_unknown_venue: bool,
    sym_venues: Vec<(String, String)>,
    sym_explicit_imrs: Vec<Option<f64>>,
    alloc_off_mult: Option<f64>,
}

impl VenueCapsRuntime {
    pub(super) fn new(
        manifest: &PortfolioReplayManifest,
        configs: &[BasisReplayConfig],
    ) -> Option<Self> {
        let vc = manifest.venue_risk_caps.as_ref()?;
        Some(Self {
            normalized_caps: vc.normalized_map(),
            fail_closed_unknown_venue: vc.fail_closed_unknown_venue,
            sym_venues: configs
                .iter()
                .map(|c| {
                    (
                        normalize_venue_key(&c.core.primary_venue_id),
                        normalize_venue_key(&c.core.hedge_venue_id),
                    )
                })
                .collect(),
            sym_explicit_imrs: manifest
                .entries
                .iter()
                .map(|e| e.base_imr_fraction)
                .collect(),
            alloc_off_mult: manifest
                .track02_allocator
                .map(|a| a.off_hours_imr_multiplier),
        })
    }

    pub(super) fn view<'a>(
        &'a self,
        sym_reserved_primary: &'a [f64],
        sym_reserved_hedge: &'a [f64],
        sym_off_hours: &'a [bool],
    ) -> VenueCapsView<'a> {
        VenueCapsView {
            normalized_caps: &self.normalized_caps,
            fail_closed_unknown_venue: self.fail_closed_unknown_venue,
            sym_venues: &self.sym_venues,
            sym_reserved_primary,
            sym_reserved_hedge,
            sym_explicit_imrs: &self.sym_explicit_imrs,
            sym_off_hours,
            alloc_off_mult: self.alloc_off_mult,
        }
    }
}

/// Read-only per-venue exposure and margin headroom evaluator built once per tick.
pub(super) struct VenueCapsView<'a> {
    pub(super) normalized_caps: &'a BTreeMap<String, ReplayVenueRiskCap>,
    pub(super) fail_closed_unknown_venue: bool,
    pub(super) sym_venues: &'a [(String, String)],
    pub(super) sym_reserved_primary: &'a [f64],
    pub(super) sym_reserved_hedge: &'a [f64],
    pub(super) sym_explicit_imrs: &'a [Option<f64>],
    pub(super) sym_off_hours: &'a [bool],
    pub(super) alloc_off_mult: Option<f64>,
}

fn effective_venue_imr(
    cap: &ReplayVenueRiskCap,
    entry_base_imr: Option<f64>,
    is_off_hours: bool,
    alloc_off_mult: Option<f64>,
) -> f64 {
    let base = entry_base_imr.or(cap.default_imr_fraction).unwrap_or(0.20);
    let mult = if is_off_hours {
        cap.off_hours_imr_multiplier
            .or(alloc_off_mult)
            .unwrap_or(1.0)
            .max(1.0)
    } else {
        1.0
    };
    (base * mult).max(1e-4)
}

impl VenueCapsView<'_> {
    fn single_venue_headroom_with_extra(
        &self,
        venue: &str,
        sym_idx: usize,
        legs_on_venue: f64,
        active_override: ActiveLegOverride,
        extra_notional: &BTreeMap<String, f64>,
        extra_margin: &BTreeMap<String, f64>,
    ) -> VenueHeadroom {
        let Some(vc) = self.normalized_caps.get(venue) else {
            return if self.fail_closed_unknown_venue {
                VenueHeadroom::Blocked
            } else {
                VenueHeadroom::Unbounded
            };
        };
        let mut reserved_ntl = extra_notional.get(venue).copied().unwrap_or(0.0);
        let mut used_margin = extra_margin.get(venue).copied().unwrap_or(0.0);
        let (ov_idx, (ov_p, ov_h)) = active_override;
        for j in 0..self.sym_venues.len() {
            let (rp, rh) = if j == ov_idx {
                (ov_p, ov_h)
            } else {
                (self.sym_reserved_primary[j], self.sym_reserved_hedge[j])
            };
            let mut leg_ntl = 0.0_f64;
            if self.sym_venues[j].0 == venue {
                leg_ntl += rp;
            }
            if self.sym_venues[j].1 == venue {
                leg_ntl += rh;
            }
            if leg_ntl > 0.0 {
                let imr_j = effective_venue_imr(
                    vc,
                    self.sym_explicit_imrs[j],
                    self.sym_off_hours[j],
                    self.alloc_off_mult,
                );
                reserved_ntl += leg_ntl;
                used_margin += leg_ntl * imr_j;
            }
        }
        if !reserved_ntl.is_finite()
            || reserved_ntl < 0.0
            || !used_margin.is_finite()
            || used_margin < 0.0
        {
            return VenueHeadroom::Blocked;
        }
        let util = used_margin / vc.equity_usd;
        if !util.is_finite() || util >= vc.max_margin_util - 1e-12 {
            return VenueHeadroom::Blocked;
        }
        let eff_imr = effective_venue_imr(
            vc,
            self.sym_explicit_imrs[sym_idx],
            self.sym_off_hours[sym_idx],
            self.alloc_off_mult,
        );
        if !eff_imr.is_finite() || eff_imr <= 0.0 {
            return VenueHeadroom::Blocked;
        }
        let rem_lev = (vc.equity_usd * vc.max_leverage - reserved_ntl).max(0.0) / legs_on_venue;
        let rem_mgn =
            (vc.equity_usd * vc.max_margin_util - used_margin).max(0.0) / (legs_on_venue * eff_imr);
        let rem = rem_lev.min(rem_mgn);
        if !rem.is_finite() || rem <= 1e-9 {
            return VenueHeadroom::Blocked;
        }
        VenueHeadroom::Capped(rem)
    }

    pub(super) fn symbol_headroom_with_extra(
        &self,
        sym_idx: usize,
        active_override: ActiveLegOverride,
        extra_notional: &BTreeMap<String, f64>,
        extra_margin: &BTreeMap<String, f64>,
    ) -> VenueHeadroom {
        let (ref p_venue, ref h_venue) = self.sym_venues[sym_idx];
        if p_venue == h_venue {
            return self.single_venue_headroom_with_extra(
                p_venue,
                sym_idx,
                2.0,
                active_override,
                extra_notional,
                extra_margin,
            );
        }
        let p_head = self.single_venue_headroom_with_extra(
            p_venue,
            sym_idx,
            1.0,
            active_override,
            extra_notional,
            extra_margin,
        );
        let h_head = self.single_venue_headroom_with_extra(
            h_venue,
            sym_idx,
            1.0,
            active_override,
            extra_notional,
            extra_margin,
        );
        match (p_head, h_head) {
            (VenueHeadroom::Blocked, _) | (_, VenueHeadroom::Blocked) => VenueHeadroom::Blocked,
            (VenueHeadroom::Capped(a), VenueHeadroom::Capped(b)) => VenueHeadroom::Capped(a.min(b)),
            (VenueHeadroom::Capped(a), VenueHeadroom::Unbounded)
            | (VenueHeadroom::Unbounded, VenueHeadroom::Capped(a)) => VenueHeadroom::Capped(a),
            (VenueHeadroom::Unbounded, VenueHeadroom::Unbounded) => VenueHeadroom::Unbounded,
        }
    }

    /// Deduct a sibling's allocated one-side notional (2x if `primary_venue == hedge_venue`)
    /// from virtual per-venue leverage and margin headroom during greedy allocator ranking.
    pub(super) fn record_virtual_allocation(
        &self,
        sym_idx: usize,
        alloc_one_side_usd: f64,
        extra_notional: &mut BTreeMap<String, f64>,
        extra_margin: &mut BTreeMap<String, f64>,
    ) {
        if !alloc_one_side_usd.is_finite() || alloc_one_side_usd <= 0.0 {
            return;
        }
        let (ref p_venue, ref h_venue) = self.sym_venues[sym_idx];
        let mut add_leg = |venue: &str, leg_mult: f64| {
            let Some(vc) = self.normalized_caps.get(venue) else {
                return;
            };
            let ntl = alloc_one_side_usd * leg_mult;
            let imr = effective_venue_imr(
                vc,
                self.sym_explicit_imrs[sym_idx],
                self.sym_off_hours[sym_idx],
                self.alloc_off_mult,
            );
            *extra_notional.entry(venue.to_owned()).or_insert(0.0) += ntl;
            *extra_margin.entry(venue.to_owned()).or_insert(0.0) += ntl * imr;
        };
        if p_venue == h_venue {
            add_leg(p_venue, 2.0);
        } else {
            add_leg(p_venue, 1.0);
            add_leg(h_venue, 1.0);
        }
    }
}

/// Evaluate portfolio gross-notional cap, per-venue leverage & margin-utilization caps,
/// `quota_priority`, `track02_allocator`, and optional remaining-headroom clip downsizing.
pub(super) fn evaluate_portfolio_entry_gate(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: PortfolioEntryCandidate<'_>,
) -> PortfolioEntryGateDecision {
    let downsizing = ctx.manifest.allow_remaining_headroom_downsizing;
    let gross_cap = ctx.manifest.portfolio_max_gross_notional_usd;
    let has_venue_caps = ctx.venue_caps.is_some();
    let active_full_usd = if downsizing || has_venue_caps {
        cand.candidate_usd.max(cand.conservative_usd)
    } else {
        cand.candidate_usd
    };
    let (act_p, act_h) = cand.active_reserved_by_leg;
    if !active_full_usd.is_finite()
        || active_full_usd <= 0.0
        || !act_p.is_finite()
        || act_p < 0.0
        || !act_h.is_finite()
        || act_h < 0.0
    {
        return PortfolioEntryGateDecision::Block;
    }

    let active_override: ActiveLegOverride = (ctx.sym_idx, (act_p, act_h));
    let live_reserved_before: f64 = ctx
        .sym_reserved_gross
        .iter()
        .enumerate()
        .map(|(i, &g)| if i == ctx.sym_idx { act_p + act_h } else { g })
        .sum();
    if !live_reserved_before.is_finite() || live_reserved_before < 0.0 {
        return PortfolioEntryGateDecision::Block;
    }

    let mut eff_cap = active_full_usd;
    let mut downsized = false;
    let mut cap_source_is_venue = false;
    let port_rem_one_side = gross_cap.map(|cap| 0.5 * (cap - live_reserved_before).max(0.0));

    if let Some(cap) = gross_cap {
        if !downsizing {
            if live_reserved_before + 2.0 * active_full_usd > cap {
                return PortfolioEntryGateDecision::Block;
            }
        } else {
            let Some(min_exec) = cand.min_executable_usd else {
                return PortfolioEntryGateDecision::Block;
            };
            let port_rem = port_rem_one_side.unwrap_or(0.0);
            if !port_rem.is_finite() || port_rem <= 1e-9 || port_rem + 1e-6 < min_exec {
                return PortfolioEntryGateDecision::Block;
            }
            if port_rem + 1e-6 < eff_cap {
                eff_cap = port_rem;
                downsized = true;
            }
        }
    }

    let empty_extra = BTreeMap::new();
    if let Some(vc_view) = &ctx.venue_caps {
        match vc_view.symbol_headroom_with_extra(
            ctx.sym_idx,
            active_override,
            &empty_extra,
            &empty_extra,
        ) {
            VenueHeadroom::Blocked => {
                ctx.venue_cap_blocked_entries
                    .set(ctx.venue_cap_blocked_entries.get() + 1);
                return PortfolioEntryGateDecision::Block;
            }
            VenueHeadroom::Unbounded => {}
            VenueHeadroom::Capped(v_rem) => {
                if !downsizing {
                    if active_full_usd > v_rem + 1e-6 {
                        ctx.venue_cap_blocked_entries
                            .set(ctx.venue_cap_blocked_entries.get() + 1);
                        return PortfolioEntryGateDecision::Block;
                    }
                } else {
                    let Some(min_exec) = cand.min_executable_usd else {
                        ctx.venue_cap_blocked_entries
                            .set(ctx.venue_cap_blocked_entries.get() + 1);
                        return PortfolioEntryGateDecision::Block;
                    };
                    if !v_rem.is_finite() || v_rem <= 1e-9 || v_rem + 1e-6 < min_exec {
                        ctx.venue_cap_blocked_entries
                            .set(ctx.venue_cap_blocked_entries.get() + 1);
                        return PortfolioEntryGateDecision::Block;
                    }
                    if v_rem + 1e-6 < eff_cap {
                        eff_cap = v_rem;
                        downsized = true;
                        cap_source_is_venue = true;
                    }
                }
            }
        }
    }

    let sym_cfg = &ctx.configs[ctx.sym_idx];
    let capped_qty = if downsized {
        let Some(q) = sym_cfg.constraints.downsize_paired_entry_qty(
            cand.qty,
            cand.primary_book,
            cand.hedge_book,
            cand.direction_primary_buy,
            cand.primary_limit_px,
            cand.hedge_limit_px,
            cand.extra_px_floor,
            cand.passive_primary_limit_px,
            eff_cap,
        ) else {
            if cap_source_is_venue {
                ctx.venue_cap_blocked_entries
                    .set(ctx.venue_cap_blocked_entries.get() + 1);
            }
            return PortfolioEntryGateDecision::Block;
        };
        Some(q)
    } else {
        None
    };

    if let Some(qp) = ctx.manifest.quota_priority {
        let over_quota = ctx.has_shared_budget && ctx.quota_util_pct > qp.high_water_pct;
        let low_headroom = gross_cap
            .is_some_and(|cap| (cap - live_reserved_before) / cap < qp.notional_reserve_frac);
        if (over_quota || low_headroom)
            && cand.raw_edge_bp < cand.req_edge_bp + qp.high_water_extra_edge_bps
        {
            return PortfolioEntryGateDecision::Block;
        }
    }

    if let Some((alloc_cfg, observed_frames)) = ctx.allocator_state {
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
                .map_or(eff_cap, |v| v.min(eff_cap));
            let min_u = cand.min_executable_usd.unwrap_or(req).min(req);
            (net, req, min_u)
        } else if downsizing {
            let Some(min_exec) = cand.min_executable_usd else {
                ctx.allocator_blocked_entries
                    .set(ctx.allocator_blocked_entries.get() + 1);
                return PortfolioEntryGateDecision::Block;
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
            return PortfolioEntryGateDecision::Block;
        };

        let Some(allocated_notional_usd) = venue_alloc::resolve_allocator_notional(
            ctx,
            *alloc_cfg,
            observed_frames,
            venue_alloc::ActiveAllocInput {
                net_edge_bp: active_net_edge,
                requested_usd: active_req_usd,
                min_usd: active_min_usd,
            },
            active_override,
            port_rem_one_side,
            downsizing,
        ) else {
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
            return PortfolioEntryGateDecision::Block;
        };
        if !downsizing {
            if allocated_notional_usd + 1e-6 < active_req_usd {
                ctx.allocator_blocked_entries
                    .set(ctx.allocator_blocked_entries.get() + 1);
                return PortfolioEntryGateDecision::Block;
            }
        } else {
            if allocated_notional_usd + 1e-6 < active_min_usd {
                ctx.allocator_blocked_entries
                    .set(ctx.allocator_blocked_entries.get() + 1);
                return PortfolioEntryGateDecision::Block;
            }
            if allocated_notional_usd + 1e-6 < eff_cap {
                eff_cap = allocated_notional_usd;
                downsized = true;
                let Some(aq) = sym_cfg.constraints.downsize_paired_entry_qty(
                    cand.qty,
                    cand.primary_book,
                    cand.hedge_book,
                    cand.direction_primary_buy,
                    cand.primary_limit_px,
                    cand.hedge_limit_px,
                    cand.extra_px_floor,
                    cand.passive_primary_limit_px,
                    eff_cap,
                ) else {
                    ctx.allocator_blocked_entries
                        .set(ctx.allocator_blocked_entries.get() + 1);
                    return PortfolioEntryGateDecision::Block;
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
                .is_some_and(|net| net >= alloc_cfg.min_net_edge_bps);
                if !ok_edge {
                    ctx.allocator_blocked_entries
                        .set(ctx.allocator_blocked_entries.get() + 1);
                    return PortfolioEntryGateDecision::Block;
                }
            }
        }
    }

    if downsized && eff_cap + 1e-6 < active_full_usd {
        PortfolioEntryGateDecision::AllowCapped(eff_cap)
    } else {
        PortfolioEntryGateDecision::Allow
    }
}

impl<'a> ReplayRunner<'a> {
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

#[cfg(test)]
#[path = "basis_replay_venue_caps_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "basis_replay_venue_caps_r2_tests.rs"]
mod r2_tests;
