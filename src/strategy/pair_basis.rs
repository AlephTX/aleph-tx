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
pub(crate) use exec::entry::SlotValuation;
pub(crate) use exec::{
    MIN_FLATTEN_SLIPPAGE_BPS, ReconcileReadError, ShutdownBudget, SweepFences,
    fresh_monotonic_fence,
};
#[path = "pair_basis_ids.rs"]
pub(crate) mod ids;
#[path = "pair_basis_leg2_guard.rs"]
mod leg2_guard;
pub use leg2_guard::{
    Leg2LiquidityGuardConfig, Leg2LiquidityGuardOverride, PassiveExitFeeScaledIocConfig,
};
#[path = "pair_basis_passive.rs"]
pub mod passive;

#[cfg(test)]
#[path = "pair_basis_entry_limits_tests.rs"]
mod entry_limits_tests;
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
    BasisCoreConfig, BasisLegConstraints, BasisToxicityGuardConfig, FundingSettlementConfig,
    LatencyBudgetConfig, NormalizedLegBook, ResidualRecoveryPolicy,
};
use crate::strategy::oneleg::OneLegRecoveryConfig;
use crate::strategy::tail_risk::AdlDeltaBreakerConfig;
use crate::venues::MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub use exec::PairBasisCoordinator;
pub use ids::OrderIdentityScope;

pub(super) fn scale_book_prices(
    book: &NormalizedLegBook,
    mult: Decimal,
) -> Result<NormalizedLegBook> {
    use anyhow::Context;
    ensure!(mult > Decimal::ZERO, "FX scale factor must be positive");
    let scale_levels = |levels: &[(Decimal, Decimal)]| -> Result<Vec<(Decimal, Decimal)>> {
        levels
            .iter()
            .map(|&(px, sz)| Ok((px.checked_mul(mult).context("FX price overflow")?, sz)))
            .collect()
    };
    Ok(NormalizedLegBook {
        source_ms: book.source_ms,
        receipt_ms: book.receipt_ms,
        bid_px: book.bid_px.checked_mul(mult).context("FX bid overflow")?,
        bid_sz: book.bid_sz,
        ask_px: book.ask_px.checked_mul(mult).context("FX ask overflow")?,
        ask_sz: book.ask_sz,
        bids: scale_levels(&book.bids)?,
        asks: scale_levels(&book.asks)?,
    })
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
    let px = touch * mult;
    ensure!(px > Decimal::ZERO, "computed unwind price must be positive");
    Ok(px)
}

/// Live cross-stablecoin FX observation used ONLY when primary and hedge settle in different assets.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FxQuote {
    pub primary_usd: f64,
    pub hedge_usd: f64,
    pub observed_at_ms: u64,
    /// Optional worst-case single-venue conservative depeg (bps) across fresh peg sources so
    /// median pricing stays unbiased while depeg circuit breakers remain maximally conservative.
    #[serde(default)]
    pub worst_depeg_bps: Option<f64>,
}

