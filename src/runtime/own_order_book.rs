//! Zero-heap-allocation stack-bounded own-order book stripping utility.
//!
//! Used for local TouchMicro/VWMicro fallback and self-book markout valuation so a
//! market maker never prices or marks out against its own resting liquidity.
//!
//! Safety semantics:
//! - ONLY [`OwnOrderBookState::Resting`] and [`OwnOrderBookState::PendingCancel`] orders
//!   are subtracted from visible L2 depth.
//! - [`OwnOrderBookState::PendingCreate`] (unconfirmed in-flight orders) and
//!   [`OwnOrderBookState::Terminal`] are NEVER subtracted.
//! - Fully depleted levels advance automatically to the next resting level.
//! - Subtraction saturates at zero (never negative).
//! - Fails closed (`StrippedBook::is_valid() == false`) whenever either side is empty,
//!   non-positive, non-monotonic, or crossed/locked (`best_bid >= best_ask`).

use aleph_exec::{OmsOrderState, OmsSide};
use rust_decimal::Decimal;

/// Stack-bounded maximum depth levels retained per side.
pub const MAX_BOOK_LEVELS: usize = 8;

/// Visibility state of an own order on the public L2 book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnOrderBookState {
    /// Sent locally or acknowledged by gateway but not yet confirmed resting on the book.
    PendingCreate,
    /// Confirmed resting on the public L2 book.
    Resting,
    /// Cancel sent, but order may still be visible on the public L2 book until cancel ack.
    PendingCancel,
    /// Terminal (filled/canceled/rejected): no longer resting on the book.
    Terminal,
}

impl OwnOrderBookState {
    /// Only confirmed `Resting` and `PendingCancel` orders may be stripped from the book.
    #[inline]
    #[must_use]
    pub const fn is_strippable(self) -> bool {
        matches!(self, Self::Resting | Self::PendingCancel)
    }
}

impl From<OmsOrderState> for OwnOrderBookState {
    fn from(state: OmsOrderState) -> Self {
        match state {
            OmsOrderState::PendingCreate | OmsOrderState::GatewayAccepted202 => Self::PendingCreate,
            OmsOrderState::Open | OmsOrderState::PartiallyFilled | OmsOrderState::PendingModify => {
                Self::Resting
            }
            OmsOrderState::PendingCancel => Self::PendingCancel,
            OmsOrderState::CancelledLocally
            | OmsOrderState::Filled
            | OmsOrderState::Canceled
            | OmsOrderState::Rejected => Self::Terminal,
        }
    }
}

/// Single L2 price level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BookLevel {
    pub price: Decimal,
    pub qty: Decimal,
}

impl BookLevel {
    #[inline]
    #[must_use]
    pub const fn new(price: Decimal, qty: Decimal) -> Self {
        Self { price, qty }
    }

    /// Construct a tick-quantized [`BookLevel`] from `f64` SHM depth inputs, rejecting
    /// non-finite, negative, or unrepresentable values (fail-closed).
    #[must_use]
    pub fn from_f64_quantized(price: f64, qty: f64, tick_size: Decimal) -> Option<Self> {
        if !price.is_finite()
            || !qty.is_finite()
            || price < 0.0
            || qty < 0.0
            || tick_size <= Decimal::ZERO
        {
            return None;
        }
        let raw_price = Decimal::from_f64_retain(price)?;
        let raw_qty = Decimal::from_f64_retain(qty)?;
        if raw_price == Decimal::ZERO && raw_qty == Decimal::ZERO {
            return Some(Self::new(Decimal::ZERO, Decimal::ZERO));
        }
        let quantized = raw_price
            .checked_div(tick_size)?
            .round()
            .checked_mul(tick_size)?;
        if quantized < Decimal::ZERO {
            return None;
        }
        Some(Self::new(quantized, raw_qty))
    }
}

/// Own quote candidate passed to [`strip_own_resting_orders`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnOrderQuote {
    pub side: OmsSide,
    pub price: Decimal,
    pub remaining_qty: Decimal,
    pub state: OwnOrderBookState,
}

