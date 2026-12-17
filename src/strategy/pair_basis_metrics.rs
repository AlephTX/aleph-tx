//! Pure execution metrics, fee estimation, and passive-exit eligibility helpers for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook};
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisMetrics};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;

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

pub(super) const MAX_TRADED_SOURCE_PINS: usize = 64;

#[derive(Debug, Clone)]
struct TradedSourcePin {
    valid_receipt_ms: u64,
    max_receipt_ms: u64,
    content: BookContentSnapshot,
    conflicted: bool,
}

/// Per-leg quote-order and original-freshness watermark.
///
/// Strictly separates `valid_receipt_ms` (first local receipt time for `source_ms`, governing
/// freshness expiry) from `max_receipt_ms` (highest local receipt time seen across accepted frames,
/// governing receipt-order monotonicity). Also retains up to [`MAX_TRADED_SOURCE_PINS`]
/// `traded_pins` keyed by un-accepted `source_ms` for unwind books that priced live orders (e.g.
/// future-skewed `InvalidBook` or newer-source `TimeRegressed` receipt reversals), pruning
/// surpassed prefixes in `O(k log n)` once `self.source_ms` advances. If distinct un-passed pins
/// exceed [`MAX_TRADED_SOURCE_PINS`], no existing pin is evicted; instead
/// `pin_overflow_max_source_ms` records the highest unpinned `source_ms` and blocks new entries
/// fail-closed (while preserving exits and reductions) until `self.source_ms` strictly surpasses it.
#[derive(Debug, Clone, Default)]
pub(super) struct LegQuoteState {
    pub(super) source_ms: u64,
    pub(super) valid_receipt_ms: u64,
    pub(super) max_receipt_ms: u64,
    content: Option<BookContentSnapshot>,
    same_source_conflicted: bool,
    traded_pins: BTreeMap<u64, TradedSourcePin>,
    pin_overflow_min_source_ms: u64,
    pin_overflow_max_source_ms: u64,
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
    pub(super) fn has_pin_overflow(&self) -> bool {
        self.pin_overflow_max_source_ms > 0
    }

    pub(super) fn is_in_pin_overflow_range(&self, source_ms: u64) -> bool {
        self.pin_overflow_max_source_ms > 0
            && source_ms >= self.pin_overflow_min_source_ms
            && source_ms <= self.pin_overflow_max_source_ms
    }

    fn prune_surpassed_pins(&mut self) {
        while self
            .traded_pins
            .first_key_value()
            .is_some_and(|(&src_ms, _)| src_ms <= self.source_ms)
        {
            self.traded_pins.pop_first();
        }
        if self.pin_overflow_max_source_ms > 0 && self.source_ms > self.pin_overflow_max_source_ms {
            self.pin_overflow_min_source_ms = 0;
            self.pin_overflow_max_source_ms = 0;
        }
    }

    /// Pin an unwind book that priced a live order with trusted local `receipt_ms` even though
    /// single-leg quote validation returned `InvalidBook` (e.g. future-skewed `source_ms`) or
    /// `TimeRegressed` (newer `source_ms` with earlier local `receipt_ms`).
    ///
    /// Never advances `self.source_ms`, so a bogus far-future `source_ms` cannot reject subsequent
    /// clean frames as `TimeRegressed`; if the exact `source_ms` is later re-polled,
    /// [`Self::observe`] promotes the pin using its original unwind `receipt_ms` and snapshot
    /// content so duplicates/conflicts cannot bypass refresh or freshness expiry checks.
    pub(super) fn pin_traded_unwind_book(&mut self, book: &NormalizedLegBook) {
        if book.source_ms == 0
            || book.receipt_ms == 0
            || (self.source_ms > 0 && book.source_ms < self.source_ms)
        {
            return;
        }
        let snap = BookContentSnapshot::from_book(book);
        if self.source_ms > 0 && book.source_ms == self.source_ms {
            self.valid_receipt_ms = self.valid_receipt_ms.min(book.receipt_ms);
            self.max_receipt_ms = self.max_receipt_ms.max(book.receipt_ms);
            if self.content.as_ref() != Some(&snap) {
                self.same_source_conflicted = true;
            }
            return;
        }
        if let Some(pin) = self.traded_pins.get_mut(&book.source_ms) {
            if pin.content != snap {
                pin.conflicted = true;
            }
            pin.valid_receipt_ms = pin.valid_receipt_ms.min(book.receipt_ms);
            pin.max_receipt_ms = pin.max_receipt_ms.max(book.receipt_ms);
            return;
        }
        self.prune_surpassed_pins();
        if self.traded_pins.len() >= MAX_TRADED_SOURCE_PINS {
            self.pin_overflow_min_source_ms = if self.pin_overflow_min_source_ms == 0 {
                book.source_ms
            } else {
                self.pin_overflow_min_source_ms.min(book.source_ms)
            };
            self.pin_overflow_max_source_ms = self.pin_overflow_max_source_ms.max(book.source_ms);
            return;
        }
        self.traded_pins.insert(
            book.source_ms,
            TradedSourcePin {
                valid_receipt_ms: book.receipt_ms,
                max_receipt_ms: book.receipt_ms,
                content: snap,
                conflicted: false,
            },
        );
    }

