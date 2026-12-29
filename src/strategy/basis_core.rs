//! Venue-agnostic cross-venue basis arbitrage state machine (`S2 / S3` core).
//!
//! Contains ZERO dependencies on `crate::exchanges::*`. Operates strictly on
//! [`NormalizedLegBook`] / [`NormalizedBookSnapshot`], dual-clock freshness bounds,
//! exact shared-grid LCM quantization, causal persistence, Leung–Li entry caps,
//! optional [`KalmanBasisFilter`], reference-oracle entry gating, and surviving-leg
//! `reduce_only` ADL recovery ([`evaluate_adl_delta_breaker`]).

use crate::daily_loss::DailyLossGuard;
use crate::shm_book::NormalizedBookSnapshot;
use crate::strategy::kalman_basis::{
    KalmanBasisConfig, KalmanBasisFilter, KalmanBasisSnapshot, MakerEntrySide, SessionRegime,
};
use crate::strategy::tail_risk::{
    AdlDeltaAction, AdlDeltaBreakerConfig, NetDeltaSnapshot, PairedLeg, TailRiskAction,
    evaluate_adl_delta_breaker,
};
use crate::strategy::venue_guards::{
    MultiOraclePolicy, ReferenceOracleSample, evaluate_multi_source_oracle_median,
    evaluate_reference_oracle_divergence_bps,
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Duration as ChronoDuration, NaiveDate, Timelike, Weekday};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[path = "basis_core_entry.rs"]
mod entry_persistence;

#[path = "basis_core_exit.rs"]
pub(crate) mod exit_sizing;

#[path = "basis_core_residual.rs"]
mod residual;

#[path = "basis_core_residual_p0.rs"]
mod residual_p0;

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn decimal_from_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    Decimal::from_f64_retain(value)
}

fn protective_limit(touch_px: Decimal, is_buy: bool, slippage_bps: f64) -> Option<Decimal> {
    let slip = decimal_from_f64(slippage_bps / 10_000.0)?;
    let mult = if is_buy {
        Decimal::ONE + slip
    } else {
        Decimal::ONE - slip
    };
    let px = touch_px.checked_mul(mult)?;
    (px > Decimal::ZERO).then_some(px)
}

/// Floor a positive quantity onto `step_size` (`Decimal`) cleanly.
pub fn quantize_step_qty(raw_qty: Decimal, step_size: Decimal) -> Result<Decimal> {
    ensure!(
        raw_qty > Decimal::ZERO && step_size > Decimal::ZERO,
        "raw_qty and step_size must be > 0"
    );
    let units = (raw_qty / step_size)
        .round_dp_with_strategy(0, RoundingStrategy::ToZero)
        .max(Decimal::ZERO);
    Ok((units * step_size).normalize())
}

/// Compute the exact common LCM lot step of two arbitrary positive decimal step sizes.
pub(crate) fn shared_step_lcm(primary_step: Decimal, hedge_step: Decimal) -> Result<Decimal> {
    ensure!(
        primary_step > Decimal::ZERO && hedge_step > Decimal::ZERO,
        "invalid quantization parameters"
    );
    let p_norm = primary_step.normalize();
    let h_norm = hedge_step.normalize();
    let scale = p_norm.scale().max(h_norm.scale());
    ensure!(scale <= 12, "step size precision exceeds 12 decimal places");
    let pow10 = 10_i128.checked_pow(scale).context("step scale overflow")?;
    let pow10_dec = Decimal::from_i128_with_scale(pow10, 0);

    let p_scaled = (p_norm * pow10_dec).normalize();
    ensure!(
        p_scaled.fract().is_zero() && p_scaled > Decimal::ZERO,
        "primary_step {primary_step} cannot be represented cleanly at scale {scale}"
    );
    let h_scaled = (h_norm * pow10_dec).normalize();
    ensure!(
        h_scaled.fract().is_zero() && h_scaled > Decimal::ZERO,
        "hedge_step {hedge_step} cannot be represented cleanly at scale {scale}"
    );

    let p_ticks = u128::try_from(p_scaled.mantissa()).context("primary step ticks overflow")?;
    let h_ticks = u128::try_from(h_scaled.mantissa()).context("hedge step ticks overflow")?;
    let g = gcd_u128(p_ticks, h_ticks);
    let lcm_ticks = (p_ticks / g)
        .checked_mul(h_ticks)
        .context("shared step LCM overflow")?;
    let lcm_i128 = i128::try_from(lcm_ticks).context("shared step exceeds Decimal range")?;
    Ok(Decimal::from_i128_with_scale(lcm_i128, scale).normalize())
}

/// Quantize `raw_qty` down onto the exact common LCM grid of two arbitrary decimal lot steps.
pub fn quantize_shared_step_qty(
    raw_qty: Decimal,
    primary_step: Decimal,
    hedge_step: Decimal,
) -> Result<Decimal> {
    ensure!(
        raw_qty > Decimal::ZERO && primary_step > Decimal::ZERO && hedge_step > Decimal::ZERO,
        "invalid quantization parameters"
    );
    let p_norm = primary_step.normalize();
    let h_norm = hedge_step.normalize();
    let shared_step = shared_step_lcm(primary_step, hedge_step)?;

    let units = (raw_qty / shared_step)
        .round_dp_with_strategy(0, RoundingStrategy::ToZero)
        .max(Decimal::ZERO);
    let q = (units * shared_step).normalize();
    if q > Decimal::ZERO {
        ensure!(
            (q % p_norm).is_zero(),
            "quantized qty {q} is not a multiple of primary_step {primary_step}"
        );
        ensure!(
            (q % h_norm).is_zero(),
            "quantized qty {q} is not a multiple of hedge_step {hedge_step}"
        );
    }
    Ok(q)
}

/// Venue-agnostic normalized book for one leg keeping source & local receipt clocks distinct.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedLegBook {
    pub source_ms: u64,
    pub receipt_ms: u64,
    pub bid_px: Decimal,
    pub bid_sz: Decimal,
    pub ask_px: Decimal,
    pub ask_sz: Decimal,
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
}

impl NormalizedLegBook {
    pub fn from_l1(
        source_ms: u64,
        receipt_ms: u64,
        bid_px: Decimal,
        bid_sz: Decimal,
        ask_px: Decimal,
        ask_sz: Decimal,
    ) -> Result<Self> {
        ensure!(
            source_ms > 0
                && receipt_ms > 0
                && bid_px > Decimal::ZERO
                && ask_px > bid_px
                && bid_sz > Decimal::ZERO
                && ask_sz > Decimal::ZERO,
            "invalid NormalizedLegBook L1 snapshot"
        );
        Ok(Self {
            source_ms,
            receipt_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids: vec![(bid_px, bid_sz)],
            asks: vec![(ask_px, ask_sz)],
        })
    }

    pub fn visible_size_within_limit(&self, is_buy: bool, limit_price: Decimal) -> Decimal {
        let levels = if is_buy { &self.asks } else { &self.bids };
        if levels.is_empty() {
            let (touch, touch_sz) = if is_buy {
                (self.ask_px, self.ask_sz)
            } else {
                (self.bid_px, self.bid_sz)
            };
            let within = if is_buy {
                touch <= limit_price
            } else {
                touch >= limit_price
            };
            return if touch > Decimal::ZERO && touch_sz > Decimal::ZERO && within {
                touch_sz
            } else {
                Decimal::ZERO
            };
        }
        let mut total = Decimal::ZERO;
        for &(px, sz) in levels {
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                continue;
            }
            let ok = if is_buy {
                px <= limit_price
            } else {
                px >= limit_price
            };
            if !ok {
                break;
            }
            total = total.saturating_add(sz);
        }
        total
    }

    /// Volume-weighted average execution price for filling `qty` across displayed levels
    /// within `limit_price`, returning `None` if depth within `limit_price` is `< qty`.
    pub fn vwap_within_limit(
        &self,
        is_buy: bool,
        limit_price: Decimal,
        qty: Decimal,
    ) -> Option<Decimal> {
        if qty <= Decimal::ZERO {
            return None;
        }
        let levels = if is_buy { &self.asks } else { &self.bids };
        if levels.is_empty() {
            let (touch, touch_sz) = if is_buy {
                (self.ask_px, self.ask_sz)
            } else {
                (self.bid_px, self.bid_sz)
            };
            let within = if is_buy {
                touch <= limit_price
            } else {
                touch >= limit_price
            };
            return (touch > Decimal::ZERO && touch_sz >= qty && within).then_some(touch);
        }
        let mut remaining = qty;
        let mut notional = Decimal::ZERO;
        let mut consumed_levels = 0usize;
        for &(px, sz) in levels {
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                continue;
            }
            let ok = if is_buy {
                px <= limit_price
            } else {
                px >= limit_price
            };
            if !ok {
                break;
            }
            let take = remaining.min(sz);
            consumed_levels += 1;
            if consumed_levels == 1 && take == qty {
                return Some(px);
            }
            notional = notional.checked_add(take.checked_mul(px)?)?;
            remaining -= take;
            if remaining.is_zero() {
                return notional.checked_div(qty);
            }
        }
        None
    }
}

impl TryFrom<&NormalizedBookSnapshot> for NormalizedLegBook {
    type Error = anyhow::Error;

    /// Fail closed unless an independent `feeder_receipt_ms` is present (never alias `source_ms`).
    fn try_from(snap: &NormalizedBookSnapshot) -> Result<Self> {
        let receipt_ms = snap
            .feeder_receipt_ms
            .context("NormalizedBookSnapshot missing independent feeder_receipt_ms")?;
        ensure!(
            snap.source_ms > 0
                && receipt_ms > 0
                && snap.bid_px > Decimal::ZERO
                && snap.ask_px > snap.bid_px
                && snap.bid_sz > Decimal::ZERO
                && snap.ask_sz > Decimal::ZERO,
            "invalid NormalizedBookSnapshot fields"
        );
        Ok(Self {
            source_ms: snap.source_ms,
            receipt_ms,
            bid_px: snap.bid_px,
            bid_sz: snap.bid_sz,
            ask_px: snap.ask_px,
            ask_sz: snap.ask_sz,
            bids: snap.bids.to_vec(),
            asks: snap.asks.to_vec(),
        })
    }
}

/// Residual imbalance / ADL recovery policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ResidualRecoveryPolicy {
    /// Classic partial-fill mode: neutralize net delta on the liquid hedge venue.
    PreferHedgeVenue,
    /// ADL-safe mode: honor [`evaluate_adl_delta_breaker`] and reduce whichever surviving
    /// leg maintains strict `reduce_only = true` (even if that means unwinding `Primary`).
    #[default]
    PreferReduceOnlySurvivingLeg,
}

/// Venue-agnostic per-pair lot and notional constraints.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BasisLegConstraints {
    pub primary_step_size: Decimal,
    pub primary_min_order_size: Decimal,
    pub primary_min_order_notional_usd: f64,
    #[serde(default)]
    pub primary_full_close_min_size_exempt: bool,
    pub hedge_step_size: Decimal,
    pub hedge_min_order_size: Decimal,
    pub hedge_min_order_notional_usd: f64,
    #[serde(default)]
    pub hedge_full_close_min_size_exempt: bool,
}

impl Default for BasisLegConstraints {
    fn default() -> Self {
        Self {
            primary_step_size: Decimal::new(1, 4),
            primary_min_order_size: Decimal::new(1, 3),
            primary_min_order_notional_usd: 5.0,
            primary_full_close_min_size_exempt: false,
            hedge_step_size: Decimal::new(1, 2),
            hedge_min_order_size: Decimal::new(1, 2),
            hedge_min_order_notional_usd: 10.0,
            hedge_full_close_min_size_exempt: false,
        }
    }
}

impl BasisLegConstraints {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.primary_step_size > Decimal::ZERO
                && self.primary_min_order_size >= self.primary_step_size
                && self.hedge_step_size > Decimal::ZERO
                && self.hedge_min_order_size >= self.hedge_step_size,
            "leg step sizes and minimum order sizes must be positive"
        );
        ensure!(
            self.primary_min_order_notional_usd.is_finite()
                && self.primary_min_order_notional_usd >= 0.0
                && self.hedge_min_order_notional_usd.is_finite()
                && self.hedge_min_order_notional_usd >= 0.0,
            "minimum order notionals must be finite and >= 0"
        );
        Ok(())
    }

    pub fn min_entry_notional_usd(&self) -> f64 {
        self.primary_min_order_notional_usd
            .max(self.hedge_min_order_notional_usd)
    }
}

fn default_require_reference_oracle_for_entry() -> bool {
    true
}

fn default_take_fraction() -> f64 {
    0.5
}

fn nth_sunday_of_month(year: i32, month: u32, nth: u32) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid first day of month");
    let offset =
        (7 + Weekday::Sun.num_days_from_monday() - first.weekday().num_days_from_monday()) % 7;
    first + ChronoDuration::days(i64::from(offset) + 7 * i64::from(nth - 1))
}

/// Determine US equity/perp [`SessionRegime`] dynamically from a UTC Unix timestamp in ms,
/// accounting for US Eastern Time (EST/EDT DST transitions) and weekends.
pub fn session_regime_at(now_ms: u64) -> SessionRegime {
    let Ok(secs) = i64::try_from(now_ms / 1_000) else {
        return SessionRegime::OffHours;
    };
    let Some(utc_dt) = chrono::DateTime::from_timestamp(secs, 0) else {
        return SessionRegime::OffHours;
    };
    let utc_naive = utc_dt.naive_utc();
    let year = utc_naive.year();
    // US DST: 2nd Sunday in March at 02:00 EST (07:00 UTC) .. 1st Sunday in November at 02:00 EDT (06:00 UTC).
    let dst_start = nth_sunday_of_month(year, 3, 2)
        .and_hms_opt(7, 0, 0)
        .expect("valid DST start");
    let dst_end = nth_sunday_of_month(year, 11, 1)
        .and_hms_opt(6, 0, 0)
        .expect("valid DST end");
    let et_offset_hours = if utc_naive >= dst_start && utc_naive < dst_end {
        -4
    } else {
        -5
    };
    let et = utc_naive + ChronoDuration::hours(et_offset_hours);
    if matches!(et.weekday(), Weekday::Sat | Weekday::Sun) {
        return SessionRegime::OffHours;
    }
    let minute_of_day = et.hour() * 60 + et.minute();
    if (240..570).contains(&minute_of_day) {
        SessionRegime::PreMarket
    } else if (570..960).contains(&minute_of_day) {
        SessionRegime::UsRth
    } else if (960..1200).contains(&minute_of_day) {
        SessionRegime::PostMarket
    } else {
        SessionRegime::OffHours
    }
}

