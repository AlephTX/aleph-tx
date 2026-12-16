//! Pure execution metrics, fee estimation, and passive-exit eligibility helpers for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook};
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisMetrics};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Last validated hedge-leg mid price and freshness timestamps used for open-position valuation.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TrustedMidQuote {
    pub(super) mid_px: f64,
    pub(super) receipt_ms: u64,
    pub(super) source_ms: u64,
}

impl TrustedMidQuote {
    /// Inclusive `[min_ts_ms, max_ts_ms]` window during which this valuation remains trustworthy.
    pub(super) fn valid_window(self, cfg: &BasisCoreConfig) -> Option<(u64, u64)> {
        if !self.mid_px.is_finite()
            || self.mid_px <= 0.0
            || self.receipt_ms == 0
            || self.source_ms == 0
        {
            return None;
        }
        let max_age = cfg.max_hedge_book_age_ms;
        let skew = cfg.max_venue_clock_skew_ms;
        let valid_from = self.receipt_ms.max(self.source_ms.saturating_sub(skew));
        let valid_until = self
            .receipt_ms
            .saturating_add(max_age)
            .min(self.source_ms.saturating_add(max_age).saturating_add(skew));
        (valid_from <= valid_until).then_some((valid_from, valid_until))
    }
}

/// Validate a fetched hedge-leg book independently of primary-leg or FX status and refresh
/// `last_mid` only when the hedge book passes `hedge_book_problem` AND does not regress in
/// exchange (`source_ms`) or local receipt (`receipt_ms`) time relative to the last trusted
/// valuation. Returns whether the hedge book passed `hedge_book_problem`.
pub(super) fn record_trusted_hedge_valuation(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    hedge_book: &NormalizedLegBook,
    last_mid: &mut TrustedMidQuote,
) -> bool {
    let hedge_ok = core_cfg.hedge_book_problem(now_ms, hedge_book).is_none();
    if hedge_ok
        && let (Some(h_bid), Some(h_ask)) = (hedge_book.bid_px.to_f64(), hedge_book.ask_px.to_f64())
        && h_bid.is_finite()
        && h_ask.is_finite()
        && h_ask > 0.0
    {
        let new_mid = 0.5 * (h_bid + h_ask);
        let has_prior = last_mid.mid_px.is_finite()
            && last_mid.mid_px > 0.0
            && last_mid.receipt_ms > 0
            && last_mid.source_ms > 0;
        if !has_prior
            || (hedge_book.source_ms > last_mid.source_ms
                && hedge_book.receipt_ms >= last_mid.receipt_ms)
        {
            last_mid.mid_px = new_mid;
            last_mid.receipt_ms = hedge_book.receipt_ms;
            last_mid.source_ms = hedge_book.source_ms;
        } else if hedge_book.source_ms == last_mid.source_ms
            && hedge_book.receipt_ms >= last_mid.receipt_ms
        {
            // Ordering within the same millisecond is unprovable: keep the conservative upper
            // price bound and never extend `receipt_ms` so repeated frozen timestamps expire.
            last_mid.mid_px = last_mid.mid_px.max(new_mid);
        }
    }
    hedge_ok
}

/// Update trusted hedge-leg valuation and (only when BOTH legs pass `book_problem` AND FX is
/// valid) increment `valid_observations` and best observed edges.
pub(super) fn record_trusted_book_observation(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    fx_valid: bool,
    last_mid: &mut TrustedMidQuote,
    metrics: &mut PairBasisMetrics,
) {
    let hedge_ok = record_trusted_hedge_valuation(core_cfg, now_ms, hedge_book, last_mid);
    if hedge_ok
        && fx_valid
        && core_cfg
            .book_problem(now_ms, eval_primary, hedge_book)
            .is_none()
        && let (Some(p_bid), Some(p_ask), Some(h_bid), Some(h_ask)) = (
            eval_primary.bid_px.to_f64(),
            eval_primary.ask_px.to_f64(),
            hedge_book.bid_px.to_f64(),
            hedge_book.ask_px.to_f64(),
        )
        && p_bid.is_finite()
        && p_ask.is_finite()
        && h_bid.is_finite()
        && h_ask.is_finite()
        && p_ask > 0.0
        && h_ask > 0.0
    {
        let first_valid_obs = metrics.valid_observations == 0;
        metrics.valid_observations += 1;
        let long_p_short_h = ((h_bid - p_ask) / p_ask) * 10_000.0;
        let short_p_long_h = ((p_bid - h_ask) / h_ask) * 10_000.0;
        if first_valid_obs || long_p_short_h > metrics.best_long_primary_edge_bp {
            metrics.best_long_primary_edge_bp = long_p_short_h;
        }
        if first_valid_obs || short_p_long_h > metrics.best_short_primary_edge_bp {
            metrics.best_short_primary_edge_bp = short_p_long_h;
        }
    }
}

