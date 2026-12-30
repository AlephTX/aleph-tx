//! Exchange-agnostic two-leg funding join, FX-scaled multi-oracle resolution, and
//! [`PairBasisConfig`](super::PairBasisConfig) market-metadata policies.
//!
//! Enforces three safety invariants:
//! 1. **No single-leg funding fabrication**: both `primary` and `hedge` must provide fresh,
//!    in-range, non-expired [`VenueLegFundingSample`] snapshots before emitting a
//!    [`FundingClockSample`]; heterogeneous or asynchronous settlement clocks normalize ongoing
//!    exit carry via daily rates while isolating imminent `pre_settlement_blackout_ms` cashflows
//!    to the leg(s) actually settling within `funding_settlement_sync_tol_ms`.
//! 2. **FX-consistent dual-leg oracle verification**: `primary`'s oracle price is multiplied by
//!    `primary_price_scale` into hedge quote currency (and dropped whenever `corrupt_fx_fallback`
//!    is active), distinct `"primary:"`/`"hedge:"` source IDs prevent duplicate collisions in
//!    `MultiOraclePolicy`, and both `eval_primary` mid and `hedge` mid must agree with oracle(s).
//! 3. **Zero hot-path network I/O**: purely consumes synchronous snapshots from `VenuePort`.

use crate::runtime::venue_port::VenueLegFundingSample;
use crate::strategy::basis_core::{FundingClockSample, FundingSettlementConfig, NormalizedLegBook};
use crate::strategy::tail_risk::TailRiskAction;
use crate::strategy::venue_guards::{
    MultiOraclePolicy, ReferenceOracleSample, evaluate_multi_source_oracle_median,
    evaluate_reference_oracle_divergence_bps,
};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

const MAX_ABS_FUNDING_BPS_PER_PERIOD: f64 = 500.0;
const MS_PER_DAY_F64: f64 = 86_400_000.0;

fn default_max_oracle_divergence_bps() -> f64 {
    100.0
}

fn default_max_funding_sample_age_ms() -> u64 {
    120_000
}

fn default_max_oracle_sample_age_ms() -> u64 {
    60_000
}

fn default_funding_settlement_sync_tol_ms() -> u64 {
    5_000
}

/// Optional live funding-settlement and multi-oracle policy nested under [`super::PairBasisConfig`].
///
/// Defaults match the legacy `PairBasisConfig::to_basis_core_config()` behavior bit-for-bit
/// (`max_oracle_divergence_bps = 100.0`, `require_reference_oracle_for_entry = false`,
/// `multi_oracle = None`, `funding_settlement.enabled = false`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PairMarketMetaConfig {
    #[serde(default = "default_max_oracle_divergence_bps")]
    pub max_oracle_divergence_bps: f64,
    pub require_reference_oracle_for_entry: bool,
    pub multi_oracle: Option<MultiOraclePolicy>,
    pub funding_settlement: FundingSettlementConfig,
    /// When `true` alongside `funding_settlement.enabled`, block new entries if either leg lacks a
    /// fresh valid funding sample (exits and residual recovery remain permanently exempt).
    pub require_fresh_funding_for_entry: bool,
    #[serde(default = "default_max_funding_sample_age_ms")]
    pub max_funding_sample_age_ms: u64,
    #[serde(default = "default_max_oracle_sample_age_ms")]
    pub max_oracle_sample_age_ms: u64,
    #[serde(default = "default_funding_settlement_sync_tol_ms")]
    pub funding_settlement_sync_tol_ms: u64,
}

impl Default for PairMarketMetaConfig {
    fn default() -> Self {
        Self {
            max_oracle_divergence_bps: default_max_oracle_divergence_bps(),
            require_reference_oracle_for_entry: false,
            multi_oracle: None,
            funding_settlement: FundingSettlementConfig::default(),
            require_fresh_funding_for_entry: false,
            max_funding_sample_age_ms: default_max_funding_sample_age_ms(),
            max_oracle_sample_age_ms: default_max_oracle_sample_age_ms(),
            funding_settlement_sync_tol_ms: default_funding_settlement_sync_tol_ms(),
        }
    }
}

