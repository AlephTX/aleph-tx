//! Isolated Track 02 cross-venue basis allocation, L2 clip sizing, hybrid
//! maker/IOC hedging, and funding-carry vs basis-convergence exit decisions.
//!
//! Operates strictly within Track 02 margin and loss budgets with no cross-track
//! capital or turnover subsidy and no `.unwrap()`/`.expect()` in production paths.

use super::basis_core::NormalizedLegBook;
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

pub(crate) fn passive_leg1_net_edge_bps(
    is_buy: bool,
    maker_limit: Decimal,
    hedge: &NormalizedLegBook,
    roundtrip_fee_bps: f64,
) -> Option<f64> {
    let limit = maker_limit.to_f64()?;
    let touch = if is_buy { hedge.bid_px } else { hedge.ask_px }.to_f64()?;
    if limit <= 0.0 || touch <= 0.0 || !roundtrip_fee_bps.is_finite() {
        return None;
    }
    let spread = if is_buy { touch - limit } else { limit - touch };
    Some(spread / limit * 10_000.0 - roundtrip_fee_bps)
}

fn default_true() -> bool {
    true
}

fn default_one() -> f64 {
    1.0
}

/// Candidate Track 02 relative-value / basis pair evaluated for quota allocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairOpportunity {
    pub symbol: String,
    /// Net expected edge (bps) after maker/taker fees and funding carry adjustment.
    pub net_expected_edge_bps: f64,
    /// Desired target notional (USD) for this signal before quota/depth caps.
    pub requested_notional_usd: f64,
    /// Regular-session combined initial margin ratio (`> 0.0`), e.g. `0.20` for 5x.
    pub base_imr_fraction: f64,
    /// Whether either venue/symbol is currently in off-hours / weekend thin-margin regime.
    pub is_off_hours: bool,
    /// Whether this symbol is currently actionable (passes its own entry threshold/gates).
    /// Non-actionable siblings are skipped so they cannot phantom-starve live candidates.
    #[serde(default = "default_true")]
    pub actionable: bool,
    /// Expected exchange API/tx weight per clip (default `1.0`), penalized by
    /// [`QuotaAllocationContext::api_weight_shadow_price_usd`].
    #[serde(default = "default_one")]
    pub expected_api_weight: f64,
    /// Existing reserved margin (USD) already held by this symbol on open/in-flight positions.
    #[serde(default)]
    pub existing_symbol_margin_usd: f64,
    /// Minimum atomic clip notional (USD) required to execute (`0.0` allows partial allocation).
    #[serde(default)]
    pub min_executable_notional_usd: f64,
}

/// Ranked allocation decision produced by [`EdgePerQuotaAllocator`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaAllocation {
    pub symbol: String,
    pub allocated_notional_usd: f64,
    pub margin_required_usd: f64,
    pub effective_imr_fraction: f64,
    /// Net expected edge per unit margin dollar (higher = better margin efficiency).
    pub edge_per_quota_bps: f64,
}

/// Ranks Track 02 pairs by edge per unit margin quota with 1.5x off-hours IMR scaling.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgePerQuotaConfig {
    /// Minimum net expected edge (bps) required to allocate any quota.
    pub min_net_edge_bps: f64,
    /// Multiplier applied to `base_imr_fraction` during off-hours regimes (default `1.5`).
    pub off_hours_imr_multiplier: f64,
    /// Maximum fraction of total margin budget a single symbol may consume.
    pub max_single_symbol_quota_share: f64,
}

impl Default for EdgePerQuotaConfig {
    fn default() -> Self {
        Self {
            min_net_edge_bps: 0.5,
            off_hours_imr_multiplier: 1.5,
            max_single_symbol_quota_share: 0.45,
        }
    }
}

/// Runtime budget context for [`EdgePerQuotaAllocator::allocate_with_context`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaAllocationContext {
    /// Total portfolio margin cap (USD) used to anchor `max_single_symbol_quota_share`
    /// instead of shrinking the single-symbol ceiling as remaining margin falls.
    /// When `None`, falls back to `available_margin_usd` (legacy behavior).
    #[serde(default)]
    pub total_margin_budget_usd: Option<f64>,
    /// Shadow price (USD per unit `expected_api_weight`) folded into effective quota cost.
    /// `0.0` (default) preserves bit-identical legacy edge/IMR ranking.
    #[serde(default)]
    pub api_weight_shadow_price_usd: f64,
}

