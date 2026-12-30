//! Cross-stablecoin FX quote representation, sided conversion multipliers, and trust-state
//! resolution separating voluntary exits from mandatory risk-exit `1:1` parity fallbacks.

use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Hard plausibility ceiling (bps from `$1.00`, i.e., USD prices inside `[0.50, 1.50]`) beyond
/// which a stablecoin FX print is treated as corrupt/untrusted (`parity_fallback = true`) rather
/// than a real depeg, preventing `Decimal` scaling overflows and phantom exits / PnL corruption.
pub const MAX_TRUSTED_STABLECOIN_DEPEG_BPS: f64 = 5_000.0;

/// Sided cross-stablecoin FX multipliers converting primary prices into hedge quote currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FxScaleTriple {
    /// Unbiased mid primary->hedge multiplier (`Decimal::ONE` on same-currency or parity fallback).
    pub mid: Decimal,
    /// Conservative multiplier when buying primary / selling hedge (`>= mid`).
    pub buy_primary: Decimal,
    /// Conservative multiplier when selling primary / buying hedge (`<= mid`).
    pub sell_primary: Decimal,
}

impl FxScaleTriple {
    pub const PARITY: Self = Self {
        mid: Decimal::ONE,
        buy_primary: Decimal::ONE,
        sell_primary: Decimal::ONE,
    };

    #[must_use]
    pub fn uniform(scale: Decimal) -> Self {
        Self {
            mid: scale,
            buy_primary: scale,
            sell_primary: scale,
        }
    }

    #[must_use]
    pub fn for_primary_side(self, primary_is_buy: bool) -> Decimal {
        if primary_is_buy {
            self.buy_primary
        } else {
            self.sell_primary
        }
    }
}

/// Resolved cross-stablecoin FX multipliers and trust state for a single evaluation tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFx {
    pub scales: FxScaleTriple,
    /// Present whenever new entries must be blocked (missing, stale, future, invalid, or depeg).
    pub entry_block_reason: Option<String>,
    /// True ONLY when no fresh valid FX quote was available and multipliers degraded to `1:1`
    /// parity fallback (blocks voluntary exits while keeping mandatory risk exits unblocked).
    /// False on same-currency pairs and on fresh valid depeg quotes priced at true live FX.
    pub parity_fallback: bool,
}

impl ResolvedFx {
    #[must_use]
    pub fn same_currency() -> Self {
        Self {
            scales: FxScaleTriple::PARITY,
            entry_block_reason: None,
            parity_fallback: false,
        }
    }

    #[must_use]
    pub fn parity_fallback(reason: impl Into<String>) -> Self {
        Self {
            scales: FxScaleTriple::PARITY,
            entry_block_reason: Some(reason.into()),
            parity_fallback: true,
        }
    }

    #[must_use]
    pub fn for_primary_side(&self, primary_is_buy: bool) -> Decimal {
        self.scales.for_primary_side(primary_is_buy)
    }
}

pub(in crate::strategy) fn scale_book_prices_sided(
    book: &NormalizedLegBook,
    scales: FxScaleTriple,
) -> Result<NormalizedLegBook> {
    ensure!(
        scales.mid > Decimal::ZERO
            && scales.buy_primary > Decimal::ZERO
            && scales.sell_primary > Decimal::ZERO
            && scales.sell_primary <= scales.buy_primary,
        "FX scale factors must be positive and ordered (sell_primary <= buy_primary)"
    );
    if scales == FxScaleTriple::PARITY {
        return Ok(book.clone());
    }
    let scale_levels =
        |levels: &[(Decimal, Decimal)], mult: Decimal| -> Result<Vec<(Decimal, Decimal)>> {
            levels
                .iter()
                .map(|&(px, sz)| Ok((px.checked_mul(mult).context("FX price overflow")?, sz)))
                .collect()
        };
    Ok(NormalizedLegBook {
        source_ms: book.source_ms,
        receipt_ms: book.receipt_ms,
        bid_px: book
            .bid_px
            .checked_mul(scales.sell_primary)
            .context("FX bid overflow")?,
        bid_sz: book.bid_sz,
        ask_px: book
            .ask_px
            .checked_mul(scales.buy_primary)
            .context("FX ask overflow")?,
        ask_sz: book.ask_sz,
        bids: scale_levels(&book.bids, scales.sell_primary)?,
        asks: scale_levels(&book.asks, scales.buy_primary)?,
    })
}

pub(in crate::strategy) fn scale_book_prices(
    book: &NormalizedLegBook,
    mult: Decimal,
) -> Result<NormalizedLegBook> {
    scale_book_prices_sided(book, FxScaleTriple::uniform(mult))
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
    /// Optional executable bid/ask USD prices for primary and hedge settlement assets.
    #[serde(default)]
    pub primary_bid_usd: Option<f64>,
    #[serde(default)]
    pub primary_ask_usd: Option<f64>,
    #[serde(default)]
    pub hedge_bid_usd: Option<f64>,
    #[serde(default)]
    pub hedge_ask_usd: Option<f64>,
}

impl FxQuote {
    #[must_use]
    pub fn new(primary_usd: f64, hedge_usd: f64, observed_at_ms: u64) -> Self {
        Self {
            primary_usd,
            hedge_usd,
            observed_at_ms,
            worst_depeg_bps: None,
            primary_bid_usd: None,
            primary_ask_usd: None,
            hedge_bid_usd: None,
            hedge_ask_usd: None,
        }
    }

