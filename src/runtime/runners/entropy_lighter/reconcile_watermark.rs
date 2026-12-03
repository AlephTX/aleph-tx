//! Detailed Lighter terminal VWAP verification and monotonic venue refresh watermarks.

use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{LighterTrading, OrderDetail, PositionEvidence};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;

const RECONCILE_MAX_ATTEMPTS: usize = 6;
const RECONCILE_BASE_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LighterTerminalConfirmation {
    pub filled_qty: Decimal,
    pub avg_fill_px: Option<Decimal>,
    pub status: String,
    pub fill_watermark: u64,
    pub position_watermark: Option<u64>,
    pub after_pos: Decimal,
}

/// Compute actual execution VWAP from `filled_quote_amount / filled_base_amount`.
/// Preserves unknown as `None` when the venue history omits quote notional, and
/// rejects non-positive quote notional on a positive fill.
pub(crate) fn lighter_order_avg_fill_price(order: &HistoricalOrder) -> Result<Option<Decimal>> {
    if order.filled_base_amount <= Decimal::ZERO {
        return Ok(None);
    }
    let Some(quote_amt) = order.filled_quote_amount else {
        return Ok(None);
    };
    ensure!(
        quote_amt > Decimal::ZERO,
        "Lighter filled order reports non-positive filled_quote_amount {} for filled_base_amount {}",
        quote_amt,
        order.filled_base_amount
    );
    Ok(Some((quote_amt / order.filled_base_amount).normalize()))
}

pub(crate) fn verify_lighter_order_terminal_detail(
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
    active_orders: &[OrderDetail],
    history: &[HistoricalOrder],
    after_ev: &PositionEvidence,
) -> Result<Option<LighterTerminalConfirmation>> {
    ensure!(
        client_order_index > 0,
        "Lighter order missing positive client_order_index"
    );
    if active_orders
        .iter()
        .any(|o| o.client_order_index == client_order_index)
    {
        return Ok(None);
    }
    let (order, fill_watermark) = match order_state(
        history,
        client_order_index,
        after_ev.account_index,
        after_ev.market_id,
    )? {
        OrderState::Missing | OrderState::Live(_) => return Ok(None),
        OrderState::Terminal {
            order,
            fill_watermark,
        } => (order, fill_watermark),
    };
    ensure!(
        order.filled_base_amount <= order_qty,
        "Lighter filled quantity {} exceeds submitted size {}",
        order.filled_base_amount,
        order_qty
    );
    if !after_ev.covers(fill_watermark) {
        return Ok(None);
    }
    let delta = if is_buy {
        after_ev.position.checked_sub(before_pos)
    } else {
        before_pos.checked_sub(after_ev.position)
    }
    .context("Invalid Lighter position delta")?;
    ensure!(
        delta >= Decimal::ZERO && delta <= order_qty,
        "Lighter account position delta {} contradicts submitted size {}",
        delta,
        order_qty
    );
    if delta != order.filled_base_amount {
        return Ok(None);
    }
    let avg_fill_px = lighter_order_avg_fill_price(order)?;
    Ok(Some(LighterTerminalConfirmation {
        filled_qty: order.filled_base_amount,
        avg_fill_px,
        status: order.status.clone(),
        fill_watermark,
        position_watermark: after_ev.transaction_time,
        after_pos: after_ev.position,
    }))
}

pub(crate) async fn reconcile_lighter_order_detail(
    lighter_trading: &LighterTrading,
    client_id: &str,
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
) -> Result<LighterTerminalConfirmation> {
    ensure!(
        client_order_index > 0,
        "Lighter order {client_id} has invalid client_order_index {client_order_index}"
    );
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let round: Result<Option<LighterTerminalConfirmation>> = async {
            let active_orders = lighter_trading.get_active_orders().await?;
            if active_orders
                .iter()
                .any(|o| o.client_order_index == client_order_index)
            {
                return Ok(None);
            }
            let history = lighter_trading
                .account_orders_by_client_ids(&[client_order_index])
                .await?;
            let after_ev = lighter_trading.position_evidence().await?;
            verify_lighter_order_terminal_detail(
                client_order_index,
                is_buy,
                before_pos,
                order_qty,
                &active_orders,
                &history,
                &after_ev,
            )
        }
        .await;
        match round {
            Ok(Some(confirmed)) => return Ok(confirmed),
            Ok(None) => {}
            Err(err) if attempt + 1 >= RECONCILE_MAX_ATTEMPTS => {
                return Err(err).context(format!(
                    "Lighter terminal + watermark reconcile failed for {client_id} (coi={client_order_index})"
                ));
            }
            Err(err) => {
                if err
                    .downcast_ref::<crate::exchanges::lighter::trading::recovery::OrderContradiction>()
                    .is_some()
                {
                    return Err(err);
                }
            }
        }
        if attempt + 1 < RECONCILE_MAX_ATTEMPTS {
            let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
            let delay_ms = RECONCILE_BASE_MS.saturating_mul(1_u64 << shift);
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
    }
    bail!(
        "Lighter order {client_id} (coi={client_order_index}) remained open or lacked authoritative terminal history + position watermark confirmation"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshDecision {
    Accept {
        entropy_ms: u64,
        lighter_tx_time: u64,
    },
    RejectActiveReservations,
    RejectStaleEntropy {
        snapshot_ms: u64,
        watermark_ms: u64,
    },
    RejectStaleLighter {
        snapshot_tx_time: Option<u64>,
        watermark_tx_time: u64,
    },
}

/// Enforces monotonic venue timestamps/watermarks on periodic position refreshes
/// so stale or active-reservation snapshots never overwrite confirmed fills.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct VenuePositionWatermarkGuard {
    last_entropy_ms: u64,
    last_lighter_tx_time: u64,
}

impl VenuePositionWatermarkGuard {
    pub(crate) fn advance_entropy(&mut self, ts_ms: u64) {
        if ts_ms > self.last_entropy_ms {
            self.last_entropy_ms = ts_ms;
        }
    }

    pub(crate) fn advance_lighter(&mut self, tx_time: u64) {
        if tx_time > self.last_lighter_tx_time {
            self.last_lighter_tx_time = tx_time;
        }
    }

    pub(crate) fn accept_periodic_refresh(
        &mut self,
        hl_time_ms: u64,
        lt_tx_time: Option<u64>,
        has_active_reservations: bool,
    ) -> RefreshDecision {
        if has_active_reservations {
            return RefreshDecision::RejectActiveReservations;
        }
        if hl_time_ms == 0 || hl_time_ms < self.last_entropy_ms {
            return RefreshDecision::RejectStaleEntropy {
                snapshot_ms: hl_time_ms,
                watermark_ms: self.last_entropy_ms,
            };
        }
        if self.last_lighter_tx_time > 0
            && !lt_tx_time.is_some_and(|t| t >= self.last_lighter_tx_time)
        {
            return RefreshDecision::RejectStaleLighter {
                snapshot_tx_time: lt_tx_time,
                watermark_tx_time: self.last_lighter_tx_time,
            };
        }
        self.advance_entropy(hl_time_ms);
        if let Some(t) = lt_tx_time {
            self.advance_lighter(t);
        }
        RefreshDecision::Accept {
            entropy_ms: hl_time_ms,
            lighter_tx_time: lt_tx_time.unwrap_or(0),
        }
    }
}
