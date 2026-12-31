//! Sparse cumulative same-price-band book depletion tracker for basis replay (`W38` + `M41A`).
//!
//! Stores ONLY price bands with `consumed > Decimal::ZERO`, making clean ticks (no active fill
//! depletion) strictly O(1) with zero `BTreeMap` or `Vec` heap allocations while preserving
//! bit-identical behavior under both `LegacyExactMatch` and `CausalDeltaPessimistic`.

use super::{BookDepletionMode, NormalizedLegBook, PairedLeg};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Price-size ladder slice for one side of a leg book.
pub type BookLevels = Vec<(Decimal, Decimal)>;

/// Copy a [`NormalizedLegBook`] into an existing `Option` slot, reusing `bids`/`asks` `Vec`
/// capacity in place to avoid steady-state heap allocations.
#[inline]
pub(super) fn clone_book_into(slot: &mut Option<NormalizedLegBook>, src: &NormalizedLegBook) {
    if let Some(dst) = slot.as_mut() {
        dst.source_ms = src.source_ms;
        dst.receipt_ms = src.receipt_ms;
        dst.bid_px = src.bid_px;
        dst.bid_sz = src.bid_sz;
        dst.ask_px = src.ask_px;
        dst.ask_sz = src.ask_sz;
        dst.bids.clear();
        dst.bids.extend_from_slice(&src.bids);
        dst.asks.clear();
        dst.asks.extend_from_slice(&src.asks);
    } else {
        *slot = Some(src.clone());
    }
}

/// Store a `Cow<'_, NormalizedLegBook>` into an `Option` slot without allocating on borrowed hits.
#[inline]
pub(super) fn store_cow_book(
    slot: &mut Option<NormalizedLegBook>,
    book: Cow<'_, NormalizedLegBook>,
) {
    match book {
        Cow::Owned(b) => *slot = Some(b),
        Cow::Borrowed(b) => clone_book_into(slot, b),
    }
}

/// Resolve the strategy-visible leg book without cloning on the zero-delay clean-depletion path.
#[inline]
pub(super) fn visible_leg_book_cow<'a>(
    delay_ms: u64,
    delayed_latest: Option<&NormalizedLegBook>,
    dep: &mut Option<BookDepletionState>,
    leg: PairedLeg,
    raw: &'a NormalizedLegBook,
) -> Cow<'a, NormalizedLegBook> {
    if delay_ms == 0 {
        if let Some(d) = dep.as_mut() {
            d.materialized_book_cow(leg, raw, true)
        } else {
            Cow::Borrowed(raw)
        }
    } else {
        Cow::Owned(delayed_latest.cloned().unwrap_or_else(|| raw.clone()))
    }
}

pub(super) fn effective_book_side_levels(
    book: &NormalizedLegBook,
    is_buy: bool,
) -> Cow<'_, [(Decimal, Decimal)]> {
    let levels = if is_buy { &book.asks } else { &book.bids };
    if levels.is_empty() {
        let (px, sz) = if is_buy {
            (book.ask_px, book.ask_sz)
        } else {
            (book.bid_px, book.bid_sz)
        };
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            Cow::Owned(vec![(px, sz)])
        } else {
            Cow::Borrowed(&[])
        }
    } else {
        Cow::Borrowed(levels.as_slice())
    }
}

/// Per-leg, per-side sparse cumulative same-price-band depth depletion tracker.
#[derive(Debug, Clone, Default)]
pub struct LegSideDepletion {
    /// Active depleted bands only: `price -> (last_observed_raw_size, cumulative_consumed_size > 0)`.
    bands: BTreeMap<Decimal, (Decimal, Decimal)>,
    mode: BookDepletionMode,
}

