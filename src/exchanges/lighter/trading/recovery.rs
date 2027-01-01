//! REST recovery with terminal-order and account position evidence.

use super::*;
use crate::exchanges::lighter::rest_guard::check_response_waf_and_json_now;
use anyhow::{Context, ensure};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct OrderHistory {
    code: i32,
    orders: Vec<HistoricalOrder>,
}

/// One `accountOrders` entry, as recovery and the offline audit read it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct HistoricalOrder {
    pub(crate) client_order_index: i64,
    pub(crate) market_index: i64,
    pub(crate) owner_account_index: i64,
    pub(crate) status: String,
    pub(crate) filled_base_amount: Decimal,
    #[serde(default)]
    pub(crate) filled_quote_amount: Option<Decimal>,
    pub(crate) transaction_time: u64,
}

/// Where one known client order stands in an order history.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OrderState<'a> {
    /// Not in the history: neither terminal nor absent is proven.
    Missing,
    /// Listed but not terminal.
    Live(&'a HistoricalOrder),
    /// Terminal; `fill_watermark` is the order's `transaction_time` when it
    /// filled anything and 0 when it filled nothing.
    Terminal {
        order: &'a HistoricalOrder,
        fill_watermark: u64,
    },
}

/// Why a history entry for a known client order contradicts recovery's
/// identity and quantity rules; never a pending state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderContradiction {
    Duplicate,
    ForeignAccount,
    ForeignMarket,
    NegativeFill,
    InconsistentFillAmounts,
    FillWithoutWatermark,
    FilledWithoutQuantity,
}

impl OrderContradiction {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Duplicate => "duplicate",
            Self::ForeignAccount => "foreign_account",
            Self::ForeignMarket => "foreign_market",
            Self::NegativeFill => "negative_fill",
            Self::InconsistentFillAmounts => "inconsistent_fill_amounts",
            Self::FillWithoutWatermark => "fill_without_watermark",
            Self::FilledWithoutQuantity => "filled_without_quantity",
        }
    }
}

impl std::fmt::Display for OrderContradiction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Duplicate => "Lighter historical order is listed more than once",
            Self::ForeignAccount => "Lighter historical order belongs to another account",
            Self::ForeignMarket => "Lighter historical order is for another market",
            Self::NegativeFill => "Lighter historical order reports a negative fill",
            Self::InconsistentFillAmounts => {
                "Lighter terminal order reports inconsistent base and quote fills"
            }
            Self::FillWithoutWatermark => "Lighter fill has no transaction watermark",
            Self::FilledWithoutQuantity => "Lighter filled order reports zero quantity",
        })
    }
}

impl std::error::Error for OrderContradiction {}

/// Offline form of the `accountOrders` read: the same code check and
/// entries as recovery parses them.
pub(crate) fn order_history(response: &serde_json::Value) -> Result<Vec<HistoricalOrder>> {
    let response = OrderHistory::deserialize(response)?;
    ensure!(
        response.code == 200,
        "Lighter order reconciliation failed with code {}",
        response.code
    );
    Ok(response.orders)
}

#[derive(Clone, Copy)]
enum RecoveryMode {
    Flatten,
    ReconcileInPlace,
}

impl LighterTrading {
    pub(super) async fn recover_flat(&self) -> Result<()> {
        self.recover_with_mode(RecoveryMode::Flatten)
            .await
            .map(|_| ())
    }

    pub(super) async fn reconcile_non_flat(&self) -> Result<f64> {
        self.recover_with_mode(RecoveryMode::ReconcileInPlace).await
    }