/// Compute FX-adjusted realized gross edge (bps) strictly from exchange-reported average fill
/// prices on both legs; returns `None` whenever either leg lacks an authoritative fill price.
pub(super) fn compute_realized_pair_edge_bps(
    first_leg: LegRole,
    first_buy: bool,
    first_avg_px: Option<Decimal>,
    second_avg_px: Option<Decimal>,
    primary_price_scale: Decimal,
) -> Option<f64> {
    let p1 = first_avg_px?.to_f64()?;
    let p2 = second_avg_px?.to_f64()?;
    let scale = primary_price_scale.to_f64()?;
    if !(p1.is_finite()
        && p2.is_finite()
        && scale.is_finite()
        && p1 > 0.0
        && p2 > 0.0
        && scale > 0.0)
    {
        return None;
    }
    let (e1, e2) = match first_leg {
        LegRole::Primary => (p1 * scale, p2),
        LegRole::Hedge => (p1, p2 * scale),
    };
    let edge = if first_buy {
        ((e2 - e1) / e1) * 10_000.0
    } else {
        ((e1 - e2) / e2) * 10_000.0
    };
    edge.is_finite().then_some(edge)
}

/// Estimate 2-leg execution fees (`est_cycle_fee_bps`, `est_fee_usd`) distinguishing passive
/// `PostOnly` Leg-1 fills (`maker_fee_bps`) from IOC taker fills (`taker_fee_bps`), plus any
/// taker orphan-unwind on `first_leg` (`qtys.2`, which is `0` when an exit recovery closes
/// `second_leg` and is already included in `qtys.1`).
pub(super) fn estimate_cycle_fees(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_leg_passive: bool,
    qtys: (Decimal, Decimal, Decimal),
    pxs: (Option<Decimal>, Option<Decimal>, f64),
) -> (f64, f64) {
    let (first_spec, second_spec) = match first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary),
    };
    let l1_bps = if first_leg_passive {
        first_spec.maker_fee_bps
    } else {
        first_spec.taker_fee_bps
    };
    let l2_bps = second_spec.taker_fee_bps;
    let cycle_bps = l1_bps + l2_bps;
    let fallback = if pxs.2.is_finite() && pxs.2 > 0.0 {
        pxs.2
    } else {
        0.0
    };
    let p1 = pxs
        .0
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let p2 = pxs
        .1
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let q1 = qtys.0.abs().to_f64().unwrap_or(0.0);
    let q2 = qtys.1.abs().to_f64().unwrap_or(0.0);
    let qu = qtys.2.abs().to_f64().unwrap_or(0.0);
    let fee_usd =
        (q1 * p1 * l1_bps + q2 * p2 * l2_bps + qu * p1 * first_spec.taker_fee_bps) / 10_000.0;
    (
        if cycle_bps.is_finite() {
            cycle_bps
        } else {
            0.0
        },
        if fee_usd.is_finite() { fee_usd } else { 0.0 },
    )
}

/// Combine two fill slices on the same leg into an authoritative VWAP, returning `None` if any
/// positive-quantity slice lacks a fill price (never fabricating partial averages).
pub(super) fn combine_fill_vwap(
    q1: Decimal,
    px1: Option<Decimal>,
    q2: Decimal,
    px2: Option<Decimal>,
) -> Option<Decimal> {
    if q2 <= Decimal::ZERO {
        return px1;
    }
    if q1 <= Decimal::ZERO {
        return px2;
    }
    let (Some(p1), Some(p2)) = (px1, px2) else {
        return None;
    };
    let total = q1 + q2;
    if total <= Decimal::ZERO {
        return None;
    }
    Some((q1 * p1 + q2 * p2) / total)
}

/// Inputs for [`should_use_passive_leg1_exit`].
#[derive(Debug, Clone, Copy)]
pub(super) struct PassiveExitEval<'a> {
    pub(super) first_leg: LegRole,
    pub(super) first_buy: bool,
    pub(super) reduce_only: bool,
    pub(super) timed_out: bool,
    pub(super) qty: Decimal,
    pub(super) primary_book: &'a NormalizedLegBook,
    pub(super) hedge_book: &'a NormalizedLegBook,
    pub(super) primary_limit_px: Decimal,
    pub(super) hedge_limit_px: Decimal,
    pub(super) primary_price_scale: Decimal,
}