impl LegSideDepletion {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            bands: BTreeMap::new(),
            mode,
        }
    }

    #[inline]
    pub fn is_clean(&self) -> bool {
        self.bands.is_empty()
    }

    #[inline]
    fn reconciled_consumed(
        &self,
        prev_raw: Decimal,
        prev_consumed: Decimal,
        raw_sz: Decimal,
    ) -> Decimal {
        match self.mode {
            BookDepletionMode::LegacyExactMatch => {
                if prev_raw == raw_sz {
                    prev_consumed.min(raw_sz)
                } else {
                    Decimal::ZERO
                }
            }
            BookDepletionMode::CausalDeltaPessimistic => {
                let drop = (prev_raw - raw_sz).max(Decimal::ZERO);
                (prev_consumed - drop).max(Decimal::ZERO).min(raw_sz)
            }
        }
    }

    /// Sparse sync against raw feed levels: retains ONLY `consumed > 0` bands so clean ticks
    /// incur zero `BTreeMap` allocations.
    pub fn sync_and_remaining(
        &mut self,
        raw_levels: &[(Decimal, Decimal)],
    ) -> Vec<(Decimal, Decimal)> {
        let mut remaining = Vec::with_capacity(raw_levels.len());
        if self.bands.is_empty() {
            for &(px, raw_sz) in raw_levels {
                if px > Decimal::ZERO && raw_sz > Decimal::ZERO {
                    remaining.push((px, raw_sz));
                }
            }
            return remaining;
        }
        let mut next_bands: BTreeMap<Decimal, (Decimal, Decimal)> = BTreeMap::new();
        for &(px, raw_sz) in raw_levels {
            if px <= Decimal::ZERO || raw_sz <= Decimal::ZERO {
                continue;
            }
            let consumed = match self.bands.get(&px) {
                Some(&(prev_raw, prev_consumed)) => {
                    self.reconciled_consumed(prev_raw, prev_consumed, raw_sz)
                }
                None => Decimal::ZERO,
            };
            if consumed > Decimal::ZERO {
                next_bands.insert(px, (raw_sz, consumed));
            } else {
                next_bands.remove(&px);
            }
            let rem = (raw_sz - consumed).max(Decimal::ZERO);
            if rem > Decimal::ZERO {
                remaining.push((px, rem));
            }
        }
        self.bands = next_bands;
        remaining
    }

    fn sync_only(&mut self, raw_levels: &[(Decimal, Decimal)]) {
        if self.bands.is_empty() {
            return;
        }
        let mut next_bands: BTreeMap<Decimal, (Decimal, Decimal)> = BTreeMap::new();
        for &(px, raw_sz) in raw_levels {
            if px <= Decimal::ZERO || raw_sz <= Decimal::ZERO {
                continue;
            }
            if let Some(&(prev_raw, prev_consumed)) = self.bands.get(&px) {
                let consumed = self.reconciled_consumed(prev_raw, prev_consumed, raw_sz);
                if consumed > Decimal::ZERO {
                    next_bands.insert(px, (raw_sz, consumed));
                } else {
                    next_bands.remove(&px);
                }
            } else {
                next_bands.remove(&px);
            }
        }
        self.bands = next_bands;
    }

    /// Record consumed fill quantity across `raw_levels` in book priority order.
    pub fn record_fill(&mut self, raw_levels: &[(Decimal, Decimal)], filled_qty: Decimal) {
        if filled_qty <= Decimal::ZERO {
            return;
        }
        let mut left = filled_qty;
        let mode = self.mode;
        for &(px, raw_sz) in raw_levels {
            if left <= Decimal::ZERO {
                break;
            }
            if px <= Decimal::ZERO || raw_sz <= Decimal::ZERO {
                continue;
            }
            let entry = self.bands.entry(px).or_insert((raw_sz, Decimal::ZERO));
            if entry.0 != raw_sz {
                let carried = match mode {
                    BookDepletionMode::LegacyExactMatch => Decimal::ZERO,
                    BookDepletionMode::CausalDeltaPessimistic => {
                        let drop = (entry.0 - raw_sz).max(Decimal::ZERO);
                        (entry.1 - drop).max(Decimal::ZERO).min(raw_sz)
                    }
                };
                *entry = (raw_sz, carried);
            }
            let avail = (raw_sz - entry.1).max(Decimal::ZERO);
            if avail <= Decimal::ZERO {
                if entry.1 <= Decimal::ZERO {
                    self.bands.remove(&px);
                }
                continue;
            }
            let take = left.min(avail);
            entry.1 = (entry.1 + take).min(raw_sz);
            if entry.1 <= Decimal::ZERO {
                self.bands.remove(&px);
            }
            left -= take;
        }
    }
}

/// Bid and ask cumulative depletion state for one venue leg.
#[derive(Debug, Clone, Default)]
pub struct LegBookDepletion {
    pub bids: LegSideDepletion,
    pub asks: LegSideDepletion,
}