    async fn recover_with_mode(&self, mode: RecoveryMode) -> Result<f64> {
        let tracker = self.order_tracker.as_ref().context(match mode {
            RecoveryMode::Flatten => "Shutdown recovery requires the order tracker",
            RecoveryMode::ReconcileInPlace => {
                "In-session reconciliation requires the order tracker"
            }
        })?;
        tracker.require_reconciliation();
        let mut orders = BTreeSet::new();
        let mut last_cancel_round: BTreeMap<i64, usize> = BTreeMap::new();
        let mut unindexed_cancel_observed = false;
        let mut closes = 0usize;
        for round in 0usize..10 {
            let epoch = tracker.reconciliation_epoch();
            orders.extend(tracker.recovery_cois());
            let open = self.get_active_orders().await?;
            if !open.is_empty() {
                for order in &open {
                    if order.client_order_index > 0 {
                        orders.insert(order.client_order_index);
                    } else {
                        unindexed_cancel_observed = true;
                    }
                }
                let cancel_targets: Vec<i64> = open
                    .iter()
                    .filter(|order| {
                        last_cancel_round
                            .get(&order.order_index)
                            .is_none_or(|&prev| round.saturating_sub(prev) >= 2)
                    })
                    .map(|order| order.order_index)
                    .collect();
                let mut cancel_failed = false;
                for chunk in cancel_targets.chunks(50) {
                    let batch: Vec<_> = chunk.iter().copied().map(BatchAction::Cancel).collect();
                    match self.execute_batch(batch).await {
                        Ok(_) => {
                            for &oid in chunk {
                                last_cancel_round.insert(oid, round);
                            }
                        }
                        Err(err) => {
                            if round + 1 >= 10 {
                                return Err(err);
                            }
                            tracing::warn!(
                                round,
                                error = %err,
                                "Lighter recovery cancel batch failed; retrying on next round"
                            );
                            cancel_failed = true;
                            break;
                        }
                    }
                }
                if cancel_failed {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            } else if let Some(fill_time) = self.terminal_fill_time(&orders).await? {
                let account = self.position_evidence().await?;
                let position = account.position;
                let watermark_ok = account.covers(fill_time)
                    && (!unindexed_cancel_observed
                        || account.transaction_time.is_some()
                        || !last_cancel_round.is_empty());
                if watermark_ok && tracker.reconciliation_epoch() == epoch {
                    match mode {
                        RecoveryMode::Flatten => {
                            if position.is_zero() {
                                if tracker.confirm_recovered_flat(epoch, &orders) {
                                    tracing::info!(
                                        "Lighter REST recovery confirmed zero position and terminal orders"
                                    );
                                    return Ok(0.0);
                                }
                            } else {
                                ensure!(
                                    closes < 3,
                                    "Lighter REST recovery left residual inventory"
                                );
                                let pos_f64: f64 = position.try_into()?;
                                let touch = self.recovery_touch(pos_f64 > 0.0).await?;
                                let close = self
                                    .place_order_with_proof(
                                        self.close_order(pos_f64, touch)?,
                                        Some(pos_f64),
                                    )
                                    .await?;
                                orders.insert(close.client_order_index);
                                closes += 1;
                            }
                        }
                        RecoveryMode::ReconcileInPlace => {
                            let pos_f64: f64 = position.try_into()?;
                            if tracker.confirm_recovered_position(epoch, pos_f64, &orders) {
                                tracing::info!(
                                    position = pos_f64,
                                    "Lighter REST recovery confirmed authoritative position and terminal orders"
                                );
                                return Ok(pos_f64);
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        match mode {
            RecoveryMode::Flatten => {
                anyhow::bail!(
                    "Lighter REST recovery could not prove zero position and terminal orders"
                )
            }
            RecoveryMode::ReconcileInPlace => {
                anyhow::bail!(
                    "Lighter REST recovery could not prove terminal orders and authoritative position"
                )
            }
        }
    }

    pub(crate) async fn account_orders_by_client_ids(
        &self,
        orders: &[i64],
    ) -> Result<Vec<HistoricalOrder>> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(
            orders.iter().all(|&id| id > 0),
            "Lighter recovery found an order without a client ID"
        );
        let mut records = Vec::new();
        for chunk in orders.chunks(20) {
            let auth = self.create_auth_token().await?;
            let ids = chunk
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let resp = self
                .client
                .get(format!("{}/api/v1/accountOrders", self.base_url))
                .query(&[
                    ("account_index", self.account_index.to_string()),
                    ("client_order_indexes", ids),
                ])
                .header("Authorization", auth.as_str())
                .send()
                .await?;
            if matches!(
                resp.status(),
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                self.invalidate_auth_token_cache();
            }
            let response: OrderHistory =
                check_response_waf_and_json_now(resp, "/api/v1/accountOrders").await?;
            ensure!(
                response.code == 200,
                "Lighter order reconciliation failed with code {}",
                response.code
            );
            records.extend(response.orders);
        }
        Ok(records)
    }

    // The absence of an order from either REST endpoint is insufficient. For
    // fills, require the account snapshot to be at least as recent as the order.
    async fn terminal_fill_time(&self, orders: &BTreeSet<i64>) -> Result<Option<u64>> {
        let orders: Vec<_> = orders.iter().copied().collect();
        let records = self.account_orders_by_client_ids(&orders).await?;
        terminal_fill_time(&records, &orders, self.account_index, self.market_id)
    }

    async fn recovery_touch(&self, sell: bool) -> Result<f64> {
        #[derive(Deserialize)]
        struct Level {
            price: String,
            remaining_base_amount: String,
        }
        #[derive(Deserialize)]
        struct Book {
            code: i32,
            bids: Vec<Level>,
            asks: Vec<Level>,
        }
        let book_url = format!("{}/api/v1/orderBookOrders", self.base_url);
        let resp = self
            .client
            .get(&book_url)
            .query(&[("market_id", self.market_id), ("limit", 1)])
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        let book: Book = check_response_waf_and_json_now(resp, &book_url).await?;
        ensure!(
            book.code == 200,
            "Lighter recovery book returned code {}",
            book.code
        );
        let touch = if sell {
            book.bids.first()
        } else {
            book.asks.first()
        }
        .context("Lighter recovery has no executable touch")?;
        let price = touch.price.parse::<f64>()?;
        let size = touch.remaining_base_amount.parse::<f64>()?;
        ensure!(
            price.is_finite() && price > 0.0 && size.is_finite() && size > 0.0,
            "Invalid Lighter recovery quote"
        );
        Ok(price)
    }
}

fn terminal_fill_time(
    records: &[HistoricalOrder],
    client_ids: &[i64],
    account_index: i64,
    market_id: i64,
) -> Result<Option<u64>> {
    let mut watermark = 0;
    for id in client_ids {
        match order_state(records, *id, account_index, market_id)? {
            OrderState::Missing | OrderState::Live(_) => return Ok(None),
            OrderState::Terminal { fill_watermark, .. } => {
                watermark = watermark.max(fill_watermark);
            }
        }
    }
    Ok(Some(watermark))
}

/// The recovery rule for one client order, shared with the offline audit:
/// a unique entry for the exact account and market with a non-negative fill,
/// a terminal status, consistent quote notional when supplied, and a trade
/// watermark on any fill.
pub(crate) fn order_state<'a>(
    records: &'a [HistoricalOrder],
    id: i64,
    account_index: i64,
    market_id: i64,
) -> std::result::Result<OrderState<'a>, OrderContradiction> {
    use OrderContradiction as C;
    let mut matched = records
        .iter()
        .filter(|order| order.client_order_index == id);
    let Some(order) = matched.next() else {
        return Ok(OrderState::Missing);
    };
    let check = |ok: bool, contradiction| if ok { Ok(()) } else { Err(contradiction) };
    check(matched.next().is_none(), C::Duplicate)?;
    check(
        order.owner_account_index == account_index,
        C::ForeignAccount,
    )?;
    check(order.market_index == market_id, C::ForeignMarket)?;
    check(order.filled_base_amount >= Decimal::ZERO, C::NegativeFill)?;
    if !(matches!(
        order.status.as_str(),
        "filled" | "canceled" | "rejected" | "expired"
    ) || order.status.starts_with("canceled-"))
    {
        return Ok(OrderState::Live(order));
    }
    let fill_watermark = if order.filled_base_amount > Decimal::ZERO {
        check(order.transaction_time > 0, C::FillWithoutWatermark)?;
        order.transaction_time
    } else {
        check(order.status != "filled", C::FilledWithoutQuantity)?;
        0
    };
    // A missing notional leaves VWAP unknown. An explicit nonzero notional
    // cannot justify the zero-fill path that needs no account watermark.
    if let Some(quote) = order.filled_quote_amount {
        let consistent = if order.filled_base_amount.is_zero() {
            quote.is_zero()
        } else {
            quote > Decimal::ZERO
        };
        check(consistent, C::InconsistentFillAmounts)?;
    }
    Ok(OrderState::Terminal {
        order,
        fill_watermark,
    })
}

#[cfg(test)]
mod tests;