/// Edge-per-quota allocator dedicated strictly to Track 02 basis margin budgets.
#[derive(Clone, Copy, Debug)]
pub struct EdgePerQuotaAllocator {
    cfg: EdgePerQuotaConfig,
}

impl Default for EdgePerQuotaAllocator {
    fn default() -> Self {
        Self::new(EdgePerQuotaConfig::default())
    }
}

impl EdgePerQuotaAllocator {
    /// Construct allocator with validated positive IMR multiplier and quota share bounds.
    #[must_use]
    pub fn new(cfg: EdgePerQuotaConfig) -> Self {
        let min_edge = if cfg.min_net_edge_bps.is_finite() {
            cfg.min_net_edge_bps.max(0.0)
        } else {
            0.5
        };
        let off_mult =
            if cfg.off_hours_imr_multiplier.is_finite() && cfg.off_hours_imr_multiplier >= 1.0 {
                cfg.off_hours_imr_multiplier
            } else {
                1.5
            };
        let max_share = if cfg.max_single_symbol_quota_share.is_finite() {
            cfg.max_single_symbol_quota_share.clamp(0.05, 1.0)
        } else {
            0.45
        };
        Self {
            cfg: EdgePerQuotaConfig {
                min_net_edge_bps: min_edge,
                off_hours_imr_multiplier: off_mult,
                max_single_symbol_quota_share: max_share,
            },
        }
    }

    /// Return the validated, normalized configuration used by this allocator.
    #[must_use]
    pub const fn config(&self) -> EdgePerQuotaConfig {
        self.cfg
    }

    /// Rank and allocate `available_margin_usd` across `candidates` greedily by edge/IMR.
    #[must_use]
    pub fn allocate(
        &self,
        candidates: &[PairOpportunity],
        available_margin_usd: f64,
    ) -> Vec<QuotaAllocation> {
        self.allocate_with_context(
            candidates,
            available_margin_usd,
            QuotaAllocationContext::default(),
        )
    }

    /// Rank and allocate `available_margin_usd` across actionable `candidates` using total
    /// portfolio margin cap, per-symbol existing margin, and optional API-weight shadow pricing.
    #[must_use]
    pub fn allocate_with_context(
        &self,
        candidates: &[PairOpportunity],
        available_margin_usd: f64,
        ctx: QuotaAllocationContext,
    ) -> Vec<QuotaAllocation> {
        if !available_margin_usd.is_finite() || available_margin_usd <= 0.0 {
            return Vec::new();
        }
        let budget_base = ctx
            .total_margin_budget_usd
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(available_margin_usd);
        let max_symbol_margin = budget_base * self.cfg.max_single_symbol_quota_share;
        let shadow_price = if ctx.api_weight_shadow_price_usd.is_finite()
            && ctx.api_weight_shadow_price_usd > 0.0
        {
            ctx.api_weight_shadow_price_usd
        } else {
            0.0
        };
        let mut scored: Vec<(f64, f64, &PairOpportunity)> = candidates
            .iter()
            .filter_map(|c| {
                if !c.actionable
                    || !c.net_expected_edge_bps.is_finite()
                    || !c.requested_notional_usd.is_finite()
                    || !c.base_imr_fraction.is_finite()
                    || !c.min_executable_notional_usd.is_finite()
                    || c.requested_notional_usd <= 0.0
                    || c.base_imr_fraction <= 0.0
                    || c.min_executable_notional_usd < 0.0
                    || c.min_executable_notional_usd > c.requested_notional_usd + 1e-9
                    || c.net_expected_edge_bps < self.cfg.min_net_edge_bps
                {
                    return None;
                }
                let mult = if c.is_off_hours {
                    self.cfg.off_hours_imr_multiplier
                } else {
                    1.0
                };
                let eff_imr = (c.base_imr_fraction * mult).max(1e-4);
                let api_w = if c.expected_api_weight.is_finite() && c.expected_api_weight > 0.0 {
                    c.expected_api_weight
                } else {
                    0.0
                };
                let eff_cost_frac =
                    (eff_imr + (api_w * shadow_price) / c.requested_notional_usd).max(1e-4);
                let efficiency = c.net_expected_edge_bps / eff_cost_frac;
                (eff_imr.is_finite() && efficiency.is_finite()).then_some((efficiency, eff_imr, c))
            })
            .collect();

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.2.symbol.cmp(&b.2.symbol))
        });

        let mut remaining_margin = available_margin_usd;
        let mut remaining_margin_by_symbol = BTreeMap::new();
        let mut out = Vec::new();
        for (efficiency, eff_imr, cand) in scored {
            if remaining_margin <= 1e-9 {
                break;
            }
            let existing = if cand.existing_symbol_margin_usd.is_finite()
                && cand.existing_symbol_margin_usd > 0.0
            {
                cand.existing_symbol_margin_usd
            } else {
                0.0
            };
            let symbol_margin = remaining_margin_by_symbol
                .entry(cand.symbol.as_str())
                .or_insert_with(|| (max_symbol_margin - existing).max(0.0));
            let desired_margin = cand.requested_notional_usd * eff_imr;
            let alloc_margin = desired_margin.min(*symbol_margin).min(remaining_margin);
            if alloc_margin <= 1e-9 {
                continue;
            }
            let alloc_notional = alloc_margin / eff_imr;
            if cand.min_executable_notional_usd > 0.0
                && alloc_notional + 1e-9 < cand.min_executable_notional_usd
            {
                continue;
            }
            remaining_margin = (remaining_margin - alloc_margin).max(0.0);
            *symbol_margin -= alloc_margin;
            out.push(QuotaAllocation {
                symbol: cand.symbol.clone(),
                allocated_notional_usd: alloc_notional,
                margin_required_usd: alloc_margin,
                effective_imr_fraction: eff_imr,
                edge_per_quota_bps: efficiency,
            });
        }
        out
    }
}