/// Output of [`plan_arb`] across fee-filtered L2 levels and `take_fraction` scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanArbResult {
    pub matched_profitable_qty: Decimal,
    pub scaled_qty: Decimal,
    pub worst_primary_px: Decimal,
    pub worst_hedge_px: Decimal,
}

/// Walk L2 depth across both legs within protective price bounds, accumulating matched size
/// only across levels whose marginal edge clears `req_edge_bp` (which already includes all 4
/// legs' fees and ladder/spread hurdles), then scale executable depth by `take_fraction` (e.g. `0.5`).
pub fn plan_arb(
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    direction_primary_buy: bool,
    req_edge_bp: f64,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    take_fraction: f64,
) -> Option<PlanArbResult> {
    if !req_edge_bp.is_finite()
        || !take_fraction.is_finite()
        || take_fraction <= 0.0
        || take_fraction > 1.0
    {
        return None;
    }
    let frac_dec = decimal_from_f64(take_fraction)?;
    let p_fallback = if direction_primary_buy {
        [(primary.ask_px, primary.ask_sz)]
    } else {
        [(primary.bid_px, primary.bid_sz)]
    };
    let h_fallback = if direction_primary_buy {
        [(hedge.bid_px, hedge.bid_sz)]
    } else {
        [(hedge.ask_px, hedge.ask_sz)]
    };
    let p_levels: &[(Decimal, Decimal)] = if direction_primary_buy {
        if primary.asks.is_empty() {
            &p_fallback
        } else {
            &primary.asks
        }
    } else if primary.bids.is_empty() {
        &p_fallback
    } else {
        &primary.bids
    };
    let h_levels: &[(Decimal, Decimal)] = if direction_primary_buy {
        if hedge.bids.is_empty() {
            &h_fallback
        } else {
            &hedge.bids
        }
    } else if hedge.asks.is_empty() {
        &h_fallback
    } else {
        &hedge.asks
    };

    let mut pi = 0usize;
    let mut hi = 0usize;
    let mut p_rem = Decimal::ZERO;
    let mut h_rem = Decimal::ZERO;
    let mut matched_profitable_qty = Decimal::ZERO;
    let mut worst_primary_px = Decimal::ZERO;
    let mut worst_hedge_px = Decimal::ZERO;

    loop {
        while p_rem <= Decimal::ZERO && pi < p_levels.len() {
            let (px, sz) = p_levels[pi];
            pi += 1;
            if px > Decimal::ZERO && sz > Decimal::ZERO {
                let ok = if direction_primary_buy {
                    px <= primary_limit_px
                } else {
                    px >= primary_limit_px
                };
                if !ok {
                    pi = p_levels.len();
                    break;
                }
                p_rem = sz;
                worst_primary_px = px;
            }
        }
        while h_rem <= Decimal::ZERO && hi < h_levels.len() {
            let (px, sz) = h_levels[hi];
            hi += 1;
            if px > Decimal::ZERO && sz > Decimal::ZERO {
                let ok = if !direction_primary_buy {
                    px <= hedge_limit_px
                } else {
                    px >= hedge_limit_px
                };
                if !ok {
                    hi = h_levels.len();
                    break;
                }
                h_rem = sz;
                worst_hedge_px = px;
            }
        }
        if p_rem <= Decimal::ZERO || h_rem <= Decimal::ZERO {
            break;
        }
        let Some(p_f) = worst_primary_px.to_f64() else {
            break;
        };
        let Some(h_f) = worst_hedge_px.to_f64() else {
            break;
        };
        if p_f <= 0.0 || h_f <= 0.0 {
            break;
        }
        let marginal_edge_bp = if direction_primary_buy {
            (h_f / p_f - 1.0) * 1e4
        } else {
            (p_f / h_f - 1.0) * 1e4
        };
        if !marginal_edge_bp.is_finite() || marginal_edge_bp < req_edge_bp {
            break;
        }
        let take = p_rem.min(h_rem);
        matched_profitable_qty = matched_profitable_qty.saturating_add(take);
        p_rem -= take;
        h_rem -= take;
    }

    if matched_profitable_qty <= Decimal::ZERO {
        return None;
    }
    let scaled_qty = matched_profitable_qty * frac_dec;
    Some(PlanArbResult {
        matched_profitable_qty,
        scaled_qty,
        worst_primary_px,
        worst_hedge_px,
    })
}

fn default_carry_sync() -> bool {
    true
}

/// Cross-venue funding settlement clock (`next_settlement_ms` cashflows + per-leg daily carry).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FundingClockSample {
    pub next_settlement_ms: u64,
    pub primary_funding_bps_per_period: f64,
    pub hedge_funding_bps_per_period: f64,
    #[serde(default)]
    pub primary_daily_carry_bps: Option<f64>,
    #[serde(default)]
    pub hedge_daily_carry_bps: Option<f64>,
    #[serde(default = "default_carry_sync")]
    pub carry_rates_synchronous: bool,
}

impl Default for FundingClockSample {
    fn default() -> Self {
        Self {
            next_settlement_ms: 0,
            primary_funding_bps_per_period: 0.0,
            hedge_funding_bps_per_period: 0.0,
            primary_daily_carry_bps: None,
            hedge_daily_carry_bps: None,
            carry_rates_synchronous: true,
        }
    }
}

/// Funding settlement blackout & exit-threshold adjustment config. Default `enabled = false`.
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
}

impl Default for FundingSettlementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pre_settlement_blackout_ms: 120_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 0.5,
            max_exit_bp_adjust: 5.0,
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
        Ok(())
    }
}

/// Rolling hedge-leg RTT latency budget & adaptive entry slippage/clip config. Default `enabled = false`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LatencyBudgetConfig {
    pub enabled: bool,
    pub window_samples: usize,
    /// Target p95 RTT (`ms`) above which entry clip starts tapering.
    pub target_rtt_ms: f64,
    /// Hard p95 RTT budget (`ms`) above which new entries are paused (exits remain open).
    pub max_entry_rtt_ms: f64,
    /// Volatility drift multiplier for adaptive hedge-window slippage (`>= 0`).
    pub vol_drift_k: f64,
    /// Upper cap on effective entry slippage buffer (`bps`).
    pub max_slippage_bps: f64,
    /// Minimum entry clip multiplier at `p95_rtt >= max_entry_rtt_ms` (`(0, 1]`).
    pub min_clip_scale: f64,
}

impl Default for LatencyBudgetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            window_samples: 32,
            target_rtt_ms: 50.0,
            max_entry_rtt_ms: 250.0,
            vol_drift_k: 1.5,
            max_slippage_bps: 25.0,
            min_clip_scale: 0.25,
        }
    }
}

impl LatencyBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.window_samples >= 1 && self.window_samples <= 1024,
            "latency_budget.window_samples must be in [1, 1024]"
        );
        ensure!(
            self.target_rtt_ms.is_finite()
                && self.max_entry_rtt_ms.is_finite()
                && self.target_rtt_ms > 0.0
                && self.max_entry_rtt_ms >= self.target_rtt_ms,
            "latency_budget requires 0 < target_rtt_ms <= max_entry_rtt_ms"
        );
        ensure!(
            self.vol_drift_k.is_finite() && self.vol_drift_k >= 0.0,
            "latency_budget.vol_drift_k must be finite and >= 0"
        );
        ensure!(
            self.max_slippage_bps.is_finite()
                && self.max_slippage_bps > 0.0
                && self.max_slippage_bps <= 100.0,
            "latency_budget.max_slippage_bps must be in (0, 100]"
        );
        ensure!(
            self.min_clip_scale.is_finite()
                && self.min_clip_scale > 0.0
                && self.min_clip_scale <= 1.0,
            "latency_budget.min_clip_scale must be finite and in (0, 1]"
        );
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct RollingRttTracker {
    cap: usize,
    samples: VecDeque<f64>,
}

impl RollingRttTracker {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            samples: VecDeque::with_capacity(cap.min(256)),
        }
    }

    fn push(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        if self.samples.len() == self.cap {
            self.samples.pop_front();
        }
        self.samples.push_back(rtt_ms);
    }

    fn p95_ms(&self) -> Option<f64> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = self.samples.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() * 95).saturating_sub(1)) / 100;
        sorted.get(idx).copied()
    }
}

/// Session-specific hurdle parameters promoted into [`BasisCoreConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisSessionBandParams {
    pub entry_bp: f64,
    pub exit_bp: f64,
    pub max_entry_bp: f64,
    pub slippage_bps: f64,
    /// Optional session-specific causal persistence override (`None` inherits `BasisCoreConfig::persist_ms`).
    pub persist_ms: Option<u64>,
}

impl Default for BasisSessionBandParams {
    fn default() -> Self {
        Self {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            slippage_bps: 8.0,
            persist_ms: None,
        }
    }
}

impl BasisSessionBandParams {
    pub fn validate(&self, label: &str) -> Result<()> {
        ensure!(
            self.entry_bp.is_finite()
                && self.exit_bp.is_finite()
                && self.max_entry_bp.is_finite()
                && self.entry_bp > 0.0
                && self.max_entry_bp > self.entry_bp,
            "session_bands.{label} requires finite 0 < entry_bp < max_entry_bp"
        );
        ensure!(
            self.slippage_bps.is_finite() && self.slippage_bps > 0.0 && self.slippage_bps <= 100.0,
            "session_bands.{label}.slippage_bps must be in (0, 100]"
        );
        Ok(())
    }
}

/// Session-aware entry/exit band hurdles covering `US_RTH` and Non-RTH regimes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisSessionBandsConfig {
    pub enabled: bool,
    pub us_rth: BasisSessionBandParams,
    pub non_rth: BasisSessionBandParams,
}

impl Default for BasisSessionBandsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            us_rth: BasisSessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 30.0,
                slippage_bps: 8.0,
                persist_ms: None,
            },
            non_rth: BasisSessionBandParams {
                entry_bp: 8.0,
                exit_bp: 0.5,
                max_entry_bp: 40.0,
                slippage_bps: 10.0,
                persist_ms: None,
            },
        }
    }
}

impl BasisSessionBandsConfig {
    pub fn validate(&self) -> Result<()> {
        self.us_rth.validate("us_rth")?;
        self.non_rth.validate("non_rth")?;
        Ok(())
    }

    #[inline]
    pub fn active_band(&self, regime: SessionRegime) -> BasisSessionBandParams {
        match regime {
            SessionRegime::UsRth => self.us_rth,
            SessionRegime::PreMarket | SessionRegime::PostMarket | SessionRegime::OffHours => {
                self.non_rth
            }
        }
    }
}

/// Causal entry-only adverse-selection, freshness, spread, and hedge jump velocity guard.
///
/// Strictly enforced ONLY on Priority 2 new entries — Priority 0 unplanned residuals and
/// Priority 1 paired exits remain permanently exempt so risk reduction is never blocked.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisToxicityGuardConfig {
    pub enabled: bool,
    /// Entry-only max receipt age for primary leg (`ms`, `0` disables).
    pub max_entry_primary_age_ms: u64,
    /// Entry-only max receipt age for hedge leg (`ms`, `0` disables).
    pub max_entry_hedge_age_ms: u64,
    /// Entry-only ceiling on combined L1 spread sum across both legs (`bps`, `0.0` disables).
    pub max_entry_combined_spread_bps: f64,
    /// Trailing causal window (`ms`) for hedge mid velocity check (`0` disables velocity check).
    pub jump_window_ms: u64,
    /// Entry-only ceiling on peak-to-trough hedge mid move inside `jump_window_ms` (`bps`, `0.0` disables).
    pub max_hedge_abs_move_bps: f64,
}

impl Default for BasisToxicityGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entry_primary_age_ms: 0,
            max_entry_hedge_age_ms: 0,
            max_entry_combined_spread_bps: 0.0,
            jump_window_ms: 3_000,
            max_hedge_abs_move_bps: 0.0,
        }
    }
}

impl BasisToxicityGuardConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_entry_combined_spread_bps.is_finite()
                && self.max_entry_combined_spread_bps >= 0.0,
            "toxicity_guard.max_entry_combined_spread_bps must be finite and >= 0"
        );
        ensure!(
            self.max_hedge_abs_move_bps.is_finite() && self.max_hedge_abs_move_bps >= 0.0,
            "toxicity_guard.max_hedge_abs_move_bps must be finite and >= 0"
        );
        Ok(())
    }
}

/// Optional real-time funding, oracle, latency, and entry eligibility context for [`BasisCoreEngine`].
#[derive(Debug, Clone, Copy, Default)]
pub struct BasisMarketContext<'a> {
    pub funding_clock: Option<FundingClockSample>,
    pub reference_oracles: Option<&'a [ReferenceOracleSample]>,
    pub hedge_rtt_ms: Option<f64>,
    pub realized_vol_bps_per_sqrt_s: Option<f64>,
    pub session_regime_override: Option<SessionRegime>,
    /// External entry gate that clears entry persistence while leaving risk reductions available.
    pub entry_block_reason: Option<&'static str>,
    /// External oracle gate (dual-leg divergence, inter-oracle conflict, or invalid oracle clock)
    /// that clears entry persistence and increments `counters.oracle_blocked_entries`.
    pub oracle_entry_block_reason: Option<&'static str>,
    /// Quote-admission gate (e.g. time regression, same-ms conflict, or duplicate original-receipt
    /// expiry) that short-circuits new entries and non-timeout refresh checks while preserving
    /// Priority 0/1 emergency reductions and timeout exits.
    pub quote_block_reason: Option<&'static str>,
    pub exit_refresh_quotes_ordered: bool,
    /// True when the hedge quote alone failed order/freshness validation so `hedge_mid_history`
    /// must not ingest it (primary-only blocks keep valid hedge samples flowing).
    pub hedge_quote_blocked: bool,
    /// Candidate original receipt times for post-trade refresh and entry toxicity-age checks.
    pub primary_entry_receipt_ms: Option<u64>,
    pub hedge_entry_receipt_ms: Option<u64>,
    /// Conservative retained hedge valuation floor (`> hedge.mid_px_upper()`) for entry clip sizing.
    pub hedge_valuation_floor_px: Option<Decimal>,
    /// True when cross-stablecoin FX scaling failed and degraded to `1:1` solely for native-price
    /// Priority 0 emergency reduction; Priority 1/2 paired-basis logic must never execute on it.
    pub corrupt_fx_fallback: bool,
}

