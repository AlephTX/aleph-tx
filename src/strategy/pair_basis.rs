//! 100% exchange-agnostic cross-venue basis coordinator wrapping [`BasisCoreEngine`].
//!
//! Operates solely over [`VenuePort`] (`Primary` / `Hedge`) with zero exchange-specific
//! imports. Supports any venue pair (`Arcus <-> TradeXYZ`, `TradeXYZ <-> Entropy`,
//! `BULK <-> Hyperliquid`, `BULK <-> TradeXYZ`, `Arcus <-> Hyperliquid`, `TradeXYZ <-> Lighter`,
//! etc.) with dynamic cross-stablecoin FX/depeg gating, journal-before-wire ordering,
//! bounded reduce-only orphan unwinds, and strict fail-closed shutdown verification.

#[path = "pair_basis_exec.rs"]
mod exec;

#[cfg(test)]
#[path = "pair_basis_tests.rs"]
mod tests;

use crate::runtime::venue_port::{
    LegRole, PairCapabilityAudit, VenueMarketSpec, audit_pair_capabilities, pair_leg_constraints,
};
use crate::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, FundingSettlementConfig, LatencyBudgetConfig,
    ResidualRecoveryPolicy,
};
use crate::strategy::tail_risk::AdlDeltaBreakerConfig;
use crate::venues::MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub use exec::PairBasisCoordinator;

/// Live cross-stablecoin FX observation used ONLY when primary and hedge settle in different assets.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FxQuote {
    pub primary_usd: f64,
    pub hedge_usd: f64,
    pub observed_at_ms: u64,
}

impl FxQuote {
    pub fn ratio_primary_to_hedge(&self) -> Option<f64> {
        if self.primary_usd.is_finite()
            && self.hedge_usd.is_finite()
            && self.primary_usd > 0.0
            && self.hedge_usd > 0.0
        {
            Some(self.primary_usd / self.hedge_usd)
        } else {
            None
        }
    }

