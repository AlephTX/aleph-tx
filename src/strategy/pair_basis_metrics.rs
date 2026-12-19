//! Pure execution metrics, fee estimation, and passive-exit eligibility helpers for
//! [`super::PairBasisCoordinator`].

use crate::runtime::venue_port::LegRole;
use crate::strategy::basis_core::{BasisCoreConfig, BasisCoreEngine, NormalizedLegBook};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;

#[path = "pair_basis_eval.rs"]
mod eval;
use eval::{
    HEDGE_ADMISSION_REASONS, PRIMARY_ADMISSION_REASONS, check_leg_entry_admission,
    effective_receipt_ms, intersect_window, quote_valid_window,
};
pub(super) use eval::{
    PassiveExitEval, combine_fill_vwap, compute_realized_pair_edge_bps, estimate_cycle_fees,
    hedge_valuation_floor_px, is_book_future_skewed_at_receipt, is_exit_leg2_candidate_admissible,
    is_passive_leg1_exit_eligible, l2_crossing_exit_edge_bps, record_trusted_book_observation,
    should_use_passive_leg1_exit,
};

/// Last validated hedge-leg mid price and original freshness timestamps used for open-position valuation.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TrustedMidQuote {
    pub(super) mid_px: f64,
    pub(super) receipt_ms: u64,
    pub(super) source_ms: u64,
    /// Optional tightened validity window when conservative pricing blends an earlier-received
    /// healed fill quote without lowering the monotonic `receipt_ms` ordering watermark.
    pub(super) valid_window_cap: Option<(u64, u64)>,
    /// Exact pinned `source_ms` that healed via `valid_window_cap` (0 unless cap-healed).
    pub(super) healed_source_ms: u64,
    /// When non-zero, an un-accepted (`InvalidBook | TimeRegressed | SameSourceConflict`) hedge
    /// fill was confirmed at this local time and valuation stays fail-closed until a post-fill
    /// trusted hedge quote arrives (either a fresh/newer quote with
    /// `effective_receipt_ms >= unverified_until_rx_ms`, or a fresh post-fill re-poll with
    /// `receipt_ms >= unverified_until_rx_ms` of the exact non-conflicted pinned fill source
    /// `(source_ms, valid_receipt_ms)`).
    pub(super) unverified_until_rx_ms: u64,
    pub(super) unverified_pinned_source: Option<(u64, u64)>,
}

impl TrustedMidQuote {
    /// Inclusive `[min_ts_ms, max_ts_ms]` window during which this valuation remains trustworthy.
    pub(super) fn valid_window(self, cfg: &BasisCoreConfig) -> Option<(u64, u64)> {
        if self.unverified_until_rx_ms > 0 || !self.mid_px.is_finite() || self.mid_px <= 0.0 {
            return None;
        }
        let base = quote_valid_window(cfg, self.source_ms, self.receipt_ms);
        match self.valid_window_cap {
            Some(cap) => intersect_window(base, Some(cap)),
            None => base,
        }
    }

    pub(super) fn is_valid_at(self, cfg: &BasisCoreConfig, now_ms: u64) -> bool {
        now_ms > 0
            && self
                .valid_window(cfg)
                .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
    }