/// Displayed L2 price level for clip-sizing checks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DepthLevel {
    pub price: f64,
    pub base_size: f64,
}

/// Caps Track 02 child order clips by displayed L2 depth within a slippage budget.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct L2DepthClipConfig {
    /// Maximum acceptable adverse book sweep relative to top-of-book (bps).
    pub max_slippage_bps: f64,
    /// Fraction of cumulative eligible L2 depth usable by a single child clip.
    pub depth_utilization_fraction: f64,
    /// Hard clip ceiling (USD), regardless of how deep the displayed book is.
    pub hard_max_clip_usd: f64,
}

impl Default for L2DepthClipConfig {
    fn default() -> Self {
        Self {
            max_slippage_bps: 4.0,
            depth_utilization_fraction: 0.25,
            hard_max_clip_usd: 25_000.0,
        }
    }
}

/// Depth-aware clip sizer guaranteeing passive/taker slices respect displayed L2 liquidity.
#[derive(Clone, Copy, Debug)]
pub struct L2DepthClipSizer {
    cfg: L2DepthClipConfig,
}

impl Default for L2DepthClipSizer {
    fn default() -> Self {
        Self::new(L2DepthClipConfig::default())
    }
}

impl L2DepthClipSizer {
    #[must_use]
    pub fn new(cfg: L2DepthClipConfig) -> Self {
        let max_slip = if cfg.max_slippage_bps.is_finite() && cfg.max_slippage_bps >= 0.0 {
            cfg.max_slippage_bps
        } else {
            4.0
        };
        let frac = if cfg.depth_utilization_fraction.is_finite() {
            cfg.depth_utilization_fraction.clamp(0.0, 1.0)
        } else {
            0.25
        };
        let hard_max = if cfg.hard_max_clip_usd.is_finite() && cfg.hard_max_clip_usd > 0.0 {
            cfg.hard_max_clip_usd
        } else {
            25_000.0
        };
        Self {
            cfg: L2DepthClipConfig {
                max_slippage_bps: max_slip,
                depth_utilization_fraction: frac,
                hard_max_clip_usd: hard_max,
            },
        }
    }

