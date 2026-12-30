//! Shared opt-in funding-carry-adjusted candidate scoring and pre-settlement adverse-funding
//! boundary guards for both live/shadow portfolio dispatch (`pair_basis_portfolio_ranking.rs`)
//! and dual-kernel `research-replay` (`EdgePerQuotaAllocator`).
//!
//! Zero network I/O, zero `.unwrap()`/`.expect()`, and 100% bit-identical to legacy ranking when
//! `FundingCarryRankingConfig::enabled` is `false` (default).

use crate::strategy::basis_core::FundingClockSample;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_imminent_exit_horizon_ms() -> u64 {
    300_000
}

fn default_imminent_exit_min_adverse_bps() -> f64 {
    5.0
}

fn default_imminent_exit_min_net_savings_bps() -> f64 {
    1.0
}

fn default_imminent_exit_edge_floor_bps() -> f64 {
    -15.0
}

/// Opt-in imminent-settlement open-position adverse-funding proactive unwind policy.
///
/// Defaults keep `enabled = false` so existing live, shadow, and replay runs remain bit-identical.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImminentFundingExitConfig {
    /// Enable proactive unwind ahead of an imminent discrete adverse funding print. Default `false`.
    pub enabled: bool,
    /// Lookahead window prior to `next_settlement_ms` inside which an imminent adverse funding
    /// outflow lowers the open position's exit hurdle (`ms`, default `300_000` = 5 min).
    #[serde(default = "default_imminent_exit_horizon_ms")]
    pub horizon_ms: u64,
    /// Minimum discrete imminent adverse funding outflow (`bps`, default `5.0`, must be `> 0`
    /// when enabled) required to activate the proactive exit override for the open `pos_sign`.
    #[serde(default = "default_imminent_exit_min_adverse_bps")]
    pub min_adverse_funding_bps: f64,
    /// Minimum expected net basis savings (`bps >= 0`, default `1.0`) required relative to
    /// `eff_band_exit_bp - adverse_bps` so we only cross early when dodging the settlement print
    /// beats holding through it by at least this margin.
    #[serde(default = "default_imminent_exit_min_net_savings_bps")]
    pub min_net_savings_bps: f64,
    /// Hard minimum executable close edge (`bps`, default `-15.0`) below which the proactive
    /// exit will NOT cross (protects against thin/blown-out books worse than the funding print).
    #[serde(default = "default_imminent_exit_edge_floor_bps")]
    pub exit_edge_floor_bps: f64,
    /// When `true` (default), bypass passive Post-Only Leg-1 exit resting while an imminent
    /// adverse funding print is active so the unwind executes immediately via IOC before
    /// `next_settlement_ms` while preserving `ExitGuard` L2 floor & FX trust revalidation.
    #[serde(default = "default_true")]
    pub force_ioc: bool,
}

impl Default for ImminentFundingExitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            horizon_ms: default_imminent_exit_horizon_ms(),
            min_adverse_funding_bps: default_imminent_exit_min_adverse_bps(),
            min_net_savings_bps: default_imminent_exit_min_net_savings_bps(),
            exit_edge_floor_bps: default_imminent_exit_edge_floor_bps(),
            force_ioc: default_true(),
        }
    }
}

impl ImminentFundingExitConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.horizon_ms <= 86_400_000,
            "funding_settlement.imminent_exit.horizon_ms must be <= 86_400_000 ms"
        );
        ensure!(
            self.min_adverse_funding_bps.is_finite()
                && (0.0..=500.0).contains(&self.min_adverse_funding_bps),
            "funding_settlement.imminent_exit.min_adverse_funding_bps must be finite and in [0, 500]"
        );
        ensure!(
            self.min_net_savings_bps.is_finite()
                && (0.0..=500.0).contains(&self.min_net_savings_bps),
            "funding_settlement.imminent_exit.min_net_savings_bps must be finite and in [0, 500]"
        );
        ensure!(
            self.exit_edge_floor_bps.is_finite()
                && (-500.0..=500.0).contains(&self.exit_edge_floor_bps),
            "funding_settlement.imminent_exit.exit_edge_floor_bps must be finite and in [-500, 500]"
        );
        if self.enabled {
            ensure!(
                self.horizon_ms > 0,
                "funding_settlement.imminent_exit.horizon_ms must be > 0 when enabled"
            );
            ensure!(
                self.min_adverse_funding_bps > 0.0,
                "funding_settlement.imminent_exit.min_adverse_funding_bps must be > 0 when enabled"
            );
        }
        Ok(())
    }
}

