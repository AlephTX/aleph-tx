//! Isolated Track 02 cross-venue basis allocation, L2 clip sizing, hybrid
//! maker/IOC hedging, and funding-carry vs basis-convergence exit decisions.
//!
//! Operates strictly within Track 02 margin and loss budgets with no cross-track
//! capital or turnover subsidy and no `.unwrap()`/`.expect()` in production paths.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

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

    /// Rank and allocate `available_margin_usd` across `candidates` greedily by edge/IMR.
    #[must_use]
    pub fn allocate(
        &self,
        candidates: &[PairOpportunity],
        available_margin_usd: f64,
    ) -> Vec<QuotaAllocation> {
        if !available_margin_usd.is_finite() || available_margin_usd <= 0.0 {
            return Vec::new();
        }
        let max_symbol_margin = available_margin_usd * self.cfg.max_single_symbol_quota_share;
        let mut scored: Vec<(f64, f64, &PairOpportunity)> = candidates
            .iter()
            .filter_map(|c| {
                if !c.net_expected_edge_bps.is_finite()
                    || !c.requested_notional_usd.is_finite()
                    || !c.base_imr_fraction.is_finite()
                    || c.requested_notional_usd <= 0.0
                    || c.base_imr_fraction <= 0.0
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
                let efficiency = c.net_expected_edge_bps / eff_imr;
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
            let symbol_margin = remaining_margin_by_symbol
                .entry(cand.symbol.as_str())
                .or_insert(max_symbol_margin);
            let desired_margin = cand.requested_notional_usd * eff_imr;
            let alloc_margin = desired_margin.min(*symbol_margin).min(remaining_margin);
            if alloc_margin <= 1e-9 {
                continue;
            }
            let alloc_notional = alloc_margin / eff_imr;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_per_quota_allocator_applies_off_hours_1_5x_imr_and_ranks_fairly() {
        let alloc = EdgePerQuotaAllocator::new(EdgePerQuotaConfig {
            min_net_edge_bps: 1.0,
            off_hours_imr_multiplier: 1.5,
            max_single_symbol_quota_share: 0.60,
        });
        let cands = vec![
            PairOpportunity {
                symbol: "NVDA".into(),
                net_expected_edge_bps: 6.0,
                requested_notional_usd: 1_000.0,
                base_imr_fraction: 0.20,
                is_off_hours: true, // effective IMR = 0.30, edge/IMR = 20.0
            },
            PairOpportunity {
                symbol: "BTC".into(),
                net_expected_edge_bps: 5.0,
                requested_notional_usd: 1_000.0,
                base_imr_fraction: 0.20,
                is_off_hours: false, // effective IMR = 0.20, edge/IMR = 25.0 (wins first!)
            },
        ];
        let res = alloc.allocate(&cands, 400.0);
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].symbol, "BTC");
        assert!((res[0].effective_imr_fraction - 0.20).abs() < 1e-9);
        assert!((res[0].margin_required_usd - 200.0).abs() < 1e-6);
        assert_eq!(res[1].symbol, "NVDA");
        assert!((res[1].effective_imr_fraction - 0.30).abs() < 1e-9);
        let total_margin: f64 = res.iter().map(|r| r.margin_required_usd).sum();
        assert!((total_margin - 400.0).abs() < 1e-6);
    }

    #[test]
    fn edge_per_quota_allocator_shares_symbol_cap_across_opportunities() {
        let first = PairOpportunity {
            symbol: "NVDA".into(),
            net_expected_edge_bps: 8.0,
            requested_notional_usd: 150.0,
            base_imr_fraction: 0.20,
            is_off_hours: false,
        };
        let second = PairOpportunity {
            net_expected_edge_bps: 7.0,
            requested_notional_usd: 1_000.0,
            ..first.clone()
        };
        let third = PairOpportunity {
            net_expected_edge_bps: 6.0,
            ..second.clone()
        };
        let other_symbol = PairOpportunity {
            symbol: "AAPL".into(),
            net_expected_edge_bps: 5.0,
            ..second.clone()
        };
        let result =
            EdgePerQuotaAllocator::default().allocate(&[first, second, third, other_symbol], 100.0);

        assert_eq!(result.len(), 3);
        assert_eq!(result[0].symbol, "NVDA");
        assert_eq!(result[1].symbol, "NVDA");
        assert_eq!(result[2].symbol, "AAPL");
        assert!((result[0].margin_required_usd - 30.0).abs() < 1e-9);
        assert!((result[1].margin_required_usd - 15.0).abs() < 1e-9);
        assert!((result[2].margin_required_usd - 45.0).abs() < 1e-9);
    }

    #[test]
    fn edge_per_quota_allocator_reserves_combined_imr_above_full_notional() {
        let pair = PairOpportunity {
            symbol: "NVDA".into(),
            net_expected_edge_bps: 8.0,
            requested_notional_usd: 100.0,
            base_imr_fraction: 0.80,
            is_off_hours: true,
        };
        let result = EdgePerQuotaAllocator::default().allocate(&[pair], 100.0);

        assert_eq!(result.len(), 1);
        assert!((result[0].effective_imr_fraction - 1.20).abs() < 1e-9);
        assert!((result[0].allocated_notional_usd - 37.50).abs() < 1e-9);
        assert!((result[0].margin_required_usd - 45.0).abs() < 1e-9);
    }

    #[test]
    fn l2_depth_clip_sizer_respects_slippage_and_fraction() {
        let sizer = L2DepthClipSizer::new(L2DepthClipConfig {
            max_slippage_bps: 5.0,
            depth_utilization_fraction: 0.25,
            hard_max_clip_usd: 5_000.0,
        });
        let asks = [
            DepthLevel {
                price: 100.00,
                base_size: 20.0, // $2,000 (0 bps)
            },
            DepthLevel {
                price: 100.04,
                base_size: 20.0, // $2,000.8 (4 bps <= 5 bps)
            },
            DepthLevel {
                price: 100.50,
                base_size: 1_000.0, // 50 bps (> 5 bps -> ignored)
            },
        ];
        // Eligible depth = $4,000.80, 25% cap = $1,000.20
        let capped = sizer.cap_clip_notional(3_000.0, &asks);
        assert!((capped - 1_000.20).abs() < 1e-6);
    }

    #[test]
    fn hybrid_hedge_planner_and_funding_carry_exit_cover_all_regimes() {
        let planner = HybridHedgePlanner::default();
        let calm = planner.plan(1.0, 6.0, 50, 1_000);
        assert!((calm.passive_post_only_base + calm.urgent_ioc_base - 1.0).abs() < 1e-9);
        assert!(calm.passive_post_only_base >= 0.70);

        let expired = planner.plan(4.0, 2.0, 1_000, 1_000);
        assert_eq!(expired.passive_post_only_base, 0.0);
        assert_eq!(expired.urgent_ioc_base, 4.0);

        let cfg = FundingCarryExitConfig::default();
        assert_eq!(
            FundingCarryExitDecision::evaluate(cfg, 4.0, 0.1, 10.0),
            FundingCarryExitDecision::HoldForCarry
        );
        assert_eq!(
            FundingCarryExitDecision::evaluate(cfg, 0.5, 0.2, 10.0),
            FundingCarryExitDecision::PassiveUnwind
        );
        assert_eq!(
            FundingCarryExitDecision::evaluate(cfg, -5.0, 3.0, 2.0),
            FundingCarryExitDecision::UrgentFlatten
        );
        assert_eq!(
            FundingCarryExitDecision::evaluate(cfg, 3.0, 1.0, 72.0),
            FundingCarryExitDecision::PassiveUnwind
        );
        // Legacy default holds when convergence is incomplete and carry is below min_carry.
        assert_eq!(
            FundingCarryExitDecision::evaluate(cfg, 0.0, 2.0, 1.0),
            FundingCarryExitDecision::HoldForCarry
        );
        // Decoupled mode allows BasisCore exits to unwind when carry is below min_carry.
        let decoupled = FundingCarryExitConfig {
            hold_until_convergence_complete: false,
            ..cfg
        };
        assert_eq!(
            FundingCarryExitDecision::evaluate(decoupled, 0.0, 2.0, 1.0),
            FundingCarryExitDecision::PassiveUnwind
        );
        assert_eq!(
            FundingCarryExitDecision::evaluate(decoupled, 3.0, 2.0, 1.0),
            FundingCarryExitDecision::HoldForCarry
        );
    }

    #[test]
    fn carry_exit_hourly_period_converts_to_daily_hold_and_flatten() {
        let ext_1h = Track02ExtensionsConfig {
            funding_carry_exit: Some(FundingCarryExitConfig {
                min_carry_bps_per_day: 5.0,
                convergence_complete_bps: 0.4,
                adverse_carry_flatten_bps_per_day: -3.0,
                max_hold_hours: 72.0,
                hold_until_convergence_complete: false,
            }),
            funding_periods_per_day: 24.0,
            ..Track02ExtensionsConfig::default()
        };
        // +0.25 bps/hr * 24 = +6.0 bps/day >= 5.0 -> HoldForCarry
        assert_eq!(
            evaluate_track02_carry_exit(&ext_1h, BpsPerPeriod(0.25), 0.1, 3_600_000),
            Some(FundingCarryExitDecision::HoldForCarry)
        );
        // -0.20 bps/hr * 24 = -4.8 bps/day <= -3.0 -> UrgentFlatten
        assert_eq!(
            evaluate_track02_carry_exit(&ext_1h, BpsPerPeriod(-0.20), 0.1, 3_600_000),
            Some(FundingCarryExitDecision::UrgentFlatten)
        );
        // 8h settlement (28_800_000 ms => 3 periods/day): +0.25 bps/8h = +0.75 bps/day -> PassiveUnwind;
        // +2.0 bps/8h = +6.0 bps/day -> HoldForCarry.
        let ext_8h = Track02ExtensionsConfig {
            funding_period_ms: Some(28_800_000),
            ..ext_1h
        };
        assert_eq!(
            evaluate_track02_carry_exit(&ext_8h, BpsPerPeriod(0.25), 0.1, 3_600_000),
            Some(FundingCarryExitDecision::PassiveUnwind)
        );
        assert_eq!(
            evaluate_track02_carry_exit(&ext_8h, BpsPerPeriod(2.0), 0.1, 3_600_000),
            Some(FundingCarryExitDecision::HoldForCarry)
        );
    }
}
