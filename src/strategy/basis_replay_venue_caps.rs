//! Opt-in per-venue leverage & margin-utilization risk caps and remaining-headroom clip
//! downsizing admission gate for multi-symbol `research-replay` portfolios (Milestone 17).
//!
//! Shared identically by both [`same_kernel::SameKernelSession`] and legacy [`ReplaySession`],
//! keeping existing manifests bit-for-bit backward compatible when `venue_risk_caps` is `None`
//! and `allow_remaining_headroom_downsizing` is `false`.

use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;
use std::borrow::Borrow;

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
    sym_explicit_off_mults: Vec<Option<f64>>,
    alloc_off_mult: Option<f64>,
}

impl VenueCapsRuntime {
    pub(super) fn new(
        manifest: &PortfolioReplayManifest,
        configs: &[BasisReplayConfig],
    ) -> Option<Self> {
        let vc = manifest.venue_risk_caps.as_ref()?;
        let alloc_off_mult = manifest
            .track02_allocator
            .map(|a| a.off_hours_imr_multiplier)
            .or(match manifest.flat_ranking_mode {
                Some(flat_ranking::ReplayFlatRankingMode::MarginEfficiency {
                    default_off_hours_imr_multiplier,
                }) => Some(default_off_hours_imr_multiplier),
                _ => None,
            });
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
            sym_explicit_off_mults: manifest
                .entries
                .iter()
                .map(|e| e.off_hours_imr_multiplier)
                .collect(),
            alloc_off_mult,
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
            sym_explicit_off_mults: &self.sym_explicit_off_mults,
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
    pub(super) sym_explicit_off_mults: &'a [Option<f64>],
    pub(super) sym_off_hours: &'a [bool],
    pub(super) alloc_off_mult: Option<f64>,
}

fn effective_venue_imr(
    cap: &ReplayVenueRiskCap,
    entry_base_imr: Option<f64>,
    entry_off_mult: Option<f64>,
    is_off_hours: bool,
    alloc_off_mult: Option<f64>,
) -> f64 {
    let base = entry_base_imr.or(cap.default_imr_fraction).unwrap_or(0.20);
    let mult = if is_off_hours {
        entry_off_mult
            .or(cap.off_hours_imr_multiplier)
            .or(alloc_off_mult)
            .unwrap_or(1.0)
            .max(1.0)
    } else {
        1.0
    };
    (base * mult).max(1e-4)
}

impl<'a> VenueCapsView<'a> {
    pub(super) fn effective_imr_for_symbol(&self, sym_idx: usize) -> Option<f64> {
        let (ref pv, ref hv) = self.sym_venues[sym_idx];
        let mut max_imr: Option<f64> = None;
        for venue in [pv.as_str(), hv.as_str()] {
            if let Some(vc) = self.normalized_caps.get(venue) {
                let imr = effective_venue_imr(
                    vc,
                    self.sym_explicit_imrs[sym_idx],
                    self.sym_explicit_off_mults[sym_idx],
                    self.sym_off_hours[sym_idx],
                    self.alloc_off_mult,
                );
                max_imr = Some(max_imr.map_or(imr, |m| m.max(imr)));
            }
        }
        max_imr
    }
    fn single_venue_headroom_with_overrides<K: Borrow<str> + Ord>(
        &self,
        venue: &str,
        sym_idx: usize,
        legs_on_venue: f64,
        active_overrides: &[ActiveSymbolOverride],
        extra_notional: &BTreeMap<K, f64>,
        extra_margin: &BTreeMap<K, f64>,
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
            let ov_j = active_overrides.iter().find(|o| o.sym_idx == j);
            let (rp, rh) = ov_j.map_or(
                (self.sym_reserved_primary[j], self.sym_reserved_hedge[j]),
                |o| o.reserved_by_leg,
            );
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
                    self.sym_explicit_off_mults[j],
                    self.sym_off_hours[j],
                    self.alloc_off_mult,
                );
                reserved_ntl += leg_ntl;
                used_margin += leg_ntl * imr_j;
            }
            if self.dynamic_venue_equity {
                let (eq_p, eq_h) = ov_j.map_or(
                    (self.sym_eq_delta_primary[j], self.sym_eq_delta_hedge[j]),
                    |o| o.eq_delta_by_leg,
                );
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
            self.sym_explicit_off_mults[sym_idx],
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

    fn headroom_for<K: Borrow<str> + Ord>(
        &self,
        sym_idx: usize,
        ov: &[ActiveSymbolOverride],
        en: &BTreeMap<K, f64>,
        em: &BTreeMap<K, f64>,
    ) -> VenueHeadroom {
        let one = |v: &str, legs: f64| {
            self.single_venue_headroom_with_overrides(v, sym_idx, legs, ov, en, em)
        };
        let (ref p_venue, ref h_venue) = self.sym_venues[sym_idx];
        if p_venue == h_venue {
            return one(p_venue, 2.0);
        }
        match (one(p_venue, 1.0), one(h_venue, 1.0)) {
            (VenueHeadroom::Blocked, _) | (_, VenueHeadroom::Blocked) => VenueHeadroom::Blocked,
            (VenueHeadroom::Capped(a), VenueHeadroom::Capped(b)) => VenueHeadroom::Capped(a.min(b)),
            (VenueHeadroom::Capped(a), VenueHeadroom::Unbounded)
            | (VenueHeadroom::Unbounded, VenueHeadroom::Capped(a)) => VenueHeadroom::Capped(a),
            (VenueHeadroom::Unbounded, VenueHeadroom::Unbounded) => VenueHeadroom::Unbounded,
        }
    }

    pub(super) fn symbol_headroom_with_overrides(
        &self,
        sym_idx: usize,
        ov: &[ActiveSymbolOverride],
        en: &BTreeMap<String, f64>,
        em: &BTreeMap<String, f64>,
    ) -> VenueHeadroom {
        self.headroom_for(sym_idx, ov, en, em)
    }

    pub(super) fn symbol_headroom_with_extra(
        &self,
        sym_idx: usize,
        ov: ActiveSymbolOverride,
        en: &BTreeMap<String, f64>,
        em: &BTreeMap<String, f64>,
    ) -> VenueHeadroom {
        self.headroom_for(sym_idx, &[ov], en, em)
    }

    pub(super) fn symbol_headroom_borrowed(
        &self,
        sym_idx: usize,
        ov: ActiveSymbolOverride,
        en: &BTreeMap<&str, f64>,
        em: &BTreeMap<&str, f64>,
    ) -> VenueHeadroom {
        self.headroom_for(sym_idx, &[ov], en, em)
    }

    pub(super) fn symbol_headroom(
        &self,
        sym_idx: usize,
        ov: ActiveSymbolOverride,
    ) -> VenueHeadroom {
        let empty = BTreeMap::<&str, f64>::new();
        self.headroom_for(sym_idx, &[ov], &empty, &empty)
    }

    fn record_virtual_generic<K: From<&'a str> + Ord>(
        &self,
        sym_idx: usize,
        alloc_one_side_usd: f64,
        en: &mut BTreeMap<K, f64>,
        em: &mut BTreeMap<K, f64>,
    ) {
        if !alloc_one_side_usd.is_finite() || alloc_one_side_usd <= 0.0 {
            return;
        }
        let (ref p_venue, ref h_venue) = self.sym_venues[sym_idx];
        let mut add_leg = |venue: &'a str, leg_mult: f64| {
            let Some(vc) = self.normalized_caps.get(venue) else {
                return;
            };
            let ntl = alloc_one_side_usd * leg_mult;
            let imr = effective_venue_imr(
                vc,
                self.sym_explicit_imrs[sym_idx],
                self.sym_explicit_off_mults[sym_idx],
                self.sym_off_hours[sym_idx],
                self.alloc_off_mult,
            );
            *en.entry(K::from(venue)).or_insert(0.0) += ntl;
            *em.entry(K::from(venue)).or_insert(0.0) += ntl * imr;
        };
        if p_venue == h_venue {
            add_leg(p_venue.as_str(), 2.0);
        } else {
            add_leg(p_venue.as_str(), 1.0);
            add_leg(h_venue.as_str(), 1.0);
        }
    }

    /// Deduct a sibling's allocated one-side notional (2x if `primary_venue == hedge_venue`)
    /// from virtual per-venue leverage and margin headroom during greedy allocator ranking.
    pub(super) fn record_virtual_allocation(
        &self,
        sym_idx: usize,
        alloc_one_side_usd: f64,
        en: &mut BTreeMap<String, f64>,
        em: &mut BTreeMap<String, f64>,
    ) {
        self.record_virtual_generic(sym_idx, alloc_one_side_usd, en, em);
    }

    /// Zero-`String`-clone borrowed variant of [`Self::record_virtual_allocation`].
    pub(super) fn record_virtual_allocation_borrowed(
        &self,
        sym_idx: usize,
        alloc_one_side_usd: f64,
        en: &mut BTreeMap<&'a str, f64>,
        em: &mut BTreeMap<&'a str, f64>,
    ) {
        self.record_virtual_generic(sym_idx, alloc_one_side_usd, en, em);
    }
}