    pub(super) fn covers_source(self, source_ms: u64) -> bool {
        source_ms > 0 && (self.source_ms == source_ms || self.healed_source_ms == source_ms)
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
    /// Highest local receipt seen across surpassed/pruned pins and unhealed higher-receipt quotes.
    surpassed_max_receipt_ms: u64,
    /// Highest local receipt of a pin promoted at the current `source_ms` (flushed on advance).
    active_pin_max_receipt_ms: u64,
    pin_overflow_min_source_ms: u64,
    pin_overflow_max_source_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::strategy::pair_basis) enum LegQuoteOrder {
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

    fn max_pinned_or_surpassed_receipt_ms(&self) -> u64 {
        self.surpassed_max_receipt_ms
            .max(self.active_pin_max_receipt_ms)
            .max(
                self.traded_pins
                    .values()
                    .map(|p| p.max_receipt_ms)
                    .max()
                    .unwrap_or(0),
            )
    }

    fn prune_surpassed_pins(&mut self) {
        while self
            .traded_pins
            .first_key_value()
            .is_some_and(|(&src_ms, _)| src_ms <= self.source_ms)
        {
            if let Some((_, pin)) = self.traded_pins.pop_first() {
                self.surpassed_max_receipt_ms =
                    self.surpassed_max_receipt_ms.max(pin.max_receipt_ms);
            }
        }
        if self.pin_overflow_max_source_ms > 0 && self.source_ms > self.pin_overflow_max_source_ms {
            self.pin_overflow_min_source_ms = 0;
            self.pin_overflow_max_source_ms = 0;
        }
    }

    /// Pin a traded book that priced a live order (`InvalidBook` or `TimeRegressed`) at `receipt_ms`
    /// without advancing `self.source_ms`; later re-polls promote via [`Self::observe`].
    #[cfg(test)]
    pub(super) fn pin_traded_unwind_book(&mut self, book: &NormalizedLegBook) {
        self.pin_traded_book_at_receipt(book, book.receipt_ms);
    }

    pub(super) fn pin_traded_book_at_receipt(&mut self, book: &NormalizedLegBook, receipt_ms: u64) {
        if receipt_ms == 0 {
            return;
        }
        if book.source_ms == 0 || (self.source_ms > 0 && book.source_ms < self.source_ms) {
            self.surpassed_max_receipt_ms = self.surpassed_max_receipt_ms.max(receipt_ms);
            return;
        }
        let snap = BookContentSnapshot::from_book(book);
        if self.source_ms > 0 && book.source_ms == self.source_ms {
            self.valid_receipt_ms = self.valid_receipt_ms.min(receipt_ms);
            self.max_receipt_ms = self.max_receipt_ms.max(receipt_ms);
            self.active_pin_max_receipt_ms = self.active_pin_max_receipt_ms.max(receipt_ms);
            if self.content.as_ref() != Some(&snap) {
                self.same_source_conflicted = true;
            }
            return;
        }
        if let Some(pin) = self.traded_pins.get_mut(&book.source_ms) {
            if pin.content != snap {
                pin.conflicted = true;
            }
            pin.valid_receipt_ms = pin.valid_receipt_ms.min(receipt_ms);
            pin.max_receipt_ms = pin.max_receipt_ms.max(receipt_ms);
            return;
        }
        self.prune_surpassed_pins();
        if self.traded_pins.len() >= MAX_TRADED_SOURCE_PINS {
            self.surpassed_max_receipt_ms = self.surpassed_max_receipt_ms.max(receipt_ms);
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
                valid_receipt_ms: receipt_ms,
                max_receipt_ms: receipt_ms,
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
            self.surpassed_max_receipt_ms = self
                .surpassed_max_receipt_ms
                .max(self.active_pin_max_receipt_ms);
            self.active_pin_max_receipt_ms = pin.max_receipt_ms;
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
            self.surpassed_max_receipt_ms = self
                .surpassed_max_receipt_ms
                .max(self.active_pin_max_receipt_ms);
            self.active_pin_max_receipt_ms = 0;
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
    pub(super) primary_order: LegQuoteOrder,
    pub(super) hedge_order: LegQuoteOrder,
    pub(super) primary_effective_receipt_ms: Option<u64>,
    pub(super) hedge_effective_receipt_ms: Option<u64>,
    pub(super) hedge_valuation_valid_window: Option<(u64, u64)>,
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
                if hedge_state.has_pin_overflow()
                    || effective_receipt_ms < last_mid.unverified_until_rx_ms
                    || effective_receipt_ms < hedge_state.max_pinned_or_surpassed_receipt_ms()
                {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                    hedge_state.surpassed_max_receipt_ms = hedge_state
                        .surpassed_max_receipt_ms
                        .max(effective_receipt_ms);
                    if last_mid.unverified_pinned_source.is_some_and(|(src, rx)| {
                        src <= hedge_book.source_ms || rx < effective_receipt_ms
                    }) {
                        last_mid.unverified_pinned_source = None;
                    }
                } else {
                    last_mid.mid_px = new_mid;
                    last_mid.receipt_ms = effective_receipt_ms;
                    last_mid.source_ms = hedge_book.source_ms;
                    last_mid.valid_window_cap = None;
                    last_mid.healed_source_ms = 0;
                    last_mid.unverified_until_rx_ms = 0;
                    last_mid.unverified_pinned_source = None;
                }
            }
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms,
            } => {
                let quote_fresh_now = check_leg_entry_admission(
                    order,
                    now_ms,
                    core_cfg.max_hedge_book_age_ms,
                    &HEDGE_ADMISSION_REASONS,
                )
                .is_ok();
                let pin_win =
                    quote_valid_window(core_cfg, hedge_book.source_ms, effective_receipt_ms);
                let pinned_heal = last_mid.unverified_until_rx_ms > 0
                    && hedge_state.traded_pins.is_empty()
                    && last_mid.unverified_pinned_source
                        == Some((hedge_book.source_ms, effective_receipt_ms))
                    && effective_receipt_ms >= hedge_state.surpassed_max_receipt_ms
                    && quote_fresh_now
                    && pin_win.is_some()
                    && hedge_book.receipt_ms >= last_mid.unverified_until_rx_ms;
                if hedge_state.has_pin_overflow()
                    || (last_mid.unverified_until_rx_ms > 0 && !pinned_heal)
                {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                    if last_mid
                        .unverified_pinned_source
                        .is_some_and(|(src, _)| src < hedge_book.source_ms)
                    {
                        last_mid.unverified_pinned_source = None;
                    }
                } else if quote_fresh_now
                    && hedge_state.traded_pins.is_empty()
                    && hedge_book.source_ms > last_mid.source_ms
                    && effective_receipt_ms
                        >= last_mid
                            .receipt_ms
                            .max(hedge_state.surpassed_max_receipt_ms)
                {
                    last_mid.mid_px = new_mid;
                    last_mid.receipt_ms = effective_receipt_ms;
                    last_mid.source_ms = hedge_book.source_ms;
                    last_mid.valid_window_cap = None;
                    last_mid.healed_source_ms = 0;
                    last_mid.unverified_until_rx_ms = 0;
                    last_mid.unverified_pinned_source = None;
                } else if pinned_heal {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                    let merged_cap = match last_mid.valid_window_cap {
                        Some(prev) => intersect_window(Some(prev), pin_win),
                        None => pin_win,
                    };
                    let base =
                        quote_valid_window(core_cfg, last_mid.source_ms, last_mid.receipt_ms);
                    if intersect_window(base, merged_cap)
                        .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
                    {
                        last_mid.valid_window_cap = merged_cap;
                        last_mid.healed_source_ms = hedge_book.source_ms;
                        last_mid.unverified_until_rx_ms = 0;
                        last_mid.unverified_pinned_source = None;
                    }
                } else {
                    last_mid.mid_px = last_mid.mid_px.max(new_mid);
                }
            }
            LegQuoteOrder::SameSourceConflict => {
                last_mid.mid_px = last_mid.mid_px.max(new_mid);
                hedge_state.surpassed_max_receipt_ms = hedge_state
                    .surpassed_max_receipt_ms
                    .max(hedge_book.receipt_ms);
                if last_mid.unverified_pinned_source.is_some_and(|(src, rx)| {
                    src <= hedge_book.source_ms || rx < hedge_book.receipt_ms
                }) {
                    last_mid.unverified_pinned_source = None;
                }
            }
            LegQuoteOrder::TimeRegressed | LegQuoteOrder::InvalidBook => {}
        }
    }
    order
}