impl FxQuote {
    #[must_use]
    pub fn new(primary_usd: f64, hedge_usd: f64, observed_at_ms: u64) -> Self {
        Self {
            primary_usd,
            hedge_usd,
            observed_at_ms,
            worst_depeg_bps: None,
        }
    }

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
        if !(p.is_finite() && h.is_finite()) {
            return f64::INFINITY;
        }
        let base = p.max(h);
        match self.worst_depeg_bps {
            Some(w) if w.is_finite() && w >= 0.0 => base.max(w),
            Some(_) => f64::INFINITY,
            None => base,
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
    /// Optional entry floor in bps at both final limits, after reserving two taker fees
    /// per leg at its entry notional. Also enables legacy convergence-exit pricing.
    /// Does not gate hedging, forced exits or recovery, or guarantee round-trip P&L.
    #[serde(default)]
    pub leg1_edge_bounded_min_net_bps: Option<f64>,
    /// Optional resting wait window (ms) for Exit-Only `PostOnly` Leg-1 orders on non-timed-out
    /// convergence exits (`0` disables passive exits and keeps legacy IOC exits).
    #[serde(default)]
    pub passive_exit_wait_ms: u64,
    /// When `true` and `passive_exit_wait_ms > 0`, step Post-Only exit quotes inside wide spreads
    /// up to `1 tick` shy of the opposite Leg-1 touch (bounded by Leg-2 touch + `exit_bp`).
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
            spread_cost_entry_coeff: self.spread_cost_entry_coeff,
            primary_entry_fee_bps: self.primary.taker_fee_bps,
            primary_exit_fee_bps: self.primary.taker_fee_bps,
            hedge_entry_fee_bps: self.hedge.taker_fee_bps,
            hedge_exit_fee_bps: self.hedge.taker_fee_bps,
            fee_rebate_bps: 0.0,
            take_fraction: self.entry_take_fraction,
            session_bands: None,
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
        if let Some(min_net_bps) = self.leg1_edge_bounded_min_net_bps {
            ensure!(
                min_net_bps.is_finite() && (-50.0..=200.0).contains(&min_net_bps),
                "leg1_edge_bounded_min_net_bps must be finite and in [-50, 200]"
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
        match (self.exit_taper_start_ms, self.exit_taper_floor_bp) {
            (Some(start_ms), Some(floor_bp)) => {
                ensure!(
                    start_ms < self.max_hold_ms,
                    "exit_taper_start_ms must be < max_hold_ms"
                );
                ensure!(
                    floor_bp.is_finite() && (-100.0..=self.exit_bp).contains(&floor_bp),
                    "exit_taper_floor_bp must be finite and in [-100, exit_bp]"
                );
            }
            (None, None) => {}
            _ => anyhow::bail!(
                "exit_taper_start_ms and exit_taper_floor_bp must both be set or both omitted"
            ),
        }
        if let Some(min_timeout_bp) = self.timeout_exit_min_edge_bp {
            ensure!(
                min_timeout_bp.is_finite() && (-100.0..=self.exit_bp).contains(&min_timeout_bp),
                "timeout_exit_min_edge_bp must be finite and in [-100, exit_bp]"
            );
        }
        Ok(audit)
    }

    /// Compute the effective exit hurdle (bps) for an open position held for `hold_ms`.
    ///
    /// Returns `self.exit_bp` unchanged until `exit_taper_start_ms`, then linearly relaxes down
    /// to `exit_taper_floor_bp` as `hold_ms` approaches `max_hold_ms`.
    #[must_use]
    pub fn effective_exit_bp(&self, hold_ms: u64) -> f64 {
        let (Some(start_ms), Some(floor_bp)) = (self.exit_taper_start_ms, self.exit_taper_floor_bp)
        else {
            return self.exit_bp;
        };
        if hold_ms <= start_ms || self.max_hold_ms <= start_ms || !floor_bp.is_finite() {
            return self.exit_bp;
        }
        let span = (self.max_hold_ms - start_ms) as f64;
        let frac = ((hold_ms - start_ms) as f64 / span).clamp(0.0, 1.0);
        self.exit_bp + frac * (floor_bp - self.exit_bp)
    }

    /// Validate and resolve cross-stablecoin FX scale factor (primary -> hedge currency).
    /// Returns `(scale, entry_block_reason)` without altering non-cross-stablecoin pairs.
    pub fn resolve_fx_scale(
        &self,
        requires_peg: bool,
        fx_quote: Option<FxQuote>,
        now_ms: u64,
    ) -> Result<(Decimal, Option<String>)> {
        use anyhow::Context;
        if !requires_peg {
            return Ok((Decimal::ONE, None));
        }
        let Some(fx) = fx_quote else {
            return Ok((
                Decimal::ONE,
                Some("missing_cross_stablecoin_fx_quote".to_owned()),
            ));
        };
        if fx.observed_at_ms > now_ms.saturating_add(self.max_venue_clock_skew_ms) {
            return Ok((Decimal::ONE, Some("future_cross_stablecoin_fx".to_owned())));
        }
        let age_ms = now_ms.saturating_sub(fx.observed_at_ms);
        if age_ms > self.cross_stablecoin_max_fx_age_ms {
            return Ok((
                Decimal::ONE,
                Some(format!("stale_cross_stablecoin_fx:{age_ms}ms")),
            ));
        }
        if fx.max_depeg_bps() > self.cross_stablecoin_max_depeg_bps {
            return Ok((
                Decimal::ONE,
                Some(format!(
                    "cross_stablecoin_depeg:{:.2}bp",
                    fx.max_depeg_bps()
                )),
            ));
        }
        match fx.ratio_primary_to_hedge() {
            Some(ratio) => Ok((
                Decimal::from_f64_retain(ratio).context("invalid FX scale factor")?,
                None,
            )),
            None => Ok((Decimal::ONE, Some("invalid_cross_stablecoin_fx".to_owned()))),
        }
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
    /// Subtotal of priceable fills on completed paired steps, excluding unknowns.
    pub total_est_fees_usd: f64,
    pub incomplete_cash_cycles: u64,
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

/// Signed execution cash for one paired step. These estimates exclude inventory
/// marks and funding. Reconciled PnL requires statements and the account bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct PairCycleCash {
    pub fx_basis: &'static str,
    pub unwind_avg_px: Option<Decimal>,
    pub trade_cash_usd: Option<Decimal>,
    pub est_fee_usd: Option<Decimal>,
    pub est_net_cash_usd: Option<Decimal>,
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
mod toxicity_wiring_tests {
    use super::*;
    use crate::runtime::venue_port::VenueKind;
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::strategy::kalman_basis::SessionRegime;

    fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        let mut s = test_support::test_spec(venue, market);
        s.tier = "growth_mode".to_owned();
        s.settlement_currency = Some("USDC".to_owned());
        s.min_order_notional_usd = 10.0;
        s
    }

    fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
        test_support::test_book_sz(ts, bid, "50", ask, "50")
    }

    fn mk_cfg(pair_id: &str) -> PairBasisConfig {
        let mut cfg = test_support::test_cfg(
            pair_id,
            mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
            mk_spec(VenueKind::Entropy, "io:NVDA"),
        );
        cfg.max_order_usd = 50.0;
        cfg
    }

    #[tokio::test]
    async fn toxicity_guard_and_spread_surcharge_block_toxic_entries_while_exempting_exits() {
        let mut cfg = mk_cfg("nvda_tox");
        cfg.spread_cost_entry_coeff = 0.5;
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_primary_age_ms: 1_000,
            max_entry_hedge_age_ms: 1_000,
            max_entry_combined_spread_bps: 20.0,
            jump_window_ms: 3_000,
            max_hedge_abs_move_bps: 15.0,
        };
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
        let t0 = 1_700_000_000_000_u64;

        // 1. Combined spread = 24 bp (> 20 bp cap) -> MUST BLOCK entry even with +15 bp edge.
        p.set_book(mk_book(t0, "99.88", "100.00"));
        h.set_book(mk_book(t0, "100.15", "100.27"));
        let wide = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(wide, PairStepOutcome::Hold { .. }), "{wide:?}");

        // 2. Combined spread = 10 bp -> spread_cost_entry_coeff (0.5) adds +5 bp on top of
        //    entry_bp (10) + 4-leg RT taker fees (3.6) => req_edge_bp = 18.6 bp.
        //    +16 bp edge MUST HOLD; +20 bp edge executes cleanly.
        let t1 = t0 + 4_000;
        p.set_book(mk_book(t1, "99.95", "100.00"));
        h.set_book(mk_book(t1, "100.16", "100.21"));
        let below = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(below, PairStepOutcome::Hold { .. }), "{below:?}");