/// Stack-allocated L2 book after subtracting own resting liquidity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrippedBook {
    pub bids: [BookLevel; MAX_BOOK_LEVELS],
    pub bid_len: usize,
    pub asks: [BookLevel; MAX_BOOK_LEVELS],
    pub ask_len: usize,
    pub stripped_bid_qty: Decimal,
    pub stripped_ask_qty: Decimal,
    raw_corrupt: bool,
}

impl StrippedBook {
    const fn invalid_empty() -> Self {
        Self {
            bids: [BookLevel::new(Decimal::ZERO, Decimal::ZERO); MAX_BOOK_LEVELS],
            bid_len: 0,
            asks: [BookLevel::new(Decimal::ZERO, Decimal::ZERO); MAX_BOOK_LEVELS],
            ask_len: 0,
            stripped_bid_qty: Decimal::ZERO,
            stripped_ask_qty: Decimal::ZERO,
            raw_corrupt: true,
        }
    }
    #[inline]
    #[must_use]
    pub fn bids(&self) -> &[BookLevel] {
        &self.bids[..self.bid_len]
    }

    #[inline]
    #[must_use]
    pub fn asks(&self) -> &[BookLevel] {
        &self.asks[..self.ask_len]
    }

    #[inline]
    #[must_use]
    pub fn best_bid(&self) -> Option<BookLevel> {
        (self.bid_len > 0).then(|| self.bids[0])
    }

    #[inline]
    #[must_use]
    pub fn best_ask(&self) -> Option<BookLevel> {
        (self.ask_len > 0).then(|| self.asks[0])
    }

    /// Returns `true` only when both sides have at least one positive resting level,
    /// bids strictly descend, asks strictly ascend, and the book is strictly uncrossed.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        if self.raw_corrupt
            || self.bid_len == 0
            || self.ask_len == 0
            || self.bid_len > MAX_BOOK_LEVELS
            || self.ask_len > MAX_BOOK_LEVELS
        {
            return false;
        }
        let bids = self.bids();
        let asks = self.asks();
        if bids
            .iter()
            .any(|l| l.price <= Decimal::ZERO || l.qty <= Decimal::ZERO)
            || asks
                .iter()
                .any(|l| l.price <= Decimal::ZERO || l.qty <= Decimal::ZERO)
        {
            return false;
        }
        if bids.windows(2).any(|w| w[0].price <= w[1].price)
            || asks.windows(2).any(|w| w[0].price >= w[1].price)
        {
            return false;
        }
        bids[0].price < asks[0].price
    }

    /// Mid-price of the stripped book, returning `None` if invalid or on overflow (fail-closed).
    #[must_use]
    pub fn mid_price(&self) -> Option<Decimal> {
        if !self.is_valid() {
            return None;
        }
        self.bids[0]
            .price
            .checked_add(self.asks[0].price)?
            .checked_div(Decimal::TWO)
    }

    /// Top-of-book size-weighted TouchMicro price, returning `None` if invalid or on overflow.
    #[must_use]
    pub fn touch_microprice(&self) -> Option<Decimal> {
        if !self.is_valid() {
            return None;
        }
        let b = self.bids[0];
        let a = self.asks[0];
        let denom = b.qty.checked_add(a.qty)?;
        if denom <= Decimal::ZERO {
            return None;
        }
        let lhs = b.price.checked_mul(a.qty)?;
        let rhs = a.price.checked_mul(b.qty)?;
        lhs.checked_add(rhs)?.checked_div(denom)
    }
}

/// Subtract own `Resting` and `PendingCancel` orders from fixed-depth L2 book levels without
/// heap allocation. Fully depleted levels advance naturally into L1; corrupt/crossed raw books
/// fail closed.
#[must_use]
pub fn strip_own_resting_orders(
    raw_bids: &[BookLevel],
    raw_asks: &[BookLevel],
    own_orders: &[OwnOrderQuote],
) -> StrippedBook {
    strip_own_resting_orders_with_tolerance(raw_bids, raw_asks, own_orders, Decimal::ZERO)
}