/// Compute the FX-normalized L2-VWAP crossing exit edge (bps, gross before fees) across BOTH legs
/// for `eval.qty` within `(primary_limit_px, hedge_limit_px)` in each leg's native currency.
/// Returns `None` when either leg lacks full displayed L2 depth within its limit price.
#[must_use]
pub(super) fn l2_crossing_exit_edge_bps(eval: PassiveExitEval<'_>) -> Option<f64> {
    let primary_buy = match eval.first_leg {
        LegRole::Primary => eval.first_buy,
        LegRole::Hedge => !eval.first_buy,
    };
    let primary_vwap =
        eval.primary_book
            .vwap_within_limit(primary_buy, eval.primary_limit_px, eval.qty)?;
    let hedge_vwap =
        eval.hedge_book
            .vwap_within_limit(!primary_buy, eval.hedge_limit_px, eval.qty)?;
    let scale = if eval.primary_price_scale > Decimal::ZERO {
        eval.primary_price_scale
    } else {
        Decimal::ONE
    };
    let (p_vwap, h_vwap, scale_f) = (
        primary_vwap.to_f64()?,
        hedge_vwap.to_f64()?,
        scale.to_f64()?,
    );
    let p_eval = p_vwap * scale_f;
    let (v1, v2) = match eval.first_leg {
        LegRole::Primary => (p_eval, h_vwap),
        LegRole::Hedge => (h_vwap, p_eval),
    };
    if !v1.is_finite() || !v2.is_finite() || v1 <= 0.0 || v2 <= 0.0 {
        return None;
    }
    let edge_bp = if eval.first_buy {
        (v2 - v1) / v1 * 10_000.0
    } else {
        (v1 - v2) / v1 * 10_000.0
    };
    edge_bp.is_finite().then_some(edge_bp)
}

/// Decide whether a paired order should rest a passive `PostOnly` Leg-1 exit quote instead of
/// crossing immediately via IOC.
///
/// Always returns `false` for entries, timed-out exits, or when `passive_exit_wait_ms == 0`.
/// When `passive_exit_ioc_bypass_edge_bp` is configured, uses [`l2_crossing_exit_edge_bps`] so
/// passive `PostOnly` is bypassed into immediate dual-IOC only when BOTH legs carry full L2 depth
/// AND the true VWAP crossing exit edge is `>= threshold` (preventing thin L1 top-of-book mirages
/// from triggering costly L2 sweep slippage).
#[must_use]
pub(super) fn should_use_passive_leg1_exit(
    cfg: &PairBasisConfig,
    eval: PassiveExitEval<'_>,
) -> bool {
    if !eval.reduce_only || eval.timed_out || cfg.passive_exit_wait_ms == 0 {
        return false;
    }
    let Some(bypass_bp) = cfg
        .passive_exit_ioc_bypass_edge_bp
        .filter(|v| v.is_finite())
    else {
        return true;
    };
    !l2_crossing_exit_edge_bps(eval).is_some_and(|edge| edge >= bypass_bp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_book(
        source_ms: u64,
        receipt_ms: u64,
        bid_cents: i64,
        ask_cents: i64,
    ) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(
            source_ms,
            receipt_ms,
            Decimal::new(bid_cents, 2),
            Decimal::TEN,
            Decimal::new(ask_cents, 2),
            Decimal::TEN,
        )
        .unwrap()
    }

    #[test]
    fn trusted_hedge_valuation_enforces_monotonic_timestamps_and_conservative_same_ms() {
        let cfg = BasisCoreConfig {
            primary_venue_id: "tradexyz".to_owned(),
            hedge_venue_id: "entropy".to_owned(),
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 20.0,
            max_order_usd: 20.0,
            max_total_notional_usd: 20.0,
            ladder_floor_frac: 1.0,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 60_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 250,
            slippage_bps: 10.0,
            max_oracle_divergence_bps: 0.0,
            require_reference_oracle_for_entry: false,
            residual_policy: Default::default(),
            adl_delta_breaker: Default::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 0.5,
            session_bands: None,
            toxicity_guard: Default::default(),
        };
        let mut last = TrustedMidQuote::default();

        // 1) Initial trusted quote sets mid and timestamps.
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_000,
            &mk_book(10_000, 10_000, 10020, 10022),
            &mut last,
        ));
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 2) Regressed source_ms (lower OR higher price) is ignored and never renews receipt_ms.
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_500,
            &mk_book(9_000, 10_500, 8000, 8002),
            &mut last,
        ));
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_500,
            &mk_book(9_500, 10_500, 12000, 12002),
            &mut last,
        ));
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 3) Regressed receipt_ms is ignored even if source_ms advanced.
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_500,
            &mk_book(10_200, 9_999, 8000, 8002),
            &mut last,
        ));
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 4) Same source_ms with non-regressing receipt_ms keeps max(mid) and does NOT extend receipt_ms.
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_600,
            &mk_book(10_000, 10_600, 8000, 8002),
            &mut last,
        ));
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert!(record_trusted_hedge_valuation(
            &cfg,
            10_600,
            &mk_book(10_000, 10_600, 11020, 11022),
            &mut last,
        ));
        assert!((last.mid_px - 110.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 5) Strictly newer source_ms with non-regressing receipt_ms accepts legitimate drops and
        //    updates freshness window (including recovery after prior quote expires).
        assert!(record_trusted_hedge_valuation(
            &cfg,
            16_000,
            &mk_book(16_000, 16_000, 8000, 8002),
            &mut last,
        ));
        assert!((last.mid_px - 80.01).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (16_000, 16_000));
    }
}