    pub(super) fn observe(&mut self, abs_valid: bool, book: &NormalizedLegBook) -> LegQuoteOrder {
        if !abs_valid {
            return LegQuoteOrder::InvalidBook;
        }
        let has_prior = self.source_ms > 0 && self.valid_receipt_ms > 0 && self.max_receipt_ms > 0;
        if has_prior && (book.source_ms < self.source_ms || book.receipt_ms < self.max_receipt_ms) {
            return LegQuoteOrder::TimeRegressed;
        }
        if let Some(pin) = self.traded_pins.get(&book.source_ms) {
            if book.receipt_ms < pin.max_receipt_ms {
                return LegQuoteOrder::TimeRegressed;
            }
            let pin = self
                .traded_pins
                .remove(&book.source_ms)
                .expect("checked traded_pins entry");
            let snap = BookContentSnapshot::from_book(book);
            self.source_ms = book.source_ms;
            self.valid_receipt_ms = pin.valid_receipt_ms;
            self.max_receipt_ms = self
                .max_receipt_ms
                .max(pin.max_receipt_ms)
                .max(book.receipt_ms);
            self.prune_surpassed_pins();
            let same = !pin.conflicted && pin.content == snap;
            self.content = Some(pin.content);
            self.same_source_conflicted = !same;
            return if same {
                LegQuoteOrder::SameSourceDuplicate {
                    effective_receipt_ms: self.valid_receipt_ms,
                }
            } else {
                LegQuoteOrder::SameSourceConflict
            };
        }
        if !has_prior || book.source_ms > self.source_ms {
            self.source_ms = book.source_ms;
            self.valid_receipt_ms = book.receipt_ms;
            self.max_receipt_ms = book.receipt_ms;
            self.prune_surpassed_pins();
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
    pub(super) exit_refresh_quotes_ordered: bool,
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
                if hedge_state.has_pin_overflow() {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                } else {
                    last_mid.mid_px = new_mid;
                    last_mid.receipt_ms = effective_receipt_ms;
                    last_mid.source_ms = hedge_book.source_ms;
                }
            }
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms,
            } => {
                if hedge_state.has_pin_overflow() {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                } else if !last_mid.mid_px.is_finite()
                    || last_mid.mid_px <= 0.0
                    || last_mid.receipt_ms == 0
                    || last_mid.source_ms == 0
                    || (hedge_book.source_ms > last_mid.source_ms
                        && effective_receipt_ms >= last_mid.receipt_ms)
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

impl BookOrderState {
    /// Pin an un-accepted hedge unwind book and keep `last_mid` synchronized when `book` shares
    /// `last_mid.source_ms` (tightening `last_mid.receipt_ms` and conservatively raising `mid_px`
    /// on same-ms BBO conflicts so open-position valuation can never stay looser than `hedge_quote`).
    pub(super) fn pin_traded_hedge_unwind_book(&mut self, book: &NormalizedLegBook) {
        self.hedge_quote.pin_traded_unwind_book(book);
        if book.receipt_ms > 0
            && self.last_mid.source_ms > 0
            && book.source_ms == self.last_mid.source_ms
        {
            if self.last_mid.receipt_ms > 0 {
                self.last_mid.receipt_ms = self.last_mid.receipt_ms.min(book.receipt_ms);
            }
            if book.bid_px > Decimal::ZERO
                && book.ask_px > book.bid_px
                && let (Some(hb), Some(ha)) = (book.bid_px.to_f64(), book.ask_px.to_f64())
                && hb.is_finite()
                && ha.is_finite()
                && ha > 0.0
            {
                let hm = 0.5 * (hb + ha);
                if hm.is_finite() && hm > 0.0 {
                    self.last_mid.mid_px = self.last_mid.mid_px.max(hm);
                }
            }
        }
    }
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
    let hm = (!state.hedge_quote.has_pin_overflow())
        .then(|| {
            check_leg_entry_admission(
                h_order,
                now_ms,
                core_cfg.max_hedge_book_age_ms,
                &HEDGE_ADMISSION_REASONS,
            )
            .ok()
        })
        .flatten()
        .and_then(|_| {
            let (hb, ha) = (hedge_book.bid_px.to_f64()?, hedge_book.ask_px.to_f64()?);
            let hm = 0.5 * (hb + ha);
            (hb.is_finite() && ha.is_finite() && ha > 0.0 && hm.is_finite() && hm > 0.0)
                .then_some(hm)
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
    let entry_block_reason = p_res
        .err()
        .or_else(|| h_res.err())
        .or_else(|| {
            state
                .primary_quote
                .has_pin_overflow()
                .then_some("primary_book_pin_capacity_exceeded")
        })
        .or_else(|| {
            state
                .hedge_quote
                .has_pin_overflow()
                .then_some("hedge_book_pin_capacity_exceeded")
        });
    let exit_refresh_quotes_ordered = p_res.is_ok()
        && h_res.is_ok()
        && !state
            .primary_quote
            .is_in_pin_overflow_range(raw_primary.source_ms)
        && !state
            .hedge_quote
            .is_in_pin_overflow_range(hedge_book.source_ms);
    BookAdmission {
        entry_block_reason,
        exit_refresh_quotes_ordered,
        hedge_quote_blocked: h_res.is_err() || state.hedge_quote.has_pin_overflow(),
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
#[path = "pair_basis_metrics_tests.rs"]
mod tests;