impl PairMarketMetaConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_oracle_divergence_bps.is_finite() && self.max_oracle_divergence_bps > 0.0,
            "market_meta.max_oracle_divergence_bps must be finite and > 0"
        );
        self.funding_settlement.validate()?;
        if let Some(multi) = &self.multi_oracle {
            multi.validate()?;
        }
        ensure!(
            !self.require_fresh_funding_for_entry || self.funding_settlement.enabled,
            "market_meta.require_fresh_funding_for_entry requires funding_settlement.enabled = true"
        );
        ensure!(
            self.max_funding_sample_age_ms > 0,
            "market_meta.max_funding_sample_age_ms must be > 0"
        );
        ensure!(
            self.max_oracle_sample_age_ms > 0,
            "market_meta.max_oracle_sample_age_ms must be > 0"
        );
        ensure!(
            self.funding_settlement_sync_tol_ms <= 60_000,
            "market_meta.funding_settlement_sync_tol_ms must be <= 60_000 ms"
        );
        Ok(())
    }
}

pub(crate) fn validate_leg_funding(
    sample: VenueLegFundingSample,
    now_ms: u64,
    max_age_ms: u64,
) -> Option<VenueLegFundingSample> {
    if now_ms == 0
        || !sample.rate_bps_per_period.is_finite()
        || sample.rate_bps_per_period.abs() > MAX_ABS_FUNDING_BPS_PER_PERIOD
        || sample.period_ms == 0
        || sample.next_settlement_ms == 0
        || sample.next_settlement_ms < now_ms
        || sample.sampled_at_ms == 0
        || sample.sampled_at_ms > now_ms
        || now_ms.saturating_sub(sample.sampled_at_ms) > max_age_ms
    {
        return None;
    }
    Some(sample)
}

/// Join single-venue primary and hedge funding snapshots into a unified [`FundingClockSample`].
///
/// Fails closed (`None`) whenever either leg is absent, stale, future-skewed, expired, or
/// non-finite so a missing hedge feed can never fabricate `0.0` funding and flip carry sign.
pub(crate) fn join_leg_funding_samples(
    primary: Option<VenueLegFundingSample>,
    hedge: Option<VenueLegFundingSample>,
    now_ms: u64,
    max_age_ms: u64,
    sync_tol_ms: u64,
) -> Option<FundingClockSample> {
    let p = validate_leg_funding(primary?, now_ms, max_age_ms)?;
    let h = validate_leg_funding(hedge?, now_ms, max_age_ms)?;
    let p_daily = p.rate_bps_per_period * (MS_PER_DAY_F64 / (p.period_ms as f64));
    let h_daily = h.rate_bps_per_period * (MS_PER_DAY_F64 / (h.period_ms as f64));
    if !(p_daily.is_finite() && h_daily.is_finite()) {
        return None;
    }
    let next_settlement_ms = p.next_settlement_ms.min(h.next_settlement_ms);
    let p_settling = p.next_settlement_ms.saturating_sub(next_settlement_ms) <= sync_tol_ms;
    let h_settling = h.next_settlement_ms.saturating_sub(next_settlement_ms) <= sync_tol_ms;
    let carry_rates_synchronous = p_settling && h_settling && p.period_ms == h.period_ms;
    Some(FundingClockSample {
        next_settlement_ms,
        primary_funding_bps_per_period: if p_settling {
            p.rate_bps_per_period
        } else {
            0.0
        },
        hedge_funding_bps_per_period: if h_settling {
            h.rate_bps_per_period
        } else {
            0.0
        },
        primary_daily_carry_bps: Some(p_daily),
        hedge_daily_carry_bps: Some(h_daily),
        carry_rates_synchronous,
    })
}

/// Compute exit-threshold shift (bps) induced by live funding carry.
///
/// Synchronous pairs preserve exact per-period `hedge - primary` arithmetic; asynchronous or
/// heterogeneous-period pairs normalize both legs to hourly-equivalent carry via
/// `(hedge_daily - primary_daily) / 24.0` so non-coincident settlements never drop a leg or mix
/// incompatible period units.
pub(crate) fn funding_exit_adjustment_bps(
    cfg: &FundingSettlementConfig,
    clock: Option<FundingClockSample>,
    pos_sign: i8,
) -> f64 {
    if !cfg.enabled || pos_sign == 0 {
        return 0.0;
    }
    let Some(fc) = clock else {
        return 0.0;
    };
    let net_long_carry = if fc.carry_rates_synchronous {
        if !(fc.primary_funding_bps_per_period.is_finite()
            && fc.hedge_funding_bps_per_period.is_finite())
        {
            return 0.0;
        }
        fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
    } else {
        let (Some(p_day), Some(h_day)) = (fc.primary_daily_carry_bps, fc.hedge_daily_carry_bps)
        else {
            return 0.0;
        };
        if !(p_day.is_finite() && h_day.is_finite()) {
            return 0.0;
        }
        (h_day - p_day) / 24.0
    };
    let pos_carry = if pos_sign > 0 {
        net_long_carry
    } else {
        -net_long_carry
    };
    (pos_carry * cfg.funding_exit_weight).clamp(-cfg.max_exit_bp_adjust, cfg.max_exit_bp_adjust)
}

