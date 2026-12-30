//! Opt-in per-venue leverage & margin-utilization risk caps and remaining-headroom clip
//! downsizing admission gate for multi-symbol `research-replay` portfolios (Milestone 17).
//!
//! Shared identically by both [`same_kernel::SameKernelSession`] and legacy [`ReplaySession`],
//! keeping existing manifests bit-for-bit backward compatible when `venue_risk_caps` is `None`
//! and `allow_remaining_headroom_downsizing` is `false`.

use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;

/// Live decision-time per-leg reserved notional and equity-delta override for `sym_idx`.
#[derive(Clone, Copy)]
pub(super) struct ActiveSymbolOverride {
    pub(super) sym_idx: usize,
    pub(super) reserved_by_leg: (f64, f64),
    pub(super) eq_delta_by_leg: (f64, f64),
}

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
    /// When `true` (default `false`), each venue's effective equity dynamically incorporates
    /// cumulative per-leg realized PnL, fees, settled funding (same-kernel), and unrealized
    /// MTM attributed to that venue (`equity_usd + venue_eq_delta`). Depleted venues
    /// (`eff_equity <= 0`) fail closed for new entries while exits/unwinds remain exempt.
    pub dynamic_venue_equity: bool,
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
    dynamic_venue_equity: bool,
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
            dynamic_venue_equity: vc.dynamic_venue_equity,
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
        sym_eq_delta_primary: &'a [f64],
        sym_eq_delta_hedge: &'a [f64],
        sym_off_hours: &'a [bool],
    ) -> VenueCapsView<'a> {
        VenueCapsView {
            normalized_caps: &self.normalized_caps,
            fail_closed_unknown_venue: self.fail_closed_unknown_venue,
            dynamic_venue_equity: self.dynamic_venue_equity,
            sym_venues: &self.sym_venues,
            sym_reserved_primary,
            sym_reserved_hedge,
            sym_eq_delta_primary,
            sym_eq_delta_hedge,
            sym_explicit_imrs: &self.sym_explicit_imrs,
            sym_off_hours,
            alloc_off_mult: self.alloc_off_mult,
        }
    }

    fn venue_equity_for(&self, venue: &str, sym_eq_p: &[f64], sym_eq_h: &[f64]) -> Option<f64> {
        let vc = self.normalized_caps.get(venue)?;
        let mut delta = 0.0_f64;
        for (j, (pv, hv)) in self.sym_venues.iter().enumerate() {
            if pv == venue {
                delta += sym_eq_p[j];
            }
            if hv == venue {
                delta += sym_eq_h[j];
            }
        }
        Some(vc.equity_usd + delta)
    }

    pub(super) fn initial_dynamic_venue_equity(&self) -> BTreeMap<String, f64> {
        if !self.dynamic_venue_equity {
            return BTreeMap::new();
        }
        self.normalized_caps
            .iter()
            .map(|(k, v)| (k.clone(), v.equity_usd))
            .collect()
    }

    pub(super) fn update_min_venue_equity(
        &self,
        sym_idx: usize,
        sym_eq_p: &[f64],
        sym_eq_h: &[f64],
        min_map: &mut BTreeMap<String, f64>,
    ) {
        if !self.dynamic_venue_equity {
            return;
        }
        let (ref pv, ref hv) = self.sym_venues[sym_idx];
        for venue in [pv.as_str(), hv.as_str()] {
            if let Some(eq) = self.venue_equity_for(venue, sym_eq_p, sym_eq_h)
                && eq.is_finite()
                && let Some(slot) = min_map.get_mut(venue)
            {
                *slot = slot.min(eq);
            }
        }
    }

    pub(super) fn terminal_dynamic_venue_equity(
        &self,
        sym_eq_p: &[f64],
        sym_eq_h: &[f64],
    ) -> BTreeMap<String, f64> {
        if !self.dynamic_venue_equity {
            return BTreeMap::new();
        }
        self.normalized_caps
            .keys()
            .filter_map(|v| Some((v.clone(), self.venue_equity_for(v, sym_eq_p, sym_eq_h)?)))
            .collect()
    }
}

