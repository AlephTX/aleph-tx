//! 100% exchange-agnostic cross-venue basis coordinator wrapping [`BasisCoreEngine`].
//!
//! Operates solely over [`VenuePort`] (`Primary` / `Hedge`) with zero exchange-specific
//! imports. Supports any venue pair (`Arcus <-> TradeXYZ`, `TradeXYZ <-> Entropy`,
//! `BULK <-> Hyperliquid`, `BULK <-> TradeXYZ`, `Arcus <-> Hyperliquid`, `TradeXYZ <-> Lighter`,
//! etc.) with dynamic cross-stablecoin FX/depeg gating, journal-before-wire ordering,
//! bounded reduce-only orphan unwinds, and strict fail-closed shutdown verification.

#[path = "pair_basis_dispatch.rs"]
pub(crate) mod dispatch;
#[path = "pair_basis_entry_limits.rs"]
mod entry_limits;
#[path = "pair_basis_exec.rs"]
mod exec;
#[path = "pair_basis_fx.rs"]
mod fx;
pub(crate) use exec::entry::{EntryGateDecision, SlotValuation};
pub(crate) use exec::{
    MIN_FLATTEN_SLIPPAGE_BPS, ReconcileReadError, ShutdownBudget, SweepFences,
    effective_equity_after_reserve, fresh_monotonic_fence,
};
#[cfg(feature = "legacy-routes")]
pub(crate) use fx::resolve_fx_with_bounds;
pub(super) use fx::scale_book_prices;
pub(crate) use fx::scale_book_prices_sided;
pub use fx::{FxQuote, FxScaleTriple, ResolvedFx};
#[path = "pair_basis_ids.rs"]
pub(crate) mod ids;
#[path = "pair_basis_leg2_guard.rs"]
mod leg2_guard;
#[cfg(test)]
pub(crate) use leg2_guard::preview_kalman_entry_allowed;
pub(crate) use leg2_guard::preview_kalman_entry_allowed_for_books;
pub use leg2_guard::{
    Leg2LiquidityGuardConfig, Leg2LiquidityGuardOverride, PassiveExitFeeScaledIocConfig,
};
#[path = "pair_basis_market_meta.rs"]
pub mod market_meta;
pub use market_meta::PairMarketMetaConfig;
#[path = "pair_basis_passive.rs"]
pub mod passive;

#[cfg(test)]
#[path = "pair_basis_entry_limits_tests.rs"]
mod entry_limits_tests;
#[cfg(test)]
#[path = "pair_basis_fx_exit_tests.rs"]
mod fx_exit_tests;
#[cfg(test)]
#[path = "pair_basis_m49_tests.rs"]
mod m49_tests;
#[cfg(test)]
#[path = "pair_basis_m50_tests.rs"]
mod m50_tests;
#[cfg(test)]
#[path = "pair_basis_prelaunch_tests.rs"]
mod prelaunch_tests;
#[cfg(test)]
#[path = "pair_basis_test_support.rs"]
pub(crate) mod test_support;
#[cfg(test)]
#[path = "pair_basis_tests.rs"]
mod tests;

use crate::runtime::venue_port::{
    LegRole, PairCapabilityAudit, VenueKind, VenueMarketSpec, audit_pair_capabilities,
    pair_leg_constraints,
};
use crate::strategy::basis_core::{
    BasisCoreConfig, BasisLegConstraints, BasisToxicityGuardConfig, LatencyBudgetConfig,
    NormalizedLegBook, ResidualRecoveryPolicy,
};
use crate::strategy::oneleg::OneLegRecoveryConfig;
use crate::strategy::tail_risk::AdlDeltaBreakerConfig;
use crate::venues::MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub use exec::{HaltState, PairBasisCoordinator};
pub use ids::OrderIdentityScope;

/// Division can round a ratio just below a whole number up before truncation.
/// Keep the step floor bounded by the actual target, including on an excess-only
/// reduction where the full leg position is a weaker limit than that target.
pub(crate) fn floor_stop_qty(target: Decimal, step: Decimal) -> Result<Decimal> {
    use anyhow::Context;
    ensure!(
        target > Decimal::ZERO && step > Decimal::ZERO,
        "invalid shutdown quantity"
    );
    let rem = target.checked_rem(step).context("invalid shutdown step")?;
    let qty = target
        .checked_sub(rem)
        .context("shutdown quantity overflow")?;
    ensure!(
        qty >= Decimal::ZERO
            && qty <= target
            && target.checked_sub(qty) == Some(rem)
            && qty.checked_rem(step) == Some(Decimal::ZERO),
        "unrepresentable shutdown lot floor"
    );
    Ok(qty.normalize())
}