/// Venue-agnostic cross-venue basis arbitrage configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasisCoreConfig {
    pub primary_venue_id: String,
    pub hedge_venue_id: String,
    pub entry_bp: f64,
    pub exit_bp: f64,
    pub max_entry_bp: f64,
    pub persist_ms: u64,
    pub post_trade_refresh_lock: bool,
    pub clip_usd: f64,
    pub max_notional_usd: f64,
    pub max_order_usd: f64,
    pub max_total_notional_usd: f64,
    pub ladder_floor_frac: f64,
    pub ladder_scale_bps: f64,
    pub ladder_convex_power: f64,
    pub max_hold_ms: u64,
    pub max_primary_book_age_ms: u64,
    pub max_hedge_book_age_ms: u64,
    pub max_venue_clock_skew_ms: u64,
    pub slippage_bps: f64,
    pub max_oracle_divergence_bps: f64,
    #[serde(default = "default_require_reference_oracle_for_entry")]
    pub require_reference_oracle_for_entry: bool,
    #[serde(default)]
    pub residual_policy: ResidualRecoveryPolicy,
    #[serde(default)]
    pub adl_delta_breaker: AdlDeltaBreakerConfig,
    #[serde(default)]
    pub kalman_basis: Option<KalmanBasisConfig>,
    #[serde(default)]
    pub funding_settlement: FundingSettlementConfig,
    #[serde(default)]
    pub multi_oracle: Option<MultiOraclePolicy>,
    #[serde(default)]
    pub latency_budget: LatencyBudgetConfig,
    /// Optional entry hurdle surcharge proportional to simultaneous top-of-book spread sum (`>= 0.0`).
    #[serde(default)]
    pub spread_cost_entry_coeff: f64,
    /// Explicit 4-leg taker fees in bps (zero rebate).
    #[serde(default)]
    pub primary_entry_fee_bps: f64,
    #[serde(default)]
    pub primary_exit_fee_bps: f64,
    #[serde(default)]
    pub hedge_entry_fee_bps: f64,
    #[serde(default)]
    pub hedge_exit_fee_bps: f64,
    #[serde(default)]
    pub fee_rebate_bps: f64,
    /// Fraction of fee-filtered profitable L2 depth to consume per entry (`(0.0, 1.0]`, default `0.5`).
    #[serde(default = "default_take_fraction")]
    pub take_fraction: f64,
    /// Optional dynamic session-band hurdles (`US_RTH` vs Non-RTH). Default `None`.
    #[serde(default)]
    pub session_bands: Option<BasisSessionBandsConfig>,
    /// Causal entry-only freshness, spread, and jump velocity guard. Default disabled.
    #[serde(default)]
    pub toxicity_guard: BasisToxicityGuardConfig,
}

impl BasisCoreConfig {
    /// Total 4-leg round-trip taker fee hurdle in bps with zero rebate credit.
    pub fn total_roundtrip_fee_bps(&self) -> f64 {
        self.primary_entry_fee_bps
            + self.primary_exit_fee_bps
            + self.hedge_entry_fee_bps
            + self.hedge_exit_fee_bps
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.primary_venue_id.trim().is_empty()
                && !self.hedge_venue_id.trim().is_empty()
                && self.primary_venue_id != self.hedge_venue_id,
            "primary_venue_id and hedge_venue_id must be distinct non-empty strings"
        );
        ensure!(
            self.entry_bp.is_finite()
                && self.exit_bp.is_finite()
                && self.max_entry_bp.is_finite()
                && self.entry_bp > 0.0
                && self.max_entry_bp > self.entry_bp,
            "require finite 0 < entry_bp < max_entry_bp"
        );
        ensure!(
            self.clip_usd.is_finite()
                && self.max_notional_usd.is_finite()
                && self.max_order_usd.is_finite()
                && self.max_total_notional_usd.is_finite()
                && self.clip_usd > 0.0
                && self.max_order_usd > 0.0
                && self.max_notional_usd >= self.clip_usd
                && self.max_total_notional_usd >= self.max_order_usd.min(self.clip_usd),
            "invalid basis clip or notional bounds"
        );
        ensure!(
            self.ladder_floor_frac.is_finite()
                && (0.0..1.0).contains(&self.ladder_floor_frac)
                && self.ladder_scale_bps.is_finite()
                && self.ladder_scale_bps >= 0.0
                && self.ladder_convex_power.is_finite()
                && self.ladder_convex_power >= 1.0,
            "invalid asymmetric ladder parameters"
        );
        ensure!(
            self.max_hold_ms >= 60_000
                && self.max_primary_book_age_ms > 0
                && self.max_hedge_book_age_ms > 0
                && self.max_venue_clock_skew_ms <= 30_000,
            "invalid hold, freshness, or clock-skew timing bounds"
        );
        ensure!(
            self.slippage_bps.is_finite() && self.slippage_bps > 0.0 && self.slippage_bps <= 100.0,
            "slippage_bps must be in (0, 100]"
        );
        ensure!(
            self.max_oracle_divergence_bps.is_finite() && self.max_oracle_divergence_bps > 0.0,
            "max_oracle_divergence_bps must be finite and > 0"
        );
        self.adl_delta_breaker.validate()?;
        if let Some(kalman) = &self.kalman_basis {
            kalman.validate()?;
        }
        self.funding_settlement.validate()?;
        if let Some(multi) = &self.multi_oracle {
            multi.validate()?;
        }
        self.latency_budget.validate()?;
        if self.latency_budget.enabled {
            ensure!(
                self.latency_budget.max_slippage_bps >= self.slippage_bps,
                "latency_budget.max_slippage_bps ({}) must be >= slippage_bps ({})",
                self.latency_budget.max_slippage_bps,
                self.slippage_bps
            );
        }
        ensure!(
            self.spread_cost_entry_coeff.is_finite()
                && self.spread_cost_entry_coeff >= 0.0
                && self.spread_cost_entry_coeff <= 5.0,
            "spread_cost_entry_coeff must be finite and in [0.0, 5.0]"
        );
        ensure!(
            self.primary_entry_fee_bps.is_finite()
                && self.primary_exit_fee_bps.is_finite()
                && self.hedge_entry_fee_bps.is_finite()
                && self.hedge_exit_fee_bps.is_finite()
                && self.primary_entry_fee_bps >= 0.0
                && self.primary_exit_fee_bps >= 0.0
                && self.hedge_entry_fee_bps >= 0.0
                && self.hedge_exit_fee_bps >= 0.0,
            "explicit 4-leg fee rates must be finite and >= 0"
        );
        ensure!(
            self.fee_rebate_bps.is_finite() && self.fee_rebate_bps.abs() <= f64::EPSILON,
            "fee_rebate_bps must be 0.0 under zero-rebate accounting"
        );
        ensure!(
            self.take_fraction.is_finite() && self.take_fraction > 0.0 && self.take_fraction <= 1.0,
            "take_fraction must be finite and in (0.0, 1.0]"
        );
        if let Some(bands) = &self.session_bands {
            bands.validate()?;
        }
        self.toxicity_guard.validate()?;
        Ok(())
    }

    pub fn leg_capacity(
        &self,
        price: Decimal,
        position: Decimal,
        buy: bool,
        reduce_only: bool,
    ) -> Decimal {
        if price <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        // Reduce-only risk unwinds are gated by `max_order_usd` rather than throttled by
        // the smaller `clip_usd` entry tranche size.
        let order_cap_usd = if reduce_only {
            self.max_order_usd
        } else {
            self.max_order_usd.min(self.clip_usd)
        };
        let order = decimal_from_f64(order_cap_usd).unwrap_or_default() / price;
        let along = if buy { position } else { -position };
        let room = if reduce_only {
            -along
        } else {
            decimal_from_f64(self.max_notional_usd.min(self.max_total_notional_usd))
                .unwrap_or_default()
                / price
                - along
        };
        order.min(room).max(Decimal::ZERO)
    }
}

/// Guarded action emitted by [`BasisCoreEngine::on_books`].
#[derive(Debug, Clone, PartialEq)]
pub enum BasisCoreAction {
    Hold {
        reason: &'static str,
    },
    HaltAndFlatten {
        net_delta_base: f64,
        elapsed_ms: u64,
        reason: String,
    },
    EmergencyReducePrimary {
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    },
    EmergencyReduceHedge {
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
    },
    ExitPairIoc {
        direction_primary_buy: bool,
        qty: Decimal,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        timed_out: bool,
    },
    EnterPairIoc {
        direction_primary_buy: bool,
        qty: Decimal,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        raw_edge_bp: f64,
        req_edge_bp: f64,
        brake_scale: f64,
    },
}

#[derive(Debug, Default, Clone)]
pub struct BasisCoreCounters {
    pub entries_emitted: u64,
    pub exits_emitted: u64,
    pub primary_residual_hedges: u64,
    pub hedge_residual_hedges: u64,
    pub residual_blocked: u64,
    pub adl_halts_emitted: u64,
    pub oracle_blocked_entries: u64,
    pub leung_li_blocked: u64,
    pub persist_reset_count: u64,
    pub brake_scaled_count: u64,
    pub toxicity_blocked_entries: u64,
}

type KalmanLegObs = (u64, Decimal, Decimal);
type KalmanBookObs = (KalmanLegObs, KalmanLegObs, SessionRegime);

/// Venue-agnostic paired-venue basis engine.
#[derive(Debug)]
pub struct BasisCoreEngine {
    config: BasisCoreConfig,
    constraints: BasisLegConstraints,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    in_flight: bool,
    residual_blocked_reason: Option<&'static str>,
    entry_open_ms: Option<u64>,
    unplanned_residual_since_ms: Option<u64>,
    last_trade_primary_rx_ms: u64,
    last_trade_hedge_rx_ms: u64,
    armed_dir: Option<i8>,
    armed_since_ms: u64,
    dust_qty: Decimal,
    kalman: Option<KalmanBasisFilter>,
    last_kalman_snapshot: Option<KalmanBasisSnapshot>,
    last_kalman_obs: Option<KalmanBookObs>,
    rtt_tracker: RollingRttTracker,
    hedge_mid_history: VecDeque<(u64, f64)>,
    exit_reprice_slippage_bps: Option<f64>,
    last_primary_bbo: Option<(Decimal, Decimal)>,
    last_hedge_bbo: Option<(Decimal, Decimal)>,
    last_eff_slippage_bps: f64,
    paired_exit_venue_unfeasible: bool,
    forced_paired_exit_blocked_since_ms: Option<u64>,
    pub counters: BasisCoreCounters,
}

/// Snapshot input for [`BasisCoreEngine::on_books`] and [`BasisCoreEngine::on_books_with_context`].
#[derive(Clone, Copy)]
pub struct BasisCoreBooksInput<'a> {
    pub now_ms: u64,
    pub primary: &'a NormalizedLegBook,
    pub hedge: &'a NormalizedLegBook,
    pub daily_loss: &'a DailyLossGuard,
    pub primary_lease_ok: bool,
    pub reference_oracle_px: Option<Decimal>,
    pub regime: SessionRegime,
}

