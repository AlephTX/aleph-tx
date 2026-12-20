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
mod tests {
    use super::*;

    fn sample_portfolio_toml(extra_arcus: &str, extra_bulk: &str) -> String {
        format!(
            r#"
portfolio_id = "mixed_passive_override_test"
portfolio_max_notional_usd = 100.0

[base]
pair_id = "base"
entry_bp = 8.0
exit_bp = 2.0
max_entry_bp = 80.0
persist_ms = 250
clip_usd = 20.0
max_notional_usd = 40.0
max_order_usd = 50.0
max_total_notional_usd = 100.0
max_hold_ms = 43200000
max_book_age_ms = 5000
max_venue_clock_skew_ms = 5000
slippage_bps = 8.0
orphan_unwind_slippage_bps = 25.0
daily_loss_limit_pct = 0.05
passive_exit_wait_ms = 3500
passive_exit_improve_inside_spread = true
passive_exit_cancel_edge_floor_bps = 1.5
passive_exit_ioc_bypass_edge_bp = 2.0

[base.primary]
venue = "trade_xyz"
market = "xyz:NVDA"
taker_fee_bps = 0.9
maker_fee_bps = 0.3

[base.hedge]
venue = "entropy"
market = "io:NVDA"
taker_fee_bps = 0.9
maker_fee_bps = 0.3

[[pairs]]
pair_id = "xyz_io_nvda"
primary_market = "xyz:NVDA"
hedge_market = "io:NVDA"

[[pairs]]
pair_id = "arcus_xyz_rklb"
primary_venue = "arcus"
primary_market = "RKLB-USD"
primary_settlement_currency = "USDG"
primary_taker_fee_bps = 2.25
hedge_venue = "trade_xyz"
hedge_market = "xyz:RKLB"
hedge_settlement_currency = "USDC"
hedge_taker_fee_bps = 0.9
{extra_arcus}

[[pairs]]
pair_id = "bulk_hl_btc"
primary_venue = "bulk"
primary_market = "BTC-USD"
primary_taker_fee_bps = 0.0
hedge_venue = "hyperliquid"
hedge_market = "BTC"
hedge_taker_fee_bps = 3.5
first_leg_override = "primary"
{extra_bulk}
"#
        )
    }