        let t2 = t1 + 4_000;
        p.set_book(mk_book(t2, "99.95", "100.00"));
        h.set_book(mk_book(t2, "100.20", "100.25"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let entered = coord.step(t2, None, SessionRegime::UsRth).await.unwrap();
        assert!(
            matches!(
                entered,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ),
            "{entered:?}"
        );

        // 3. Sudden +30 bp hedge jump & wide spread right after entry: exit MUST remain 100% exempt!
        let t3 = t2 + 500;
        p.set_book(mk_book(t3, "100.55", "100.75"));
        h.set_book(mk_book(t3, "100.30", "100.50"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let exited = coord.step(t3, None, SessionRegime::UsRth).await.unwrap();
        assert!(
            matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
            "{exited:?}"
        );
    }

    #[test]
    fn pair_basis_validate_delegates_core_spread_and_toxicity_and_keeps_pair_checks() {
        for ok_coeff in [0.0, 2.5, 5.0] {
            let mut c = mk_cfg("val_ok");
            c.spread_cost_entry_coeff = ok_coeff;
            assert!(c.validate().is_ok(), "coeff={ok_coeff}");
        }
        for bad_coeff in [f64::NAN, f64::INFINITY, -0.01, 5.01] {
            let mut c = mk_cfg("val_bad_coeff");
            c.spread_cost_entry_coeff = bad_coeff;
            c.daily_loss_limit_pct = 2.0; // core error must precede pair-specific check
            let err = c.validate().unwrap_err().to_string();
            assert!(
                err.contains("spread_cost_entry_coeff"),
                "{bad_coeff}: {err}"
            );
        }
        let mut bad_tox = mk_cfg("val_bad_tox");
        bad_tox.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_combined_spread_bps: -1.0,
            ..Default::default()
        };
        bad_tox.daily_loss_limit_pct = 2.0;
        let err = bad_tox.validate().unwrap_err().to_string();
        assert!(err.contains("toxicity"), "{err}");

        let mut bad_pair = mk_cfg("val_bad_pair");
        bad_pair.orphan_unwind_slippage_bps = 5.0; // < slippage_bps (8.0)
        assert!(
            bad_pair
                .validate()
                .unwrap_err()
                .to_string()
                .contains("orphan_unwind_slippage_bps")
        );
    }
}

#[cfg(test)]
#[path = "pair_basis_reliability_r337_tests.rs"]
mod reliability_r337_tests;