/// Verify that both primary (FX-scaled into hedge currency) and hedge mids lie within
/// `max_divergence_bps` of `oracle_px`.
pub(crate) fn books_within_oracle_divergence(
    primary: &NormalizedLegBook,
    hedge: &NormalizedLegBook,
    oracle_px: Decimal,
    max_divergence_bps: f64,
) -> bool {
    let half = Decimal::new(5, 1);
    let primary_mid = (primary.bid_px + primary.ask_px) * half;
    let hedge_mid = (hedge.bid_px + hedge.ask_px) * half;
    matches!(
        evaluate_reference_oracle_divergence_bps(primary_mid, oracle_px, max_divergence_bps),
        Ok((_, TailRiskAction::Normal))
    ) && matches!(
        evaluate_reference_oracle_divergence_bps(hedge_mid, oracle_px, max_divergence_bps),
        Ok((_, TailRiskAction::Normal))
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedPairOracles {
    pub(crate) reference_oracle_px: Option<Decimal>,
    pub(crate) reference_oracles: Vec<ReferenceOracleSample>,
    pub(crate) oracle_entry_block_reason: Option<&'static str>,
}

enum OracleCheck {
    Fresh(ReferenceOracleSample),
    Stale,
    Invalid,
}

fn prepare_oracle_sample(
    raw: ReferenceOracleSample,
    prefix: &str,
    price_scale: Decimal,
    now_ms: u64,
    max_age_ms: u64,
    max_future_skew_ms: u64,
) -> OracleCheck {
    let src_trimmed = raw.source_id.trim();
    if src_trimmed.is_empty()
        || now_ms == 0
        || price_scale <= Decimal::ZERO
        || raw.price <= Decimal::ZERO
        || raw.receipt_ms == 0
        || raw.receipt_ms > now_ms
        || raw.source_ms == 0
        || raw.source_ms > now_ms.saturating_add(max_future_skew_ms)
    {
        return OracleCheck::Invalid;
    }
    let Some(scaled_price) = raw.price.checked_mul(price_scale) else {
        return OracleCheck::Invalid;
    };
    if scaled_price <= Decimal::ZERO {
        return OracleCheck::Invalid;
    }
    let receipt_stale = now_ms.saturating_sub(raw.receipt_ms) > max_age_ms;
    let source_stale =
        now_ms.saturating_sub(raw.source_ms) > max_age_ms.saturating_add(max_future_skew_ms);
    if receipt_stale || source_stale {
        return OracleCheck::Stale;
    }
    OracleCheck::Fresh(ReferenceOracleSample {
        source_id: format!("{prefix}:{src_trimmed}"),
        price: scaled_price,
        source_ms: raw.source_ms,
        receipt_ms: raw.receipt_ms,
    })
}

/// Resolve primary + hedge oracle feeds into hedge quote currency for [`BasisCoreEngine`].
///
/// - Multiplies `primary`'s raw oracle by `primary_price_scale` (omitting `primary` whenever
///   `primary_fx_untrusted` is true so an unscaled `1:1` or broken cross-stablecoin FX fallback
///   never fabricates a scaled oracle).
/// - In `multi_oracle` mode, passes scaled distinct-source samples to `BasisCoreEngine` for
///   strict quorum + spread consensus and verifies both `eval_primary` and `hedge_book` mids
///   against the consensus median.
/// - In single-oracle mode, requires inter-oracle consistency plus dual-leg mid agreement and
///   fails closed on corrupted/future-skewed oracle clocks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_pair_oracle_inputs(
    primary_raw: Option<ReferenceOracleSample>,
    hedge_raw: Option<ReferenceOracleSample>,
    primary_price_scale: Decimal,
    primary_fx_untrusted: bool,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    now_ms: u64,
    max_venue_clock_skew_ms: u64,
    meta: &PairMarketMetaConfig,
) -> ResolvedPairOracles {
    if let Some(policy) = &meta.multi_oracle {
        let mut samples = Vec::with_capacity(2);
        let mut invalid = false;
        if !primary_fx_untrusted && let Some(raw) = primary_raw {
            if let Some(scaled) = raw.price.checked_mul(primary_price_scale)
                && scaled > Decimal::ZERO
                && !raw.source_id.trim().is_empty()
                && primary_price_scale > Decimal::ZERO
            {
                samples.push(ReferenceOracleSample {
                    source_id: format!("primary:{}", raw.source_id.trim()),
                    price: scaled,
                    source_ms: raw.source_ms,
                    receipt_ms: raw.receipt_ms,
                });
            } else {
                invalid = true;
            }
        }
        if let Some(raw) = hedge_raw {
            if raw.price > Decimal::ZERO && !raw.source_id.trim().is_empty() {
                samples.push(ReferenceOracleSample {
                    source_id: format!("hedge:{}", raw.source_id.trim()),
                    price: raw.price,
                    source_ms: raw.source_ms,
                    receipt_ms: raw.receipt_ms,
                });
            } else {
                invalid = true;
            }
        }
        let reference_oracles = if invalid { Vec::new() } else { samples };
        let oracle_entry_block_reason = if !invalid
            && let Ok(consensus) =
                evaluate_multi_source_oracle_median(now_ms, &reference_oracles, policy)
            && !books_within_oracle_divergence(
                eval_primary,
                hedge_book,
                consensus.median_price,
                meta.max_oracle_divergence_bps,
            ) {
            Some("oracle_divergence_reduce_only")
        } else {
            None
        };
        return ResolvedPairOracles {
            reference_oracle_px: None,
            reference_oracles,
            oracle_entry_block_reason,
        };
    }

    let p_check = if primary_fx_untrusted {
        None
    } else {
        primary_raw.map(|r| {
            prepare_oracle_sample(
                r,
                "primary",
                primary_price_scale,
                now_ms,
                meta.max_oracle_sample_age_ms,
                max_venue_clock_skew_ms,
            )
        })
    };
    let h_check = hedge_raw.map(|r| {
        prepare_oracle_sample(
            r,
            "hedge",
            Decimal::ONE,
            now_ms,
            meta.max_oracle_sample_age_ms,
            max_venue_clock_skew_ms,
        )
    });

    if matches!(p_check, Some(OracleCheck::Invalid))
        || matches!(h_check, Some(OracleCheck::Invalid))
    {
        return ResolvedPairOracles {
            reference_oracle_px: None,
            reference_oracles: Vec::new(),
            oracle_entry_block_reason: Some("oracle_invalid_reduce_only"),
        };
    }

    let p_fresh = match p_check {
        Some(OracleCheck::Fresh(s)) => Some(s),
        _ => None,
    };
    let h_fresh = match h_check {
        Some(OracleCheck::Fresh(s)) => Some(s),
        _ => None,
    };

    match (p_fresh, h_fresh) {
        (Some(p), Some(h)) => {
            let half = Decimal::new(5, 1);
            let p_mid = (eval_primary.bid_px + eval_primary.ask_px) * half;
            let h_mid = (hedge_book.bid_px + hedge_book.ask_px) * half;
            let inter_ok = matches!(
                evaluate_reference_oracle_divergence_bps(
                    p.price,
                    h.price,
                    meta.max_oracle_divergence_bps
                ),
                Ok((_, TailRiskAction::Normal))
            );
            let legs_ok = matches!(
                evaluate_reference_oracle_divergence_bps(
                    p_mid,
                    p.price,
                    meta.max_oracle_divergence_bps
                ),
                Ok((_, TailRiskAction::Normal))
            ) && matches!(
                evaluate_reference_oracle_divergence_bps(
                    h_mid,
                    h.price,
                    meta.max_oracle_divergence_bps
                ),
                Ok((_, TailRiskAction::Normal))
            );
            let consensus = p
                .price
                .checked_add(h.price)
                .and_then(|s| s.checked_div(Decimal::TWO))
                .unwrap_or_else(|| p.price + (h.price - p.price) / Decimal::TWO);
            let books_ok = books_within_oracle_divergence(
                eval_primary,
                hedge_book,
                consensus,
                meta.max_oracle_divergence_bps,
            );
            ResolvedPairOracles {
                reference_oracle_px: Some(consensus),
                reference_oracles: vec![p, h],
                oracle_entry_block_reason: (!(inter_ok && legs_ok && books_ok))
                    .then_some("oracle_divergence_reduce_only"),
            }
        }
        (Some(only), None) | (None, Some(only)) => {
            let books_ok = books_within_oracle_divergence(
                eval_primary,
                hedge_book,
                only.price,
                meta.max_oracle_divergence_bps,
            );
            ResolvedPairOracles {
                reference_oracle_px: Some(only.price),
                reference_oracles: vec![only],
                oracle_entry_block_reason: (!books_ok).then_some("oracle_divergence_reduce_only"),
            }
        }
        (None, None) => ResolvedPairOracles {
            reference_oracle_px: None,
            reference_oracles: Vec::new(),
            oracle_entry_block_reason: None,
        },
    }
}

/// Decision-time market-metadata context carried into pre-dispatch [`entry::Guard`] revalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryMarketMetaDecision {
    pub(crate) direction_primary_buy: bool,
    pub(crate) primary_price_scale: Decimal,
    pub(crate) had_funding_at_decision: bool,
    pub(crate) had_oracle_at_decision: bool,
}