/// Variant of [`strip_own_resting_orders`] accepting a non-negative `price_tolerance` for
/// matching unquantized feed prices against resting orders.
#[must_use]
pub fn strip_own_resting_orders_with_tolerance(
    raw_bids: &[BookLevel],
    raw_asks: &[BookLevel],
    own_orders: &[OwnOrderQuote],
    price_tolerance: Decimal,
) -> StrippedBook {
    if price_tolerance < Decimal::ZERO {
        return StrippedBook::invalid_empty();
    }
    let Some(raw_best_bid) = validate_raw_side(raw_bids, OmsSide::Buy) else {
        return StrippedBook::invalid_empty();
    };
    let Some(raw_best_ask) = validate_raw_side(raw_asks, OmsSide::Sell) else {
        return StrippedBook::invalid_empty();
    };
    if let (Some(bid), Some(ask)) = (raw_best_bid, raw_best_ask)
        && bid >= ask
    {
        return StrippedBook::invalid_empty();
    }

    let Some((bids, bid_len, stripped_bid_qty)) =
        strip_side(raw_bids, own_orders, OmsSide::Buy, price_tolerance)
    else {
        return StrippedBook::invalid_empty();
    };
    let Some((asks, ask_len, stripped_ask_qty)) =
        strip_side(raw_asks, own_orders, OmsSide::Sell, price_tolerance)
    else {
        return StrippedBook::invalid_empty();
    };
    StrippedBook {
        bids,
        bid_len,
        asks,
        ask_len,
        stripped_bid_qty,
        stripped_ask_qty,
        raw_corrupt: false,
    }
}

/// Validate a raw book side before stripping, ignoring only zero-qty / `(0, 0)` SHM padding.
/// Returns `None` on negative values, zero-price positive-qty levels, or non-monotonic prices,
/// otherwise `Some(best_active_price)`.
fn validate_raw_side(levels: &[BookLevel], side: OmsSide) -> Option<Option<Decimal>> {
    let mut prev_price: Option<Decimal> = None;
    let mut best_price: Option<Decimal> = None;
    for level in levels {
        if level.price < Decimal::ZERO || level.qty < Decimal::ZERO {
            return None;
        }
        if level.qty == Decimal::ZERO {
            continue;
        }
        if level.price == Decimal::ZERO {
            return None;
        }
        if let Some(prev) = prev_price {
            let monotonic = match side {
                OmsSide::Buy => level.price < prev,
                OmsSide::Sell => level.price > prev,
            };
            if !monotonic {
                return None;
            }
        } else {
            best_price = Some(level.price);
        }
        prev_price = Some(level.price);
    }
    Some(best_price)
}

