//! Pure execution metrics, fee estimation, and passive-exit eligibility helpers for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook};
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisMetrics};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Last validated hedge-leg mid price and original freshness timestamps used for open-position valuation.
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct BookContentSnapshot {
    bid_px: Decimal,
    bid_sz: Decimal,
    ask_px: Decimal,
    ask_sz: Decimal,
    bids: Vec<(Decimal, Decimal)>,
    asks: Vec<(Decimal, Decimal)>,
}

impl BookContentSnapshot {
    fn from_book(book: &NormalizedLegBook) -> Self {
        Self {
            bid_px: book.bid_px,
            bid_sz: book.bid_sz,
            ask_px: book.ask_px,
            ask_sz: book.ask_sz,
            bids: book.bids.clone(),
            asks: book.asks.clone(),
        }
    }
}

/// Per-leg quote-order and original-freshness watermark.
///
/// Strictly separates `valid_receipt_ms` (first local receipt time for `source_ms`, governing
/// freshness expiry) from `max_receipt_ms` (highest local receipt time seen across accepted frames,
/// governing receipt-order monotonicity).
#[derive(Debug, Clone, Default)]
pub(super) struct LegQuoteState {
    pub(super) source_ms: u64,
    pub(super) valid_receipt_ms: u64,
    pub(super) max_receipt_ms: u64,
    content: Option<BookContentSnapshot>,
    same_source_conflicted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LegQuoteOrder {
    /// First valid frame or strictly newer `source_ms` with non-regressing `receipt_ms`.
    Fresh { effective_receipt_ms: u64 },
    /// Exact duplicate quote content at the current `source_ms` with non-regressing `receipt_ms`;
    /// reusable only within the original `effective_receipt_ms` freshness window.
    SameSourceDuplicate { effective_receipt_ms: u64 },
    /// Same `source_ms` with conflicting prices or fillable sizes (ordering unprovable).
    SameSourceConflict,
    /// Exchange `source_ms` or local `receipt_ms` regressed behind the observed watermark.
    TimeRegressed,
    /// Failed single-leg absolute quote/freshness validation (watermark left untouched).
    InvalidBook,
}

impl LegQuoteState {
    pub(super) fn observe(&mut self, abs_valid: bool, book: &NormalizedLegBook) -> LegQuoteOrder {
        if !abs_valid {
            return LegQuoteOrder::InvalidBook;
        }
        let has_prior = self.source_ms > 0 && self.valid_receipt_ms > 0 && self.max_receipt_ms > 0;
        if !has_prior {
            self.source_ms = book.source_ms;
            self.valid_receipt_ms = book.receipt_ms;
            self.max_receipt_ms = book.receipt_ms;
            self.content = Some(BookContentSnapshot::from_book(book));
            self.same_source_conflicted = false;
            return LegQuoteOrder::Fresh {
                effective_receipt_ms: self.valid_receipt_ms,
            };
        }
        if book.source_ms < self.source_ms || book.receipt_ms < self.max_receipt_ms {
            return LegQuoteOrder::TimeRegressed;
        }
        if book.source_ms > self.source_ms {
            self.source_ms = book.source_ms;
            self.valid_receipt_ms = book.receipt_ms;
            self.max_receipt_ms = book.receipt_ms;
            self.content = Some(BookContentSnapshot::from_book(book));
            self.same_source_conflicted = false;
            return LegQuoteOrder::Fresh {
                effective_receipt_ms: self.valid_receipt_ms,
            };
        }
        // Same exchange timestamp (`book.source_ms == self.source_ms`) with non-regressing receipt:
        // always advance `max_receipt_ms` so earlier-received quotes can never overtake later ones,
        // and never extend `valid_receipt_ms` so duplicates/conflicts cannot prolong expiry.
        self.max_receipt_ms = self.max_receipt_ms.max(book.receipt_ms);
        let snap = BookContentSnapshot::from_book(book);
        if !self.same_source_conflicted && self.content.as_ref() == Some(&snap) {
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: self.valid_receipt_ms,
            }
        } else {
            self.same_source_conflicted = true;
            LegQuoteOrder::SameSourceConflict
        }
    }
}

/// Entry-admission result derived from raw primary and hedge quote-order checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BookAdmission {
    pub(super) entry_block_reason: Option<&'static str>,
    pub(super) hedge_quote_blocked: bool,
    pub(super) primary_effective_receipt_ms: Option<u64>,
    pub(super) hedge_effective_receipt_ms: Option<u64>,
}

/// Validate a raw primary-leg book independently of hedge-leg status and advance its watermark.
pub(super) fn record_primary_quote(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    raw_primary: &NormalizedLegBook,
    primary_state: &mut LegQuoteState,
) -> LegQuoteOrder {
    let abs_valid = core_cfg.primary_book_problem(now_ms, raw_primary).is_none();
    primary_state.observe(abs_valid, raw_primary)
}

