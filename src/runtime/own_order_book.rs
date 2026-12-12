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
}

impl StrippedBook {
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
        if self.bid_len == 0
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

    /// Mid-price of the stripped book, returning `None` if invalid (fail-closed).
    #[must_use]
    pub fn mid_price(&self) -> Option<Decimal> {
        if !self.is_valid() {
            return None;
        }
        Some((self.bids[0].price + self.asks[0].price) / Decimal::TWO)
    }

    /// Top-of-book size-weighted TouchMicro price, returning `None` if invalid.
    #[must_use]
    pub fn touch_microprice(&self) -> Option<Decimal> {
        if !self.is_valid() {
            return None;
        }
        let b = self.bids[0];
        let a = self.asks[0];
        let denom = b.qty + a.qty;
        if denom <= Decimal::ZERO {
            return None;
        }
        Some((b.price * a.qty + a.price * b.qty) / denom)
    }
}

/// Subtract own `Resting` and `PendingCancel` orders from fixed-depth L2 book levels without
/// heap allocation. Fully depleted levels are skipped so L2 advances naturally into L1.
#[must_use]
pub fn strip_own_resting_orders(
    raw_bids: &[BookLevel],
    raw_asks: &[BookLevel],
    own_orders: &[OwnOrderQuote],
) -> StrippedBook {
    let (bids, bid_len, stripped_bid_qty) = strip_side(raw_bids, own_orders, OmsSide::Buy);
    let (asks, ask_len, stripped_ask_qty) = strip_side(raw_asks, own_orders, OmsSide::Sell);
    StrippedBook {
        bids,
        bid_len,
        asks,
        ask_len,
        stripped_bid_qty,
        stripped_ask_qty,
    }
}

fn strip_side(
    raw_levels: &[BookLevel],
    own_orders: &[OwnOrderQuote],
    side: OmsSide,
) -> ([BookLevel; MAX_BOOK_LEVELS], usize, Decimal) {
    let mut out = [BookLevel::default(); MAX_BOOK_LEVELS];
    let mut out_len = 0usize;
    let mut total_stripped = Decimal::ZERO;

    for (idx, level) in raw_levels.iter().enumerate() {
        if out_len >= MAX_BOOK_LEVELS {
            break;
        }
        if level.price <= Decimal::ZERO || level.qty <= Decimal::ZERO {
            continue;
        }
        // Guard against double-subtracting own orders if malformed input repeats a price level.
        let duplicate_price = raw_levels[..idx]
            .iter()
            .any(|prev| prev.price == level.price);
        let own_qty = if duplicate_price {
            Decimal::ZERO
        } else {
            own_orders
                .iter()
                .filter(|o| {
                    o.side == side
                        && o.state.is_strippable()
                        && o.price == level.price
                        && o.remaining_qty > Decimal::ZERO
                })
                .fold(Decimal::ZERO, |acc, o| acc + o.remaining_qty)
        };

        let deducted = level.qty.min(own_qty);
        total_stripped += deducted;
        let remaining = (level.qty - deducted).max(Decimal::ZERO);
        if remaining > Decimal::ZERO {
            out[out_len] = BookLevel::new(level.price, remaining);
            out_len += 1;
        }
    }

    (out, out_len, total_stripped)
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
    }
}