/// Combined per-leg quote watermarks and trusted hedge valuation tracked by [`super::PairBasisCoordinator`].
#[derive(Debug, Clone, Default)]
pub(in crate::strategy::pair_basis) struct BookOrderState {
    pub(super) primary_quote: LegQuoteState,
    pub(super) hedge_quote: LegQuoteState,
    pub(super) last_mid: TrustedMidQuote,
}

/// Return `receipt_ms` if it does not exceed `exec_ms`, else `0` (prevents untrusted future
/// receipt timestamps from poisoning post-trade refresh watermarks).
pub(super) fn bounded_receipt_ms(receipt_ms: u64, exec_ms: u64) -> u64 {
    if receipt_ms <= exec_ms { receipt_ms } else { 0 }
}

impl BookOrderState {
    #[cfg(test)]
    pub(super) fn pin_traded_hedge_unwind_book(&mut self, book: &NormalizedLegBook) {
        self.pin_traded_hedge_book_at_receipt(book, book.receipt_ms);
    }

    /// Returns `Some((source_ms, valid_receipt_ms))` iff `source_ms` is a non-conflicted resident
    /// hedge pin that strictly advances `last_mid.source_ms` and dominates all surpassed receipt
    /// floors and other resident pins in both `source_ms` and `max_receipt_ms`.
    fn dominant_unverified_pin(&self, source_ms: u64) -> Option<(u64, u64)> {
        if self.hedge_quote.has_pin_overflow() || source_ms <= self.last_mid.source_ms {
            return None;
        }
        let pin = self.hedge_quote.traded_pins.get(&source_ms)?;
        let floor_rx = self
            .hedge_quote
            .surpassed_max_receipt_ms
            .max(self.hedge_quote.active_pin_max_receipt_ms);
        if pin.conflicted || pin.valid_receipt_ms < floor_rx {
            return None;
        }
        let dominates_all = self.hedge_quote.traded_pins.iter().all(|(&src, p)| {
            src == source_ms || (src < source_ms && p.max_receipt_ms <= pin.valid_receipt_ms)
        });
        dominates_all.then_some((source_ms, pin.valid_receipt_ms))
    }