impl BasisCoreEngine {
    pub fn new(config: BasisCoreConfig, constraints: BasisLegConstraints) -> Result<Self> {
        config.validate()?;
        constraints.validate()?;
        let rtt_cap = config.latency_budget.window_samples;
        let kalman = config
            .kalman_basis
            .map(KalmanBasisFilter::new)
            .transpose()?;
        let last_eff_slippage_bps = config.slippage_bps;
        Ok(Self {
            config,
            constraints,
            inv_primary: Decimal::ZERO,
            inv_hedge: Decimal::ZERO,
            in_flight: false,
            residual_blocked_reason: None,
            entry_open_ms: None,
            unplanned_residual_since_ms: None,
            last_trade_primary_rx_ms: 0,
            last_trade_hedge_rx_ms: 0,
            armed_dir: None,
            armed_since_ms: 0,
            dust_qty: constraints
                .primary_step_size
                .min(constraints.hedge_step_size)
                * Decimal::new(5, 1),
            kalman,
            last_kalman_snapshot: None,
            last_kalman_obs: None,
            rtt_tracker: RollingRttTracker::new(rtt_cap),
            hedge_mid_history: VecDeque::with_capacity(64),
            exit_reprice_slippage_bps: None,
            last_primary_bbo: None,
            last_hedge_bbo: None,
            last_eff_slippage_bps,
            paired_exit_venue_unfeasible: false,
            forced_paired_exit_blocked_since_ms: None,
            counters: BasisCoreCounters::default(),
        })
    }
    pub fn set_exit_reprice_slippage_bps(&mut self, bps: f64) {
        if bps.is_finite() && bps >= self.config.slippage_bps && bps <= 200.0 {
            self.exit_reprice_slippage_bps = Some(bps);
        }
    }
    pub fn set_constraints(&mut self, constraints: BasisLegConstraints) {
        if constraints.validate().is_err() {
            return;
        }
        self.constraints = constraints;
        self.dust_qty = constraints
            .primary_step_size
            .min(constraints.hedge_step_size)
            * Decimal::new(5, 1);
    }
    pub fn constraints(&self) -> BasisLegConstraints {
        self.constraints
    }
    pub fn config(&self) -> &BasisCoreConfig {
        &self.config
    }
    pub fn entry_open_ms(&self) -> Option<u64> {
        self.entry_open_ms
    }
    pub fn set_exit_bp(&mut self, exit_bp: f64) {
        if exit_bp.is_finite() {
            self.config.exit_bp = exit_bp;
        }
    }
    pub fn residual_blocked(&self) -> Option<&'static str> {
        self.residual_blocked_reason
    }
    pub fn unplanned_residual_since_ms(&self) -> Option<u64> {
        self.unplanned_residual_since_ms
    }
    /// Evaluate unplanned paired-leg delta for sub-100ms ADL recovery / 200ms halt escalation.
    pub fn evaluate_adl_delta(&self, now_ms: u64) -> Result<AdlDeltaAction> {
        let gross = self.inv_primary.abs().max(self.inv_hedge.abs());
        let snap = NetDeltaSnapshot {
            now_ms,
            unplanned_since_ms: self.unplanned_residual_since_ms,
            target_leg_base: self.inv_primary.to_f64().unwrap_or(f64::NAN),
            hedge_leg_base: self.inv_hedge.to_f64().unwrap_or(f64::NAN),
            reference_gross_base: gross.to_f64().unwrap_or(f64::NAN),
        };
        evaluate_adl_delta_breaker(&self.config.adl_delta_breaker, &snap)
    }
    pub fn inv_primary(&self) -> Decimal {
        self.inv_primary
    }
    pub fn inv_hedge(&self) -> Decimal {
        self.inv_hedge
    }
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }
    /// Release an un-dispatched `in_flight` flag without advancing `last_trade_*_rx_ms`.
    pub fn clear_undispatched_in_flight(&mut self) {
        self.in_flight = false;
    }
    pub fn last_kalman_snapshot(&self) -> Option<KalmanBasisSnapshot> {
        self.last_kalman_snapshot
    }
    /// Reconcile authoritative positions from both venues after dispatch or on startup.
    pub fn reconcile_positions(
        &mut self,
        inv_primary: Decimal,
        inv_hedge: Decimal,
        primary_rx_ms: u64,
        hedge_rx_ms: u64,
        now_ms: u64,
    ) {
        if inv_primary != self.inv_primary || inv_hedge != self.inv_hedge {
            self.paired_exit_venue_unfeasible = false;
            self.forced_paired_exit_blocked_since_ms = None;
        }
        self.inv_primary = inv_primary;
        self.inv_hedge = inv_hedge;
        self.in_flight = false;
        let residual = (self.inv_primary + self.inv_hedge).abs();
        if residual <= self.dust_qty {
            self.residual_blocked_reason = None;
            self.forced_paired_exit_blocked_since_ms = None;
        }
        if !self.has_active_adl_delta_breach() {
            self.unplanned_residual_since_ms = None;
        } else if self.unplanned_residual_since_ms.is_none() {
            self.unplanned_residual_since_ms = Some(now_ms);
        }
        self.last_trade_primary_rx_ms = self.last_trade_primary_rx_ms.max(primary_rx_ms);
        self.last_trade_hedge_rx_ms = self.last_trade_hedge_rx_ms.max(hedge_rx_ms);
        if self.inv_primary.abs() <= self.dust_qty && self.inv_hedge.abs() <= self.dust_qty {
            self.entry_open_ms = None;
        } else if self.entry_open_ms.is_none() {
            self.entry_open_ms = Some(now_ms);
        }
    }

    pub(crate) fn reset_persist(&mut self) {
        if self.armed_dir.take().is_some() {
            self.armed_since_ms = 0;
            self.counters.persist_reset_count += 1;
        }
    }

    /// Record a validated hedge mid price into the toxicity jump-velocity history window.
    pub fn record_hedge_mid_sample(&mut self, now_ms: u64, hm: f64) {
        if !self.config.toxicity_guard.enabled
            || self.config.toxicity_guard.jump_window_ms == 0
            || self.config.toxicity_guard.max_hedge_abs_move_bps <= 0.0
            || !hm.is_finite()
            || hm <= 0.0
        {
            return;
        }
        let cutoff = now_ms.saturating_sub(self.config.toxicity_guard.jump_window_ms);
        while let Some(&(ts, _)) = self.hedge_mid_history.front() {
            if ts < cutoff {
                self.hedge_mid_history.pop_front();
            } else {
                break;
            }
        }
        if self
            .hedge_mid_history
            .back()
            .is_some_and(|&(ts, _)| ts > now_ms)
        {
            self.hedge_mid_history.clear();
        }
        let (mut lo, mut hi) = (hm, hm);
        let hist = &mut self.hedge_mid_history;
        while hist.back().is_some_and(|&(t, _)| t == now_ms) {
            if let Some((_, prev)) = hist.pop_back() {
                (lo, hi) = (lo.min(prev), hi.max(prev));
            }
        }
        hist.push_back((now_ms, lo));
        if hi > lo {
            hist.push_back((now_ms, hi));
        }
    }

    fn dual_refresh_ok(&self, primary_rx_ms: u64, hedge_rx_ms: u64, quotes_ordered: bool) -> bool {
        if !self.config.post_trade_refresh_lock
            || (self.last_trade_primary_rx_ms == 0 && self.last_trade_hedge_rx_ms == 0)
        {
            return true;
        }
        quotes_ordered
            && primary_rx_ms > self.last_trade_primary_rx_ms
            && hedge_rx_ms > self.last_trade_hedge_rx_ms
    }

    fn ladder_add_penalty_bp(&self, abs_pos_usd: f64) -> f64 {
        if self.config.ladder_scale_bps <= 0.0 || self.config.max_notional_usd <= 0.0 {
            return 0.0;
        }
        let u = (abs_pos_usd / self.config.max_notional_usd).clamp(0.0, 1.0);
        if u <= self.config.ladder_floor_frac {
            return 0.0;
        }
        let frac =
            (u - self.config.ladder_floor_frac) / (1.0 - self.config.ladder_floor_frac).max(1e-9);
        self.config.ladder_scale_bps * frac.powf(self.config.ladder_convex_power)
    }

    pub fn on_books(&mut self, inp: BasisCoreBooksInput<'_>) -> BasisCoreAction {
        self.on_books_with_context(inp, BasisMarketContext::default())
    }

    pub fn on_books_with_context(
        &mut self,
        inp: BasisCoreBooksInput<'_>,
        ctx: BasisMarketContext<'_>,
    ) -> BasisCoreAction {
        let BasisCoreBooksInput {
            now_ms,
            primary,
            hedge,
            daily_loss,
            primary_lease_ok,
            reference_oracle_px,
            regime,
        } = inp;
        if ctx.entry_block_reason.is_some() || ctx.quote_block_reason.is_some() {
            self.reset_persist();
        }
        if self.in_flight {
            return BasisCoreAction::Hold {
                reason: "in_flight",
            };
        }
        let hedge_mid_trusted = !ctx.hedge_quote_blocked
            && !matches!(
                ctx.quote_block_reason,
                Some(
                    "hedge_book_time_regressed"
                        | "hedge_book_same_ms_conflict"
                        | "stale_hedge_book"
                )
            );
        let book_err = self.config.book_problem(now_ms, primary, hedge);
        if hedge_mid_trusted
            && (book_err.is_none() || self.config.hedge_book_problem(now_ms, hedge).is_none())
            && let (Some(hb), Some(ha)) = (hedge.bid_px.to_f64(), hedge.ask_px.to_f64())
            && hb.is_finite()
            && ha.is_finite()
            && ha > 0.0
        {
            self.record_hedge_mid_sample(now_ms, 0.5 * (hb + ha));
        }
        if let Some(reason) = book_err {
            if let Some(action) = self.try_single_leg_residual_on_book_err(now_ms, primary, hedge) {
                return action;
            }
            self.reset_persist();
            return BasisCoreAction::Hold { reason };
        }
        if self.config.latency_budget.enabled
            && let Some(rtt_ms) = ctx.hedge_rtt_ms
        {
            self.rtt_tracker.push(rtt_ms);
        }

        let effective_regime = ctx.session_regime_override.unwrap_or(regime);
        let (eff_entry_bp, eff_band_exit_bp, eff_max_entry_bp, eff_slippage_bps, eff_persist_ms) =
            match self.config.session_bands {
                Some(bands) if bands.enabled => {
                    let b = bands.active_band(effective_regime);
                    (
                        b.entry_bp,
                        b.exit_bp,
                        b.max_entry_bp,
                        b.slippage_bps,
                        b.persist_ms.unwrap_or(self.config.persist_ms),
                    )
                }
                _ => (
                    self.config.entry_bp,
                    self.config.exit_bp,
                    self.config.max_entry_bp,
                    self.config.slippage_bps,
                    self.config.persist_ms,
                ),
            };

        self.last_eff_slippage_bps = eff_slippage_bps;
        let bbo_quotes_ordered =
            ctx.quote_block_reason.is_none() || ctx.exit_refresh_quotes_ordered;
        if !ctx.corrupt_fx_fallback && bbo_quotes_ordered && !ctx.hedge_quote_blocked {
            self.last_primary_bbo = Some((primary.bid_px, primary.ask_px));
            self.last_hedge_bbo = Some((hedge.bid_px, hedge.ask_px));
            if !self.has_active_adl_delta_breach() {
                self.unplanned_residual_since_ms = None;
            } else if self.unplanned_residual_since_ms.is_none() {
                self.unplanned_residual_since_ms = Some(now_ms);
            }
        }

        // Priority 0: Handle unplanned residual / ADL imbalance on either leg.
        let net_residual = self.inv_primary + self.inv_hedge;
        if net_residual.abs() > self.dust_qty
            && let Some(action) = self.resolve_priority0_residual(
                now_ms,
                primary,
                hedge,
                net_residual,
                eff_slippage_bps,
                ctx.corrupt_fx_fallback,
            )
        {
            return action;
        }
        if ctx.corrupt_fx_fallback {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "corrupt_fx_fallback",
            };
        }

        let (Some(pb), Some(pa)) = (primary.bid_px.to_f64(), primary.ask_px.to_f64()) else {
            return BasisCoreAction::Hold {
                reason: "primary_px_overflow",
            };
        };
        let (Some(hb), Some(ha)) = (hedge.bid_px.to_f64(), hedge.ask_px.to_f64()) else {
            return BasisCoreAction::Hold {
                reason: "hedge_px_overflow",
            };
        };
        let pm = 0.5 * (pb + pa);
        let hm = 0.5 * (hb + ha);
        if pm <= 0.0 || pa <= 0.0 || ha <= 0.0 || hm <= 0.0 {
            return BasisCoreAction::Hold {
                reason: "invalid_prices",
            };
        }

        let combined_spread_bps = (((pa - pb) / pm + (ha - hb) / hm) * 1e4).max(0.0);
        let kalman_snap = if ctx.quote_block_reason.is_none()
            && ctx.entry_block_reason.is_none()
            && !ctx.hedge_quote_blocked
            && let Some(kalman) = self.kalman.as_mut()
        {
            let obs = (
                (primary.source_ms, primary.bid_px, primary.ask_px),
                (hedge.source_ms, hedge.bid_px, hedge.ask_px),
                effective_regime,
            );
            let same_ms_conflict = self.last_kalman_obs.is_some_and(|(p, h, _)| {
                (p.0 == primary.source_ms && (p.1 != primary.bid_px || p.2 != primary.ask_px))
                    || (h.0 == hedge.source_ms && (h.1 != hedge.bid_px || h.2 != hedge.ask_px))
            });
            if self.last_kalman_obs == Some(obs) {
                self.last_kalman_snapshot
            } else if same_ms_conflict {
                None
            } else {
                let basis_bps = (pm / hm - 1.0) * 1e4;
                let snap = kalman.observe(now_ms, basis_bps, combined_spread_bps, effective_regime);
                self.last_kalman_obs = Some(obs);
                self.last_kalman_snapshot = Some(snap);
                Some(snap)
            }
        } else {
            None
        };

        let edge_pos_bp = (hb / pa - 1.0) * 1e4;
        let edge_neg_bp = (pb / ha - 1.0) * 1e4;
        let primary_entry_rx = ctx.primary_entry_receipt_ms.unwrap_or(primary.receipt_ms);
        let hedge_entry_rx = ctx.hedge_entry_receipt_ms.unwrap_or(hedge.receipt_ms);
        let quotes_ok = ctx.quote_block_reason.is_none() || ctx.exit_refresh_quotes_ordered;
        let refresh_ok = self.dual_refresh_ok(primary_entry_rx, hedge_entry_rx, quotes_ok);

        // Priority 1: Paired exit (NEVER blocked by oracle divergence).
        if self.inv_primary.abs() > self.dust_qty {
            let pos_sign: i8 = if self.inv_primary > Decimal::ZERO {
                1
            } else {
                -1
            };
            let hold_ms = now_ms.saturating_sub(self.entry_open_ms.unwrap_or(now_ms));
            let kalman_time_stop = self
                .kalman
                .as_ref()
                .zip(kalman_snap.as_ref().or(self.last_kalman_snapshot.as_ref()))
                .is_some_and(|(k, s)| k.should_time_stop(s, hold_ms));
            let kalman_cfg = self.config.kalman_basis;
            let cap_ms = kalman_cfg.map_or(u64::MAX, |c| c.max_hold_ms_cap);
            let timed_out = hold_ms >= self.config.max_hold_ms.min(cap_ms) || kalman_time_stop;
            let close_edge_bp = if pos_sign > 0 {
                edge_neg_bp
            } else {
                edge_pos_bp
            };
            let funding_exit_adj_bp =
                crate::strategy::pair_basis::market_meta::funding_exit_adjustment_bps(
                    &self.config.funding_settlement,
                    ctx.funding_clock,
                    pos_sign,
                );
            let eff_exit_bp = eff_band_exit_bp + funding_exit_adj_bp;
            let forced_residual_exit = !ctx.corrupt_fx_fallback
                && self.is_forced_paired_exit_for_adl_breach(primary, hedge, eff_slippage_bps);
            if forced_residual_exit && !refresh_ok {
                if let Some(halt) = self.record_blocked_forced_paired_exit(now_ms, net_residual) {
                    return halt;
                }
                self.reset_persist();
                return BasisCoreAction::Hold {
                    reason: "forced_exit_awaiting_refresh",
                };
            }
            if timed_out || forced_residual_exit || (close_edge_bp >= eff_exit_bp && refresh_ok) {
                self.reset_persist();
                let direction_primary_buy = pos_sign < 0;
                let p_touch = if direction_primary_buy {
                    primary.ask_px
                } else {
                    primary.bid_px
                };
                let h_touch = if direction_primary_buy {
                    hedge.bid_px
                } else {
                    hedge.ask_px
                };
                let Some(primary_limit_px) =
                    protective_limit(p_touch, direction_primary_buy, eff_slippage_bps)
                else {
                    if forced_residual_exit
                        && let Some(halt) =
                            self.record_blocked_forced_paired_exit(now_ms, net_residual)
                    {
                        return halt;
                    }
                    return BasisCoreAction::Hold {
                        reason: "invalid_exit_limit",
                    };
                };
                let Some(hedge_limit_px) =
                    protective_limit(h_touch, !direction_primary_buy, eff_slippage_bps)
                else {
                    if forced_residual_exit
                        && let Some(halt) =
                            self.record_blocked_forced_paired_exit(now_ms, net_residual)
                    {
                        return halt;
                    }
                    return BasisCoreAction::Hold {
                        reason: "invalid_exit_limit",
                    };
                };
                let p_vis =
                    primary.visible_size_within_limit(direction_primary_buy, primary_limit_px);
                let h_vis = hedge.visible_size_within_limit(!direction_primary_buy, hedge_limit_px);
                let max_close = self.size_paired_exit_qty(
                    direction_primary_buy,
                    primary,
                    hedge,
                    primary_limit_px,
                    hedge_limit_px,
                    p_vis,
                    h_vis,
                    eff_slippage_bps,
                );
                let lim = (primary_limit_px, hedge_limit_px);
                if let Err(reason) =
                    self.validate_exit_qty(max_close, (primary, hedge), direction_primary_buy, lim)
                {
                    if forced_residual_exit
                        && let Some(halt) =
                            self.record_blocked_forced_paired_exit(now_ms, net_residual)
                    {
                        return halt;
                    }
                    return BasisCoreAction::Hold { reason };
                }
                self.in_flight = true;
                self.counters.exits_emitted += 1;
                return BasisCoreAction::ExitPairIoc {
                    direction_primary_buy,
                    qty: max_close,
                    primary_limit_px,
                    hedge_limit_px,
                    timed_out: timed_out || forced_residual_exit,
                };
            }
        }

        // Priority 2: Paired entry under strict drawdown, oracle, lease, refresh, and cap gates.
        if net_residual.abs() > self.dust_qty {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "residual_blocks_entry",
            };
        }
        if let Some(reason) = ctx.quote_block_reason {
            self.reset_persist();
            return BasisCoreAction::Hold { reason };
        }
        let brake_scale = daily_loss.risk_scale();
        if brake_scale <= 0.0 {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "daily_loss_halted",
            };
        }
        if !primary_lease_ok {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "primary_lease_required",
            };
        }
        if !refresh_ok {
            return BasisCoreAction::Hold {
                reason: "awaiting_post_trade_refresh",
            };
        }
        if self.config.toxicity_guard.enabled {
            let tg = &self.config.toxicity_guard;
            let tox_reason = if tg.max_entry_primary_age_ms > 0
                && now_ms.saturating_sub(primary_entry_rx) > tg.max_entry_primary_age_ms
            {
                Some("toxicity_stale_entry_primary")
            } else if tg.max_entry_hedge_age_ms > 0
                && now_ms.saturating_sub(hedge_entry_rx) > tg.max_entry_hedge_age_ms
            {
                Some("toxicity_stale_entry_hedge")
            } else if tg.max_entry_combined_spread_bps > 0.0
                && combined_spread_bps > tg.max_entry_combined_spread_bps
            {
                Some("toxicity_wide_spread")
            } else if tg.jump_window_ms > 0
                && tg.max_hedge_abs_move_bps > 0.0
                && self.hedge_mid_history.len() >= 2
            {
                let (mut min_h, mut max_h) = (hm, hm);
                for &(_, v) in &self.hedge_mid_history {
                    min_h = min_h.min(v);
                    max_h = max_h.max(v);
                }
                let move_bps = if min_h > 0.0 {
                    (max_h / min_h).ln().abs() * 1e4
                } else {
                    f64::INFINITY
                };
                (move_bps > tg.max_hedge_abs_move_bps).then_some("toxicity_hedge_jump_velocity")
            } else {
                None
            };
            if let Some(reason) = tox_reason {
                self.reset_persist();
                self.counters.toxicity_blocked_entries += 1;
                return BasisCoreAction::Hold { reason };
            }
        }
        let (rtt_clip_scale, eff_entry_slippage_bps) = if self.config.latency_budget.enabled {
            let lb = &self.config.latency_budget;
            if let Some(p95_ms) = self
                .rtt_tracker
                .p95_ms()
                .or_else(|| ctx.hedge_rtt_ms.filter(|r| r.is_finite() && *r > 0.0))
            {
                if p95_ms > lb.max_entry_rtt_ms {
                    self.reset_persist();
                    return BasisCoreAction::Hold {
                        reason: "latency_budget_exceeded",
                    };
                }
                let sigma = ctx
                    .realized_vol_bps_per_sqrt_s
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(1.0);
                let drift_bps = lb.vol_drift_k * sigma * (p95_ms / 1_000.0).sqrt();
                let eff_slip = (eff_slippage_bps + drift_bps)
                    .clamp(eff_slippage_bps, lb.max_slippage_bps.max(eff_slippage_bps));
                let scale = if p95_ms > lb.target_rtt_ms {
                    let span = (lb.max_entry_rtt_ms - lb.target_rtt_ms).max(1.0);
                    let frac = ((p95_ms - lb.target_rtt_ms) / span).clamp(0.0, 1.0);
                    (1.0 - (1.0 - lb.min_clip_scale) * frac).clamp(lb.min_clip_scale, 1.0)
                } else {
                    1.0
                };
                (scale, eff_slip)
            } else {
                (1.0, eff_slippage_bps)
            }
        } else {
            (1.0, eff_slippage_bps)
        };

        let outer_entry_blocked = matches!(
            ctx.entry_block_reason,
            Some("cross_stablecoin_fx_blocked" | "pending_position_confirmation")
        );
        if !outer_entry_blocked {
            if let Some(reason) = ctx.oracle_entry_block_reason {
                self.reset_persist();
                self.counters.oracle_blocked_entries += 1;
                return BasisCoreAction::Hold { reason };
            }
            let effective_oracle_px = if let Some(ref policy) = self.config.multi_oracle {
                let samples = ctx.reference_oracles.unwrap_or(&[]);
                match evaluate_multi_source_oracle_median(now_ms, samples, policy) {
                    Ok(consensus) => Some(consensus.median_price),
                    Err(_) => {
                        self.reset_persist();
                        self.counters.oracle_blocked_entries += 1;
                        return BasisCoreAction::Hold {
                            reason: "multi_oracle_consensus_failed",
                        };
                    }
                }
            } else {
                reference_oracle_px
            };

            match effective_oracle_px {
                Some(oracle_px) => {
                    let pair_ref = (primary.bid_px + primary.ask_px) * Decimal::new(5, 1);
                    if !matches!(
                        evaluate_reference_oracle_divergence_bps(
                            pair_ref,
                            oracle_px,
                            self.config.max_oracle_divergence_bps,
                        ),
                        Ok((_, TailRiskAction::Normal))
                    ) {
                        self.reset_persist();
                        self.counters.oracle_blocked_entries += 1;
                        return BasisCoreAction::Hold {
                            reason: "oracle_divergence_reduce_only",
                        };
                    }
                }
                None if self.config.require_reference_oracle_for_entry => {
                    self.reset_persist();
                    self.counters.oracle_blocked_entries += 1;
                    return BasisCoreAction::Hold {
                        reason: "oracle_missing_reduce_only",
                    };
                }
                None => {}
            }
        }

        let min_entry_usd = self.constraints.min_entry_notional_usd();
        let pos_usd = self.inv_primary.abs().to_f64().unwrap_or(f64::MAX) * pm;
        let remaining_usd = self.config.max_notional_usd - pos_usd;
        if remaining_usd < min_entry_usd {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "max_notional_reached",
            };
        }
        if self.config.funding_settlement.enabled
            && let Some(fc) = ctx.funding_clock
            && (!fc.primary_funding_bps_per_period.is_finite()
                || !fc.hedge_funding_bps_per_period.is_finite())
        {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "invalid_funding_clock",
            };
        }

        let allowed_dirs: [i8; 2] = if self.inv_primary.abs() > self.dust_qty {
            let s = if self.inv_primary > Decimal::ZERO {
                1
            } else {
                -1
            };
            [s, 0]
        } else {
            [1, -1]
        };

        let penalty_bp = self.ladder_add_penalty_bp(pos_usd);
        let spread_surcharge_bp = if self.config.spread_cost_entry_coeff > 0.0 {
            self.config.spread_cost_entry_coeff * combined_spread_bps
        } else {
            0.0
        };
        let roundtrip_fee_bp = self.config.total_roundtrip_fee_bps();
        let req_edge_bp = eff_entry_bp + penalty_bp + spread_surcharge_bp + roundtrip_fee_bp;
        let mut best_dir = 0_i8;
        let mut best_raw_bp = f64::NEG_INFINITY;
        let mut leung_li_hit = false;
        let mut kalman_blocked = false;
        let mut funding_blocked = false;
        let kalman_eval = self
            .kalman
            .as_ref()
            .zip(kalman_snap.as_ref())
            .map(|(k, s)| k.evaluate_entry(s));

        for &dir in &allowed_dirs {
            if dir == 0 {
                continue;
            }
            let raw_bp = if dir > 0 { edge_pos_bp } else { edge_neg_bp };
            if raw_bp > eff_max_entry_bp {
                leung_li_hit = true;
                continue;
            }
            if let Some(eval) = kalman_eval {
                let side_matches = (dir > 0 && eval.preferred_side == Some(MakerEntrySide::Buy))
                    || (dir < 0 && eval.preferred_side == Some(MakerEntrySide::Sell));
                if !eval.allowed || !side_matches {
                    if raw_bp >= req_edge_bp {
                        kalman_blocked = true;
                    }
                    continue;
                }
            }
            if self.config.funding_settlement.enabled
                && let Some(fc) = ctx.funding_clock
                && fc.primary_funding_bps_per_period.is_finite()
                && fc.hedge_funding_bps_per_period.is_finite()
                && fc.next_settlement_ms >= now_ms
                && fc.next_settlement_ms - now_ms
                    <= self.config.funding_settlement.pre_settlement_blackout_ms
            {
                let dir_carry = if dir > 0 {
                    fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
                } else {
                    fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
                };
                if dir_carry < -self.config.funding_settlement.adverse_funding_block_bps {
                    if raw_bp >= req_edge_bp {
                        funding_blocked = true;
                    }
                    continue;
                }
            }
            if raw_bp >= req_edge_bp && raw_bp > best_raw_bp {
                best_raw_bp = raw_bp;
                best_dir = dir;
            }
        }

        if best_dir == 0 {
            if leung_li_hit {
                self.counters.leung_li_blocked += 1;
            }
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: if leung_li_hit {
                    "leung_li_structural_cap"
                } else if funding_blocked {
                    "funding_blackout_adverse_carry"
                } else if kalman_blocked {
                    "kalman_ou_entry_blocked"
                } else {
                    "below_entry_threshold"
                },
            };
        }

        if let Err(reason) =
            self.check_entry_persistence(now_ms, best_dir, eff_persist_ms, ctx.entry_block_reason)
        {
            return BasisCoreAction::Hold { reason };
        }

        let eff_clip_usd = (self.config.clip_usd * brake_scale * rtt_clip_scale).min(remaining_usd);
        if eff_clip_usd < min_entry_usd {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "braked_below_min_notional",
            };
        }
        let direction_primary_buy = best_dir > 0;
        let p_touch = if direction_primary_buy {
            primary.ask_px
        } else {
            primary.bid_px
        };
        let h_touch = if direction_primary_buy {
            hedge.bid_px
        } else {
            hedge.ask_px
        };
        let Some(primary_limit_px) =
            protective_limit(p_touch, direction_primary_buy, eff_entry_slippage_bps)
        else {
            return BasisCoreAction::Hold {
                reason: "invalid_entry_limit",
            };
        };
        let Some(hedge_limit_px) =
            protective_limit(h_touch, !direction_primary_buy, eff_entry_slippage_bps)
        else {
            return BasisCoreAction::Hold {
                reason: "invalid_entry_limit",
            };
        };
        let Some(arb_plan) = plan_arb(
            primary,
            hedge,
            direction_primary_buy,
            req_edge_bp,
            primary_limit_px,
            hedge_limit_px,
            self.config.take_fraction,
        ) else {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "thin_entry_book",
            };
        };
        let p_bound = p_touch.max(primary_limit_px);
        let h_floor = hedge
            .mid_px_upper()
            .max(ctx.hedge_valuation_floor_px.unwrap_or_default());
        let h_bound = h_touch.max(hedge_limit_px).max(h_floor);
        let clip = decimal_from_f64(eff_clip_usd).unwrap_or_default() / p_bound.max(h_bound);
        let raw_capped_qty = clip
            .min(arb_plan.scaled_qty)
            .min(
                self.config
                    .leg_capacity(p_bound, self.inv_primary, direction_primary_buy, false),
            )
            .min(
                self.config
                    .leg_capacity(h_bound, self.inv_hedge, !direction_primary_buy, false),
            );
        let qty = if raw_capped_qty > Decimal::ZERO {
            quantize_shared_step_qty(
                raw_capped_qty,
                self.constraints.primary_step_size,
                self.constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        if qty <= self.dust_qty
            || qty < self.constraints.primary_min_order_size
            || qty < self.constraints.hedge_min_order_size
        {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "thin_entry_book",
            };
        }
        let lim = (primary_limit_px, hedge_limit_px);
        if !self.entry_qty_ok(qty, (primary, hedge), direction_primary_buy, lim) {
            self.reset_persist();
            return BasisCoreAction::Hold {
                reason: "entry_below_venue_min",
            };
        }

        self.armed_dir = None;
        self.armed_since_ms = 0;
        self.in_flight = true;
        self.counters.entries_emitted += 1;
        if brake_scale < 1.0 - 1e-9 {
            self.counters.brake_scaled_count += 1;
        }
        BasisCoreAction::EnterPairIoc {
            direction_primary_buy,
            qty,
            primary_limit_px,
            hedge_limit_px,
            raw_edge_bp: best_raw_bp,
            req_edge_bp,
            brake_scale,
        }
    }
}