    pub fn max_depeg_bps(&self) -> f64 {
        let p = (self.primary_usd - 1.0).abs() * 10_000.0;
        let h = (self.hedge_usd - 1.0).abs() * 10_000.0;
        if p.is_finite() && h.is_finite() {
            p.max(h)
        } else {
            f64::INFINITY
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_persist_ms() -> u64 {
    250
}

fn default_max_hold_ms() -> u64 {
    28_800_000
}

fn default_max_book_age_ms() -> u64 {
    5_000
}

fn default_max_clock_skew_ms() -> u64 {
    5_000
}

fn default_slippage_bps() -> f64 {
    8.0
}

fn default_orphan_unwind_slippage_bps() -> f64 {
    25.0
}

fn default_daily_loss_limit_pct() -> f64 {
    0.05
}

fn default_cross_stablecoin_max_depeg_bps() -> f64 {
    MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS
}

fn default_cross_stablecoin_max_fx_age_ms() -> u64 {
    60_000
}

/// Pure venue-agnostic TOML/JSON configuration for any two-venue basis pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairBasisConfig {
    pub pair_id: String,
    pub primary: VenueMarketSpec,
    pub hedge: VenueMarketSpec,
    pub entry_bp: f64,
    pub exit_bp: f64,
    pub max_entry_bp: f64,
    #[serde(default = "default_persist_ms")]
    pub persist_ms: u64,
    #[serde(default = "default_true")]
    pub post_trade_refresh_lock: bool,
    pub clip_usd: f64,
    pub max_notional_usd: f64,
    pub max_order_usd: f64,
    pub max_total_notional_usd: f64,
    #[serde(default = "default_max_hold_ms")]
    pub max_hold_ms: u64,
    #[serde(default = "default_max_book_age_ms")]
    pub max_book_age_ms: u64,
    #[serde(default = "default_max_clock_skew_ms")]
    pub max_venue_clock_skew_ms: u64,
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
    #[serde(default = "default_orphan_unwind_slippage_bps")]
    pub orphan_unwind_slippage_bps: f64,
    #[serde(default = "default_daily_loss_limit_pct")]
    pub daily_loss_limit_pct: f64,
    #[serde(default)]
    pub first_leg_override: Option<LegRole>,
    #[serde(default = "default_true")]
    pub dual_taker_required: bool,
    #[serde(default = "default_cross_stablecoin_max_depeg_bps")]
    pub cross_stablecoin_max_depeg_bps: f64,
    #[serde(default = "default_cross_stablecoin_max_fx_age_ms")]
    pub cross_stablecoin_max_fx_age_ms: u64,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub shm_bbo_path: Option<String>,
    #[serde(default)]
    pub shm_depth_path: Option<String>,
}

impl PairBasisConfig {
    pub fn to_basis_core_config(&self) -> BasisCoreConfig {
        BasisCoreConfig {
            primary_venue_id: self.primary.venue.as_str().to_owned(),
            hedge_venue_id: self.hedge.venue.as_str().to_owned(),
            entry_bp: self.entry_bp,
            exit_bp: self.exit_bp,
            max_entry_bp: self.max_entry_bp,
            persist_ms: self.persist_ms,
            post_trade_refresh_lock: self.post_trade_refresh_lock,
            clip_usd: self.clip_usd,
            max_notional_usd: self.max_notional_usd,
            max_order_usd: self.max_order_usd,
            max_total_notional_usd: self.max_total_notional_usd,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: self.max_hold_ms,
            max_primary_book_age_ms: self.max_book_age_ms,
            max_hedge_book_age_ms: self.max_book_age_ms,
            max_venue_clock_skew_ms: self.max_venue_clock_skew_ms,
            slippage_bps: self.slippage_bps,
            max_oracle_divergence_bps: 100.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
            multi_oracle: None,
            latency_budget: LatencyBudgetConfig::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: self.primary.taker_fee_bps,
            primary_exit_fee_bps: self.primary.taker_fee_bps,
            hedge_entry_fee_bps: self.hedge.taker_fee_bps,
            hedge_exit_fee_bps: self.hedge.taker_fee_bps,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        }
    }

    pub fn to_leg_constraints(&self) -> Result<BasisLegConstraints> {
        pair_leg_constraints(&self.primary, &self.hedge)
    }

    pub fn validate(&self) -> Result<PairCapabilityAudit> {
        ensure!(!self.pair_id.trim().is_empty(), "pair_id must not be empty");
        let audit = audit_pair_capabilities(&self.primary, &self.hedge, self.dual_taker_required)?;
        self.to_basis_core_config().validate()?;
        self.to_leg_constraints()?;
        ensure!(
            self.orphan_unwind_slippage_bps.is_finite()
                && self.orphan_unwind_slippage_bps >= self.slippage_bps
                && self.orphan_unwind_slippage_bps <= 200.0,
            "orphan_unwind_slippage_bps must be in [slippage_bps, 200]"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be in (0, 1)"
        );
        ensure!(
            self.cross_stablecoin_max_depeg_bps.is_finite()
                && self.cross_stablecoin_max_depeg_bps > 0.0
                && self.cross_stablecoin_max_depeg_bps
                    <= MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS,
            "cross_stablecoin_max_depeg_bps must be in (0, {MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS}]"
        );
        Ok(audit)
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct PairBasisMetrics {
    pub ticks: u64,
    pub book_errors: u64,
    pub fx_blocks: u64,
    pub signals_enter: u64,
    pub signals_exit: u64,
    pub executed_entries: u64,
    pub executed_exits: u64,
    pub orphan_unwinds: u64,
    pub uncertain_halts: u64,
    pub best_long_primary_edge_bp: f64,
    pub best_short_primary_edge_bp: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PairStepOutcome {
    Hold {
        reason: String,
    },
    ShadowSignal {
        action_kind: &'static str,
        raw_edge_bp: Option<f64>,
        req_edge_bp: Option<f64>,
        qty: Option<Decimal>,
    },
    PairedExecuted {
        kind: &'static str,
        first_leg: LegRole,
        first_filled: Decimal,
        second_filled: Decimal,
        orphan_unwound: Decimal,
        residual: Decimal,
    },
    SingleLegReduced {
        leg: LegRole,
        filled: Decimal,
    },
    HaltedUncertain {
        client_order_id: String,
        leg: LegRole,
        reason: String,
    },
    HaltedRisk {
        reason: String,
    },
}