    fn pin_traded_hedge_book_at_receipt(&mut self, book: &NormalizedLegBook, receipt_ms: u64) {
        self.hedge_quote
            .pin_traded_book_at_receipt(book, receipt_ms);
        if let Some((pin_src, pin_rx)) = self.last_mid.unverified_pinned_source {
            self.last_mid.unverified_pinned_source =
                self.dominant_unverified_pin(pin_src).or_else(|| {
                    self.dominant_unverified_pin(book.source_ms)
                        .filter(|&(s, r)| s > pin_src && r >= pin_rx)
                        .map(|_| (pin_src, pin_rx))
                });
        }
        if receipt_ms == 0 {
            return;
        }
        if self.last_mid.source_ms > 0
            && book.source_ms == self.last_mid.source_ms
            && self.last_mid.receipt_ms > 0
        {
            self.last_mid.receipt_ms = self.last_mid.receipt_ms.min(receipt_ms);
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

    /// Returns `true` iff the hedge pricing quote itself is ordered, fresh at `now_ms`, and free
    /// of active pin-capacity overflow.
    pub(super) fn is_hedge_book_fresh_at(
        &self,
        core_cfg: &BasisCoreConfig,
        book: &NormalizedLegBook,
        order: LegQuoteOrder,
        now_ms: u64,
    ) -> bool {
        !self.hedge_quote.has_pin_overflow()
            && !self.hedge_quote.is_in_pin_overflow_range(book.source_ms)
            && check_leg_entry_admission(
                order,
                now_ms,
                core_cfg.max_hedge_book_age_ms,
                &HEDGE_ADMISSION_REASONS,
            )
            .is_ok()
    }

    fn max_other_pinned_or_surpassed_receipt_ms(&self, source_ms: u64) -> u64 {
        let active_floor = if source_ms == self.hedge_quote.source_ms {
            0
        } else {
            self.hedge_quote.active_pin_max_receipt_ms
        };
        self.hedge_quote
            .surpassed_max_receipt_ms
            .max(active_floor)
            .max(
                self.hedge_quote
                    .traded_pins
                    .values()
                    .map(|p| p.max_receipt_ms)
                    .max()
                    .unwrap_or(0),
            )
    }

    /// Conservatively constrain valuation after a confirmed hedge fill whose pricing quote is not
    /// fresh/ordered at `quote_now_ms`, was not accepted into `last_mid`, OR while `last_mid` is
    /// unverified/stale at `quote_now_ms`: floors `last_mid.mid_px` with `fill_px` and fences
    /// `unverified_until_rx_ms` at `fill_confirm_ms`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn constrain_hedge_valuation_from_fill(
        &mut self,
        core_cfg: &BasisCoreConfig,
        leg: LegRole,
        book: &NormalizedLegBook,
        order: LegQuoteOrder,
        quote_now_ms: u64,
        fill_confirm_ms: u64,
        fill_px: Option<Decimal>,
    ) {
        let accepted_into_valuation = self.last_mid.covers_source(book.source_ms)
            && effective_receipt_ms(order).is_some_and(|rx| {
                rx >= self.max_other_pinned_or_surpassed_receipt_ms(book.source_ms)
            });
        if leg != LegRole::Hedge
            || (self.is_hedge_book_fresh_at(core_cfg, book, order, quote_now_ms)
                && self.last_mid.is_valid_at(core_cfg, quote_now_ms)
                && accepted_into_valuation)
        {
            return;
        }
        if let Some(px) = fill_px
            .and_then(|px| px.to_f64())
            .filter(|px| px.is_finite() && *px > 0.0)
        {
            self.last_mid.mid_px = self.last_mid.mid_px.max(px);
        }
        let prev_unverified = self.last_mid.unverified_until_rx_ms > 0;
        let prev_pin = self.last_mid.unverified_pinned_source;
        self.last_mid.unverified_until_rx_ms = self
            .last_mid
            .unverified_until_rx_ms
            .max(fill_confirm_ms.max(1));
        self.last_mid.unverified_pinned_source = self
            .dominant_unverified_pin(book.source_ms)
            .filter(|&(src, rx)| {
                !prev_unverified || prev_pin.is_some_and(|(p_src, p_rx)| src >= p_src && rx >= p_rx)
            });
    }

    /// Unified traded-book recorder across paired fills, single-leg emergency reductions, and
    /// orphan unwinds. Expects raw (unscaled) venue books; clamps missing/future `book.receipt_ms`
    /// to `exec_ms` and pins un-accepted (`InvalidBook | TimeRegressed`) snapshots.
    pub(super) fn record_traded_book(
        &mut self,
        leg: LegRole,
        book: &NormalizedLegBook,
        order: LegQuoteOrder,
        exec_ms: u64,
        rec_primary_rx: &mut u64,
        rec_hedge_rx: &mut u64,
    ) {
        let trusted_rx = if book.receipt_ms > 0 && book.receipt_ms <= exec_ms {
            book.receipt_ms
        } else {
            exec_ms
        };
        if trusted_rx == 0 {
            return;
        }
        let pin_untracked = matches!(
            order,
            LegQuoteOrder::InvalidBook | LegQuoteOrder::TimeRegressed
        );
        match leg {
            LegRole::Primary => {
                *rec_primary_rx = (*rec_primary_rx).max(trusted_rx);
                if pin_untracked {
                    self.primary_quote
                        .pin_traded_book_at_receipt(book, trusted_rx);
                }
            }
            LegRole::Hedge => {
                *rec_hedge_rx = (*rec_hedge_rx).max(trusted_rx);
                if pin_untracked {
                    self.pin_traded_hedge_book_at_receipt(book, trusted_rx);
                }
            }
        }
    }
}

/// Record a single-leg raw book read during passive Leg-1 supervision, reusing the standard
/// per-leg quote-order, open-position valuation, and hedge jump-velocity paths without touching
/// dual-leg readiness counters or entry persistence. Returns the resulting [`LegQuoteOrder`] so
/// cancel-race Leg-2 fills can also pin/constrain the latest supervised book.
pub(in crate::strategy::pair_basis) fn observe_supervised_leg_book(
    core: &mut BasisCoreEngine,
    book_order: &mut BookOrderState,
    leg: LegRole,
    obs_ms: u64,
    book: &NormalizedLegBook,
) -> LegQuoteOrder {
    match leg {
        LegRole::Primary => {
            record_primary_quote(core.config(), obs_ms, book, &mut book_order.primary_quote)
        }
        LegRole::Hedge => {
            let (order, hm) = record_surviving_hedge_quote(core.config(), obs_ms, book, book_order);
            if let Some(hm) = hm {
                core.record_hedge_mid_sample(obs_ms, hm);
            }
            order
        }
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
    let hm = (!state
        .hedge_quote
        .is_in_pin_overflow_range(hedge_book.source_ms))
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
    let hedge_valuation_valid_window = state.last_mid.valid_window(core_cfg);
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
        })
        .or_else(|| {
            (state.last_mid.unverified_until_rx_ms > 0).then_some("hedge_valuation_unverified")
        })
        .or_else(|| {
            (!state.last_mid.is_valid_at(core_cfg, now_ms)).then_some("stale_hedge_valuation")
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
        hedge_quote_blocked: h_res.is_err()
            || state
                .hedge_quote
                .is_in_pin_overflow_range(hedge_book.source_ms),
        primary_order: p_order,
        hedge_order: h_order,
        primary_effective_receipt_ms: effective_receipt_ms(p_order),
        hedge_effective_receipt_ms: effective_receipt_ms(h_order),
        hedge_valuation_valid_window,
    }
}

#[cfg(test)]
#[path = "pair_basis_metrics_tests.rs"]
mod tests;