#[cfg(test)]
/// Shared WP1-A input fixtures and explicit pre-unification diff list between
/// [`BasisCoreEngine`] and [`crate::strategy::arcus_xyz_basis::ArcusXyzBasisEngine`].
///
/// ## WP1-A Explicit Diff List (BasisCoreEngine vs ArcusXyzBasisEngine)
/// 1. **Entry Fee Deduction (`ALIGN_ADOPT`)**: Neither engine deducted 4-leg fees in `on_books` (`arcus_xyz_basis.rs:1295` used raw `entry_bp + penalty_bp`, `basis_core.rs:1399` used raw `entry_bp + penalty_bp + spread_surcharge_bp`). WP1-B/C deducts explicit 4-leg fees (`rebate = 0`).
/// 2. **`plan_arb` L2 Fee-Filtered Depth & `take_fraction = 0.5` (`ADOPT`)**: `ArcusXyzBasisEngine` used L1 touch on Arcus and 100% of visible size; `BasisCoreEngine` used `visible_size_within_limit` at 100%. WP1-C unifies onto `plan_arb` with `take_fraction = 0.5`.
/// 3. **Quantization Duplication (`REMOVE_LEGACY`)**: `ArcusXyzBasisEngine` called `quantize_shared_base_qty` and `quantize_hl_base_qty`; `BasisCoreEngine` called `quantize_shared_step_qty` and `quantize_step_qty`. WP1-C delegates everything to `quantize_shared_step_qty` / `quantize_step_qty`.
/// 4. **Residual / ADL Handling (`ADOPT_BASIS_CORE`)**: `ArcusXyzBasisEngine::on_books` always emitted `HedgeResidualXyz` on hedge venue and only exposed `evaluate_adl_delta()` externally; `BasisCoreEngine::on_books_with_context` enforces `evaluate_adl_delta_breaker` + `ResidualRecoveryPolicy` inline (Priority 0).
/// 5. **Oracle Divergence Gate (`ADOPT_BASIS_CORE`)**: `BasisCoreEngine` validates `reference_oracle_px` / `multi_oracle` inline (`require_reference_oracle_for_entry`); `ArcusXyzBasisEngine` omitted oracle gating in `on_books`.
/// 6. **Funding Settlement Clock & Blackout (`ADOPT_BASIS_CORE`)**: `BasisCoreEngine` adjusts `exit_bp` and blocks adverse-carry entries during `pre_settlement_blackout_ms`; `ArcusXyzBasisEngine` ignored funding clock.
/// 7. **Latency Budget & RTT Tapering (`ADOPT_BASIS_CORE`)**: `BasisCoreEngine` supports `LatencyBudgetConfig` + `RollingRttTracker` (`max_entry_rtt_ms` pause, `vol_drift_k` slippage, `min_clip_scale` taper); `ArcusXyzBasisEngine` used static `slippage_bps` and `clip_usd`.
/// 8. **Spread Surcharge (`ADOPT_BASIS_CORE`)**: `BasisCoreEngine` supports `spread_cost_entry_coeff * combined_spread_bps`; `ArcusXyzBasisEngine` did not.
/// 9. **SessionRegime (`REMOVE_HARDCODED_US_RTH`)**: `ArcusXyzBasisEngine::on_books` (`L1027`) hardcoded `SessionRegime::UsRth`; `BasisCoreEngine` takes explicit `SessionRegime` and WP1-C resolves regime from UTC/ET market hours (`session_regime_at(now_ms)`).
/// 10. **Exit Leg Capacity Cap (`ALIGN_BASIS_CORE`)**: `ArcusXyzBasisConfig::leg_capacity` capped `reduce_only` exits at `canary_max_order_usd.min(clip_usd)`, whereas `BasisCoreConfig::leg_capacity` uses `max_order_usd` on `reduce_only` unwinds.
pub(crate) mod wp1_shared_fixtures {
    use super::*;
    use crate::daily_loss::DailyLossGuard;