/// Revalidate funding-settlement blackout/freshness and oracle consensus/divergence right before
/// dispatching a new pair's opening leg, catching boundary crossings or metadata expiry that
/// occurred during async pre-send awaits or journal appends.
#[allow(clippy::too_many_arguments)]
pub(crate) fn revalidate_entry_market_meta(
    cfg: &PairMarketMetaConfig,
    max_venue_clock_skew_ms: u64,
    now_ms: u64,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    decision: EntryMarketMetaDecision,
    primary_funding: Option<VenueLegFundingSample>,
    hedge_funding: Option<VenueLegFundingSample>,
    primary_oracle: Option<ReferenceOracleSample>,
    hedge_oracle: Option<ReferenceOracleSample>,
) -> Option<&'static str> {
    if cfg.funding_settlement.enabled {
        match join_leg_funding_samples(
            primary_funding,
            hedge_funding,
            now_ms,
            cfg.max_funding_sample_age_ms,
            cfg.funding_settlement_sync_tol_ms,
        ) {
            None if cfg.require_fresh_funding_for_entry || decision.had_funding_at_decision => {
                return Some("funding_sample_missing_or_stale");
            }
            Some(fc) => {
                if !fc.primary_funding_bps_per_period.is_finite()
                    || !fc.hedge_funding_bps_per_period.is_finite()
                {
                    return Some("invalid_funding_clock");
                }
                if fc.next_settlement_ms >= now_ms
                    && fc.next_settlement_ms - now_ms
                        <= cfg.funding_settlement.pre_settlement_blackout_ms
                {
                    let dir_carry = if decision.direction_primary_buy {
                        fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
                    } else {
                        fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
                    };
                    if dir_carry < -cfg.funding_settlement.adverse_funding_block_bps {
                        return Some("funding_blackout_adverse_carry");
                    }
                }
            }
            None => {}
        }
    }

    if decision.primary_price_scale <= Decimal::ZERO {
        return Some("oracle_invalid_reduce_only");
    }
    let oracles = resolve_pair_oracle_inputs(
        primary_oracle,
        hedge_oracle,
        decision.primary_price_scale,
        false,
        eval_primary,
        hedge_book,
        now_ms,
        max_venue_clock_skew_ms,
        cfg,
    );
    if let Some(reason) = oracles.oracle_entry_block_reason {
        return Some(reason);
    }
    if let Some(ref policy) = cfg.multi_oracle {
        match evaluate_multi_source_oracle_median(now_ms, &oracles.reference_oracles, policy) {
            Ok(consensus) => {
                if !books_within_oracle_divergence(
                    eval_primary,
                    hedge_book,
                    consensus.median_price,
                    cfg.max_oracle_divergence_bps,
                ) {
                    return Some("oracle_divergence_reduce_only");
                }
            }
            Err(_) => return Some("multi_oracle_consensus_failed"),
        }
    } else {
        match oracles.reference_oracle_px {
            Some(oracle_px) => {
                if !books_within_oracle_divergence(
                    eval_primary,
                    hedge_book,
                    oracle_px,
                    cfg.max_oracle_divergence_bps,
                ) {
                    return Some("oracle_divergence_reduce_only");
                }
            }
            None if cfg.require_reference_oracle_for_entry => {
                return Some("oracle_missing_reduce_only");
            }
            None if decision.had_oracle_at_decision => {
                return Some("oracle_stale_at_dispatch");
            }
            None => {}
        }
    }
    None
}

#[cfg(test)]
#[path = "pair_basis_market_meta_tests.rs"]
mod tests;