/// Validate a fetched hedge-leg book independently of primary-leg or FX status, advance its
/// watermark, and refresh `last_mid` monotonically (keeping conservative `max(mid)` on same-ms
/// conflicts without extending `last_mid.receipt_ms`, and ignoring regressed/invalid frames).
pub(super) fn record_trusted_hedge_quote(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    hedge_book: &NormalizedLegBook,
    hedge_state: &mut LegQuoteState,
    last_mid: &mut TrustedMidQuote,
) -> LegQuoteOrder {
    let abs_valid = core_cfg.hedge_book_problem(now_ms, hedge_book).is_none();
    let order = hedge_state.observe(abs_valid, hedge_book);
    if let (Some(h_bid), Some(h_ask)) = (hedge_book.bid_px.to_f64(), hedge_book.ask_px.to_f64())
        && h_bid.is_finite()
        && h_ask.is_finite()
        && h_ask > 0.0
    {
        let new_mid = 0.5 * (h_bid + h_ask);
        match order {
            LegQuoteOrder::Fresh {
                effective_receipt_ms,
            } => {
                last_mid.mid_px = new_mid;
                last_mid.receipt_ms = effective_receipt_ms;
                last_mid.source_ms = hedge_book.source_ms;
            }
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms,
            } => {
                if !last_mid.mid_px.is_finite()
                    || last_mid.mid_px <= 0.0
                    || last_mid.receipt_ms == 0
                    || last_mid.source_ms == 0
                {
                    last_mid.mid_px = new_mid;
                    last_mid.receipt_ms = effective_receipt_ms;
                    last_mid.source_ms = hedge_book.source_ms;
                }
            }
            LegQuoteOrder::SameSourceConflict => {
                last_mid.mid_px = last_mid.mid_px.max(new_mid);
            }
            LegQuoteOrder::TimeRegressed | LegQuoteOrder::InvalidBook => {}
        }
    }
    order
}

/// Combined per-leg quote watermarks and trusted hedge valuation tracked by [`super::PairBasisCoordinator`].
#[derive(Debug, Clone, Default)]
pub(super) struct BookOrderState {
    pub(super) primary_quote: LegQuoteState,
    pub(super) hedge_quote: LegQuoteState,
    pub(super) last_mid: TrustedMidQuote,
}

struct LegAdmissionReasons {
    time_regressed: &'static str,
    same_ms_conflict: &'static str,
    stale_book: &'static str,
}

const PRIMARY_ADMISSION_REASONS: LegAdmissionReasons = LegAdmissionReasons {
    time_regressed: "primary_book_time_regressed",
    same_ms_conflict: "primary_book_same_ms_conflict",
    stale_book: "stale_primary_book",
};

const HEDGE_ADMISSION_REASONS: LegAdmissionReasons = LegAdmissionReasons {
    time_regressed: "hedge_book_time_regressed",
    same_ms_conflict: "hedge_book_same_ms_conflict",
    stale_book: "stale_hedge_book",
};

fn check_leg_entry_admission(
    order: LegQuoteOrder,
    now_ms: u64,
    max_book_age_ms: u64,
    reasons: &LegAdmissionReasons,
) -> Result<u64, &'static str> {
    let eff_receipt_ms = match order {
        LegQuoteOrder::Fresh {
            effective_receipt_ms,
        }
        | LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms,
        } => effective_receipt_ms,
        LegQuoteOrder::TimeRegressed => return Err(reasons.time_regressed),
        LegQuoteOrder::SameSourceConflict => return Err(reasons.same_ms_conflict),
        LegQuoteOrder::InvalidBook => return Err(reasons.stale_book),
    };
    if eff_receipt_ms == 0
        || eff_receipt_ms > now_ms
        || now_ms.saturating_sub(eff_receipt_ms) > max_book_age_ms
    {
        return Err(reasons.stale_book);
    }
    Ok(eff_receipt_ms)
}

fn effective_receipt_ms(order: LegQuoteOrder) -> Option<u64> {
    match order {
        LegQuoteOrder::Fresh {
            effective_receipt_ms,
        }
        | LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms,
        } => Some(effective_receipt_ms),
        LegQuoteOrder::SameSourceConflict
        | LegQuoteOrder::TimeRegressed
        | LegQuoteOrder::InvalidBook => None,
    }
}

