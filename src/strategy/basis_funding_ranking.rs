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

/// Opt-in funding-carry ranking and pre-settlement adverse-funding entry guard policy.
///
/// Defaults keep `enabled = false` so existing portfolios and replay manifests remain bit-identical.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FundingCarryRankingConfig {
    /// Enable carry-adjusted ranking (`net_edge_bp + carry_adj_bp`). Default `false`.
    pub enabled: bool,
    /// Expected holding horizon in hours used to value continuous funding carry (bps).
    /// Decomposed independently per leg: when a leg settles inside `imminent_settlement_horizon_ms`
    /// with `imminent_settlement_weight > 0`, that leg's own inferred cadence period is priced by
    /// its discrete upcoming settlement and only its residual hold hours accrue continuous carry,
    /// while a non-settling counter-leg still accrues its full `expected_hold_hours` carry.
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
    /// Optional minimum carry-adjusted edge (`bps`) enforced uniformly across live, shadow, and
    /// dual-kernel `research-replay` (entries below this floor are demoted in ranking AND hard-blocked
    /// in live/shadow `entry_gate` / pre-dispatch guard and replay `evaluate_portfolio_entry_gate`).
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

#[allow(clippy::too_many_arguments)]
fn leg_carry_contribution_bps(
    cfg: &FundingCarryRankingConfig,
    settle_bps: f64,
    daily_opt: Option<f64>,
    synchronous: bool,
    imminent_active: bool,
    fb_ppd: f64,
    leg_sign: f64,
) -> f64 {
    let valid_day = daily_opt.filter(|d| d.is_finite());
    let valid_settle = if settle_bps.is_finite() {
        settle_bps
    } else {
        0.0
    };
    let leg_hourly_bps = if let Some(day) = valid_day {
        day / 24.0
    } else if synchronous {
        valid_settle * (fb_ppd / 24.0)
    } else {
        0.0
    };
    let raw_leg = if imminent_active && valid_settle.abs() > 1e-12 {
        let covered_hours = if let Some(day) = valid_day
            && day.abs() > 1e-12
        {
            (24.0 * (valid_settle / day).abs()).clamp(0.25, 24.0)
        } else {
            (24.0 / fb_ppd).clamp(0.25, 24.0)
        };
        let residual_hours = (cfg.expected_hold_hours - covered_hours).max(0.0);
        valid_settle * cfg.imminent_settlement_weight
            + leg_hourly_bps * residual_hours * cfg.carry_weight
    } else {
        leg_hourly_bps * cfg.expected_hold_hours * cfg.carry_weight
    };
    let out = leg_sign * raw_leg;
    if out.is_finite() { out } else { 0.0 }
}

/// Compute signed funding-carry adjustment (bps) for a candidate entry direction via independent
/// per-leg decomposition so staggered settlements (`:00` vs `:30`) never erase counter-leg carry
/// and heterogeneous `8h vs 1h` schedules produce identical live & replay carry scores (`P1-3`).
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
    let fb_ppd = if fallback_periods_per_day.is_finite() && fallback_periods_per_day > 0.0 {
        fallback_periods_per_day.clamp(1.0, 96.0)
    } else {
        24.0
    };
    let imminent_active = cfg.imminent_settlement_horizon_ms > 0
        && cfg.imminent_settlement_weight > 0.0
        && fc.next_settlement_ms >= now_ms
        && fc.next_settlement_ms - now_ms <= cfg.imminent_settlement_horizon_ms;

    // Long Primary pays positive primary funding (-1.0) and receives positive hedge funding (+1.0).
    let primary_sign = if dir_buy_primary { -1.0 } else { 1.0 };
    let hedge_sign = -primary_sign;
    let raw_carry = leg_carry_contribution_bps(
        cfg,
        fc.primary_funding_bps_per_period,
        fc.primary_daily_carry_bps,
        fc.carry_rates_synchronous,
        imminent_active,
        fb_ppd,
        primary_sign,
    ) + leg_carry_contribution_bps(
        cfg,
        fc.hedge_funding_bps_per_period,
        fc.hedge_daily_carry_bps,
        fc.carry_rates_synchronous,
        imminent_active,
        fb_ppd,
        hedge_sign,
    );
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