/// Funding settlement blackout, exit-threshold adjustment, and opt-in imminent-settlement
/// adverse-funding proactive exit config. Default `enabled = false`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FundingSettlementConfig {
    pub enabled: bool,
    /// Block adverse-carry entries inside this window prior to next settlement (`ms`).
    pub pre_settlement_blackout_ms: u64,
    /// Adverse net carry magnitude (`bps`) that triggers the pre-settlement entry block (`>= 0`).
    pub adverse_funding_block_bps: f64,
    /// Weight applied to net funding carry (`hedge - primary` for +1 pair) when shifting `exit_bp`.
    pub funding_exit_weight: f64,
    /// Symmetric clamp on funding-induced `exit_bp` adjustment (`bps >= 0`).
    pub max_exit_bp_adjust: f64,
    /// Opt-in imminent-settlement proactive adverse-funding unwind guard for open positions.
    #[serde(default, skip_serializing_if = "ImminentFundingExitConfig::is_default")]
    pub imminent_exit: ImminentFundingExitConfig,
}

impl Default for FundingSettlementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pre_settlement_blackout_ms: 120_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 0.5,
            max_exit_bp_adjust: 5.0,
            imminent_exit: ImminentFundingExitConfig::default(),
        }
    }
}

impl FundingSettlementConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.adverse_funding_block_bps.is_finite() && self.adverse_funding_block_bps >= 0.0,
            "funding_settlement.adverse_funding_block_bps must be finite and >= 0"
        );
        ensure!(
            self.funding_exit_weight.is_finite() && self.funding_exit_weight >= 0.0,
            "funding_settlement.funding_exit_weight must be finite and >= 0"
        );
        ensure!(
            self.max_exit_bp_adjust.is_finite() && self.max_exit_bp_adjust >= 0.0,
            "funding_settlement.max_exit_bp_adjust must be finite and >= 0"
        );
        self.imminent_exit.validate()?;
        ensure!(
            !self.imminent_exit.enabled || self.enabled,
            "funding_settlement.imminent_exit.enabled requires funding_settlement.enabled = true"
        );
        Ok(())
    }
}

/// Evaluation result of [`evaluate_imminent_adverse_funding_exit`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ImminentFundingExitEval {
    /// Effective voluntary exit hurdle (`bps`), lowered to `base_eff_exit_bp.min(target_bp)`
    /// whenever imminent adverse funding applies.
    pub(crate) eff_exit_bp: f64,
    /// Imminent proactive exit hurdle `Some(target_bp)` when inside `horizon_ms` with
    /// `adverse_bps >= min_adverse_funding_bps`, where
    /// `target_bp = (eff_band_exit_bp - adverse_bps + min_net_savings_bps).max(exit_edge_floor_bps)`.
    /// `None` when disabled, outside horizon, expired, non-finite, or below `min_adverse_funding_bps`.
    pub(crate) imminent_target_bp: Option<f64>,
}

