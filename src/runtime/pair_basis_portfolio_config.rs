//! Configuration types and disjoint-leg validation for [`super::PairPortfolioConfig`].

use crate::runtime::venue_port::{LegRole, PairCapabilityAudit, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::BasisToxicityGuardConfig;
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::pair_basis::{
    Leg2LiquidityGuardOverride, PairBasisConfig, PassiveExitFeeScaledIocConfig,
};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Per-symbol override inside a [`PairPortfolioConfig`] (supports both homogeneous and
/// heterogeneous multi-venue portfolios sharing one HL nonce pool, private WS, and caches).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPortfolioSlotOverride {
    pub pair_id: String,
    pub primary_market: String,
    pub hedge_market: String,
    #[serde(default)]
    pub primary_venue: Option<VenueKind>,
    #[serde(default)]
    pub hedge_venue: Option<VenueKind>,
    #[serde(default)]
    pub primary_settlement_currency: Option<String>,
    #[serde(default)]
    pub hedge_settlement_currency: Option<String>,
    #[serde(default)]
    pub primary_taker_fee_bps: Option<f64>,
    #[serde(default)]
    pub primary_maker_fee_bps: Option<f64>,
    #[serde(default)]
    pub hedge_taker_fee_bps: Option<f64>,
    #[serde(default)]
    pub hedge_maker_fee_bps: Option<f64>,
    #[serde(default)]
    pub primary_shm_exchange_id: Option<u8>,
    #[serde(default)]
    pub hedge_shm_exchange_id: Option<u8>,
    #[serde(default)]
    pub first_leg_override: Option<LegRole>,
    #[serde(default)]
    pub shm_symbol_id: Option<usize>,
    #[serde(default)]
    pub entry_bp: Option<f64>,
    #[serde(default)]
    pub exit_bp: Option<f64>,
    #[serde(default)]
    pub passive_exit_wait_ms: Option<u64>,
    #[serde(default)]
    pub passive_exit_improve_inside_spread: Option<bool>,
    #[serde(default)]
    pub passive_exit_cancel_edge_floor_bps: Option<f64>,
    #[serde(default)]
    pub passive_exit_ioc_bypass_edge_bp: Option<f64>,
    #[serde(default)]
    pub passive_exit_disable_during_us_rth: Option<bool>,
    #[serde(default)]
    pub passive_exit_rth_fee_scaled_ioc: Option<PassiveExitFeeScaledIocConfig>,
    #[serde(default)]
    pub exit_taper_start_ms: Option<u64>,
    #[serde(default)]
    pub exit_taper_floor_bp: Option<f64>,
    #[serde(default)]
    pub timeout_exit_min_edge_bp: Option<f64>,
    #[serde(default)]
    pub spread_cost_entry_coeff: Option<f64>,
    #[serde(default)]
    pub toxicity_guard: Option<BasisToxicityGuardConfig>,
    #[serde(default)]
    pub entry_take_fraction: Option<f64>,
    #[serde(default)]
    pub leg2_liquidity_guard: Option<Leg2LiquidityGuardOverride>,
    #[serde(default)]
    pub clip_usd: Option<f64>,
    #[serde(default)]
    pub max_notional_usd: Option<f64>,
    #[serde(default)]
    pub primary_step_size: Option<Decimal>,
    #[serde(default)]
    pub hedge_step_size: Option<Decimal>,
    #[serde(default)]
    pub primary_min_order_size: Option<Decimal>,
    #[serde(default)]
    pub hedge_min_order_size: Option<Decimal>,
    #[serde(default)]
    pub primary_min_order_notional_usd: Option<f64>,
    #[serde(default)]
    pub hedge_min_order_notional_usd: Option<f64>,
    #[serde(default)]
    pub base_imr_fraction: Option<f64>,
    #[serde(default)]
    pub off_hours_imr_multiplier: Option<f64>,
    #[serde(default)]
    pub leg2_entry_slip_reserve_bps: Option<f64>,
    #[serde(default)]
    pub post_leg1_min_roundtrip_net_bps: Option<f64>,
    #[serde(default)]
    pub passive_exit_min_notional_mult: Option<f64>,
    #[serde(default)]
    pub session_bands: Option<crate::strategy::basis_core::BasisSessionBandsConfig>,
    #[serde(default)]
    pub kalman_basis: Option<crate::strategy::kalman_basis::KalmanBasisConfig>,
}

fn default_max_venue_margin_util() -> f64 {
    0.70
}

fn default_max_venue_leverage() -> f64 {
    1.5
}

fn default_off_hours_imr_multiplier() -> f64 {
    1.5
}

/// Flat-slot ranking objective for executable candidates across portfolio sweeps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PortfolioFlatRankingMode {
    /// Legacy descending executable L2 crossing-VWAP net entry edge (bps).
    #[default]
    NetEdgeBps,
    /// Margin-efficiency ranking (`net_edge_bp / eff_imr`) aligned with `EdgePerQuotaAllocator`,
    /// scaling per-slot `base_imr_fraction` outside US RTH and enforcing post-trade margin caps.
    MarginEfficiency {
        #[serde(default = "default_off_hours_imr_multiplier")]
        default_off_hours_imr_multiplier: f64,
    },
}