fn strip_side(
    raw_levels: &[BookLevel],
    own_orders: &[OwnOrderQuote],
    side: OmsSide,
    price_tolerance: Decimal,
) -> Option<([BookLevel; MAX_BOOK_LEVELS], usize, Decimal)> {
    // Enforce single-consumption conservation and fail closed whenever a strippable
    // own order has invalid fields or matches more than one active book level under
    // a non-zero price tolerance (preventing double-subtraction across adjacent ticks).
    for o in own_orders {
        if o.side != side || !o.state.is_strippable() {
            continue;
        }
        if o.remaining_qty < Decimal::ZERO {
            return None;
        }
        if o.remaining_qty == Decimal::ZERO {
            continue;
        }
        if o.price <= Decimal::ZERO {
            return None;
        }
        if price_tolerance > Decimal::ZERO {
            let mut matched_levels = 0usize;
            for level in raw_levels {
                if level.price <= Decimal::ZERO || level.qty <= Decimal::ZERO {
                    continue;
                }
                if o.price
                    .checked_sub(level.price)
                    .is_some_and(|diff| diff.abs() <= price_tolerance)
                {
                    matched_levels += 1;
                    if matched_levels > 1 {
                        return None;
                    }
                }
            }
        }
    }

    let mut out = [BookLevel::default(); MAX_BOOK_LEVELS];
    let mut out_len = 0usize;
    let mut total_stripped = Decimal::ZERO;

    for level in raw_levels {
        if out_len >= MAX_BOOK_LEVELS {
            break;
        }
        if level.price <= Decimal::ZERO || level.qty <= Decimal::ZERO {
            continue;
        }
        let own_qty = own_orders
            .iter()
            .filter(|o| {
                o.side == side
                    && o.state.is_strippable()
                    && o.remaining_qty > Decimal::ZERO
                    && o.price
                        .checked_sub(level.price)
                        .is_some_and(|diff| diff.abs() <= price_tolerance)
            })
            .fold(Decimal::ZERO, |acc, o| acc.saturating_add(o.remaining_qty));

        let deducted = level.qty.min(own_qty);
        total_stripped = total_stripped.saturating_add(deducted);
        let remaining = (level.qty - deducted).max(Decimal::ZERO);
        if remaining > Decimal::ZERO {
            out[out_len] = BookLevel::new(level.price, remaining);
            out_len += 1;
        }
    }

    Some((out, out_len, total_stripped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn lvl(px: &str, qty: &str) -> BookLevel {
        BookLevel::new(d(px), d(qty))
    }

    #[test]
    fn partial_strip_reduces_touch_size_and_updates_microprice() {
        let bids = [lvl("100.00", "10"), lvl("99.90", "20")];
        let asks = [lvl("100.10", "8"), lvl("100.20", "15")];
        let own = [OwnOrderQuote {
            side: OmsSide::Buy,
            price: d("100.00"),
            remaining_qty: d("6"),
            state: OwnOrderBookState::Resting,
        }];

        let stripped = strip_own_resting_orders(&bids, &asks, &own);
        assert!(stripped.is_valid());
        assert_eq!(stripped.best_bid(), Some(lvl("100.00", "4")));
        assert_eq!(stripped.best_ask(), Some(lvl("100.10", "8")));
        assert_eq!(stripped.stripped_bid_qty, d("6"));
        assert_eq!(stripped.stripped_ask_qty, Decimal::ZERO);
        // TouchMicro = (100.00*8 + 100.10*4) / 12 = 1200.40 / 12
        let expected_micro = (d("100.00") * d("8") + d("100.10") * d("4")) / d("12");
        assert_eq!(stripped.touch_microprice(), Some(expected_micro));
    }

    #[test]
    fn full_level_depletion_advances_to_l2_and_aggregates_multiple_own_orders() {
        let bids = [lvl("100.00", "5"), lvl("99.95", "12"), lvl("99.90", "7")];
        let asks = [lvl("100.05", "4"), lvl("100.10", "9")];
        let own = [
            OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("100.00"),
                remaining_qty: d("3"),
                state: OwnOrderBookState::Resting,
            },
            OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("100.00"),
                remaining_qty: d("4"), // 3 + 4 = 7 > 5 -> saturates at 0, never negative
                state: OwnOrderBookState::PendingCancel,
            },
            OwnOrderQuote {
                side: OmsSide::Sell,
                price: d("100.05"),
                remaining_qty: d("4"),
                state: OwnOrderBookState::PendingCancel,
            },
        ];

        let stripped = strip_own_resting_orders(&bids, &asks, &own);
        assert!(stripped.is_valid());
        assert_eq!(stripped.bids(), &[lvl("99.95", "12"), lvl("99.90", "7")]);
        assert_eq!(stripped.asks(), &[lvl("100.10", "9")]);
        assert_eq!(stripped.stripped_bid_qty, d("5"));
        assert_eq!(stripped.stripped_ask_qty, d("4"));
    }

    #[test]
    fn unconfirmed_pending_create_and_terminal_orders_are_never_subtracted() {
        let bids = [lvl("100.00", "5")];
        let asks = [lvl("100.10", "5")];
        let own = [
            OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("100.00"),
                remaining_qty: d("5"),
                state: OwnOrderBookState::PendingCreate,
            },
            OwnOrderQuote {
                side: OmsSide::Sell,
                price: d("100.10"),
                remaining_qty: d("5"),
                state: OwnOrderBookState::Terminal,
            },
        ];

        let stripped = strip_own_resting_orders(&bids, &asks, &own);
        assert!(stripped.is_valid());
        assert_eq!(stripped.best_bid(), Some(lvl("100.00", "5")));
        assert_eq!(stripped.best_ask(), Some(lvl("100.10", "5")));
        assert_eq!(stripped.stripped_bid_qty, Decimal::ZERO);
        assert_eq!(stripped.stripped_ask_qty, Decimal::ZERO);
        assert_eq!(
            OwnOrderBookState::from(OmsOrderState::PendingCreate),
            OwnOrderBookState::PendingCreate
        );
        assert_eq!(
            OwnOrderBookState::from(OmsOrderState::GatewayAccepted202),
            OwnOrderBookState::PendingCreate
        );
        assert_eq!(
            OwnOrderBookState::from(OmsOrderState::Open),
            OwnOrderBookState::Resting
        );
        assert_eq!(
            OwnOrderBookState::from(OmsOrderState::PendingCancel),
            OwnOrderBookState::PendingCancel
        );
    }

    #[test]
    fn depleted_empty_or_crossed_books_fail_closed() {
        // Side completely depleted by own resting order.
        let depleted = strip_own_resting_orders(
            &[lvl("100.00", "5")],
            &[lvl("100.10", "5")],
            &[OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("100.00"),
                remaining_qty: d("5"),
                state: OwnOrderBookState::Resting,
            }],
        );
        assert!(!depleted.is_valid());
        assert_eq!(depleted.mid_price(), None);
        assert_eq!(depleted.touch_microprice(), None);

        // Empty sides fail closed.
        let empty = strip_own_resting_orders(&[], &[lvl("100.10", "5")], &[]);
        assert!(!empty.is_valid());

        // Crossed and locked books fail closed.
        let crossed = strip_own_resting_orders(&[lvl("100.20", "5")], &[lvl("100.10", "5")], &[]);
        assert!(!crossed.is_valid());
        let locked = strip_own_resting_orders(&[lvl("100.10", "5")], &[lvl("100.10", "5")], &[]);
        assert!(!locked.is_valid());

        // Pre-strip crossed raw L1 MUST fail closed even if an own order would deplete the crossed L1.
        let crossed_masked = strip_own_resting_orders(
            &[lvl("100.20", "5"), lvl("99.90", "10")],
            &[lvl("100.10", "5")],
            &[OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("100.20"),
                remaining_qty: d("5"),
                state: OwnOrderBookState::Resting,
            }],
        );
        assert!(!crossed_masked.is_valid());

        // Negative raw price/qty and non-monotonic raw levels fail closed (SHM zero padding is allowed).
        assert!(
            !strip_own_resting_orders(
                &[lvl("100.00", "5"), lvl("-1.00", "1")],
                &[lvl("100.10", "5")],
                &[]
            )
            .is_valid()
        );
        assert!(
            !strip_own_resting_orders(
                &[lvl("99.90", "5"), lvl("100.00", "5")],
                &[lvl("100.10", "5")],
                &[]
            )
            .is_valid()
        );
        let padded = strip_own_resting_orders(
            &[lvl("100.00", "5"), lvl("0", "0")],
            &[lvl("100.10", "5"), lvl("0", "0")],
            &[],
        );
        assert!(padded.is_valid());

        // Extreme Decimal values fail closed with None instead of panicking on overflow.
        let extreme = strip_own_resting_orders(
            &[BookLevel::new(Decimal::MAX - Decimal::ONE, Decimal::MAX)],
            &[BookLevel::new(Decimal::MAX, Decimal::MAX)],
            &[
                OwnOrderQuote {
                    side: OmsSide::Buy,
                    price: Decimal::MAX - Decimal::ONE,
                    remaining_qty: Decimal::MAX,
                    state: OwnOrderBookState::Resting,
                },
                OwnOrderQuote {
                    side: OmsSide::Buy,
                    price: Decimal::MAX - Decimal::ONE,
                    remaining_qty: Decimal::ONE,
                    state: OwnOrderBookState::Resting,
                },
            ],
        );
        assert!(!extreme.is_valid());
        let extreme_valid = strip_own_resting_orders(
            &[BookLevel::new(Decimal::MAX - Decimal::ONE, Decimal::MAX)],
            &[BookLevel::new(Decimal::MAX, Decimal::MAX)],
            &[],
        );
        assert!(extreme_valid.is_valid());
        assert_eq!(extreme_valid.mid_price(), None);
        assert_eq!(extreme_valid.touch_microprice(), None);

        // f64 tick quantization rejects NaN/Inf/negatives and aligns binary float drift cleanly.
        assert!(BookLevel::from_f64_quantized(f64::NAN, 1.0, d("0.01")).is_none());
        assert!(BookLevel::from_f64_quantized(100.0, f64::INFINITY, d("0.01")).is_none());
        assert!(BookLevel::from_f64_quantized(-1.0, 1.0, d("0.01")).is_none());
        let q_bid = BookLevel::from_f64_quantized(3000.0000000000005, 5.0, d("0.01")).unwrap();
        let q_ask = BookLevel::from_f64_quantized(3000.05, 4.0, d("0.01")).unwrap();
        let stripped_q = strip_own_resting_orders(
            &[q_bid],
            &[q_ask],
            &[OwnOrderQuote {
                side: OmsSide::Buy,
                price: d("3000.00"),
                remaining_qty: d("2.0"),
                state: OwnOrderBookState::Resting,
            }],
        );
        assert_eq!(stripped_q.best_bid(), Some(lvl("3000.00", "3.0")));
    }

    #[test]
    fn non_zero_tolerance_ambiguity_fails_closed_and_preserves_conservation() {
        let bids = [lvl("100.00", "1"), lvl("99.99", "1"), lvl("99.98", "1")];
        let asks = [lvl("100.05", "1"), lvl("100.06", "1"), lvl("100.07", "1")];
        let own_bid = [OwnOrderQuote {
            side: OmsSide::Buy,
            price: d("100.00"),
            remaining_qty: d("1"),
            state: OwnOrderBookState::Resting,
        }];

        // Exact match (tolerance = 0): strips 1 from 100.00 only, advancing L1 to 99.99.
        let exact = strip_own_resting_orders(&bids, &asks, &own_bid);
        assert!(exact.is_valid());
        assert_eq!(exact.best_bid(), Some(lvl("99.99", "1")));
        assert_eq!(exact.stripped_bid_qty, d("1"));

        // Ambiguous tolerance = 0.01 covers both 100.00 and 99.99: MUST fail closed
        // instead of double-subtracting qty=2 and advancing L1 to 99.98!
        let ambig_bid = strip_own_resting_orders_with_tolerance(&bids, &asks, &own_bid, d("0.01"));
        assert!(!ambig_bid.is_valid());
        assert_eq!(ambig_bid.mid_price(), None);
        assert_eq!(ambig_bid.touch_microprice(), None);
        assert_eq!(ambig_bid.stripped_bid_qty, Decimal::ZERO);

        // Ask-side ambiguity also fails closed.
        let own_ask = [OwnOrderQuote {
            side: OmsSide::Sell,
            price: d("100.05"),
            remaining_qty: d("1"),
            state: OwnOrderBookState::PendingCancel,
        }];
        let ambig_ask = strip_own_resting_orders_with_tolerance(&bids, &asks, &own_ask, d("0.01"));
        assert!(!ambig_ask.is_valid());
        assert_eq!(ambig_ask.mid_price(), None);

        // Non-zero tolerance matching a UNIQUE level succeeds and conserves quantity.
        let wide_bids = [lvl("100.00", "5"), lvl("99.90", "10")];
        let unique_own = [OwnOrderQuote {
            side: OmsSide::Buy,
            price: d("100.005"),
            remaining_qty: d("2"),
            state: OwnOrderBookState::Resting,
        }];
        let unique =
            strip_own_resting_orders_with_tolerance(&wide_bids, &asks, &unique_own, d("0.01"));
        assert!(unique.is_valid());
        assert_eq!(unique.best_bid(), Some(lvl("100.00", "3")));
        assert_eq!(unique.stripped_bid_qty, d("2"));

        // Non-strippable (PendingCreate/Terminal) orders never trigger ambiguity failure.
        let non_strippable = [OwnOrderQuote {
            side: OmsSide::Buy,
            price: d("100.00"),
            remaining_qty: d("1"),
            state: OwnOrderBookState::PendingCreate,
        }];
        let ignored =
            strip_own_resting_orders_with_tolerance(&bids, &asks, &non_strippable, d("0.01"));
        assert!(ignored.is_valid());
        assert_eq!(ignored.best_bid(), Some(lvl("100.00", "1")));
        assert_eq!(ignored.stripped_bid_qty, Decimal::ZERO);
    }
}