    #[derive(Debug, Clone, Copy)]
    pub struct SharedTickInput {
        pub now_ms: u64,
        pub primary_source_ms: u64,
        pub primary_receipt_ms: u64,
        pub primary_bid: &'static str,
        pub primary_bid_sz: &'static str,
        pub primary_ask: &'static str,
        pub primary_ask_sz: &'static str,
        pub hedge_source_ms: u64,
        pub hedge_receipt_ms: u64,
        pub hedge_bid: &'static str,
        pub hedge_bid_sz: &'static str,
        pub hedge_ask: &'static str,
        pub hedge_ask_sz: &'static str,
    }

    pub fn dec(s: &str) -> Decimal {
        Decimal::from_str_exact(s).unwrap()
    }

    pub fn shared_constraints() -> BasisLegConstraints {
        BasisLegConstraints {
            primary_step_size: dec("0.01"),
            primary_min_order_size: dec("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: dec("0.01"),
            hedge_min_order_size: dec("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        }
    }

    pub fn shared_basis_core_config() -> BasisCoreConfig {
        BasisCoreConfig {
            primary_venue_id: "arcus".into(),
            hedge_venue_id: "trade_xyz".into(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            persist_ms: 0,
            post_trade_refresh_lock: true,
            clip_usd: 500.0,
            max_notional_usd: 2_000.0,
            max_order_usd: 500.0,
            max_total_notional_usd: 2_000.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 7_200_000,
            max_primary_book_age_ms: 250,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 25.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
            multi_oracle: None,
            latency_budget: LatencyBudgetConfig::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: default_take_fraction(),
            session_bands: None,
            toxicity_guard: BasisToxicityGuardConfig::default(),
        }
    }

    pub fn to_normalized_books(input: SharedTickInput) -> (NormalizedLegBook, NormalizedLegBook) {
        let p = NormalizedLegBook::from_l1(
            input.primary_source_ms,
            input.primary_receipt_ms,
            dec(input.primary_bid),
            dec(input.primary_bid_sz),
            dec(input.primary_ask),
            dec(input.primary_ask_sz),
        )
        .unwrap();
        let h = NormalizedLegBook::from_l1(
            input.hedge_source_ms,
            input.hedge_receipt_ms,
            dec(input.hedge_bid),
            dec(input.hedge_bid_sz),
            dec(input.hedge_ask),
            dec(input.hedge_ask_sz),
        )
        .unwrap();
        (p, h)
    }

    pub fn fixture_entry_20bp() -> SharedTickInput {
        SharedTickInput {
            now_ms: 10_000,
            primary_source_ms: 10_000,
            primary_receipt_ms: 10_000,
            primary_bid: "99.98",
            primary_bid_sz: "10",
            primary_ask: "100.00",
            primary_ask_sz: "10",
            hedge_source_ms: 10_000,
            hedge_receipt_ms: 10_000,
            hedge_bid: "100.20",
            hedge_bid_sz: "10",
            hedge_ask: "100.22",
            hedge_ask_sz: "10",
        }
    }

    pub fn fixture_leung_li_45bp() -> SharedTickInput {
        SharedTickInput {
            hedge_bid: "100.45",
            hedge_ask: "100.47",
            ..fixture_entry_20bp()
        }
    }

    pub fn fixture_ladder_10_5bp() -> SharedTickInput {
        SharedTickInput {
            hedge_bid: "100.105",
            hedge_ask: "100.125",
            ..fixture_entry_20bp()
        }
    }

    pub fn fixture_exit_reversal() -> SharedTickInput {
        SharedTickInput {
            now_ms: 20_000,
            primary_source_ms: 20_000,
            primary_receipt_ms: 20_000,
            primary_bid: "100.15",
            primary_bid_sz: "10",
            primary_ask: "100.17",
            primary_ask_sz: "10",
            hedge_source_ms: 20_000,
            hedge_receipt_ms: 20_000,
            hedge_bid: "100.00",
            hedge_bid_sz: "10",
            hedge_ask: "100.02",
            hedge_ask_sz: "10",
        }
    }

    pub fn fixture_stale_primary() -> SharedTickInput {
        SharedTickInput {
            now_ms: 10_300,
            ..fixture_entry_20bp()
        }
    }

    pub fn healthy_guard() -> DailyLossGuard {
        DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap()
    }

    pub fn breached_guard() -> DailyLossGuard {
        let mut g = healthy_guard();
        let _ = g.check(900.0, 100);
        g
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_loss::utc_day_now;
    use crate::shm_book::FixedPriceLevels;

    fn d(s: &str) -> Decimal {
        Decimal::from_str_exact(s).unwrap()
    }

    #[inline]
    fn step_books(
        e: &mut BasisCoreEngine,
        now_ms: u64,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        daily_loss: &DailyLossGuard,
        primary_lease_ok: bool,
        reference_oracle_px: Option<Decimal>,
        regime: SessionRegime,
    ) -> BasisCoreAction {
        e.on_books(BasisCoreBooksInput {
            now_ms,
            primary: books.0,
            hedge: books.1,
            daily_loss,
            primary_lease_ok,
            reference_oracle_px,
            regime,
        })
    }

    #[inline]
    fn step_ctx(
        e: &mut BasisCoreEngine,
        now_ms: u64,
        books: (&NormalizedLegBook, &NormalizedLegBook),
        daily_loss: &DailyLossGuard,
        oracle: Option<Decimal>,
        regime: SessionRegime,
        ctx: BasisMarketContext<'_>,
    ) -> BasisCoreAction {
        e.on_books_with_context(
            BasisCoreBooksInput {
                now_ms,
                primary: books.0,
                hedge: books.1,
                daily_loss,
                primary_lease_ok: true,
                reference_oracle_px: oracle,
                regime,
            },
            ctx,
        )
    }

    fn base_cfg() -> BasisCoreConfig {
        BasisCoreConfig {
            primary_venue_id: "venue_a".into(),
            hedge_venue_id: "venue_b".into(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 500.0,
            max_order_usd: 250.0,
            max_total_notional_usd: 500.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 3_600_000,
            max_primary_book_age_ms: 250,
            max_hedge_book_age_ms: 2_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 25.0,
            require_reference_oracle_for_entry: true,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: FundingSettlementConfig::default(),
            multi_oracle: None,
            latency_budget: LatencyBudgetConfig::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: default_take_fraction(),
            session_bands: None,
            toxicity_guard: BasisToxicityGuardConfig::default(),
        }
    }

    #[test]
    fn shared_step_lcm_handles_arbitrary_steps_and_fails_closed() {
        let q1 = quantize_shared_step_qty(d("1.237"), d("0.005"), d("0.01")).unwrap();
        assert_eq!(q1, d("1.23"));
        let q2 = quantize_shared_step_qty(d("1.23"), d("0.25"), d("0.1")).unwrap();
        assert_eq!(q2, d("1.0"));
        assert!(quantize_shared_step_qty(Decimal::ZERO, d("0.01"), d("0.01")).is_err());
        assert!(quantize_shared_step_qty(d("1.0"), Decimal::ZERO, d("0.01")).is_err());
    }

    #[test]
    fn normalized_leg_book_rejects_missing_feeder_receipt_clock() {
        let missing = NormalizedBookSnapshot {
            source_ms: 1_000,
            feeder_receipt_ms: None,
            bid_px: d("99.9"),
            bid_sz: d("10"),
            ask_px: d("100.1"),
            ask_sz: d("10"),
            bids: FixedPriceLevels::from_l1(d("99.9"), d("10")),
            asks: FixedPriceLevels::from_l1(d("100.1"), d("10")),
        };
        assert!(NormalizedLegBook::try_from(&missing).is_err());

        let mut ok = missing;
        ok.feeder_receipt_ms = Some(1_002);
        assert!(NormalizedLegBook::try_from(&ok).is_ok());
    }

    #[test]
    fn adl_on_hedge_unwinds_surviving_primary_leg_with_reduce_only_and_escalates_past_sla() {
        let constraints = BasisLegConstraints {
            primary_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        };
        let mut engine = BasisCoreEngine::new(base_cfg(), constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();
        let p_book =
            NormalizedLegBook::from_l1(1_000, 1_000, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();
        let h_book =
            NormalizedLegBook::from_l1(1_000, 1_000, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();

        // Hedge leg shrunk by ADL from -10 to -8 while Primary stays +10 -> net residual +2.
        // MUST reduce Primary (-2, reduce_only=true) instead of opening risky non-reduce short on Hedge!
        engine.reconcile_positions(d("10"), d("-8"), 1_000, 1_000, 1_000);
        let act = step_books(
            &mut engine,
            1_050,
            (&p_book, &h_book),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        );
        assert!(matches!(
            act,
            BasisCoreAction::EmergencyReducePrimary { is_buy: false, qty, reduce_only: true, .. } if qty == d("2")
        ));

        // If Primary was ADL-shrunk (+8 primary, -10 hedge -> residual -2), reduce Hedge (+2, reduce_only=true).
        engine.reconcile_positions(d("8"), d("-10"), 1_100, 1_100, 1_100);
        let p_book2 =
            NormalizedLegBook::from_l1(1_150, 1_150, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();
        let h_book2 =
            NormalizedLegBook::from_l1(1_150, 1_150, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();
        let act2 = step_books(
            &mut engine,
            1_150,
            (&p_book2, &h_book2),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        );
        assert!(matches!(
            act2,
            BasisCoreAction::EmergencyReduceHedge { is_buy: true, qty, reduce_only: true, .. } if qty == d("2")
        ));

        // Beyond halt_sla_ms (200 ms) escalates cleanly to HaltAndFlatten!
        let p_book3 =
            NormalizedLegBook::from_l1(1_350, 1_350, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();
        let h_book3 =
            NormalizedLegBook::from_l1(1_350, 1_350, d("100.00"), d("20"), d("100.02"), d("20"))
                .unwrap();
        engine.reconcile_positions(d("8"), d("-10"), 1_100, 1_100, 1_100);
        let act3 = step_books(
            &mut engine,
            1_350,
            (&p_book3, &h_book3),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        );
        assert!(matches!(act3, BasisCoreAction::HaltAndFlatten { .. }));
    }

    #[test]
    fn oracle_divergence_blocks_entry_while_allowing_paired_exit() {
        let constraints = BasisLegConstraints::default();
        let mut cfg = base_cfg();
        cfg.persist_ms = 0;
        let mut engine = BasisCoreEngine::new(cfg, constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();

        // Rich entry edge (+20 bps) but oracle diverged by 40 bps -> entry MUST block.
        let p_book =
            NormalizedLegBook::from_l1(2_000, 2_000, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let h_book =
            NormalizedLegBook::from_l1(2_000, 2_000, d("100.20"), d("10"), d("100.22"), d("10"))
                .unwrap();
        let blocked = step_books(
            &mut engine,
            2_000,
            (&p_book, &h_book),
            &guard,
            true,
            Some(d("99.50")),
            SessionRegime::UsRth,
        );
        assert_eq!(
            blocked,
            BasisCoreAction::Hold {
                reason: "oracle_divergence_reduce_only"
            }
        );

        // Carrying paired position + exit condition -> exit proceeds EVEN WITH oracle diverged!
        engine.reconcile_positions(d("0.5"), d("-0.5"), 2_000, 2_000, 2_000);
        let p_exit =
            NormalizedLegBook::from_l1(2_100, 2_100, d("100.05"), d("10"), d("100.07"), d("10"))
                .unwrap();
        let h_exit =
            NormalizedLegBook::from_l1(2_100, 2_100, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let exited = step_books(
            &mut engine,
            2_100,
            (&p_exit, &h_exit),
            &guard,
            true,
            Some(d("99.50")),
            SessionRegime::UsRth,
        );
        assert!(matches!(exited, BasisCoreAction::ExitPairIoc { .. }));
    }

    #[test]
    fn missing_oracle_blocks_new_entries_when_required_while_keeping_exits_and_adl_alive() {
        let constraints = BasisLegConstraints::default();
        let mut guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();
        let _ = &mut guard;

        let p_entry =
            NormalizedLegBook::from_l1(2_000, 2_000, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let h_entry =
            NormalizedLegBook::from_l1(2_000, 2_000, d("100.20"), d("10"), d("100.22"), d("10"))
                .unwrap();

        // Required oracle missing (None) -> new entry MUST block fail-closed.
        let mut req_engine = BasisCoreEngine::new(base_cfg(), constraints).unwrap();
        let blocked = step_books(
            &mut req_engine,
            2_000,
            (&p_entry, &h_entry),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        );
        assert_eq!(
            blocked,
            BasisCoreAction::Hold {
                reason: "oracle_missing_reduce_only"
            }
        );
        assert_eq!(req_engine.counters.oracle_blocked_entries, 1);

        // Paired exit and ADL recovery remain permitted even when oracle is missing.
        req_engine.reconcile_positions(d("0.5"), d("-0.5"), 2_000, 2_000, 2_000);
        let p_exit =
            NormalizedLegBook::from_l1(2_100, 2_100, d("100.05"), d("10"), d("100.07"), d("10"))
                .unwrap();
        let h_exit =
            NormalizedLegBook::from_l1(2_100, 2_100, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        assert!(matches!(
            step_books(
                &mut req_engine,
                2_100,
                (&p_exit, &h_exit),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::ExitPairIoc { .. }
        ));

        req_engine.reconcile_positions(d("2.0"), d("-1.5"), 2_200, 2_200, 2_200);
        let p_adl =
            NormalizedLegBook::from_l1(2_250, 2_250, d("100.00"), d("10"), d("100.02"), d("10"))
                .unwrap();
        let h_adl =
            NormalizedLegBook::from_l1(2_250, 2_250, d("100.00"), d("10"), d("100.02"), d("10"))
                .unwrap();
        assert!(matches!(
            step_books(
                &mut req_engine,
                2_250,
                (&p_adl, &h_adl),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::EmergencyReducePrimary {
                reduce_only: true,
                ..
            }
        ));

        // Explicit opt-out allows entry with None oracle.
        let mut opt_cfg = base_cfg();
        opt_cfg.require_reference_oracle_for_entry = false;
        let mut opt_engine = BasisCoreEngine::new(opt_cfg, constraints).unwrap();
        assert!(matches!(
            step_books(
                &mut opt_engine,
                2_000,
                (&p_entry, &h_entry),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::EnterPairIoc { .. }
        ));
    }

    #[test]
    fn strict_reduce_only_recovery_holds_when_surviving_leg_book_thin_never_opening_hedge() {
        let constraints = BasisLegConstraints {
            primary_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        };
        let mut engine = BasisCoreEngine::new(base_cfg(), constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();
        engine.reconcile_positions(d("10"), d("-8"), 1_000, 1_000, 1_000);
        let thin_primary =
            NormalizedLegBook::from_l1(1_050, 1_050, d("100.00"), d("0.001"), d("100.02"), d("10"))
                .unwrap();
        let deep_hedge =
            NormalizedLegBook::from_l1(1_050, 1_050, d("100.00"), d("50"), d("100.02"), d("50"))
                .unwrap();
        let act = step_books(
            &mut engine,
            1_050,
            (&thin_primary, &deep_hedge),
            &guard,
            true,
            Some(d("100.01")),
            SessionRegime::UsRth,
        );
        assert_eq!(
            act,
            BasisCoreAction::Hold {
                reason: "residual_recovery_blocked"
            }
        );
        assert_eq!(engine.counters.hedge_residual_hedges, 0);
    }

    #[test]
    fn basis_core_enforces_funding_blackout_multi_oracle_consensus_and_rtt_budget() {
        let constraints = BasisLegConstraints {
            primary_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        };
        let mut cfg = base_cfg();
        cfg.funding_settlement = FundingSettlementConfig {
            enabled: true,
            pre_settlement_blackout_ms: 120_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 0.5,
            max_exit_bp_adjust: 5.0,
        };
        cfg.multi_oracle = Some(MultiOraclePolicy {
            min_sources: 2,
            max_oracle_age_ms: 2_000,
            max_future_skew_ms: 2_000,
            max_inter_source_spread_bps: 30.0,
        });
        cfg.latency_budget = LatencyBudgetConfig {
            enabled: true,
            window_samples: 8,
            target_rtt_ms: 50.0,
            max_entry_rtt_ms: 200.0,
            vol_drift_k: 2.0,
            max_slippage_bps: 25.0,
            min_clip_scale: 0.25,
        };
        let mut engine = BasisCoreEngine::new(cfg, constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();
        let now_ms = 10_000_u64;
        let p_book =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("99.90"), d("10"), d("99.92"), d("10"))
                .unwrap();
        let h_book =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("100.10"), d("10"), d("100.12"), d("10"))
                .unwrap();
        let good_oracles = [
            ReferenceOracleSample {
                source_id: "s1".into(),
                price: d("100.00"),
                source_ms: 9_800,
                receipt_ms: 9_900,
            },
            ReferenceOracleSample {
                source_id: "s2".into(),
                price: d("100.04"),
                source_ms: 9_850,
                receipt_ms: 9_950,
            },
        ];

        let blk = step_ctx(
            &mut engine,
            now_ms,
            (&p_book, &h_book),
            &guard,
            None,
            SessionRegime::UsRth,
            BasisMarketContext {
                funding_clock: Some(FundingClockSample {
                    next_settlement_ms: now_ms + 30_000,
                    primary_funding_bps_per_period: 3.0,
                    hedge_funding_bps_per_period: 0.0,
                    ..FundingClockSample::default()
                }),
                reference_oracles: Some(&good_oracles),
                hedge_rtt_ms: Some(40.0),
                realized_vol_bps_per_sqrt_s: Some(1.0),
                ..BasisMarketContext::default()
            },
        );
        assert_eq!(
            blk,
            BasisCoreAction::Hold {
                reason: "funding_blackout_adverse_carry"
            }
        );

        // 2. Single oracle / missing quorum fails closed on multi_oracle check.
        let single_oracle = &good_oracles[..1];
        let bad_quorum = step_ctx(
            &mut engine,
            now_ms,
            (&p_book, &h_book),
            &guard,
            None,
            SessionRegime::UsRth,
            BasisMarketContext {
                funding_clock: None,
                reference_oracles: Some(single_oracle),
                hedge_rtt_ms: Some(40.0),
                realized_vol_bps_per_sqrt_s: Some(1.0),
                ..BasisMarketContext::default()
            },
        );
        assert_eq!(
            bad_quorum,
            BasisCoreAction::Hold {
                reason: "multi_oracle_consensus_failed"
            }
        );

        // 3. Elevated RTT within budget scales down clip and widens slippage; >max_entry_rtt_ms pauses entry.
        let scaled = step_ctx(
            &mut engine,
            now_ms,
            (&p_book, &h_book),
            &guard,
            None,
            SessionRegime::UsRth,
            BasisMarketContext {
                funding_clock: None,
                reference_oracles: Some(&good_oracles),
                hedge_rtt_ms: Some(150.0),
                realized_vol_bps_per_sqrt_s: Some(1.0),
                ..BasisMarketContext::default()
            },
        );
        let BasisCoreAction::EnterPairIoc {
            qty,
            hedge_limit_px,
            ..
        } = scaled
        else {
            panic!("expected scaled EnterPairIoc, got {scaled:?}");
        };
        assert!(qty < d("0.8")); // tapered down by p95 RTT
        assert!(hedge_limit_px < d("100.10") * d("0.9992")); // widened slippage beyond base 8 bp
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, now_ms, now_ms, now_ms);

        let paused = step_ctx(
            &mut engine,
            now_ms,
            (&p_book, &h_book),
            &guard,
            None,
            SessionRegime::UsRth,
            BasisMarketContext {
                funding_clock: None,
                reference_oracles: Some(&good_oracles),
                hedge_rtt_ms: Some(300.0),
                realized_vol_bps_per_sqrt_s: Some(1.0),
                ..BasisMarketContext::default()
            },
        );
        assert_eq!(
            paused,
            BasisCoreAction::Hold {
                reason: "latency_budget_exceeded"
            }
        );
    }

    #[test]
    fn basis_core_rejects_under_floor_latency_slippage_and_fails_closed_on_nan_funding_while_allowing_exit()
     {
        let mut under_floor_cfg = base_cfg();
        under_floor_cfg.latency_budget = LatencyBudgetConfig {
            enabled: true,
            window_samples: 8,
            target_rtt_ms: 50.0,
            max_entry_rtt_ms: 200.0,
            vol_drift_k: 2.0,
            max_slippage_bps: 5.0, // < slippage_bps (8.0)
            min_clip_scale: 0.25,
        };
        assert!(under_floor_cfg.validate().is_err());
        under_floor_cfg.latency_budget.max_slippage_bps = under_floor_cfg.slippage_bps;
        assert!(under_floor_cfg.validate().is_ok());

        let constraints = BasisLegConstraints {
            primary_step_size: d("0.01"),
            primary_min_order_size: d("0.01"),
            primary_min_order_notional_usd: 5.0,
            hedge_step_size: d("0.01"),
            hedge_min_order_size: d("0.01"),
            hedge_min_order_notional_usd: 10.0,
            ..Default::default()
        };
        let mut cfg = base_cfg();
        cfg.funding_settlement = FundingSettlementConfig {
            enabled: true,
            pre_settlement_blackout_ms: 120_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 0.5,
            max_exit_bp_adjust: 5.0,
        };
        let mut engine = BasisCoreEngine::new(cfg, constraints).unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_now()).unwrap();
        let now_ms = 10_000_u64;
        let nan_funding = BasisMarketContext {
            funding_clock: Some(FundingClockSample {
                next_settlement_ms: now_ms + 30_000,
                primary_funding_bps_per_period: f64::NAN,
                hedge_funding_bps_per_period: 0.0,
                ..FundingClockSample::default()
            }),
            reference_oracles: Some(&[ReferenceOracleSample {
                source_id: "s1".into(),
                price: d("100.00"),
                source_ms: 9_850,
                receipt_ms: 9_950,
            }]),
            hedge_rtt_ms: Some(40.0),
            realized_vol_bps_per_sqrt_s: Some(1.0),
            ..BasisMarketContext::default()
        };
        let entry_p =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("99.90"), d("10"), d("99.92"), d("10"))
                .unwrap();
        let entry_h =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("100.10"), d("10"), d("100.12"), d("10"))
                .unwrap();

        let blocked = step_ctx(
            &mut engine,
            now_ms,
            (&entry_p, &entry_h),
            &guard,
            Some(d("100.00")),
            SessionRegime::UsRth,
            nan_funding,
        );
        assert_eq!(
            blocked,
            BasisCoreAction::Hold {
                reason: "invalid_funding_clock"
            }
        );

        // Open paired position must still emit reduce-only exit under the same NaN funding clock.
        engine.reconcile_positions(
            d("0.5"),
            d("-0.5"),
            now_ms - 5_000,
            now_ms - 5_000,
            now_ms - 5_000,
        );
        let exit_p =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("100.10"), d("10"), d("100.12"), d("10"))
                .unwrap();
        let exit_h =
            NormalizedLegBook::from_l1(now_ms, now_ms, d("99.90"), d("10"), d("99.92"), d("10"))
                .unwrap();
        let exit_act = step_ctx(
            &mut engine,
            now_ms,
            (&exit_p, &exit_h),
            &guard,
            Some(d("100.00")),
            SessionRegime::UsRth,
            nan_funding,
        );
        assert!(matches!(
            exit_act,
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy: false,
                ..
            }
        ));
    }

    #[test]
    fn spread_cost_entry_coeff_blocks_wide_simultaneous_books_and_defaults_to_zero() {
        let mut cfg = base_cfg();
        cfg.spread_cost_entry_coeff = 0.5;
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1_000).unwrap();
        let mut engine = BasisCoreEngine::new(cfg, BasisLegConstraints::default()).unwrap();

        let p =
            NormalizedLegBook::from_l1(10_000, 10_000, d("99.91"), d("10"), d("100.01"), d("10"))
                .unwrap();
        let h =
            NormalizedLegBook::from_l1(10_000, 10_000, d("100.12"), d("10"), d("100.22"), d("10"))
                .unwrap();
        let act = step_ctx(
            &mut engine,
            10_000,
            (&p, &h),
            &guard,
            Some(d("100.05")),
            SessionRegime::OffHours,
            BasisMarketContext::default(),
        );
        assert_eq!(
            act,
            BasisCoreAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        let mut bad = base_cfg();
        bad.spread_cost_entry_coeff = -0.1;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn normalized_leg_book_vwap_within_limit_walks_l2_levels_and_preserves_l1_touch() {
        let mut book =
            NormalizedLegBook::from_l1(1_000, 1_000, d("99.9"), d("0.25"), d("100.0"), d("0.4"))
                .unwrap();
        book.bids = vec![(d("99.9"), d("0.25")), (d("99.5"), d("0.75"))];
        book.asks = vec![
            (d("100.0"), d("0.4")),
            (d("100.5"), d("0.6")),
            (d("102.0"), d("5.0")),
        ];

        // 1. Single-level buy fits within L1 exact price without rounding drift.
        assert_eq!(
            book.vwap_within_limit(true, d("101.0"), d("0.4")),
            Some(d("100.0"))
        );
        // 2. Multi-level buy walks L1 (0.4 @ 100.0 = 40.0) + L2 (0.6 @ 100.5 = 60.3) => 100.3.
        assert_eq!(
            book.vwap_within_limit(true, d("101.0"), d("1.0")),
            Some(d("100.3"))
        );
        // 3. Limit below L2 cuts off available depth (only 0.4 visible <= 100.4), returning None for 1.0.
        assert_eq!(book.visible_size_within_limit(true, d("100.4")), d("0.4"));
        assert_eq!(book.vwap_within_limit(true, d("100.4"), d("1.0")), None);

        // 4. Multi-level sell walks L1 (0.25 @ 99.9 = 24.975) + L2 (0.75 @ 99.5 = 74.625) => 99.6.
        assert_eq!(
            book.vwap_within_limit(false, d("99.5"), d("1.0")),
            Some(d("99.6"))
        );
        assert_eq!(book.vwap_within_limit(false, d("99.6"), d("1.0")), None);

        // 5. Empty-levels L1 fallback matches touch and enforces limit + size.
        book.asks.clear();
        assert_eq!(
            book.vwap_within_limit(true, d("100.0"), d("0.4")),
            Some(d("100.0"))
        );
        assert_eq!(book.vwap_within_limit(true, d("100.0"), d("0.5")), None);
        assert_eq!(book.vwap_within_limit(true, d("99.95"), d("0.4")), None);
        assert_eq!(
            book.vwap_within_limit(true, d("100.0"), Decimal::ZERO),
            None
        );
    }

    #[test]
    fn wp1a_basis_core_characterization_matches_frozen_baseline() {
        use super::wp1_shared_fixtures::*;

        let guard = healthy_guard();
        let constraints = shared_constraints();

        // 1. Entry (+20 bp) -> unified WP1-C plan_arb scales depth by take_fraction=0.5; mid-bounded clip=4.98.
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        let f_entry = fixture_entry_20bp();
        let (p, h) = to_normalized_books(f_entry);
        match step_books(
            &mut engine,
            f_entry.now_ms,
            (&p, &h),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        ) {
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                qty,
                raw_edge_bp,
                req_edge_bp,
                brake_scale,
                ..
            } => {
                assert!(direction_primary_buy);
                assert_eq!(qty, d("4.98"));
                assert!((raw_edge_bp - 20.0).abs() < 1e-6);
                assert!((req_edge_bp - 10.0).abs() < 1e-6);
                assert_eq!(brake_scale, 1.0);
            }
            other => panic!("expected EnterPairIoc, got {other:?}"),
        }

        // 2. Leung-Li structural cap (+45 bp > 35 bp).
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        let f_ll = fixture_leung_li_45bp();
        let (p, h) = to_normalized_books(f_ll);
        assert_eq!(
            step_books(
                &mut engine,
                f_ll.now_ms,
                (&p, &h),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::Hold {
                reason: "leung_li_structural_cap"
            }
        );

        // 3. Asymmetric ladder penalty (10 units open -> ~$1000 / $2000 -> req = 10.67 bp > 10.5 bp).
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        engine.reconcile_positions(d("10"), d("-10"), 1_000, 1_000, 1_000);
        let f_lad = fixture_ladder_10_5bp();
        let (p, h) = to_normalized_books(f_lad);
        assert_eq!(
            step_books(
                &mut engine,
                f_lad.now_ms,
                (&p, &h),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::Hold {
                reason: "below_entry_threshold"
            }
        );

        // 4. Exit reversal (+2 primary, -2 hedge -> closes 2 units).
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        engine.reconcile_positions(d("2"), d("-2"), 1_000, 1_000, 1_000);
        let f_exit = fixture_exit_reversal();
        let (p, h) = to_normalized_books(f_exit);
        assert!(
            matches!(step_books(&mut engine, f_exit.now_ms, (&p, &h), &guard, true, None, SessionRegime::UsRth), BasisCoreAction::ExitPairIoc { direction_primary_buy: false, qty, timed_out: false, .. } if qty == d("2"))
        );

        // 5. Unhedged residual (+5 primary, -2 hedge -> BasisCore reduces Primary with reduce_only=true).
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        engine.reconcile_positions(d("5"), d("-2"), 9_950, 9_950, 9_950);
        let (p, h) = to_normalized_books(f_entry);
        assert!(
            matches!(step_books(&mut engine, f_entry.now_ms, (&p, &h), &guard, true, None, SessionRegime::UsRth), BasisCoreAction::EmergencyReducePrimary { is_buy: false, qty, reduce_only: true, .. } if qty == d("3"))
        );

        // 6. Stale primary book (300 ms > 250 ms).
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        let f_stale = fixture_stale_primary();
        let (p, h) = to_normalized_books(f_stale);
        assert_eq!(
            step_books(
                &mut engine,
                f_stale.now_ms,
                (&p, &h),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::Hold {
                reason: "stale_primary_book"
            }
        );

        // 7. Daily loss halted.
        let halted = breached_guard();
        let mut engine = BasisCoreEngine::new(shared_basis_core_config(), constraints).unwrap();
        let (p, h) = to_normalized_books(f_entry);
        assert_eq!(
            step_books(
                &mut engine,
                f_entry.now_ms,
                (&p, &h),
                &halted,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::Hold {
                reason: "daily_loss_halted"
            }
        );
    }

    #[test]
    fn wp1c_plan_arb_filters_l2_levels_after_fees_and_applies_half_take_fraction() {
        let mut p =
            NormalizedLegBook::from_l1(10_000, 10_000, d("99.95"), d("5"), d("100.00"), d("2.0"))
                .unwrap();
        p.asks = vec![(d("100.00"), d("2.0")), (d("100.12"), d("4.0"))];
        let mut h =
            NormalizedLegBook::from_l1(10_000, 10_000, d("100.25"), d("3.0"), d("100.30"), d("5"))
                .unwrap();
        h.bids = vec![(d("100.25"), d("3.0")), (d("100.10"), d("5.0"))];

        let res = plan_arb(&p, &h, true, 16.3, d("100.20"), d("100.05"), 0.5).unwrap();
        assert_eq!(res.matched_profitable_qty, d("2.0"));
        assert_eq!(res.scaled_qty, d("1.0"));

        let mut cfg = base_cfg();
        cfg.require_reference_oracle_for_entry = false;
        cfg.clip_usd = 1_000.0;
        cfg.max_notional_usd = 2_000.0;
        cfg.max_order_usd = 1_000.0;
        cfg.max_total_notional_usd = 2_000.0;
        cfg.primary_entry_fee_bps = 2.25;
        cfg.primary_exit_fee_bps = 2.25;
        cfg.hedge_entry_fee_bps = 0.90;
        cfg.hedge_exit_fee_bps = 0.90;
        let guard = DailyLossGuard::open(None, 0.05, 5_000.0, 100).unwrap();
        let mut engine = BasisCoreEngine::new(cfg, BasisLegConstraints::default()).unwrap();
        match step_books(
            &mut engine,
            10_000,
            (&p, &h),
            &guard,
            true,
            None,
            SessionRegime::UsRth,
        ) {
            BasisCoreAction::EnterPairIoc {
                qty, req_edge_bp, ..
            } => {
                assert_eq!(qty, d("1.0"));
                assert!((req_edge_bp - 16.30).abs() < 1e-9);
            }
            other => panic!("expected EnterPairIoc with take_fraction=0.5, got {other:?}"),
        }
    }

    #[test]
    fn wp1c_session_regime_at_tracks_et_hours_weekends_and_dst() {
        let to_ms = |y: i32, m: u32, d: u32, hh: u32, mm: u32| -> u64 {
            let dt = NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(hh, mm, 0)
                .unwrap();
            u64::try_from(dt.and_utc().timestamp_millis()).unwrap()
        };
        // Winter EST (UTC-5): 2026-01-15 (Thu): 09:30 ET = 14:30 UTC; 16:00 ET = 21:00 UTC.
        assert_eq!(
            session_regime_at(to_ms(2026, 1, 15, 13, 59)),
            SessionRegime::PreMarket
        );
        assert_eq!(
            session_regime_at(to_ms(2026, 1, 15, 14, 30)),
            SessionRegime::UsRth
        );
        assert_eq!(
            session_regime_at(to_ms(2026, 1, 15, 21, 0)),
            SessionRegime::PostMarket
        );
        assert_eq!(
            session_regime_at(to_ms(2026, 1, 15, 1, 0)),
            SessionRegime::OffHours
        );
        // Summer EDT (UTC-4): 2026-07-15 (Wed): 09:30 ET = 13:30 UTC; 16:00 ET = 20:00 UTC.
        assert_eq!(
            session_regime_at(to_ms(2026, 7, 15, 13, 29)),
            SessionRegime::PreMarket
        );
        assert_eq!(
            session_regime_at(to_ms(2026, 7, 15, 13, 30)),
            SessionRegime::UsRth
        );
        assert_eq!(
            session_regime_at(to_ms(2026, 7, 15, 20, 0)),
            SessionRegime::PostMarket
        );
        // Weekend: 2026-07-18 (Sat) -> OffHours even at 15:00 UTC.
        assert_eq!(
            session_regime_at(to_ms(2026, 7, 18, 15, 0)),
            SessionRegime::OffHours
        );
    }

    #[test]
    fn basis_core_session_bands_and_toxicity_guard_enforce_entry_only_safety() {
        let mut cfg = base_cfg();
        cfg.require_reference_oracle_for_entry = false;
        cfg.session_bands = Some(BasisSessionBandsConfig {
            enabled: true,
            us_rth: BasisSessionBandParams {
                entry_bp: 5.0,
                exit_bp: 0.0,
                max_entry_bp: 25.0,
                slippage_bps: 8.0,
                persist_ms: Some(250),
            },
            non_rth: BasisSessionBandParams {
                entry_bp: 12.0,
                exit_bp: 1.0,
                max_entry_bp: 40.0,
                slippage_bps: 10.0,
                persist_ms: Some(0),
            },
        });
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_primary_age_ms: 150,
            max_entry_hedge_age_ms: 150,
            max_entry_combined_spread_bps: 12.0,
            jump_window_ms: 3_000,
            max_hedge_abs_move_bps: 15.0,
        };
        let guard = DailyLossGuard::open(None, 0.05, 5_000.0, 100).unwrap();
        let mut engine = BasisCoreEngine::new(cfg, BasisLegConstraints::default()).unwrap();

        // 1. 9.0 bp edge clears UsRth (5.0 bp, requires 250ms persist) but NOT OffHours (12.0 bp).
        let p_ok =
            NormalizedLegBook::from_l1(10_000, 10_000, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let h_9bp =
            NormalizedLegBook::from_l1(10_000, 10_000, d("100.09"), d("10"), d("100.11"), d("10"))
                .unwrap();
        assert_eq!(
            step_books(
                &mut engine,
                10_000,
                (&p_ok, &h_9bp),
                &guard,
                true,
                None,
                SessionRegime::OffHours
            ),
            BasisCoreAction::Hold {
                reason: "below_entry_threshold"
            }
        );
        assert_eq!(
            step_books(
                &mut engine,
                10_000,
                (&p_ok, &h_9bp),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::Hold {
                reason: "persistence_arming"
            }
        );
        let p_ok_2 =
            NormalizedLegBook::from_l1(10_250, 10_250, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let h_9bp_2 =
            NormalizedLegBook::from_l1(10_250, 10_250, d("100.09"), d("10"), d("100.11"), d("10"))
                .unwrap();
        assert!(matches!(
            step_books(
                &mut engine,
                10_250,
                (&p_ok_2, &h_9bp_2),
                &guard,
                true,
                None,
                SessionRegime::UsRth
            ),
            BasisCoreAction::EnterPairIoc { .. }
        ));

        // 2. While holding paired inventory, Priority 1 exit is NEVER blocked by entry toxicity guard!
        engine.reconcile_positions(d("1.0"), d("-1.0"), 10_250, 10_250, 10_250);
        let p_exit_stale =
            NormalizedLegBook::from_l1(10_300, 10_300, d("100.20"), d("10"), d("100.35"), d("10"))
                .unwrap();
        let h_exit_jump =
            NormalizedLegBook::from_l1(10_300, 10_300, d("99.80"), d("10"), d("99.85"), d("10"))
                .unwrap();
        assert!(matches!(
            step_books(
                &mut engine,
                10_500,
                (&p_exit_stale, &h_exit_jump),
                &guard,
                true,
                None,
                SessionRegime::OffHours
            ),
            BasisCoreAction::ExitPairIoc { .. }
        ));

        // 3. When flat again: verify freshness, wide spread, and hedge jump toxicity blocks.
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, 10_500, 10_500, 10_500);
        let p_stale_entry =
            NormalizedLegBook::from_l1(11_400, 11_400, d("99.98"), d("10"), d("100.00"), d("10"))
                .unwrap();
        let h_fresh =
            NormalizedLegBook::from_l1(11_550, 11_550, d("100.20"), d("10"), d("100.22"), d("10"))
                .unwrap();
        assert_eq!(
            step_books(
                &mut engine,
                11_600,
                (&p_stale_entry, &h_fresh),
                &guard,
                true,
                None,
                SessionRegime::OffHours
            ),
            BasisCoreAction::Hold {
                reason: "toxicity_stale_entry_primary"
            }
        );

        let p_wide =
            NormalizedLegBook::from_l1(11_600, 11_600, d("99.80"), d("10"), d("100.00"), d("10"))
                .unwrap();
        assert_eq!(
            step_books(
                &mut engine,
                11_600,
                (&p_wide, &h_fresh),
                &guard,
                true,
                None,
                SessionRegime::OffHours
            ),
            BasisCoreAction::Hold {
                reason: "toxicity_wide_spread"
            }
        );

        let p_clean =
            NormalizedLegBook::from_l1(11_700, 11_700, d("100.18"), d("10"), d("100.20"), d("10"))
                .unwrap();
        let h_jumped =
            NormalizedLegBook::from_l1(11_700, 11_700, d("100.40"), d("10"), d("100.42"), d("10"))
                .unwrap();
        assert_eq!(
            step_books(
                &mut engine,
                11_700,
                (&p_clean, &h_jumped),
                &guard,
                true,
                None,
                SessionRegime::OffHours
            ),
            BasisCoreAction::Hold {
                reason: "toxicity_hedge_jump_velocity"
            }
        );
        assert_eq!(engine.counters.toxicity_blocked_entries, 3);
    }

    #[test]
    fn set_constraints_recomputes_dust_qty_for_shrunk_and_grown_step_sizes() {
        let mk_c = |step| BasisLegConstraints {
            primary_step_size: step,
            primary_min_order_size: step,
            primary_min_order_notional_usd: 0.0,
            hedge_step_size: step,
            hedge_min_order_size: step,
            hedge_min_order_notional_usd: 0.0,
            ..BasisLegConstraints::default()
        };
        let guard = DailyLossGuard::open(None, 0.05, 5_000.0, 100).unwrap();
        let mut engine = BasisCoreEngine::new(base_cfg(), mk_c(d("0.01"))).unwrap();
        assert_eq!(engine.dust_qty, d("0.005"));
        let book =
            NormalizedLegBook::from_l1(1_050, 1_050, d("99.99"), d("10"), d("100.01"), d("10"))
                .unwrap();
        // Shrinking step sizes must tighten dust_qty so a 5-lot residual triggers recovery.
        engine.set_constraints(mk_c(d("0.001")));
        assert_eq!(engine.dust_qty, d("0.0005"));
        engine.reconcile_positions(d("0.005"), Decimal::ZERO, 1_000, 1_000, 1_000);
        let shrunk = step_books(
            &mut engine,
            1_050,
            (&book, &book),
            &guard,
            true,
            Some(d("100.00")),
            SessionRegime::UsRth,
        );
        assert!(matches!(
            shrunk,
            BasisCoreAction::EmergencyReducePrimary { .. }
        ));
        // Growing step sizes widens dust_qty so sub-half-step dust is flat Hold.
        engine.set_constraints(mk_c(d("0.1")));
        assert_eq!(engine.dust_qty, d("0.05"));
        engine.reconcile_positions(d("0.005"), Decimal::ZERO, 1_050, 1_050, 1_050);
        let grown = step_books(
            &mut engine,
            1_050,
            (&book, &book),
            &guard,
            true,
            Some(d("100.00")),
            SessionRegime::UsRth,
        );
        assert!(matches!(grown, BasisCoreAction::Hold { .. }));
        // Invalid constraints (zero step size) must leave constraints and dust_qty untouched.
        engine.set_constraints(BasisLegConstraints {
            primary_step_size: Decimal::ZERO,
            ..engine.constraints()
        });
        assert_eq!(engine.constraints().primary_step_size, d("0.1"));
        assert_eq!(engine.dust_qty, d("0.05"));
    }
}

#[cfg(test)]
#[path = "basis_core_kalman_tests.rs"]
mod kalman_fix_tests;