/// Evaluate portfolio gross-notional cap, per-venue leverage & margin-utilization caps,
/// `quota_priority`, `track02_allocator`, and optional remaining-headroom clip downsizing.
pub(super) fn evaluate_portfolio_entry_gate(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: PortfolioEntryCandidate<'_>,
) -> PortfolioEntryGateDecision {
    if ctx
        .sym_rotation_reentry_until_ms
        .get(ctx.sym_idx)
        .is_some_and(|&until| ctx.frame.now_ms < until)
    {
        return PortfolioEntryGateDecision::Block;
    }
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

    if let Some(vc_view) = &ctx.venue_caps {
        match vc_view.symbol_headroom(ctx.sym_idx, active_override) {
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

    if !flat_ranking::no_allocator_entry_passes_carry_floor(ctx, &cand, capped_qty) {
        return PortfolioEntryGateDecision::Block;
    }

    if ctx.allocator_state.is_none()
        && let Some(mode) = ctx.manifest.flat_ranking_mode
        && let Some(decision) = flat_ranking::apply_no_allocator_flat_ranking_gate(
            ctx,
            &cand,
            mode,
            capped_qty,
            active_full_usd,
            active_override,
            port_rem_one_side,
            &mut eff_cap,
            &mut downsized,
        )
    {
        return decision;
    }

    if ctx.allocator_state.is_none()
        && ctx.manifest.flat_ranking_mode.is_none()
        && ctx.active_rotation_challenger.is_some()
        && let Some(decision) = rotation::apply_fifo_challenger_headroom_reservation(
            ctx,
            &cand,
            active_full_usd,
            active_override,
            port_rem_one_side,
            &mut eff_cap,
            &mut downsized,
        )
    {
        return decision;
    }

    if let Some((alloc_cfg, observed_frames)) = ctx.allocator_state
        && let Some(decision) = venue_alloc::apply_allocator_entry_gate(
            ctx,
            &cand,
            *alloc_cfg,
            observed_frames,
            capped_qty,
            active_full_usd,
            active_override,
            port_rem_one_side,
            &mut eff_cap,
            &mut downsized,
        )
    {
        return decision;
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

#[cfg(test)]
#[path = "basis_replay_flat_ranking_tests.rs"]
mod flat_ranking_tests;

#[cfg(test)]
#[path = "basis_replay_flat_ranking_r2_tests.rs"]
mod flat_ranking_r2_tests;

#[cfg(test)]
#[path = "basis_replay_m21_tests.rs"]
mod m21_tests;

#[cfg(test)]
#[path = "basis_replay_m21_r2_tests.rs"]
mod m21_r2_tests;

#[cfg(test)]
#[path = "basis_replay_m22_tests.rs"]
mod m22_tests;

#[cfg(test)]
#[path = "basis_replay_m22_r2_tests.rs"]
mod m22_r2_tests;

#[cfg(test)]
#[path = "basis_replay_m23_tests.rs"]
mod m23_tests;

#[cfg(test)]
#[path = "basis_replay_m24_tests.rs"]
mod m24_tests;
