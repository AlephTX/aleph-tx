use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::SequentialLeg;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Execution fill model separating single-frame pipeline wiring checks from
/// conservative multi-frame passive queue-fill simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowFillModel {
    /// Exercises the full 2-leg FSM + OMS + shortfall/summary pipeline on a single
    /// book snapshot. Explicitly tagged in output so it is never confused with passive PnL.
    #[default]
    WiringDiagnostic,
    /// Conservative resting-order model for passive Leg 1 evaluation:
    /// - Never grants a post-only fill on the entry frame alone.
    /// - Initializes FIFO `queue_ahead` from same-side touch depth and advances only on
    ///   subsequent trade prints or strict book trade-throughs.
    /// - Models `PendingCancel` / cancel-in-flight windows (`cancel_effective_ms`): trades
    ///   arriving before cancel completion are absorbed and hedged (never dropped).
    ConservativeQueuePassive,
}

impl ShadowFillModel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WiringDiagnostic => "wiring_diagnostic",
            Self::ConservativeQueuePassive => "conservative_queue_passive",
        }
    }

    pub const fn contract_label(self) -> &'static str {
        match self {
            Self::WiringDiagnostic => "wiring_diagnostic_not_passive_pnl",
            Self::ConservativeQueuePassive => "conservative_queue_passive_trade_through",
        }
    }

    pub fn parse_cli(raw: &str) -> Result<Self> {
        match raw.trim() {
            "wiring_diagnostic" => Ok(Self::WiringDiagnostic),
            "conservative_queue_passive" => Ok(Self::ConservativeQueuePassive),
            other => bail!(
                "unknown --fill-model '{other}'; expected 'wiring_diagnostic' or 'conservative_queue_passive'"
            ),
        }
    }
}

/// Public trade print fed into [`super::ArcusShadowRunner::on_passive_trade_print`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowTradePrint {
    pub ts_ms: u64,
    pub is_buy_aggressor: bool,
    pub price: Decimal,
    pub qty: Decimal,
}

#[derive(Debug, Clone)]
pub(super) struct RestingPassiveLeg1 {
    pub(super) leg: SequentialLeg,
    pub(super) client_id: String,
    pub(super) is_buy: bool,
    pub(super) remaining: Decimal,
    pub(super) filled_qty: Decimal,
    pub(super) limit_price: Decimal,
    pub(super) reduce_only: bool,
    pub(super) time_in_force: aleph_exec::OmsTimeInForce,
    pub(super) posted_ms: u64,
    pub(super) wait_deadline_ms: u64,
    pub(super) queue_ahead: Decimal,
    pub(super) cancel_effective_ms: Option<u64>,
}

impl RestingPassiveLeg1 {
    pub(super) fn crosses_book(
        is_buy: bool,
        limit_price: Decimal,
        book: &NormalizedLegBook,
    ) -> bool {
        (is_buy && limit_price >= book.ask_px) || (!is_buy && limit_price <= book.bid_px)
    }

    pub(super) fn initial_queue_ahead(
        is_buy: bool,
        limit_price: Decimal,
        book: &NormalizedLegBook,
    ) -> Decimal {
        if is_buy {
            if limit_price <= book.bid_px {
                book.bid_sz
            } else {
                Decimal::ZERO
            }
        } else if limit_price >= book.ask_px {
            book.ask_sz
        } else {
            Decimal::ZERO
        }
    }

    pub(super) fn apply_trade_print(&mut self, trade: ShadowTradePrint) -> (Decimal, bool) {
        let opposing_aggressor = if self.is_buy {
            !trade.is_buy_aggressor
        } else {
            trade.is_buy_aggressor
        };
        if !opposing_aggressor {
            return (Decimal::ZERO, false);
        }
        let strict_through = if self.is_buy {
            trade.price < self.limit_price
        } else {
            trade.price > self.limit_price
        };
        let fill_delta = if strict_through {
            self.remaining.min(trade.qty)
        } else if trade.price == self.limit_price {
            if trade.qty > self.queue_ahead {
                let overflow = trade.qty - self.queue_ahead;
                self.queue_ahead = Decimal::ZERO;
                self.remaining.min(overflow)
            } else {
                self.queue_ahead -= trade.qty;
                Decimal::ZERO
            }
        } else {
            Decimal::ZERO
        };
        if fill_delta > Decimal::ZERO {
            let was_cif = self
                .cancel_effective_ms
                .is_some_and(|cancel_at| trade.ts_ms < cancel_at);
            self.filled_qty += fill_delta;
            self.remaining -= fill_delta;
            (fill_delta, was_cif)
        } else {
            (Decimal::ZERO, false)
        }
    }
}