pub(crate) fn protective_unwind_price(
    book: &NormalizedLegBook,
    is_buy: bool,
    slip_bps: f64,
) -> Result<Decimal> {
    use anyhow::Context;
    let touch = if is_buy { book.ask_px } else { book.bid_px };
    let slip = Decimal::from_f64_retain(slip_bps / 10_000.0).context("invalid unwind slippage")?;
    let mult = if is_buy {
        Decimal::ONE + slip
    } else {
        Decimal::ONE - slip
    };
    let px = touch.checked_mul(mult).context("unwind price overflow")?;
    ensure!(px > Decimal::ZERO, "computed unwind price must be positive");
    Ok(px)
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

fn default_passive_exit_cancel_edge_floor_bps() -> f64 {
    0.5
}

fn default_orphan_unwind_cooldown_ms() -> u64 {
    30_000
}

fn default_entry_take_fraction() -> f64 {
    1.0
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
    /// Optional entry floor in bps at both final limits, after reserving two taker fees per leg.
    #[serde(default)]
    pub leg1_edge_bounded_min_net_bps: Option<f64>,
    /// Optional Leg-2 adverse slippage reserve (bps, `<= slippage_bps`) used to anchor
    /// `leg1_edge_bounded_min_net_bps` on Leg-2 L2 crossing VWAP instead of worst-case
    /// emergency `slippage_bps` (`None` preserves legacy full-`slippage_bps` wire bounding).
    #[serde(default)]
    pub leg2_entry_slip_reserve_bps: Option<f64>,
    /// Optional post-Leg-1 net round-trip floor (bps, `[-50, 50]`) used ONLY when repricing
    /// sequential Leg-2 after Leg-1 has already filled (`None` inherits pre-Leg-1 entry floor).
    #[serde(default)]
    pub post_leg1_min_roundtrip_net_bps: Option<f64>,
    /// Optional multiplier (`[1.0, 20.0]`) on `max(primary, hedge).min_order_notional_usd` below
    /// which passive `PostOnly` exits are bypassed for IOC to prevent sub-minimum partial stubs.
    #[serde(default)]
    pub passive_exit_min_notional_mult: Option<f64>,
    /// Optional resting wait window (ms) for Exit-Only `PostOnly` Leg-1 orders (`0` disables).
    #[serde(default)]
    pub passive_exit_wait_ms: u64,
    /// When `true` and `passive_exit_wait_ms > 0`, supervise resting `PostOnly` exits tick-by-tick
    /// without blocking sibling portfolio slots inside `tokio::time::sleep`.
    #[serde(default)]
    pub non_blocking_passive_supervision: bool,
    /// When `true` and `passive_exit_wait_ms > 0`, step Post-Only exit quotes inside wide spreads.
    #[serde(default)]
    pub passive_exit_improve_inside_spread: bool,
    /// Live edge floor cushion (bps below `exit_bp`) before fast-canceling a resting Post-Only exit.
    #[serde(default = "default_passive_exit_cancel_edge_floor_bps")]
    pub passive_exit_cancel_edge_floor_bps: f64,
    /// Optional live crossing exit edge threshold (bps, gross before fees) above which normal
    /// convergence exits bypass `PostOnly` passive waiting and cross immediately via IOC to lock
    /// in deep convergence profit and rapidly recycle capital (`None` disables bypass).
    #[serde(default)]
    pub passive_exit_ioc_bypass_edge_bp: Option<f64>,
    /// When `true`, disable passive `PostOnly` Leg-1 exits during [`SessionRegime::UsRth`] and
    /// route directly to IOC (without incrementing `passive_exit_ioc_bypasses`), keeping passive
    /// exits active outside US RTH.
    #[serde(default)]
    pub passive_exit_disable_during_us_rth: bool,
    /// Optional fee-adaptive US RTH conditional IOC exit rule (`None` disables; default off).
    #[serde(default)]
    pub passive_exit_rth_fee_scaled_ioc: Option<PassiveExitFeeScaledIocConfig>,
    /// Per-slot entry cooldown (ms) armed after an entry experiences an orphan unwind so toxic or
    /// thin-book symbols do not bleed via immediate repeat re-entries (`0` disables; exits exempt).
    #[serde(default = "default_orphan_unwind_cooldown_ms")]
    pub orphan_unwind_cooldown_ms: u64,
    /// Optional hold duration (ms) after which `exit_bp` linearly relaxes toward
    /// `exit_taper_floor_bp` up to `max_hold_ms` (avoiding cliff-edge forced timeout exits).
    #[serde(default)]
    pub exit_taper_start_ms: Option<u64>,
    /// Optional floor exit edge (bps, `<= exit_bp`) reached at `hold_ms >= max_hold_ms`.
    #[serde(default)]
    pub exit_taper_floor_bp: Option<f64>,
    /// Optional minimum FX-normalized L2-VWAP crossing exit edge (bps, gross before fees)
    /// required to execute a `max_hold_ms` timeout IOC exit before the 2x hard cap
    /// (`hold_ms >= max_hold_ms.saturating_mul(2)`). Prevents forced off-RTH time stops from
    /// dumping delta-neutral hedges across blown-out spreads; emergency flattens remain exempt.
    #[serde(default)]
    pub timeout_exit_min_edge_bp: Option<f64>,
    /// Optional causal entry hurdle surcharge proportional to simultaneous top-of-book spread sum.
    #[serde(default)]
    pub spread_cost_entry_coeff: f64,
    /// Optional causal entry-only freshness, combined spread, and hedge jump velocity guard
    /// (exits and unplanned residual recovery remain permanently exempt).
    #[serde(default)]
    pub toxicity_guard: BasisToxicityGuardConfig,
    /// Fraction of fee-filtered matched profitable L2 depth consumed per entry (`(0.0, 1.0]`, default `1.0`).
    #[serde(default = "default_entry_take_fraction")]
    pub entry_take_fraction: f64,
    /// Optional causal entry-only Leg-2 liquidity coverage & freshness guard (exits exempt).
    #[serde(default)]
    pub leg2_liquidity_guard: Leg2LiquidityGuardConfig,
    /// Optional live funding-settlement and multi-oracle verification policy.
    #[serde(default)]
    pub market_meta: PairMarketMetaConfig,
    /// Persistent session entry-block latch once `incomplete_cash_cycles` reaches this bound
    /// (`0` disables the count latch; exits and Priority-0 single-leg reductions remain exempt).
    #[serde(default = "default_max_incomplete_cash_cycles")]
    pub max_incomplete_cash_cycles: u64,
    /// Optional per-slot base initial margin ratio in `(0, 1]` used by `MarginEfficiency`
    /// portfolio flat-slot ranking (defaults to `1 / max_venue_leverage` when omitted).
    #[serde(default)]
    pub base_imr_fraction: Option<f64>,
    /// Optional per-slot off-hours IMR multiplier (`>= 1.0`) applied outside US RTH when
    /// `MarginEfficiency` ranking is active (e.g. `1.0` for 24/7 crypto vs `1.5` for equity RWA).
    #[serde(default)]
    pub off_hours_imr_multiplier: Option<f64>,
    /// Optional session-regime parameter overrides (US RTH vs Off-Hours entry/exit/slippage).
    #[serde(default)]
    pub session_bands: Option<crate::strategy::basis_core::BasisSessionBandsConfig>,
    /// Optional online 1D Kalman slow-equilibrium basis & OU stationarity filter.
    #[serde(default)]
    pub kalman_basis: Option<crate::strategy::kalman_basis::KalmanBasisConfig>,
}

fn default_max_incomplete_cash_cycles() -> u64 {
    3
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
            max_oracle_divergence_bps: self.market_meta.max_oracle_divergence_bps,
            require_reference_oracle_for_entry: self.market_meta.require_reference_oracle_for_entry,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: self.kalman_basis,
            funding_settlement: self.market_meta.funding_settlement,
            multi_oracle: self.market_meta.multi_oracle,
            latency_budget: LatencyBudgetConfig::default(),
            spread_cost_entry_coeff: self.spread_cost_entry_coeff,
            primary_entry_fee_bps: self.primary.taker_fee_bps,
            primary_exit_fee_bps: self.primary.taker_fee_bps,
            hedge_entry_fee_bps: self.hedge.taker_fee_bps,
            hedge_exit_fee_bps: self.hedge.taker_fee_bps,
            fee_rebate_bps: 0.0,
            take_fraction: self.entry_take_fraction,
            session_bands: self.session_bands,
            toxicity_guard: self.toxicity_guard,
        }
    }

    pub fn to_leg_constraints(&self) -> Result<BasisLegConstraints> {
        pair_leg_constraints(&self.primary, &self.hedge)
    }

    pub fn validate(&self) -> Result<PairCapabilityAudit> {
        ensure!(!self.pair_id.trim().is_empty(), "pair_id must not be empty");
        ensure!(
            self.entry_take_fraction.is_finite()
                && self.entry_take_fraction > 0.0
                && self.entry_take_fraction <= 1.0,
            "entry_take_fraction must be finite and in (0.0, 1.0]"
        );
        self.leg2_liquidity_guard.validate()?;
        self.market_meta.validate()?;
        let audit = audit_pair_capabilities(&self.primary, &self.hedge, self.dual_taker_required)?;
        self.to_basis_core_config().validate()?;
        self.to_leg_constraints()?;
        let max_eff_slip = self.max_effective_slippage_bps();
        ensure!(
            self.orphan_unwind_slippage_bps.is_finite()
                && self.orphan_unwind_slippage_bps >= max_eff_slip
                && self.orphan_unwind_slippage_bps <= 200.0,
            "orphan_unwind_slippage_bps must be in [max_effective_slippage_bps, 200]"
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
        if let Some(min_net_bps) = self.leg1_edge_bounded_min_net_bps {
            ensure!(
                min_net_bps.is_finite() && (-50.0..=200.0).contains(&min_net_bps),
                "leg1_edge_bounded_min_net_bps must be finite and in [-50, 200]"
            );
        }
        if let Some(reserve_bps) = self.leg2_entry_slip_reserve_bps {
            ensure!(
                reserve_bps.is_finite() && (0.0..=max_eff_slip).contains(&reserve_bps),
                "leg2_entry_slip_reserve_bps must be finite and in [0, max_effective_slippage_bps]"
            );
        }
        if let Some(post_floor_bps) = self.post_leg1_min_roundtrip_net_bps {
            ensure!(
                post_floor_bps.is_finite() && (-50.0..=50.0).contains(&post_floor_bps),
                "post_leg1_min_roundtrip_net_bps must be finite and in [-50, 50]"
            );
        }
        if let Some(mult) = self.passive_exit_min_notional_mult {
            ensure!(
                mult.is_finite() && (1.0..=20.0).contains(&mult),
                "passive_exit_min_notional_mult must be finite and in [1.0, 20.0]"
            );
        }
        ensure!(
            self.passive_exit_wait_ms <= 60_000,
            "passive_exit_wait_ms must be <= 60_000 ms"
        );
        let first_venue = match self
            .first_leg_override
            .unwrap_or(audit.recommended_first_leg)
        {
            LegRole::Primary => self.primary.venue,
            LegRole::Hedge => self.hedge.venue,
        };
        ensure!(
            !(self.passive_exit_wait_ms > 0 && first_venue == VenueKind::Bulk),
            "passive_exit_wait_ms > 0 is unsupported when resolved first leg is BULK (cancel_order/query_order_terminal not implemented)"
        );
        ensure!(
            self.passive_exit_cancel_edge_floor_bps.is_finite()
                && (0.0..=50.0).contains(&self.passive_exit_cancel_edge_floor_bps),
            "passive_exit_cancel_edge_floor_bps must be finite and in [0, 50]"
        );
        if let Some(bypass_bp) = self.passive_exit_ioc_bypass_edge_bp {
            ensure!(
                bypass_bp.is_finite() && (-50.0..=200.0).contains(&bypass_bp),
                "passive_exit_ioc_bypass_edge_bp must be finite and in [-50, 200]"
            );
        }
        if let Some(fee_cfg) = self.passive_exit_rth_fee_scaled_ioc {
            fee_cfg.validate()?;
        }
        let min_reachable_exit_bp = match self.session_bands {
            Some(b) if b.enabled => b.us_rth.exit_bp.min(b.non_rth.exit_bp),
            _ => self.exit_bp,
        };
        match (self.exit_taper_start_ms, self.exit_taper_floor_bp) {
            (Some(start_ms), Some(floor_bp)) => {
                ensure!(
                    start_ms < self.effective_max_hold_ms(),
                    "exit_taper_start_ms must be < effective_max_hold_ms"
                );
                ensure!(
                    floor_bp.is_finite() && (-100.0..=min_reachable_exit_bp).contains(&floor_bp),
                    "exit_taper_floor_bp must be finite and in [-100, min_reachable_exit_bp]"
                );
            }
            (None, None) => {}
            _ => anyhow::bail!(
                "exit_taper_start_ms and exit_taper_floor_bp must both be set or both omitted"
            ),
        }
        if let Some(min_timeout_bp) = self.timeout_exit_min_edge_bp {
            ensure!(
                min_timeout_bp.is_finite()
                    && (-100.0..=min_reachable_exit_bp).contains(&min_timeout_bp),
                "timeout_exit_min_edge_bp must be finite and in [-100, min_reachable_exit_bp]"
            );
        }
        if let Some(imr) = self.base_imr_fraction {
            ensure!(
                imr.is_finite() && imr > 0.0 && imr <= 1.0,
                "base_imr_fraction must be finite and in (0, 1]"
            );
        }
        if let Some(mult) = self.off_hours_imr_multiplier {
            ensure!(
                mult.is_finite() && mult >= 1.0,
                "off_hours_imr_multiplier must be finite and >= 1.0"
            );
        }
        Ok(audit)
    }

    /// Compute the effective exit hurdle (bps) for an open position held for `hold_ms`.
    #[must_use]
    pub fn effective_exit_bp(&self, hold_ms: u64) -> f64 {
        self.effective_exit_bp_for_regime(
            hold_ms,
            crate::strategy::kalman_basis::SessionRegime::OffHours,
        )
    }

    /// Validate and resolve cross-stablecoin FX multipliers and parity-fallback trust state.
    pub fn resolve_fx(
        &self,
        requires_peg: bool,
        fx_quote: Option<FxQuote>,
        now_ms: u64,
    ) -> Result<ResolvedFx> {
        fx::resolve_fx_with_bounds(
            requires_peg,
            fx_quote,
            now_ms,
            self.max_venue_clock_skew_ms,
            self.cross_stablecoin_max_fx_age_ms,
            self.cross_stablecoin_max_depeg_bps,
        )
    }

    /// Validate and resolve cross-stablecoin mid FX scale factor (primary -> hedge currency).
    pub fn resolve_fx_scale(
        &self,
        requires_peg: bool,
        fx_quote: Option<FxQuote>,
        now_ms: u64,
    ) -> Result<(Decimal, Option<String>)> {
        let resolved = self.resolve_fx(requires_peg, fx_quote, now_ms)?;
        Ok((resolved.scales.mid, resolved.entry_block_reason))
    }

    /// Native limits before venue rounding. An infeasible entry returns zero prices.
    /// The coordinator uses actual venue rounding when evaluating bounded entries.
    #[must_use]
    pub fn bound_pair_limits(&self, ctx: PairLimitContext<'_>) -> (Decimal, Decimal) {
        if self.leg1_edge_bounded_min_net_bps.is_none() || (ctx.reduce_only && ctx.timed_out) {
            return (ctx.primary_native_limit, ctx.hedge_native_limit);
        }
        if !ctx.reduce_only {
            return self
                .bounded_entry_limits(ctx, |_, px, _| Some(px))
                .unwrap_or_default();
        }
        let scale = if ctx.primary_price_scale > Decimal::ZERO {
            ctx.primary_price_scale
        } else {
            Decimal::ONE
        };
        let rec = OneLegRecoveryConfig {
            leg1_edge_bounded_min_net_bps: self.leg1_edge_bounded_min_net_bps,
            ..Default::default()
        };
        let (first_buy, first_book, second_book, fallback_eval) = match ctx.first_leg {
            LegRole::Primary => (
                ctx.direction_primary_buy,
                ctx.eval_primary,
                ctx.hedge_book,
                ctx.primary_native_limit * scale,
            ),
            LegRole::Hedge => (
                !ctx.direction_primary_buy,
                ctx.hedge_book,
                ctx.eval_primary,
                ctx.hedge_native_limit,
            ),
        };
        let first_touch = if first_buy {
            first_book.ask_px
        } else {
            first_book.bid_px
        };
        let second_touch = if first_buy {
            second_book.bid_px
        } else {
            second_book.ask_px
        };
        let bounded_eval = rec.edge_bounded_leg1_exit_ioc_limit(
            first_buy,
            first_touch,
            second_touch,
            ctx.effective_exit_bp,
            fallback_eval,
        );
        match ctx.first_leg {
            LegRole::Primary => ((bounded_eval / scale).normalize(), ctx.hedge_native_limit),
            LegRole::Hedge => (ctx.primary_native_limit, bounded_eval),
        }
    }
}