/// Read-only per-venue exposure and margin headroom evaluator built once per tick.
pub(super) struct VenueCapsView<'a> {
    pub(super) normalized_caps: &'a BTreeMap<String, ReplayVenueRiskCap>,
    pub(super) fail_closed_unknown_venue: bool,
    pub(super) dynamic_venue_equity: bool,
    pub(super) sym_venues: &'a [(String, String)],
    pub(super) sym_reserved_primary: &'a [f64],
    pub(super) sym_reserved_hedge: &'a [f64],
    pub(super) sym_eq_delta_primary: &'a [f64],
    pub(super) sym_eq_delta_hedge: &'a [f64],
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
        active_override: ActiveSymbolOverride,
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
        let mut venue_eq_delta = 0.0_f64;
        for j in 0..self.sym_venues.len() {
            let (rp, rh) = if j == active_override.sym_idx {
                active_override.reserved_by_leg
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
            if self.dynamic_venue_equity {
                let (eq_p, eq_h) = if j == active_override.sym_idx {
                    active_override.eq_delta_by_leg
                } else {
                    (self.sym_eq_delta_primary[j], self.sym_eq_delta_hedge[j])
                };
                if self.sym_venues[j].0 == venue {
                    venue_eq_delta += eq_p;
                }
                if self.sym_venues[j].1 == venue {
                    venue_eq_delta += eq_h;
                }
            }
        }
        let eff_equity = if self.dynamic_venue_equity {
            vc.equity_usd + venue_eq_delta
        } else {
            vc.equity_usd
        };
        if !eff_equity.is_finite()
            || eff_equity <= 0.0
            || !reserved_ntl.is_finite()
            || reserved_ntl < 0.0
            || !used_margin.is_finite()
            || used_margin < 0.0
        {
            return VenueHeadroom::Blocked;
        }
        let util = used_margin / eff_equity;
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
        let rem_lev = (eff_equity * vc.max_leverage - reserved_ntl).max(0.0) / legs_on_venue;
        let rem_mgn =
            (eff_equity * vc.max_margin_util - used_margin).max(0.0) / (legs_on_venue * eff_imr);
        let rem = rem_lev.min(rem_mgn);
        if !rem.is_finite() || rem <= 1e-9 {
            return VenueHeadroom::Blocked;
        }
        VenueHeadroom::Capped(rem)
    }

    pub(super) fn symbol_headroom_with_extra(
        &self,
        sym_idx: usize,
        active_override: ActiveSymbolOverride,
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
    let (act_eq_p, act_eq_h) = cand.active_equity_delta_by_leg;
    if !active_full_usd.is_finite()
        || active_full_usd <= 0.0
        || !act_p.is_finite()
        || act_p < 0.0
        || !act_h.is_finite()
        || act_h < 0.0
        || !act_eq_p.is_finite()
        || !act_eq_h.is_finite()
    {
        return PortfolioEntryGateDecision::Block;
    }

    let active_override = ActiveSymbolOverride {
        sym_idx: ctx.sym_idx,
        reserved_by_leg: (act_p, act_h),
        eq_delta_by_leg: (act_eq_p, act_eq_h),
    };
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

    if !venue_alloc::no_allocator_entry_passes_carry_floor(ctx, &cand, capped_qty) {
        return PortfolioEntryGateDecision::Block;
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
            return PortfolioEntryGateDecision::Block;
        }

        let Some(allocated_notional_usd) = venue_alloc::resolve_allocator_notional(
            ctx,
            *alloc_cfg,
            observed_frames,
            venue_alloc::ActiveAllocInput {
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

#[cfg(test)]
#[path = "basis_replay_venue_caps_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "basis_replay_venue_caps_r2_tests.rs"]
mod r2_tests;

#[cfg(test)]
#[path = "basis_replay_venue_equity_tests.rs"]
mod equity_tests;

#[cfg(test)]
#[path = "basis_replay_funding_ranking_tests.rs"]
mod funding_ranking_tests;