impl LegBookDepletion {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            bids: LegSideDepletion::with_mode(mode),
            asks: LegSideDepletion::with_mode(mode),
        }
    }

    #[inline]
    pub fn is_clean(&self) -> bool {
        self.bids.is_clean() && self.asks.is_clean()
    }

    pub fn sync_only(&mut self, book: &NormalizedLegBook) {
        if !self.bids.is_clean() {
            let raw_bids = effective_book_side_levels(book, false);
            self.bids.sync_only(&raw_bids);
        }
        if !self.asks.is_clean() {
            let raw_asks = effective_book_side_levels(book, true);
            self.asks.sync_only(&raw_asks);
        }
    }

    /// Synchronize both sides against `book`, returning the remaining `(bids, asks)` slices.
    pub fn sync_book(&mut self, book: &NormalizedLegBook) -> (BookLevels, BookLevels) {
        let raw_bids = effective_book_side_levels(book, false);
        let raw_asks = effective_book_side_levels(book, true);
        (
            self.bids.sync_and_remaining(&raw_bids),
            self.asks.sync_and_remaining(&raw_asks),
        )
    }

    /// Zero-allocation fast path returning `Cow::Borrowed(book)` whenever depletion is clean and
    /// `book` already has positive normalized levels matching its touch.
    pub fn materialized_book_cow<'a>(
        &mut self,
        book: &'a NormalizedLegBook,
        for_engine: bool,
    ) -> Cow<'a, NormalizedLegBook> {
        if self.is_clean()
            && !book.bids.is_empty()
            && !book.asks.is_empty()
            && book.bids[0] == (book.bid_px, book.bid_sz)
            && book.asks[0] == (book.ask_px, book.ask_sz)
            && book
                .bids
                .iter()
                .all(|&(p, s)| p > Decimal::ZERO && s > Decimal::ZERO)
            && book
                .asks
                .iter()
                .all(|&(p, s)| p > Decimal::ZERO && s > Decimal::ZERO)
        {
            return Cow::Borrowed(book);
        }
        Cow::Owned(self.materialized_book(book, for_engine))
    }

    /// Materialize a depleted [`NormalizedLegBook`] view. When `for_engine` is `true`, a fully
    /// depleted side keeps a `1e-18` sentinel size so `BasisCoreConfig::book_problem` never
    /// rejects healthy opposite-side exits/ADL trims while `quantize_shared_step_qty` floors to 0.
    pub fn materialized_book(
        &mut self,
        book: &NormalizedLegBook,
        for_engine: bool,
    ) -> NormalizedLegBook {
        let (rem_bids, rem_asks) = self.sync_book(book);
        let empty_sz = if for_engine {
            Decimal::new(1, 18)
        } else {
            Decimal::ZERO
        };
        let (bid_px, bid_sz, bids) = if let Some(&(px, sz)) = rem_bids.first() {
            (px, sz, rem_bids)
        } else {
            (book.bid_px, empty_sz, vec![(book.bid_px, empty_sz)])
        };
        let (ask_px, ask_sz, asks) = if let Some(&(px, sz)) = rem_asks.first() {
            (px, sz, rem_asks)
        } else {
            (book.ask_px, empty_sz, vec![(book.ask_px, empty_sz)])
        };
        NormalizedLegBook {
            source_ms: book.source_ms,
            receipt_ms: book.receipt_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids,
            asks,
        }
    }

    pub fn record_fill(&mut self, book: &NormalizedLegBook, is_buy: bool, filled_qty: Decimal) {
        let raw_levels = effective_book_side_levels(book, is_buy);
        if is_buy {
            self.asks.record_fill(&raw_levels, filled_qty);
        } else {
            self.bids.record_fill(&raw_levels, filled_qty);
        }
    }
}

/// Two-leg cumulative same-price-band depletion state for replay execution.
#[derive(Debug, Clone, Default)]
pub struct BookDepletionState {
    pub primary: LegBookDepletion,
    pub hedge: LegBookDepletion,
}

impl BookDepletionState {
    pub fn with_mode(mode: BookDepletionMode) -> Self {
        Self {
            primary: LegBookDepletion::with_mode(mode),
            hedge: LegBookDepletion::with_mode(mode),
        }
    }

    pub fn sync_frame(&mut self, primary: &NormalizedLegBook, hedge: &NormalizedLegBook) {
        self.primary.sync_only(primary);
        self.hedge.sync_only(hedge);
    }

    pub fn leg_mut(&mut self, leg: PairedLeg) -> &mut LegBookDepletion {
        match leg {
            PairedLeg::Primary => &mut self.primary,
            PairedLeg::Hedge => &mut self.hedge,
        }
    }

    pub fn materialized_book_cow<'a>(
        &mut self,
        leg: PairedLeg,
        book: &'a NormalizedLegBook,
        for_engine: bool,
    ) -> Cow<'a, NormalizedLegBook> {
        self.leg_mut(leg).materialized_book_cow(book, for_engine)
    }

    pub fn materialized_book(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        for_engine: bool,
    ) -> NormalizedLegBook {
        self.leg_mut(leg).materialized_book(book, for_engine)
    }

    pub fn record_fill(
        &mut self,
        leg: PairedLeg,
        book: &NormalizedLegBook,
        is_buy: bool,
        filled_qty: Decimal,
    ) {
        self.leg_mut(leg).record_fill(book, is_buy, filled_qty);
    }
}