/// Inputs for [`PairBasisConfig::bound_pair_limits`].
#[derive(Debug, Clone, Copy)]
pub struct PairLimitContext<'a> {
    pub first_leg: LegRole,
    pub direction_primary_buy: bool,
    pub reduce_only: bool,
    pub timed_out: bool,
    pub effective_exit_bp: f64,
    pub eval_primary: &'a NormalizedLegBook,
    pub hedge_book: &'a NormalizedLegBook,
    pub primary_price_scale: Decimal,
    pub primary_native_limit: Decimal,
    pub hedge_native_limit: Decimal,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct PairBasisMetrics {
    pub ticks: u64,
    pub valid_observations: u64,
    pub book_errors: u64,
    pub fx_blocks: u64,
    pub signals_enter: u64,
    pub signals_exit: u64,
    pub executed_entries: u64,
    pub executed_exits: u64,
    pub passive_exit_fills: u64,
    pub passive_exit_ioc_bypasses: u64,
    pub timeout_exit_deferrals: u64,
    #[serde(default)]
    pub imminent_funding_exits_emitted: u64,
    #[serde(default)]
    pub imminent_funding_passive_preempts: u64,
    #[serde(default)]
    pub cap_rotation_exits_emitted: u64,
    #[serde(default)]
    pub cap_rotation_passive_preempts: u64,
    /// Subtotal of priceable fills on completed paired steps, excluding unknowns.
    pub total_est_fees_usd: f64,
    pub incomplete_cash_cycles: u64,
    /// Cumulative conservative worst-case fee/slippage/FX reserve booked on incomplete cash cycles.
    pub unpriced_loss_reserve_usd: f64,
    /// Active conservative loss reserve accumulated since the last authoritative equity reconcile.
    #[serde(skip)]
    pub(crate) intra_window_unpriced_reserve_usd: f64,
    /// Latest fill completion timestamp (ms) that booked into `intra_window_unpriced_reserve_usd`.
    #[serde(skip)]
    pub(crate) last_unpriced_reserve_ms: u64,
    /// Per-leg (`[Primary, Hedge]`) timestamped `(done_ms, reserve_usd)` intra-window unpriced
    /// loss reserves awaiting authoritative venue reconciliation (`P2-1`).
    #[serde(skip)]
    pub(crate) intra_window_unpriced_reserve_events_by_leg: [Vec<(u64, f64)>; 2],
    /// Per-leg (`[Primary, Hedge]`) timestamped `(done_ms, loss_usd)` monotonic loss-only realized
    /// cash outflows (fees + close/unwind losses) for isolated venue collateral caps (`P2-1`).
    #[serde(skip)]
    pub(crate) intra_window_realized_loss_events_by_leg: [Vec<(u64, f64)>; 2],
    /// Per-leg (`[Primary, Hedge]`) timestamped `(done_ms, signed_net_cash_usd)` events for
    /// portfolio-wide daily-loss equity checks (credits positive close PnL ONLY on balanced
    /// fully-hedged cycles with valid dual-leg cost basis; `P1-1`).
    #[serde(skip)]
    pub(crate) intra_window_signed_net_cash_events_by_leg: [Vec<(u64, f64)>; 2],
    /// Lightweight per-leg `(signed_qty, avg_entry_usd)` cost basis for intra-window close losses.
    #[serde(skip)]
    pub(crate) leg_open_pos_cost_usd: [(Decimal, f64); 2],
    /// Per-leg (`[Primary, Hedge]`) latched upcoming funding settlement awaiting boundary crossing.
    #[serde(skip)]
    pub(crate) pending_leg_funding: [Option<(u64, f64, u64)>; 2],
    /// Last processed funding settlement timestamp per leg (`[Primary, Hedge]`) for deduplication.
    #[serde(skip)]
    pub(crate) last_booked_funding_settlement_ms: [u64; 2],
    /// Highest authoritative account reconciliation watermark observed per leg (`[Primary, Hedge]`).
    #[serde(skip)]
    pub(crate) last_reconciled_obs_ms: [u64; 2],
    /// Latest portfolio telemetry venue observation watermarks `[primary_obs_ms, hedge_obs_ms]`
    /// synchronized right before stepping a portfolio slot (`P1-2`).
    #[serde(skip)]
    pub(crate) portfolio_venue_obs_ms: [u64; 2],
    /// Unpaired recent funding settlement `(settle_ms, signed_inv, cash_usd)` per leg for
    /// within-`funding_settlement_sync_tol_ms` hedged pairing across adjacent ticks.
    #[serde(skip)]
    pub(crate) unpaired_funding_settlement_by_leg: [Option<(u64, Decimal, f64)>; 2],
    /// Count of open-leg intra-window funding settlement boundary crossings observed.
    pub intra_window_funding_settlements: u64,
    /// Cumulative estimated intra-window adverse funding outflows booked before account reconcile.
    pub est_intra_window_funding_loss_usd: f64,
    /// True iff the most recent `step_sampled` call canceled a resting passive exit with 0 fill
    /// and retried an immediate IOC tick (`alo_imminent_funding_ioc` or single-poll `alo_cap_rotation_ioc`).
    #[serde(skip)]
    pub(crate) retried_after_zero_fill_passive_preempt: bool,
    /// Last authoritative combined equity observed on startup or venue reconcile.
    #[serde(skip)]
    pub(crate) last_reconciled_equity_usd: f64,
    pub orphan_unwinds: u64,
    pub leg2_liquidity_blocks: u64,
    pub cooldown_blocks: u64,
    pub uncertain_halts: u64,
    pub best_long_primary_edge_bp: f64,
    pub best_short_primary_edge_bp: f64,
    pub observed_arrival_ewma_ms: Option<f64>,
    pub observed_arrival_samples: u64,
    pub arrival_latency_gated_fallbacks: u64,
}

