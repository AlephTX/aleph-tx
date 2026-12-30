//! Shared opt-in funding-carry-adjusted candidate scoring and pre-settlement adverse-funding
//! boundary guards for both live/shadow portfolio dispatch (`pair_basis_portfolio_ranking.rs`)
//! and dual-kernel `research-replay` (`EdgePerQuotaAllocator`).
//!
//! Zero network I/O, zero `.unwrap()`/`.expect()`, and 100% bit-identical to legacy ranking when
//! `FundingCarryRankingConfig::enabled` is `false` (default).

use crate::strategy::basis_core::{FundingClockSample, FundingSettlementConfig};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

fn default_one() -> f64 {
    1.0
}

fn default_imminent_settlement_horizon_ms() -> u64 {
    600_000
}

fn default_max_abs_carry_adjust_bps() -> f64 {
    25.0
}

/// Opt-in funding-carry ranking and pre-settlement adverse-funding demotion policy.
///
/// Defaults keep `enabled = false` so existing portfolios and replay manifests remain bit-identical.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FundingCarryRankingConfig {
    /// Enable carry-adjusted ranking (`net_edge_bp + carry_adj_bp`). Default `false`.
    pub enabled: bool,
    /// Expected holding horizon in hours used to value continuous funding carry (bps).
    /// When inside `imminent_settlement_horizon_ms` with `imminent_settlement_weight > 0`, one
    /// funding period is priced by the discrete upcoming settlement and only residual hold hours
    /// accrue continuous carry, avoiding double-counting.
    pub expected_hold_hours: f64,
    /// Weight in `[0.0, 2.0]` applied to continuous hold carry (default `1.0`).
    #[serde(default = "default_one")]
    pub carry_weight: f64,
    /// Imminent settlement lookahead window (`ms`, default `600_000` = 10 min).
    #[serde(default = "default_imminent_settlement_horizon_ms")]
    pub imminent_settlement_horizon_ms: u64,
    /// Weight in `[0.0, 2.0]` applied to discrete imminent settlement cashflow (default `1.0`).
    #[serde(default = "default_one")]
    pub imminent_settlement_weight: f64,
    /// Asymmetric multiplier in `[1.0, 5.0]` applied ONLY to negative (adverse) carry terms so
    /// imminent adverse funding prints penalize more sharply than positive carry boosts.
    #[serde(default = "default_one")]
    pub adverse_carry_penalty_multiplier: f64,
    /// Symmetric clamp on carry adjustment magnitude (`bps`, default `25.0`).
    #[serde(default = "default_max_abs_carry_adjust_bps")]
    pub max_abs_carry_adjust_bps: f64,
    /// Optional minimum carry-adjusted edge (`bps`) required for a candidate to remain actionable
    /// (live/shadow demotes below actionable peers; replay allocator excludes it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_carry_adjusted_edge_bps: Option<f64>,
}

impl Default for FundingCarryRankingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            expected_hold_hours: 0.0,
            carry_weight: default_one(),
            imminent_settlement_horizon_ms: default_imminent_settlement_horizon_ms(),
            imminent_settlement_weight: default_one(),
            adverse_carry_penalty_multiplier: default_one(),
            max_abs_carry_adjust_bps: default_max_abs_carry_adjust_bps(),
            min_carry_adjusted_edge_bps: None,
        }
    }
}

impl FundingCarryRankingConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.expected_hold_hours.is_finite()
                && self.expected_hold_hours >= 0.0
                && self.expected_hold_hours <= 168.0,
            "funding_carry_ranking.expected_hold_hours must be finite and in [0, 168]"
        );
        ensure!(
            self.carry_weight.is_finite() && (0.0..=2.0).contains(&self.carry_weight),
            "funding_carry_ranking.carry_weight must be finite and in [0, 2]"
        );
        ensure!(
            self.imminent_settlement_horizon_ms <= 86_400_000,
            "funding_carry_ranking.imminent_settlement_horizon_ms must be <= 86_400_000 ms"
        );
        ensure!(
            self.imminent_settlement_weight.is_finite()
                && (0.0..=2.0).contains(&self.imminent_settlement_weight),
            "funding_carry_ranking.imminent_settlement_weight must be finite and in [0, 2]"
        );
        ensure!(
            self.adverse_carry_penalty_multiplier.is_finite()
                && (1.0..=5.0).contains(&self.adverse_carry_penalty_multiplier),
            "funding_carry_ranking.adverse_carry_penalty_multiplier must be finite and in [1, 5]"
        );
        ensure!(
            self.max_abs_carry_adjust_bps.is_finite()
                && (0.0..=500.0).contains(&self.max_abs_carry_adjust_bps),
            "funding_carry_ranking.max_abs_carry_adjust_bps must be finite and in [0, 500]"
        );
        if let Some(min_bp) = self.min_carry_adjusted_edge_bps {
            ensure!(
                min_bp.is_finite(),
                "funding_carry_ranking.min_carry_adjusted_edge_bps must be finite"
            );
        }
        Ok(())
    }
}

/// Exact pre-settlement adverse-funding directional blackout check matching
/// [`crate::strategy::basis_core::BasisCoreEngine`].
#[must_use]
pub(crate) fn funding_direction_blackout_blocked(
    cfg: &FundingSettlementConfig,
    clock: Option<FundingClockSample>,
    now_ms: u64,
    dir_buy_primary: bool,
) -> bool {
    if !cfg.enabled {
        return false;
    }
    let Some(fc) = clock else {
        return false;
    };
    if !(fc.primary_funding_bps_per_period.is_finite()
        && fc.hedge_funding_bps_per_period.is_finite()
        && cfg.adverse_funding_block_bps.is_finite()
        && fc.next_settlement_ms >= now_ms
        && fc.next_settlement_ms - now_ms <= cfg.pre_settlement_blackout_ms)
    {
        return false;
    }
    let dir_carry = if dir_buy_primary {
        fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
    } else {
        fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
    };
    dir_carry < -cfg.adverse_funding_block_bps
}