    #[must_use]
    pub fn with_sided_bbo(
        mut self,
        primary_bid_usd: f64,
        primary_ask_usd: f64,
        hedge_bid_usd: f64,
        hedge_ask_usd: f64,
    ) -> Self {
        self.primary_bid_usd = Some(primary_bid_usd);
        self.primary_ask_usd = Some(primary_ask_usd);
        self.hedge_bid_usd = Some(hedge_bid_usd);
        self.hedge_ask_usd = Some(hedge_ask_usd);
        self
    }

    pub fn ratio_primary_to_hedge(&self) -> Option<f64> {
        if self.primary_usd.is_finite()
            && self.hedge_usd.is_finite()
            && self.primary_usd > 0.0
            && self.hedge_usd > 0.0
        {
            let ratio = self.primary_usd / self.hedge_usd;
            (ratio.is_finite() && ratio > 0.0).then_some(ratio)
        } else {
            None
        }
    }

    /// Resolve `(mid, buy_primary, sell_primary)` conversion ratios (`primary -> hedge`).
    /// Rejects partial or crossed sided quotes (`bid > ask`, `bid > mid`, `ask < mid`).
    pub fn sided_ratios_primary_to_hedge(&self) -> Option<(f64, f64, f64)> {
        let mid = self.ratio_primary_to_hedge()?;
        let resolve_bbo = |fair: f64, bid: Option<f64>, ask: Option<f64>| -> Option<(f64, f64)> {
            match (bid, ask) {
                (None, None) => Some((fair, fair)),
                (Some(b), Some(a))
                    if b.is_finite() && a.is_finite() && b > 0.0 && b <= fair && fair <= a =>
                {
                    Some((b, a))
                }
                _ => None,
            }
        };
        let (p_bid, p_ask) =
            resolve_bbo(self.primary_usd, self.primary_bid_usd, self.primary_ask_usd)?;
        let (h_bid, h_ask) = resolve_bbo(self.hedge_usd, self.hedge_bid_usd, self.hedge_ask_usd)?;
        let buy_primary = p_ask / h_bid;
        let sell_primary = p_bid / h_ask;
        (buy_primary.is_finite()
            && sell_primary.is_finite()
            && sell_primary > 0.0
            && sell_primary <= mid
            && mid <= buy_primary)
            .then_some((mid, buy_primary, sell_primary))
    }

    pub fn max_depeg_bps(&self) -> f64 {
        let mut worst = 0.0_f64;
        for px in [Some(self.primary_usd), Some(self.hedge_usd)]
            .into_iter()
            .chain([
                self.primary_bid_usd,
                self.primary_ask_usd,
                self.hedge_bid_usd,
                self.hedge_ask_usd,
            ])
            .flatten()
        {
            if !px.is_finite() || px <= 0.0 {
                return f64::INFINITY;
            }
            let d = (px - 1.0).abs() * 10_000.0;
            if !d.is_finite() {
                return f64::INFINITY;
            }
            worst = worst.max(d);
        }
        match self.worst_depeg_bps {
            Some(w) if w.is_finite() && w >= 0.0 => worst.max(w),
            Some(_) => f64::INFINITY,
            None => worst,
        }
    }
}

pub(super) fn resolve_fx_with_bounds(
    requires_peg: bool,
    fx_quote: Option<FxQuote>,
    now_ms: u64,
    max_venue_clock_skew_ms: u64,
    max_fx_age_ms: u64,
    max_depeg_bps: f64,
) -> Result<ResolvedFx> {
    if !requires_peg {
        return Ok(ResolvedFx::same_currency());
    }
    let Some(fx) = fx_quote else {
        return Ok(ResolvedFx::parity_fallback(
            "missing_cross_stablecoin_fx_quote",
        ));
    };
    if fx.observed_at_ms > now_ms.saturating_add(max_venue_clock_skew_ms) {
        return Ok(ResolvedFx::parity_fallback("future_cross_stablecoin_fx"));
    }
    let age_ms = now_ms.saturating_sub(fx.observed_at_ms);
    if age_ms > max_fx_age_ms {
        return Ok(ResolvedFx::parity_fallback(format!(
            "stale_cross_stablecoin_fx:{age_ms}ms"
        )));
    }
    let Some((mid_f, buy_f, sell_f)) = fx.sided_ratios_primary_to_hedge() else {
        return Ok(ResolvedFx::parity_fallback("invalid_cross_stablecoin_fx"));
    };
    let (Some(mid), Some(buy_primary), Some(sell_primary)) = (
        Decimal::from_f64_retain(mid_f),
        Decimal::from_f64_retain(buy_f),
        Decimal::from_f64_retain(sell_f),
    ) else {
        return Ok(ResolvedFx::parity_fallback("invalid_cross_stablecoin_fx"));
    };
    if !(mid > Decimal::ZERO
        && buy_primary > Decimal::ZERO
        && sell_primary > Decimal::ZERO
        && sell_primary <= mid
        && mid <= buy_primary)
    {
        return Ok(ResolvedFx::parity_fallback("invalid_cross_stablecoin_fx"));
    }
    let depeg = fx.max_depeg_bps();
    if !depeg.is_finite() || depeg > MAX_TRUSTED_STABLECOIN_DEPEG_BPS {
        return Ok(ResolvedFx::parity_fallback("invalid_cross_stablecoin_fx"));
    }
    let entry_block_reason =
        (depeg > max_depeg_bps).then(|| format!("cross_stablecoin_depeg:{depeg:.2}bp"));
    Ok(ResolvedFx {
        scales: FxScaleTriple {
            mid,
            buy_primary,
            sell_primary,
        },
        entry_block_reason,
        parity_fallback: false,
    })
}