impl PortfolioFlatRankingMode {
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

/// Accounting basis for comparing open exposure + incoming clip against `portfolio_max_notional_usd`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortfolioNotionalCapBasis {
    /// Legacy one-side notional sum (`sum(max(|p|, |h|) * mid) + clip <= cap`).
    #[default]
    LegacyOneSide,
    /// Conservative two-leg gross notional (`2 * (sum(open) + clip) <= cap`), aligned with replay.
    TwoLegGross,
}

/// Multi-symbol exchange-agnostic portfolio configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPortfolioConfig {
    pub portfolio_id: String,
    pub portfolio_max_notional_usd: f64,
    /// Optional notional-cap accounting basis (`legacy_one_side` default, `two_leg_gross` recommended).
    #[serde(default)]
    pub notional_cap_basis: PortfolioNotionalCapBasis,
    /// Optional flat-slot ranking objective (`net_edge_bps` default, or `margin_efficiency`).
    #[serde(default)]
    pub flat_ranking_mode: PortfolioFlatRankingMode,
    /// Optional funding-carry-adjusted flat-slot ranking & imminent settlement demotion (default disabled).
    #[serde(default)]
    pub funding_carry_ranking: FundingCarryRankingConfig,
    /// Optional saturated-cap open-position opportunity-cost rotation policy (default disabled).
    #[serde(default, skip_serializing_if = "CapRotationConfig::is_default")]
    pub cap_rotation: CapRotationConfig,
    /// Optional inverse-volatility + stressed-correlation cap plan applied at startup.
    #[serde(default)]
    pub risk_cap_plan: Option<crate::strategy::portfolio_risk::BasisPortfolioCapRequest>,
    /// Block new entries when either leg's venue margin util `>=` this fraction (default `0.70`).
    #[serde(default = "default_max_venue_margin_util")]
    pub max_venue_margin_util: f64,
    /// Block new entries when either leg's venue open + `clip_usd > equity * lev` (default `1.5`).
    #[serde(default = "default_max_venue_leverage")]
    pub max_venue_leverage: f64,
    /// Optional max concurrent open pair slots across the portfolio (`>= 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_open_pairs: Option<usize>,
    /// Optional per-venue max concurrent open pair slots (e.g. `{ arcus = 2 }`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub max_open_slots_per_venue: std::collections::BTreeMap<VenueKind, usize>,
    /// Enable non-blocking tick-driven passive `PostOnly` exit supervision across all slots.
    #[serde(default)]
    pub non_blocking_passive_supervision: bool,
    pub base: PairBasisConfig,
    pub pairs: Vec<PairPortfolioSlotOverride>,
}

pub(crate) fn sanitize_id(id: &str) -> Result<String> {
    let trimmed = id.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "identifier '{id}' must contain only ASCII alphanumeric, '_' or '-'"
    );
    Ok(trimmed.to_owned())
}

impl PairPortfolioConfig {
    /// Materialize the zero-allocation runtime open-slot cap policy for this portfolio.
    #[must_use]
    pub fn slot_caps(&self) -> super::PortfolioSlotCaps {
        super::PortfolioSlotCaps::from_config(self.max_open_pairs, &self.max_open_slots_per_venue)
    }