    #[test]
    fn per_slot_passive_exit_overrides_isolate_arcus_and_unblock_bulk_slots() {
        let toml_str = sample_portfolio_toml(
            "passive_exit_wait_ms = 0\npassive_exit_improve_inside_spread = false\npassive_exit_cancel_edge_floor_bps = 3.25",
            "passive_exit_wait_ms = 0",
        );
        let cfg: PairPortfolioConfig = toml::from_str(&toml_str).unwrap();
        let expanded = cfg.expand_and_validate().unwrap();
        assert_eq!(expanded.len(), 3);

        // Slot 0 (TradeXYZ <-> Entropy) inherits [base] passive exit settings untouched.
        assert_eq!(expanded[0].0.passive_exit_wait_ms, 3_500);
        assert!(expanded[0].0.passive_exit_improve_inside_spread);
        assert!((expanded[0].0.passive_exit_cancel_edge_floor_bps - 1.5).abs() < 1e-12);

        // Slot 1 (Arcus <-> TradeXYZ) overrides passive_exit_wait_ms=0 + improve/floor cleanly.
        assert_eq!(expanded[1].0.passive_exit_wait_ms, 0);
        assert!(!expanded[1].0.passive_exit_improve_inside_spread);
        assert!((expanded[1].0.passive_exit_cancel_edge_floor_bps - 3.25).abs() < 1e-12);

        // Slot 2 (BULK first-leg) succeeds when slot overrides passive_exit_wait_ms=0.
        assert_eq!(expanded[2].0.passive_exit_wait_ms, 0);

        // Omitting passive_exit_wait_ms=0 on a BULK first-leg slot still fails closed.
        let bad_bulk: PairPortfolioConfig = toml::from_str(&sample_portfolio_toml("", "")).unwrap();
        let err = format!("{:#}", bad_bulk.expand_and_validate().unwrap_err());
        assert!(
            err.contains("bulk_hl_btc") && err.contains("BULK"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn existing_example_multivenue_portfolio_toml_inherits_base_passive_exit_unchanged() {
        let cfg: PairPortfolioConfig = toml::from_str(include_str!(
            "../../config.pair_basis.multivenue_portfolio.example.toml"
        ))
        .unwrap();
        let expanded = cfg.expand_and_validate().unwrap();
        assert!(!expanded.is_empty());
        assert!(expanded.iter().all(|(c, _)| {
            c.passive_exit_wait_ms == cfg.base.passive_exit_wait_ms
                && c.passive_exit_improve_inside_spread
                    == cfg.base.passive_exit_improve_inside_spread
                && c.passive_exit_disable_during_us_rth
                    == cfg.base.passive_exit_disable_during_us_rth
                && (c.passive_exit_cancel_edge_floor_bps
                    - cfg.base.passive_exit_cancel_edge_floor_bps)
                    .abs()
                    < 1e-12
        }));
    }

    #[test]
    fn per_slot_passive_exit_disable_during_us_rth_inherits_and_overrides() {
        let toml_str = sample_portfolio_toml(
            "passive_exit_disable_during_us_rth = true",
            "passive_exit_wait_ms = 0",
        );
        let mut cfg: PairPortfolioConfig = toml::from_str(&toml_str).unwrap();
        let expanded = cfg.expand_and_validate().unwrap();
        assert!(!expanded[0].0.passive_exit_disable_during_us_rth);
        assert!(expanded[1].0.passive_exit_disable_during_us_rth);
        assert!(!expanded[2].0.passive_exit_disable_during_us_rth);

        // When [base] disables US RTH passive exits, slots inherit `true` unless explicitly `false`.
        cfg.base.passive_exit_disable_during_us_rth = true;
        cfg.pairs[0].passive_exit_disable_during_us_rth = Some(false);
        cfg.pairs[1].passive_exit_disable_during_us_rth = None;
        let expanded2 = cfg.expand_and_validate().unwrap();
        assert!(!expanded2[0].0.passive_exit_disable_during_us_rth);
        assert!(expanded2[1].0.passive_exit_disable_during_us_rth);
        assert!(expanded2[2].0.passive_exit_disable_during_us_rth);
    }

    #[test]
    fn per_slot_passive_exit_overrides_enforce_validation_bounds() {
        for (override_toml, expected_substr) in [
            ("passive_exit_wait_ms = 60001", "passive_exit_wait_ms"),
            (
                "passive_exit_cancel_edge_floor_bps = -0.1",
                "passive_exit_cancel_edge_floor_bps",
            ),
            (
                "passive_exit_cancel_edge_floor_bps = 50.1",
                "passive_exit_cancel_edge_floor_bps",
            ),
        ] {
            let toml_str = sample_portfolio_toml(override_toml, "passive_exit_wait_ms = 0");
            let cfg: PairPortfolioConfig = toml::from_str(&toml_str).unwrap();
            let err = format!("{:#}", cfg.expand_and_validate().unwrap_err());
            assert!(
                err.contains(expected_substr),
                "override `{override_toml}` expected `{expected_substr}`, got `{err}`"
            );
        }

        // NaN floor via Rust struct construction also fails closed.
        let mut nan_cfg: PairPortfolioConfig = toml::from_str(&sample_portfolio_toml(
            "passive_exit_wait_ms = 0",
            "passive_exit_wait_ms = 0",
        ))
        .unwrap();
        nan_cfg.pairs[1].passive_exit_cancel_edge_floor_bps = Some(f64::NAN);
        let err = format!("{:#}", nan_cfg.expand_and_validate().unwrap_err());
        assert!(err.contains("passive_exit_cancel_edge_floor_bps"), "{err}");
    }
}