/// Evaluate the opt-in imminent-settlement adverse-funding proactive exit floor for an open
/// paired position (`pos_sign`: `+1` = Long Primary / Short Hedge, `-1` = Short Primary / Long Hedge).
///
/// Uses the discrete settling-leg cashflows populated on [`FundingClockSample`] (both live
/// `join_leg_funding_samples` and replay `build_funding_clock_sample` zero non-settling counter-legs
/// on staggered `:00` vs `:30` clocks), never lowers below `exit_edge_floor_bps`, never tightens
/// above `base_eff_exit_bp`, and fails closed (returning `base_eff_exit_bp` and
/// `imminent_target_bp = None`) on disabled, missing, expired (`next_settlement_ms < now_ms`), or
/// non-finite samples.
#[must_use]
pub(crate) fn evaluate_imminent_adverse_funding_exit(
    cfg: &FundingSettlementConfig,
    clock: Option<FundingClockSample>,
    now_ms: u64,
    pos_sign: i8,
    eff_band_exit_bp: f64,
    base_eff_exit_bp: f64,
) -> ImminentFundingExitEval {
    let fallback = ImminentFundingExitEval {
        eff_exit_bp: base_eff_exit_bp,
        imminent_target_bp: None,
    };
    if !cfg.enabled || !cfg.imminent_exit.enabled || pos_sign == 0 {
        return fallback;
    }
    let Some(fc) = clock else {
        return fallback;
    };
    let im = cfg.imminent_exit;
    if im.horizon_ms == 0
        || fc.next_settlement_ms == 0
        || fc.next_settlement_ms < now_ms
        || fc.next_settlement_ms - now_ms > im.horizon_ms
        || !fc.primary_funding_bps_per_period.is_finite()
        || !fc.hedge_funding_bps_per_period.is_finite()
        || !eff_band_exit_bp.is_finite()
        || !base_eff_exit_bp.is_finite()
        || !im.min_adverse_funding_bps.is_finite()
        || !im.min_net_savings_bps.is_finite()
        || !im.exit_edge_floor_bps.is_finite()
    {
        return fallback;
    }
    let long_cashflow_bps = fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period;
    let pos_cashflow_bps = if pos_sign > 0 {
        long_cashflow_bps
    } else {
        -long_cashflow_bps
    };
    let adverse_bps = -pos_cashflow_bps;
    if !adverse_bps.is_finite() || adverse_bps < im.min_adverse_funding_bps {
        return fallback;
    }
    let target_bp =
        (eff_band_exit_bp - adverse_bps + im.min_net_savings_bps).max(im.exit_edge_floor_bps);
    if !target_bp.is_finite() {
        return fallback;
    }
    ImminentFundingExitEval {
        eff_exit_bp: base_eff_exit_bp.min(target_bp),
        imminent_target_bp: Some(target_bp),
    }
}