    /// Expand and validate every symbol slot in this portfolio.
    pub fn expand_and_validate(&self) -> Result<Vec<(PairBasisConfig, PairCapabilityAudit)>> {
        let _ = sanitize_id(&self.portfolio_id)?;
        ensure!(
            self.portfolio_max_notional_usd.is_finite() && self.portfolio_max_notional_usd > 0.0,
            "portfolio_max_notional_usd must be finite and > 0"
        );
        ensure!(
            self.max_venue_margin_util.is_finite()
                && self.max_venue_margin_util > 0.0
                && self.max_venue_margin_util <= 1.0,
            "max_venue_margin_util must be in (0, 1]"
        );
        ensure!(
            self.max_venue_leverage.is_finite() && self.max_venue_leverage > 0.0,
            "max_venue_leverage must be finite and > 0"
        );
        self.flat_ranking_mode.validate()?;
        self.funding_carry_ranking.validate()?;
        self.cap_rotation.validate()?;
        self.slot_caps().validate()?;
        ensure!(
            !self.pairs.is_empty(),
            "portfolio must define at least 1 pair"
        );
        let mut seen_ids = HashSet::new();
        let mut seen_legs = HashSet::new();
        let mut out = Vec::with_capacity(self.pairs.len());
        for slot in &self.pairs {
            let pid = sanitize_id(&slot.pair_id)?;
            ensure!(seen_ids.insert(pid.clone()), "duplicate pair_id '{pid}'");
            let mut cfg = self.base.clone();
            cfg.pair_id = pid;
            if self.non_blocking_passive_supervision {
                cfg.non_blocking_passive_supervision = true;
            }
            apply_leg_override(
                &mut cfg.primary,
                &slot.primary_market,
                slot.primary_venue,
                &slot.primary_settlement_currency,
                (slot.primary_taker_fee_bps, slot.primary_maker_fee_bps),
                slot.primary_shm_exchange_id,
                (
                    slot.primary_step_size,
                    slot.primary_min_order_size,
                    slot.primary_min_order_notional_usd,
                ),
            );
            apply_leg_override(
                &mut cfg.hedge,
                &slot.hedge_market,
                slot.hedge_venue,
                &slot.hedge_settlement_currency,
                (slot.hedge_taker_fee_bps, slot.hedge_maker_fee_bps),
                slot.hedge_shm_exchange_id,
                (
                    slot.hedge_step_size,
                    slot.hedge_min_order_size,
                    slot.hedge_min_order_notional_usd,
                ),
            );
            if let Some(sid) = slot.shm_symbol_id {
                cfg.primary.shm_symbol_id = Some(sid);
                cfg.hedge.shm_symbol_id = Some(sid);
            }
            if let Some(v) = slot.first_leg_override {
                cfg.first_leg_override = Some(v);
            }
            if let Some(v) = slot.entry_bp {
                cfg.entry_bp = v;
            }
            if let Some(v) = slot.exit_bp {
                cfg.exit_bp = v;
            }
            if let Some(v) = slot.passive_exit_wait_ms {
                cfg.passive_exit_wait_ms = v;
            }
            if let Some(v) = slot.passive_exit_improve_inside_spread {
                cfg.passive_exit_improve_inside_spread = v;
            }
            if let Some(v) = slot.passive_exit_cancel_edge_floor_bps {
                cfg.passive_exit_cancel_edge_floor_bps = v;
            }
            if let Some(v) = slot.passive_exit_ioc_bypass_edge_bp {
                cfg.passive_exit_ioc_bypass_edge_bp = Some(v);
            }
            if let Some(v) = slot.passive_exit_disable_during_us_rth {
                cfg.passive_exit_disable_during_us_rth = v;
            }
            if let Some(v) = slot.passive_exit_rth_fee_scaled_ioc {
                cfg.passive_exit_rth_fee_scaled_ioc = Some(v);
            }
            if let Some(v) = slot.exit_taper_start_ms {
                cfg.exit_taper_start_ms = Some(v);
            }
            if let Some(v) = slot.exit_taper_floor_bp {
                cfg.exit_taper_floor_bp = Some(v);
            }
            if let Some(v) = slot.timeout_exit_min_edge_bp {
                cfg.timeout_exit_min_edge_bp = Some(v);
            }
            if let Some(v) = slot.spread_cost_entry_coeff {
                cfg.spread_cost_entry_coeff = v;
            }
            if let Some(v) = slot.toxicity_guard {
                cfg.toxicity_guard = v;
            }
            if let Some(v) = slot.entry_take_fraction {
                cfg.entry_take_fraction = v;
            }
            if let Some(ov) = &slot.leg2_liquidity_guard {
                cfg.leg2_liquidity_guard = cfg.leg2_liquidity_guard.apply_override(ov);
            }
            if let Some(v) = slot.clip_usd {
                cfg.clip_usd = v;
            }
            if let Some(v) = slot.max_notional_usd {
                cfg.max_notional_usd = v;
                cfg.max_total_notional_usd = cfg.max_total_notional_usd.max(v);
            }
            if let Some(v) = slot.base_imr_fraction {
                cfg.base_imr_fraction = Some(v);
            }
            if let Some(v) = slot.off_hours_imr_multiplier {
                cfg.off_hours_imr_multiplier = Some(v);
            }
            if let Some(v) = slot.leg2_entry_slip_reserve_bps {
                cfg.leg2_entry_slip_reserve_bps = Some(v);
            }
            if let Some(v) = slot.post_leg1_min_roundtrip_net_bps {
                cfg.post_leg1_min_roundtrip_net_bps = Some(v);
            }
            if let Some(v) = slot.passive_exit_min_notional_mult {
                cfg.passive_exit_min_notional_mult = Some(v);
            }
            if let Some(v) = slot.session_bands {
                cfg.session_bands = Some(v);
            }
            if let Some(v) = slot.kalman_basis {
                cfg.kalman_basis = Some(v);
            }
            for (venue, market) in [
                (cfg.primary.venue, &cfg.primary.market),
                (cfg.hedge.venue, &cfg.hedge.market),
            ] {
                let leg_key = (
                    venue.as_str().to_owned(),
                    market.trim().to_ascii_uppercase(),
                );
                ensure!(
                    seen_legs.insert(leg_key.clone()),
                    "overlapping venue/market leg {:?} across portfolio slots (position attribution requires disjoint legs)",
                    leg_key
                );
            }
            let audit = cfg
                .validate()
                .with_context(|| format!("validating portfolio slot {}", cfg.pair_id))?;
            out.push((cfg, audit));
        }
        if let Some(req) = &self.risk_cap_plan {
            let keys: Vec<crate::strategy::portfolio_risk_apply::RiskCapSlotMatchKey<'_>> = out
                .iter()
                .map(
                    |(cfg, _)| crate::strategy::portfolio_risk_apply::RiskCapSlotMatchKey {
                        exact_key: &cfg.pair_id,
                        base_source: &cfg.primary.market,
                        label: &cfg.pair_id,
                    },
                )
                .collect();
            let (_plan, matched) =
                crate::strategy::portfolio_risk_apply::resolve_risk_cap_allocations(
                    req, &keys, false,
                )?;
            for ((cfg, audit), caps_opt) in out.iter_mut().zip(matched) {
                if let Some(caps) = caps_opt {
                    cfg.max_notional_usd = cfg.max_notional_usd.min(caps.max_notional_usd);
                    cfg.max_total_notional_usd =
                        cfg.max_total_notional_usd.min(caps.max_notional_usd);
                    cfg.clip_usd = cfg.clip_usd.min(caps.clip_usd).min(cfg.max_notional_usd);
                    cfg.max_order_usd = cfg.max_order_usd.min(cfg.clip_usd);
                    *audit = cfg.validate().with_context(|| {
                        format!("re-validating risk-clamped slot {}", cfg.pair_id)
                    })?;
                }
            }
        }
        crate::strategy::pair_basis::OrderIdentityScope::portfolio(&self.portfolio_id)
            .check_slots(out.iter().map(|(cfg, _)| cfg))?;
        Ok(out)
    }
}