    /// Compute capped notional (USD) for `desired_notional_usd` given book `levels`.
    /// Levels may be bids (descending) or asks (ascending); slippage is measured vs `levels[0].price`.
    #[must_use]
    pub fn cap_clip_notional(&self, desired_notional_usd: f64, levels: &[DepthLevel]) -> f64 {
        if !desired_notional_usd.is_finite() || desired_notional_usd <= 0.0 || levels.is_empty() {
            return 0.0;
        }
        let best_px = levels[0].price;
        if !best_px.is_finite() || best_px <= 0.0 {
            return 0.0;
        }
        let slip_frac = self.cfg.max_slippage_bps / 10_000.0;
        let mut eligible_notional = 0.0;
        for lvl in levels {
            if !lvl.price.is_finite()
                || !lvl.base_size.is_finite()
                || lvl.price <= 0.0
                || lvl.base_size <= 0.0
            {
                continue;
            }
            let rel_slip = (lvl.price - best_px).abs() / best_px;
            if rel_slip <= slip_frac + 1e-12 {
                eligible_notional += lvl.price * lvl.base_size;
            }
        }
        let depth_cap = eligible_notional * self.cfg.depth_utilization_fraction;
        desired_notional_usd
            .min(depth_cap)
            .min(self.cfg.hard_max_clip_usd)
            .max(0.0)
    }
}

/// Hybrid post-only + urgent IOC split planned for a residual Track 02 hedge imbalance.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HybridHedgeSplit {
    pub passive_post_only_base: f64,
    pub urgent_ioc_base: f64,
}

/// Splits residual basis hedge demand between passive ALO recovery and urgent IOC flatten.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HybridHedgePlanner {
    /// Residual base magnitude above which immediate IOC escalation begins.
    pub ioc_escalation_threshold_base: f64,
    /// Spread (bps) below which urgent IOC crossing is inexpensive enough to take aggressively.
    pub tight_spread_bps: f64,
    /// Minimum passive fraction reserved when urgency is strictly below full critical breach.
    pub min_passive_fraction_when_calm: f64,
}

impl Default for HybridHedgePlanner {
    fn default() -> Self {
        Self {
            ioc_escalation_threshold_base: 5.0,
            tight_spread_bps: 3.0,
            min_passive_fraction_when_calm: 0.70,
        }
    }
}

impl HybridHedgePlanner {
    /// Plan passive ALO vs urgent IOC slice sizes summing conservatively to `residual_abs_base`.
    #[must_use]
    pub fn plan(
        &self,
        residual_abs_base: f64,
        hedge_spread_bps: f64,
        age_ms: u64,
        max_passive_wait_ms: u64,
    ) -> HybridHedgeSplit {
        if !residual_abs_base.is_finite() || residual_abs_base <= 0.0 {
            return HybridHedgeSplit {
                passive_post_only_base: 0.0,
                urgent_ioc_base: 0.0,
            };
        }
        let thr = if self.ioc_escalation_threshold_base.is_finite()
            && self.ioc_escalation_threshold_base > 0.0
        {
            self.ioc_escalation_threshold_base
        } else {
            5.0
        };
        if age_ms >= max_passive_wait_ms {
            return HybridHedgeSplit {
                passive_post_only_base: 0.0,
                urgent_ioc_base: residual_abs_base,
            };
        }
        let age_ratio = if max_passive_wait_ms > 0 {
            (age_ms as f64 / max_passive_wait_ms as f64).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let size_pressure = (residual_abs_base / thr).clamp(0.0, 1.0);
        let spread_bonus =
            if hedge_spread_bps.is_finite() && hedge_spread_bps <= self.tight_spread_bps {
                0.20
            } else {
                0.0
            };
        let mut ioc_fraction =
            (0.5 * age_ratio + 0.5 * size_pressure + spread_bonus).clamp(0.0, 1.0);
        if age_ratio < 0.25 && size_pressure < 0.50 {
            let max_ioc = 1.0 - self.min_passive_fraction_when_calm.clamp(0.0, 1.0);
            ioc_fraction = ioc_fraction.min(max_ioc);
        }
        let urgent_ioc_base = residual_abs_base * ioc_fraction;
        let passive_post_only_base = (residual_abs_base - urgent_ioc_base).max(0.0);
        HybridHedgeSplit {
            passive_post_only_base,
            urgent_ioc_base,
        }
    }
}

/// Compile-time unit newtype for funding carry expressed in **bps per settlement period**.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BpsPerPeriod(pub f64);

/// Compile-time unit newtype for funding carry expressed in **bps per day**.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BpsPerDay(pub f64);

impl BpsPerPeriod {
    /// Convert per-period funding carry (`bps/period`) into daily carry (`bps/day`).
    #[must_use]
    pub fn to_per_day(self, periods_per_day: f64) -> BpsPerDay {
        BpsPerDay(self.0 * periods_per_day)
    }
}

/// Exit state returned when arbitrating funding carry vs basis convergence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FundingCarryExitDecision {
    /// Positive net funding carry outweighs remaining basis reversion; hold position.
    HoldForCarry,
    /// Basis converged or carry faded below exit hurdle; unwind passively via maker/post-only.
    PassiveUnwind,
    /// Funding inverted sharply or risk horizon expired; flatten urgently.
    UrgentFlatten,
}