/// Shared preemption check for resting passive Post-Only Leg-1 exits across live/shadow
/// (`PairBasisCoordinator` blocking & non-blocking) and same-kernel replay (`SameKernelSession`).
///
/// Returns `true` iff `imminent_exit` (`enabled && force_ioc`) produces `imminent_target_bp = Some(t)`
/// for `pos_sign` at `now_ms`, AND the current FX-scaled `(primary, hedge)` books clear `t` at both
/// L1 touch and L2 crossing VWAP across `qty` (matching `BasisCoreEngine`'s exact `[P1-2]`
/// qualification predicate so preemption never triggers a passive cancel-resubmit churn loop when
/// `base_eff_exit_bp <= close_edge < target_bp`). When fresh books are unavailable synchronously on
/// a REST-only port (`books == None`), preempts only when `target_bp <= base_eff_exit_bp`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn should_preempt_resting_passive_exit_for_imminent_funding(
    cfg: &FundingSettlementConfig,
    clock: Option<FundingClockSample>,
    now_ms: u64,
    pos_sign: i8,
    eff_band_exit_bp: f64,
    slippage_bps: f64,
    qty: rust_decimal::Decimal,
    books: Option<(
        &crate::strategy::basis_core::NormalizedLegBook,
        &crate::strategy::basis_core::NormalizedLegBook,
        rust_decimal::Decimal,
    )>,
) -> bool {
    use crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps;
    use rust_decimal::Decimal;
    use rust_decimal::prelude::ToPrimitive;

    if !cfg.enabled || !cfg.imminent_exit.enabled || !cfg.imminent_exit.force_ioc || pos_sign == 0 {
        return false;
    }
    let funding_exit_adj_bp =
        crate::strategy::pair_basis::market_meta::funding_exit_adjustment_bps(cfg, clock, pos_sign);
    let base_eff_exit_bp = eff_band_exit_bp + funding_exit_adj_bp;
    let Some(target_bp) = evaluate_imminent_adverse_funding_exit(
        cfg,
        clock,
        now_ms,
        pos_sign,
        eff_band_exit_bp,
        base_eff_exit_bp,
    )
    .imminent_target_bp
    else {
        return false;
    };
    let Some((raw_p, h_book, p_scale)) = books else {
        return target_bp <= base_eff_exit_bp;
    };
    if qty <= Decimal::ZERO || p_scale <= Decimal::ZERO || !slippage_bps.is_finite() {
        return false;
    }
    let scaled_owned;
    let eval_p = if p_scale == Decimal::ONE {
        raw_p
    } else {
        let Ok(scaled) = crate::strategy::pair_basis::scale_book_prices(raw_p, p_scale) else {
            return false;
        };
        scaled_owned = scaled;
        &scaled_owned
    };
    let (Some(pb), Some(pa), Some(hb), Some(ha)) = (
        eval_p.bid_px.to_f64(),
        eval_p.ask_px.to_f64(),
        h_book.bid_px.to_f64(),
        h_book.ask_px.to_f64(),
    ) else {
        return false;
    };
    if !(pb.is_finite()
        && pa.is_finite()
        && hb.is_finite()
        && ha.is_finite()
        && pb > 0.0
        && pa > pb
        && hb > 0.0
        && ha > hb)
    {
        return false;
    }
    let dir_primary_buy = pos_sign < 0;
    let close_edge_bp = if dir_primary_buy {
        (hb / pa - 1.0) * 1e4
    } else {
        (pb / ha - 1.0) * 1e4
    };
    if !close_edge_bp.is_finite() || close_edge_bp < target_bp {
        return false;
    }
    let Ok(p_lim) =
        crate::strategy::pair_basis::protective_unwind_price(eval_p, dir_primary_buy, slippage_bps)
    else {
        return false;
    };
    let Ok(h_lim) = crate::strategy::pair_basis::protective_unwind_price(
        h_book,
        !dir_primary_buy,
        slippage_bps,
    ) else {
        return false;
    };
    pair_crossing_vwap_edge_bps(eval_p, h_book, dir_primary_buy, p_lim, h_lim, qty)
        .is_some_and(|vwap_bp| vwap_bp >= target_bp)
}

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

/// Exact pre-settlement adverse-funding directional blackout check shared across
/// [`crate::strategy::basis_core::BasisCoreEngine`], live/shadow pre-dispatch revalidation,
/// live/shadow portfolio ranking, and dual-kernel `research-replay` sibling scoring.
///
/// When `cfg.imminent_exit.enabled` is `true`, also blocks opening/adding in any direction that
/// would immediately qualify for imminent adverse-funding exit inside `imminent_exit.horizon_ms`,
/// preventing open -> imminent-exit -> re-open taker churn loops.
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
        && fc.next_settlement_ms > 0
        && fc.next_settlement_ms >= now_ms)
    {
        return false;
    }
    let time_to_settle_ms = fc.next_settlement_ms - now_ms;
    let dir_carry = if dir_buy_primary {
        fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
    } else {
        fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
    };
    let blackout_hit = time_to_settle_ms <= cfg.pre_settlement_blackout_ms
        && dir_carry < -cfg.adverse_funding_block_bps;
    let im = cfg.imminent_exit;
    let imminent_churn_guard = im.enabled
        && im.horizon_ms > 0
        && time_to_settle_ms <= im.horizon_ms
        && im.min_adverse_funding_bps.is_finite()
        && -dir_carry >= im.min_adverse_funding_bps;
    blackout_hit || imminent_churn_guard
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

#[cfg(test)]
#[path = "basis_imminent_funding_exit_tests.rs"]
mod imminent_funding_exit_tests;

#[cfg(test)]
#[path = "basis_imminent_funding_exit_r2_tests.rs"]
mod imminent_funding_exit_r2_tests;