fn infer_synchronous_period_hours(fc: FundingClockSample, fallback_periods_per_day: f64) -> f64 {
    let inferred = if let Some(p_day) = fc.primary_daily_carry_bps
        && p_day.is_finite()
        && fc.primary_funding_bps_per_period.is_finite()
        && fc.primary_funding_bps_per_period.abs() > 1e-9
    {
        Some((p_day / fc.primary_funding_bps_per_period).abs())
    } else if let Some(h_day) = fc.hedge_daily_carry_bps
        && h_day.is_finite()
        && fc.hedge_funding_bps_per_period.is_finite()
        && fc.hedge_funding_bps_per_period.abs() > 1e-9
    {
        Some((h_day / fc.hedge_funding_bps_per_period).abs())
    } else {
        None
    };
    let ppd = inferred
        .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 96.0)
        .unwrap_or_else(|| {
            if fallback_periods_per_day.is_finite() && fallback_periods_per_day > 0.0 {
                fallback_periods_per_day.clamp(1.0, 96.0)
            } else {
                24.0
            }
        });
    (24.0 / ppd).clamp(0.25, 24.0)
}

/// Compute signed funding-carry adjustment (bps) for a candidate entry direction without
/// double-counting imminent settlements against continuous expected hold carry.
///
/// Returns `0.0` when `cfg.enabled` is `false`, `clock` is `None`, or `clock.next_settlement_ms`
/// is non-zero and already expired (`< now_ms`).
#[must_use]
pub(crate) fn funding_carry_adjustment_bps(
    cfg: &FundingCarryRankingConfig,
    clock: Option<FundingClockSample>,
    now_ms: u64,
    dir_buy_primary: bool,
    fallback_periods_per_day: f64,
) -> f64 {
    if !cfg.enabled {
        return 0.0;
    }
    let Some(fc) = clock else {
        return 0.0;
    };
    // Reject expired funding clocks that already crossed a settlement boundary.
    if fc.next_settlement_ms > 0 && fc.next_settlement_ms < now_ms {
        return 0.0;
    }
    let settle_carry_bps = if fc.primary_funding_bps_per_period.is_finite()
        && fc.hedge_funding_bps_per_period.is_finite()
    {
        if dir_buy_primary {
            fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
        } else {
            fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
        }
    } else {
        0.0
    };
    let fb_ppd = if fallback_periods_per_day.is_finite() && fallback_periods_per_day > 0.0 {
        fallback_periods_per_day.clamp(1.0, 96.0)
    } else {
        24.0
    };
    let hourly_carry_bps = if let (Some(p_day), Some(h_day)) =
        (fc.primary_daily_carry_bps, fc.hedge_daily_carry_bps)
        && p_day.is_finite()
        && h_day.is_finite()
    {
        let net_day = if dir_buy_primary {
            h_day - p_day
        } else {
            p_day - h_day
        };
        net_day / 24.0
    } else if fc.carry_rates_synchronous {
        settle_carry_bps * (fb_ppd / 24.0)
    } else {
        0.0
    };

    let imminent_active = cfg.imminent_settlement_horizon_ms > 0
        && cfg.imminent_settlement_weight > 0.0
        && fc.next_settlement_ms >= now_ms
        && fc.next_settlement_ms - now_ms <= cfg.imminent_settlement_horizon_ms;

    let raw_carry = if imminent_active {
        let period_hours = if fc.carry_rates_synchronous {
            infer_synchronous_period_hours(fc, fb_ppd)
        } else {
            1.0
        };
        let residual_hours = (cfg.expected_hold_hours - period_hours).max(0.0);
        settle_carry_bps * cfg.imminent_settlement_weight
            + hourly_carry_bps * residual_hours * cfg.carry_weight
    } else {
        hourly_carry_bps * cfg.expected_hold_hours * cfg.carry_weight
    };
    if !raw_carry.is_finite() {
        return 0.0;
    }
    let mult = if raw_carry < 0.0 {
        cfg.adverse_carry_penalty_multiplier
    } else {
        1.0
    };
    let weighted = raw_carry * mult;
    if !weighted.is_finite() {
        return 0.0;
    }
    let max_abs = if cfg.max_abs_carry_adjust_bps.is_finite() {
        cfg.max_abs_carry_adjust_bps.max(0.0)
    } else {
        0.0
    };
    weighted.clamp(-max_abs, max_abs)
}

/// Apply [`FundingCarryRankingConfig`] to an executable `net_edge_bp` and return
/// `(carry_adjusted_edge_bp, passes_min_carry_floor)`.
#[must_use]
pub(crate) fn apply_funding_carry_to_edge(
    cfg: &FundingCarryRankingConfig,
    net_edge_bp: f64,
    clock: Option<FundingClockSample>,
    now_ms: u64,
    dir_buy_primary: bool,
    fallback_periods_per_day: f64,
) -> (f64, bool) {
    if !cfg.enabled {
        return (net_edge_bp, true);
    }
    let adj = funding_carry_adjustment_bps(
        cfg,
        clock,
        now_ms,
        dir_buy_primary,
        fallback_periods_per_day,
    );
    let score = net_edge_bp + adj;
    let ok = score.is_finite()
        && cfg
            .min_carry_adjusted_edge_bps
            .is_none_or(|min_bp| score >= min_bp);
    (score, ok)
}