fn default_hold_until_convergence_complete() -> bool {
    true
}

/// Thresholds governing funding-carry vs basis-convergence exit evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FundingCarryExitConfig {
    /// Minimum net carry (bps/day) required to justify keeping an open basis leg past target convergence.
    pub min_carry_bps_per_day: f64,
    /// Remaining expected convergence edge (bps) below which carry rules the hold decision.
    pub convergence_complete_bps: f64,
    /// Negative funding carry floor (bps/day) triggering urgent flatten.
    pub adverse_carry_flatten_bps_per_day: f64,
    /// Maximum position holding duration (hours) before passive unwind is forced.
    pub max_hold_hours: f64,
    /// When `true` (legacy default), hold open positions whenever `remaining_convergence_bps`
    /// exceeds `convergence_complete_bps`, even if funding carry is below `min_carry_bps_per_day`.
    /// When `false`, zero/low funding carry never blocks a requested convergence exit.
    #[serde(default = "default_hold_until_convergence_complete")]
    pub hold_until_convergence_complete: bool,
}

impl Default for FundingCarryExitConfig {
    fn default() -> Self {
        Self {
            min_carry_bps_per_day: 2.0,
            convergence_complete_bps: 0.4,
            adverse_carry_flatten_bps_per_day: -4.0,
            max_hold_hours: 72.0,
            hold_until_convergence_complete: true,
        }
    }
}

impl FundingCarryExitDecision {
    /// Evaluate whether an open Track 02 basis position should hold for carry, unwind passively,
    /// or flatten urgently using compile-time `BpsPerDay` carry units.
    #[must_use]
    pub fn evaluate_typed(
        cfg: FundingCarryExitConfig,
        net_funding_carry: BpsPerDay,
        remaining_convergence_bps: f64,
        held_hours: f64,
    ) -> Self {
        Self::evaluate(
            cfg,
            net_funding_carry.0,
            remaining_convergence_bps,
            held_hours,
        )
    }

    /// Evaluate whether an open Track 02 basis position should hold for carry, unwind passively,
    /// or flatten urgently. Non-finite inputs fail conservatively to `PassiveUnwind` / `UrgentFlatten`.
    #[must_use]
    pub fn evaluate(
        cfg: FundingCarryExitConfig,
        net_funding_carry_bps_per_day: f64,
        remaining_convergence_bps: f64,
        held_hours: f64,
    ) -> Self {
        if !net_funding_carry_bps_per_day.is_finite()
            || !remaining_convergence_bps.is_finite()
            || !held_hours.is_finite()
        {
            return Self::UrgentFlatten;
        }
        if net_funding_carry_bps_per_day <= cfg.adverse_carry_flatten_bps_per_day {
            return Self::UrgentFlatten;
        }
        if held_hours >= cfg.max_hold_hours {
            return Self::PassiveUnwind;
        }
        if net_funding_carry_bps_per_day >= cfg.min_carry_bps_per_day {
            return Self::HoldForCarry;
        }
        if !cfg.hold_until_convergence_complete
            || remaining_convergence_bps <= cfg.convergence_complete_bps
        {
            return Self::PassiveUnwind;
        }
        Self::HoldForCarry
    }
}

