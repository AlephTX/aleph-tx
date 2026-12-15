//! Configuration types and disjoint-leg validation for [`super::PairPortfolioConfig`].

use crate::runtime::venue_port::{LegRole, PairCapabilityAudit, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::BasisToxicityGuardConfig;
use crate::strategy::pair_basis::PairBasisConfig;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Per-symbol override inside a [`PairPortfolioConfig`].
///
/// Supports both homogeneous portfolios (`base` venues inherited) and heterogeneous multi-venue
/// portfolios (e.g. `Arcus <-> TradeXYZ` alongside `TradeXYZ <-> Entropy` and `BULK <-> TradeXYZ`
/// inside ONE process sharing a single HL nonce pool, private WS, and shared venue caches).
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
    pub passive_exit_ioc_bypass_edge_bp: Option<f64>,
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
}

fn default_max_venue_margin_util() -> f64 {
    0.70
}

fn default_max_venue_leverage() -> f64 {
    1.5
}

/// Multi-symbol exchange-agnostic portfolio configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPortfolioConfig {
    pub portfolio_id: String,
    pub portfolio_max_notional_usd: f64,
    /// Block new entries on any slot when either leg's venue reports margin utilization at or above
    /// this fraction (`(equity - available) / equity`, default `0.70`). Exits remain exempt.
    #[serde(default = "default_max_venue_margin_util")]
    pub max_venue_margin_util: f64,
    /// Block new entries on any slot when either leg's venue open notional + `clip_usd` would exceed
    /// `venue_equity_usd * max_venue_leverage` (default `1.5`). Exits remain exempt.
    #[serde(default = "default_max_venue_leverage")]
    pub max_venue_leverage: f64,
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
            if let Some(v) = slot.passive_exit_ioc_bypass_edge_bp {
                cfg.passive_exit_ioc_bypass_edge_bp = Some(v);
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
            if let Some(v) = slot.clip_usd {
                cfg.clip_usd = v;
            }
            if let Some(v) = slot.max_notional_usd {
                cfg.max_notional_usd = v;
                cfg.max_total_notional_usd = cfg.max_total_notional_usd.max(v);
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