/// Record a single-leg hedge book (during a primary-leg fetch error or hedge orphan unwind) and
/// return `(order, trusted_mid)` where `trusted_mid` is `Some(hm)` iff the hedge quote is ordered
/// and fresh within `max_hedge_book_age_ms` for jump-velocity tracking.
pub(super) fn record_surviving_hedge_quote(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    hedge_book: &NormalizedLegBook,
    state: &mut BookOrderState,
) -> (LegQuoteOrder, Option<f64>) {
    let h_order = record_trusted_hedge_quote(
        core_cfg,
        now_ms,
        hedge_book,
        &mut state.hedge_quote,
        &mut state.last_mid,
    );
    let hm = check_leg_entry_admission(
        h_order,
        now_ms,
        core_cfg.max_hedge_book_age_ms,
        &HEDGE_ADMISSION_REASONS,
    )
    .ok()
    .and_then(|_| {
        let (hb, ha) = (hedge_book.bid_px.to_f64()?, hedge_book.ask_px.to_f64()?);
        let hm = 0.5 * (hb + ha);
        (hb.is_finite() && ha.is_finite() && ha > 0.0 && hm.is_finite() && hm > 0.0).then_some(hm)
    });
    (h_order, hm)
}

/// Evaluate raw primary and hedge books for monotonic order, update hedge valuation, and return
/// unified entry-admission status + effective original receipt timestamps for downstream checks.
pub(super) fn admit_raw_books(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    raw_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    state: &mut BookOrderState,
) -> BookAdmission {
    let p_order = record_primary_quote(core_cfg, now_ms, raw_primary, &mut state.primary_quote);
    let h_order = record_trusted_hedge_quote(
        core_cfg,
        now_ms,
        hedge_book,
        &mut state.hedge_quote,
        &mut state.last_mid,
    );
    let p_res = check_leg_entry_admission(
        p_order,
        now_ms,
        core_cfg.max_primary_book_age_ms,
        &PRIMARY_ADMISSION_REASONS,
    );
    let h_res = check_leg_entry_admission(
        h_order,
        now_ms,
        core_cfg.max_hedge_book_age_ms,
        &HEDGE_ADMISSION_REASONS,
    );
    BookAdmission {
        entry_block_reason: p_res.err().or_else(|| h_res.err()),
        hedge_quote_blocked: h_res.is_err(),
        primary_effective_receipt_ms: effective_receipt_ms(p_order),
        hedge_effective_receipt_ms: effective_receipt_ms(h_order),
    }
}

/// Increment `valid_observations` and best observed edges ONLY when BOTH raw books passed
/// monotonic order/freshness admission, FX is valid, and FX-scaled `book_problem` is `None`.
pub(super) fn record_trusted_book_observation(
    core_cfg: &BasisCoreConfig,
    now_ms: u64,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    books_admissible: bool,
    fx_valid: bool,
    metrics: &mut PairBasisMetrics,
) {
    if books_admissible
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
        let mut state = LegQuoteState::default();
        let mut last = TrustedMidQuote::default();

        // 1) Initial trusted quote sets mid and both freshness/order watermarks.
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_000,
                &mk_book(10_000, 10_000, 10020, 10022),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: 10_000
            }
        );
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_000);

        // 2) Regressed source_ms (lower OR higher price) is ignored and never renews receipt_ms or max_receipt_ms.
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_500,
                &mk_book(9_000, 10_500, 8000, 8002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::TimeRegressed
        );
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_000);
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_500,
                &mk_book(9_500, 10_500, 12000, 12002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::TimeRegressed
        );
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 3) Regressed receipt_ms is ignored even if source_ms advanced.
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_500,
                &mk_book(10_200, 9_999, 8000, 8002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::TimeRegressed
        );
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

        // 4) Same source_ms with identical content advances max_receipt_ms without extending valid receipt_ms.
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_550,
                &mk_book(10_000, 10_550, 10020, 10022),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: 10_000
            }
        );
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_550);

        // 5) Same source_ms with conflicting price keeps max(mid), advances max_receipt_ms, does NOT extend valid receipt_ms,
        //    and blocks any subsequent frame whose receipt_ms < max_receipt_ms (even with newer source_ms = 10_001!).
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_600,
                &mk_book(10_000, 10_600, 8000, 8002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::SameSourceConflict
        );
        assert!((last.mid_px - 100.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_600);
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_700,
                &mk_book(10_000, 10_700, 11020, 11022),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::SameSourceConflict
        );
        assert!((last.mid_px - 110.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_700);
        // Frame C (Codex P1-2): source_ms = 10_001 > 10_000, receipt_ms = 10_650 < max_receipt_ms (10_700) -> REJECTED!
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_800,
                &mk_book(10_001, 10_650, 8000, 8002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::TimeRegressed
        );
        assert!((last.mid_px - 110.21).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
        assert_eq!(state.max_receipt_ms, 10_700);

        // 6) Strictly newer source_ms with receipt_ms >= max_receipt_ms accepts legitimate drops and
        //    updates freshness window (including recovery after prior quote expires).
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                16_000,
                &mk_book(16_000, 16_000, 8000, 8002),
                &mut state,
                &mut last,
            ),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: 16_000
            }
        );
        assert!((last.mid_px - 80.01).abs() < 1e-9);
        assert_eq!((last.source_ms, last.receipt_ms), (16_000, 16_000));
        assert_eq!(state.max_receipt_ms, 16_000);
    }
}