/// Composite optional Track 02 extensions wired behind explicit opt-in configuration.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Track02ExtensionsConfig {
    pub l2_depth_clip: Option<L2DepthClipConfig>,
    pub hybrid_hedge: Option<HybridHedgePlanner>,
    pub hybrid_max_passive_wait_ms: u64,
    pub funding_carry_exit: Option<FundingCarryExitConfig>,
    pub funding_periods_per_day: f64,
    /// Optional settlement cadence in milliseconds (e.g. `3_600_000` for 1h, `28_800_000` for 8h).
    /// Overrides `funding_periods_per_day` when set and positive.
    #[serde(default)]
    pub funding_period_ms: Option<u64>,
    /// Entry Leg 1 rests as a primary ALO for this many ms before cancelling; `0` keeps pure IOC.
    #[serde(default)]
    pub leg1_passive_wait_ms: u64,
    /// Optional non-drain, non-timeout exit Leg 1 passive ALO wait (ms); `0` keeps IOC exits.
    #[serde(default)]
    pub leg1_passive_exit_wait_ms: u64,
    /// Optional asymmetric early passive exit threshold (bps, net of primary maker + hedge taker fees).
    /// When set with `leg1_passive_exit_wait_ms > 0`, rests ALO exits while `BasisCore` holds below `exit_bp`,
    /// while leaving converged `ExitPairIoc` exits on immediate IOC.
    #[serde(default)]
    pub leg1_early_passive_exit_bp: Option<f64>,
    /// Cancel a resting entry ALO when the hedge touch falls below this net basis, after fees.
    #[serde(default)]
    pub leg1_passive_cancel_edge_floor_bps: Option<f64>,
    /// Fraction in `[0.0, 1.0]` of same-side visible depth at or better than `limit_price`
    /// placed ahead of the resting entry ALO at venue admission (`T_arr`).
    #[serde(default)]
    pub leg1_passive_queue_ahead_fraction: f64,
    /// When `true`, any non-zero partial fill immediately schedules a cancel of the remaining
    /// resting order (anchored to fill notification arrival) and transitions to terminal hedge.
    #[serde(default)]
    pub leg1_passive_cancel_on_partial_fill: bool,
    /// Private fill notification lag (`ms`) between exchange match (`t_fill`) and local receipt
    /// (`userFills`) before triggering partial-fill cancels or terminal Leg 2 hedge dispatch.
    #[serde(default)]
    pub leg1_passive_fill_notification_delay_ms: u64,
}

impl Track02ExtensionsConfig {
    pub(crate) fn passive_leg1_enabled(&self) -> bool {
        self.leg1_passive_wait_ms > 0 || self.leg1_passive_exit_wait_ms > 0
    }

    pub(crate) fn valid_passive_leg1(&self, primary_first: bool, max_hold_ms: u64) -> bool {
        if !self.leg1_passive_queue_ahead_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.leg1_passive_queue_ahead_fraction)
        {
            return false;
        }
        if !self.passive_leg1_enabled() {
            return self.leg1_early_passive_exit_bp.is_none()
                && self.leg1_passive_cancel_edge_floor_bps.is_none()
                && self.leg1_passive_queue_ahead_fraction == 0.0
                && !self.leg1_passive_cancel_on_partial_fill
                && self.leg1_passive_fill_notification_delay_ms == 0;
        }
        primary_first
            && self.leg1_passive_wait_ms <= max_hold_ms
            && self.leg1_passive_exit_wait_ms <= max_hold_ms
            && (self.leg1_early_passive_exit_bp.is_none() || self.leg1_passive_exit_wait_ms > 0)
            && self.leg1_early_passive_exit_bp.is_none_or(f64::is_finite)
            && self
                .leg1_passive_cancel_edge_floor_bps
                .is_none_or(f64::is_finite)
    }
}

impl Default for Track02ExtensionsConfig {
    fn default() -> Self {
        Self {
            l2_depth_clip: None,
            hybrid_hedge: None,
            hybrid_max_passive_wait_ms: 500,
            funding_carry_exit: None,
            funding_periods_per_day: 24.0,
            funding_period_ms: None,
            leg1_passive_wait_ms: 0,
            leg1_passive_exit_wait_ms: 0,
            leg1_early_passive_exit_bp: None,
            leg1_passive_cancel_edge_floor_bps: None,
            leg1_passive_queue_ahead_fraction: 0.0,
            leg1_passive_cancel_on_partial_fill: false,
            leg1_passive_fill_notification_delay_ms: 0,
        }
    }
}

impl Track02ExtensionsConfig {
    /// Resolve funding cadence into settlement periods per 24h day.
    #[must_use]
    pub fn effective_funding_periods_per_day(&self) -> f64 {
        if let Some(ms) = self.funding_period_ms
            && ms > 0
        {
            return 86_400_000.0 / (ms as f64);
        }
        if self.funding_periods_per_day.is_finite() && self.funding_periods_per_day > 0.0 {
            self.funding_periods_per_day
        } else {
            24.0
        }
    }
}