fn apply_leg_override(
    spec: &mut VenueMarketSpec,
    market: &str,
    venue: Option<VenueKind>,
    settlement_currency: &Option<String>,
    fees: (Option<f64>, Option<f64>),
    shm_exchange_id: Option<u8>,
    sizing: (Option<Decimal>, Option<Decimal>, Option<f64>),
) {
    spec.market = market.to_owned();
    if let Some(v) = venue
        && v != spec.venue
    {
        spec.venue = v;
        spec.shm_exchange_id = shm_exchange_id;
        spec.settlement_currency = settlement_currency.clone();
    } else {
        if let Some(ex_id) = shm_exchange_id {
            spec.shm_exchange_id = Some(ex_id);
        }
        if let Some(ccy) = settlement_currency {
            spec.settlement_currency = Some(ccy.clone());
        }
    }
    if let Some(v) = fees.0 {
        spec.taker_fee_bps = v;
    }
    if let Some(v) = fees.1 {
        spec.maker_fee_bps = v;
    }
    if let Some(v) = sizing.0 {
        spec.step_size = v;
    }
    if let Some(v) = sizing.1 {
        spec.min_order_size = v;
    }
    if let Some(v) = sizing.2 {
        spec.min_order_notional_usd = v;
    }
}

pub(super) fn shm_config(cfg: &PairBasisConfig) -> Option<crate::shm_book::ShmPairFeedConfig> {
    Some(crate::shm_book::ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: cfg.shm_bbo_path.clone()?,
        depth_shm_path: cfg.shm_depth_path.clone()?,
        symbol_id: cfg.primary.shm_symbol_id.or(cfg.hedge.shm_symbol_id)?,
        primary_exchange_id: cfg
            .primary
            .shm_exchange_id
            .unwrap_or_else(|| cfg.primary.venue.default_shm_exchange_id()),
        hedge_exchange_id: cfg
            .hedge
            .shm_exchange_id
            .unwrap_or_else(|| cfg.hedge.venue.default_shm_exchange_id()),
    })
}

#[cfg(test)]
#[path = "pair_basis_portfolio_config_tests.rs"]
mod tests;