impl PairBasisMetrics {
    pub(super) fn with_initial_equity(initial_equity_usd: f64) -> Self {
        Self {
            last_reconciled_equity_usd: initial_equity_usd,
            ..Self::default()
        }
    }
}

/// Signed execution cash for one paired step. These estimates exclude inventory
/// marks and funding. Reconciled PnL requires statements and the account bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct PairCycleCash {
    pub fx_basis: &'static str,
    pub primary_is_buy: bool,
    pub unwind_avg_px: Option<Decimal>,
    pub trade_cash_usd: Option<Decimal>,
    pub est_fee_usd: Option<Decimal>,
    pub est_net_cash_usd: Option<Decimal>,
    /// Gross 2-leg (+ unwind) USD notional traded in this cycle when every positive fill is priced.
    pub gross_notional_usd: Option<Decimal>,
    /// Gross cash from reversing unmatched entry quantity at the actual unwind VWAP.
    pub entry_unwind_round_trip_usd: Option<Decimal>,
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
        first_leg_passive: bool,
        first_filled: Decimal,
        second_filled: Decimal,
        orphan_unwound: Decimal,
        residual: Decimal,
        first_avg_px: Option<Decimal>,
        second_avg_px: Option<Decimal>,
        /// Gross price spread on matched quantity only, before any entry reversal.
        realized_edge_bps: Option<f64>,
        /// Standard fee schedule of the pair, independent of the actual fill quantities.
        est_cycle_fee_bps: f64,
        /// Legacy priced subtotal. Use cash.est_fee_usd for a complete estimate.
        est_fee_usd: f64,
        cash: Box<PairCycleCash>,
        exec_ms: u64,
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

#[cfg(test)]
#[path = "pair_basis_toxicity_wiring_tests.rs"]
mod toxicity_wiring_tests;

#[cfg(test)]
#[path = "pair_basis_reliability_r337_tests.rs"]
mod reliability_r337_tests;