/// Conservative paired child clip notional cap across both execution legs.
#[must_use]
pub fn cap_paired_clip_notional(
    cfg: L2DepthClipConfig,
    desired_notional_usd: f64,
    leg1_levels: &[DepthLevel],
    leg2_levels: &[DepthLevel],
) -> f64 {
    let sizer = L2DepthClipSizer::new(cfg);
    sizer
        .cap_clip_notional(desired_notional_usd, leg1_levels)
        .min(sizer.cap_clip_notional(desired_notional_usd, leg2_levels))
}

/// Evaluate [`FundingCarryExitDecision`] for an open Track 02 pair using period carry (`BpsPerPeriod`) and holding age.
#[must_use]
pub fn evaluate_track02_carry_exit(
    ext: &Track02ExtensionsConfig,
    carry_bps_per_period: BpsPerPeriod,
    remaining_convergence_bps: f64,
    held_ms: u64,
) -> Option<FundingCarryExitDecision> {
    let carry_cfg = ext.funding_carry_exit?;
    let carry_per_day = carry_bps_per_period.to_per_day(ext.effective_funding_periods_per_day());
    Some(FundingCarryExitDecision::evaluate_typed(
        carry_cfg,
        carry_per_day,
        remaining_convergence_bps,
        held_ms as f64 / 3_600_000.0,
    ))
}

/// Compute net daily funding carry (`bps/day`) from a [`FundingClockSample`], preserving missing data as `None`.
#[must_use]
pub fn compute_pair_daily_carry_bps(
    ext: &Track02ExtensionsConfig,
    funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
    long_primary: bool,
) -> Option<BpsPerDay> {
    let fc = funding_clock?;
    if let (Some(p_day), Some(h_day)) = (fc.primary_daily_carry_bps, fc.hedge_daily_carry_bps) {
        if !p_day.is_finite() || !h_day.is_finite() {
            return None;
        }
        return Some(BpsPerDay(if long_primary {
            h_day - p_day
        } else {
            p_day - h_day
        }));
    }
    if !fc.carry_rates_synchronous
        || !fc.primary_funding_bps_per_period.is_finite()
        || !fc.hedge_funding_bps_per_period.is_finite()
    {
        return None;
    }
    let period_carry = if long_primary {
        fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
    } else {
        fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
    };
    Some(BpsPerPeriod(period_carry).to_per_day(ext.effective_funding_periods_per_day()))
}

/// Evaluate Track 02 carry exit from a [`FundingClockSample`], returning `None` when carry inputs are missing/asynchronous without cadence.
#[must_use]
pub fn evaluate_track02_carry_exit_from_clock(
    ext: &Track02ExtensionsConfig,
    funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
    long_primary: bool,
    remaining_convergence_bps: f64,
    held_ms: u64,
) -> Option<FundingCarryExitDecision> {
    let carry_cfg = ext.funding_carry_exit?;
    let carry_per_day = compute_pair_daily_carry_bps(ext, funding_clock, long_primary)?;
    Some(FundingCarryExitDecision::evaluate_typed(
        carry_cfg,
        carry_per_day,
        remaining_convergence_bps,
        held_ms as f64 / 3_600_000.0,
    ))
}

impl crate::strategy::sequential_basis::EntropyLighterConfig {
    /// Returns `(cancel_threshold_bps, fee_bps)` for resting passive Leg-1 edge supervision.
    pub(crate) fn passive_leg1_cancel_threshold_and_fees(
        &self,
        is_entry: bool,
    ) -> Option<(f64, f64)> {
        let floor = self
            .track02_extensions
            .and_then(|ext| ext.leg1_passive_cancel_edge_floor_bps)?;
        if is_entry {
            return Some((floor, self.passive_leg1_roundtrip_fee_bps()));
        }
        let early = self
            .track02_extensions
            .and_then(|ext| ext.leg1_early_passive_exit_bp);
        let fee_bps = if early.is_some() {
            self.entropy_maker_fee_bps
                .unwrap_or(self.entropy_entry_fee_bps)
                + self.lighter_exit_fee_bps
        } else {
            0.0
        };
        let exit_ref_bp = early.unwrap_or(self.exit_bp);
        Some((exit_ref_bp - floor, fee_bps))
    }
}

#[cfg(test)]
#[path = "track02_allocator_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "track02_allocator_upgrade_tests.rs"]
mod upgrade_tests;
