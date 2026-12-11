//! Detailed Lighter terminal VWAP verification and monotonic venue refresh watermarks.

use crate::exchanges::lighter::private_ws::LighterWsFill;
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{LighterTrading, OrderDetail, PositionEvidence};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;

use std::time::{Duration, Instant};

const RECONCILE_MAX_ATTEMPTS: usize = 6;
const RECONCILE_BASE_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq)]
pub(in crate::runtime::runners) struct LighterTerminalConfirmation {
    pub filled_qty: Decimal,
    pub avg_fill_px: Option<Decimal>,
    pub status: String,
    pub fill_watermark: u64,
    pub position_watermark: Option<u64>,
    pub after_pos: Decimal,
    pub fills: Vec<LighterWsFill>,
}

/// Compute actual execution VWAP from `filled_quote_amount / filled_base_amount`.
/// Preserves unknown as `None` when the venue history omits quote notional, and
/// rejects non-positive quote notional on a positive fill.
pub(in crate::runtime::runners) fn lighter_order_avg_fill_price(
    order: &HistoricalOrder,
) -> Result<Option<Decimal>> {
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

pub(in crate::runtime::runners) fn verify_lighter_order_terminal_detail(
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
        fills: Vec::new(),
    }))
}

#[cfg(test)]
pub(crate) async fn reconcile_lighter_order_detail(
    lighter_trading: &LighterTrading,
    client_id: &str,
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
) -> Result<LighterTerminalConfirmation> {
    reconcile_lighter_order_with_budget(
        lighter_trading,
        client_id,
        client_order_index,
        is_buy,
        before_pos,
        order_qty,
        None,
    )
    .await
}

/// Reconcile a submitted Lighter order with optional passive (`PostOnly` / `Alo`)
/// wait budget. When a passive budget is configured and expires while the order
/// remains live, cancels that exact order by its `order_index` (resolved via
/// `client_order_index`) and confirms terminal state + position watermark
/// before returning any filled/partial quantity.
pub(in crate::runtime::runners) async fn reconcile_lighter_order_with_budget(
    lighter_trading: &LighterTrading,
    client_id: &str,
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
    passive_wait_budget: Option<Duration>,
) -> Result<LighterTerminalConfirmation> {
    ensure!(
        client_order_index > 0,
        "Lighter order {client_id} has invalid client_order_index {client_order_index}"
    );
    let mut pending_order_index: Option<i64> = None;
    if let Some(budget) = passive_wait_budget {
        let wait_started = Instant::now();
        loop {
            let round: Result<Option<LighterTerminalConfirmation>> = async {
                let active_orders = lighter_trading.get_active_orders().await?;
                if let Some(ord) = active_orders
                    .iter()
                    .find(|o| o.client_order_index == client_order_index)
                {
                    pending_order_index = Some(ord.order_index);
                    return Ok(None);
                }
                pending_order_index = None;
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
                Err(err)
                    if err
                        .downcast_ref::<crate::exchanges::lighter::trading::recovery::OrderContradiction>()
                        .is_some() =>
                {
                    return Err(err);
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        client_id,
                        client_order_index,
                        "transient Lighter error during passive wait; retrying within budget"
                    );
                }
            }
            let elapsed = wait_started.elapsed();
            if elapsed < budget {
                let step = (budget - elapsed).min(Duration::from_millis(RECONCILE_BASE_MS));
                tokio::time::sleep(step).await;
                continue;
            }
            break;
        }
    }

    let mut cancel_attempted_for: Option<i64> = None;
    let mut last_cancel_err: Option<anyhow::Error> = None;
    if let Some(oid) = pending_order_index {
        cancel_attempted_for = Some(oid);
        if let Err(err) = lighter_trading.cancel_order(oid).await {
            tracing::warn!(
                error = %err,
                client_id,
                client_order_index,
                order_index = oid,
                "passive Lighter budget-expiry cancel returned error; verifying terminal + watermark evidence"
            );
            last_cancel_err = Some(err);
        }
    }

    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let active_orders = match lighter_trading.get_active_orders().await {
            Ok(orders) => orders,
            Err(err) if attempt + 1 >= RECONCILE_MAX_ATTEMPTS => {
                return Err(err).context(format!(
                    "Lighter terminal + watermark reconcile failed for {client_id} (coi={client_order_index})"
                ));
            }
            Err(_) => {
                let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
                tokio::time::sleep(Duration::from_millis(
                    RECONCILE_BASE_MS.saturating_mul(1_u64 << shift),
                ))
                .await;
                continue;
            }
        };
        if let Some(ord) = active_orders
            .iter()
            .find(|o| o.client_order_index == client_order_index)
        {
            if passive_wait_budget.is_some()
                && (cancel_attempted_for != Some(ord.order_index) || last_cancel_err.is_some())
            {
                cancel_attempted_for = Some(ord.order_index);
                last_cancel_err = lighter_trading.cancel_order(ord.order_index).await.err();
            }
        } else {
            let round: Result<Option<LighterTerminalConfirmation>> = async {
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
                Err(err)
                    if err
                        .downcast_ref::<crate::exchanges::lighter::trading::recovery::OrderContradiction>()
                        .is_some() =>
                {
                    return Err(err);
                }
                Err(err) if attempt + 1 >= RECONCILE_MAX_ATTEMPTS => {
                    return Err(err).context(format!(
                        "Lighter terminal + watermark reconcile failed for {client_id} (coi={client_order_index})"
                    ));
                }
                Err(_) => {}
            }
        }
        if attempt + 1 < RECONCILE_MAX_ATTEMPTS {
            let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
            let delay_ms = RECONCILE_BASE_MS.saturating_mul(1_u64 << shift);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    match last_cancel_err {
        Some(ce) => bail!(
            "Lighter order {client_id} (coi={client_order_index}) remained open or unconfirmed after cancel error ({ce})"
        ),
        None => bail!(
            "Lighter order {client_id} (coi={client_order_index}) remained open or lacked authoritative terminal history + position watermark confirmation"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::runtime::runners) enum RefreshDecision {
    Accept {
        entropy_ms: u64,
        lighter_tx_time: u64,
    },
    RejectActiveReservations,
    RejectStaleEntropy {
        snapshot_ms: u64,
        watermark_ms: u64,
    },
    RejectUnverifiedEntropyFill {
        expected_pos: Decimal,
        snapshot_pos: Decimal,
        snapshot_ms: u64,
        since_ms: u64,
    },
    RejectStaleLighter {
        snapshot_tx_time: Option<u64>,
        watermark_tx_time: u64,
    },
}

/// Enforces monotonic venue timestamps/watermarks and clearinghouse fill proof
/// on both periodic refreshes and shutdown verification so stale snapshots never
/// overwrite confirmed fills.
#[derive(Debug, Default, Clone, Copy)]
pub(in crate::runtime::runners) struct VenuePositionWatermarkGuard {
    last_entropy_ms: u64,
    last_lighter_tx_time: u64,
    pending_entropy_fill: Option<(u64, Decimal)>,
    entropy_lot_size: Option<Decimal>,
}

impl VenuePositionWatermarkGuard {
    /// Seed initial server-side HL time and Lighter transaction time from preflight.
    pub(in crate::runtime::runners) fn seeded(hl_time_ms: u64, lighter_tx_time: u64) -> Self {
        Self {
            last_entropy_ms: hl_time_ms,
            last_lighter_tx_time: lighter_tx_time,
            pending_entropy_fill: None,
            entropy_lot_size: None,
        }
    }

    pub(in crate::runtime::runners) fn with_entropy_lot_size(mut self, lot_size: Decimal) -> Self {
        self.entropy_lot_size = (lot_size > Decimal::ZERO).then_some(lot_size);
        self
    }

    pub(in crate::runtime::runners) fn advance_entropy(&mut self, ts_ms: u64) {
        if ts_ms > self.last_entropy_ms {
            self.last_entropy_ms = ts_ms;
        }
    }

    /// Record an unverified HL fill anchored at the venue-clock watermark (`last_entropy_ms`)
    /// so local NTP skew never blocks subsequent HL `clearinghouseState` refreshes.
    pub(in crate::runtime::runners) fn record_unverified_entropy_fill_at_venue_clock(
        &mut self,
        expected_after_pos: Decimal,
    ) {
        let venue_since_ms = self
            .pending_entropy_fill
            .map_or(self.last_entropy_ms, |(prev, _)| {
                prev.max(self.last_entropy_ms)
            });
        self.pending_entropy_fill = Some((venue_since_ms, expected_after_pos));
    }

    #[cfg(test)]
    pub(crate) fn record_unverified_entropy_fill(
        &mut self,
        sent_ms: u64,
        expected_after_pos: Decimal,
    ) {
        let since_ms = self
            .pending_entropy_fill
            .map_or(sent_ms, |(prev, _)| prev.max(sent_ms));
        self.pending_entropy_fill = Some((since_ms, expected_after_pos));
    }

    pub(crate) fn advance_entropy_verified(&mut self, clearinghouse_ms: u64) {
        if clearinghouse_ms == 0 {
            return;
        }
        if let Some((since_ms, _)) = self.pending_entropy_fill
            && clearinghouse_ms >= since_ms
        {
            self.pending_entropy_fill = None;
        }
        self.advance_entropy(clearinghouse_ms);
    }

    pub(in crate::runtime::runners) fn advance_lighter(&mut self, tx_time: u64) {
        if tx_time > self.last_lighter_tx_time {
            self.last_lighter_tx_time = tx_time;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::runtime::runners) fn accept_periodic_refresh(
        &mut self,
        hl_time_ms: u64,
        lt_tx_time: Option<u64>,
        has_active_reservations: bool,
    ) -> RefreshDecision {
        self.accept_refresh_with_positions(hl_time_ms, None, lt_tx_time, has_active_reservations)
    }

    pub(in crate::runtime::runners) fn accept_refresh_with_positions(
        &mut self,
        hl_time_ms: u64,
        hl_pos: Option<Decimal>,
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
        if let Some((since_ms, expected_pos)) = self.pending_entropy_fill {
            if hl_time_ms < since_ms {
                return RefreshDecision::RejectStaleEntropy {
                    snapshot_ms: hl_time_ms,
                    watermark_ms: since_ms,
                };
            }
            let match_tol = self
                .entropy_lot_size
                .filter(|l| *l > Decimal::ZERO)
                .map(|l| l / Decimal::from(2))
                .unwrap_or_else(|| Decimal::new(1, 8));
            let matched = hl_pos.is_some_and(|p| (p - expected_pos).abs() <= match_tol);
            if !matched {
                return RefreshDecision::RejectUnverifiedEntropyFill {
                    expected_pos,
                    snapshot_pos: hl_pos.unwrap_or(Decimal::ZERO),
                    snapshot_ms: hl_time_ms,
                    since_ms,
                };
            }
        }
        if self.last_lighter_tx_time > 0
            && !lt_tx_time.is_some_and(|t| t >= self.last_lighter_tx_time)
        {
            return RefreshDecision::RejectStaleLighter {
                snapshot_tx_time: lt_tx_time,
                watermark_tx_time: self.last_lighter_tx_time,
            };
        }
        self.pending_entropy_fill = None;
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

impl super::ws_state::EntropyLighterWsBundle {
    /// Submit one reduce-only Lighter flatten IOC and reconcile its terminal outcome
    /// onto both `LighterTrading`'s attached `OrderTracker` and the position watermark.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::runners) async fn flatten_lighter_residual_ioc(
        &self,
        lt: &LighterTrading,
        http: &reqwest::Client,
        lighter_base_url: &str,
        cfg: &crate::strategy::sequential_basis::EntropyLighterConfig,
        constraints: &crate::strategy::sequential_basis::SequentialLegConstraints,
        before_inv_lt: Decimal,
        slip: Decimal,
        clock: &aleph_domain::SystemClock,
    ) -> Result<()> {
        use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
        use aleph_domain::{Clock, LatencyTrace};
        use rust_decimal::prelude::ToPrimitive;

        let now_ms = clock.now_unix_ms();
        let shm_lb = super::ShmBookFeed::open_required(cfg)
            .ok()
            .flatten()
            .and_then(|mut s| {
                s.read_books(cfg, now_ms).map(|(_, lb)| lb).or_else(|| {
                    s.read_books_raw().map(|(_, lb)| lb).filter(|lb| {
                        lb.bid_px > Decimal::ZERO
                            && lb.ask_px > lb.bid_px
                            && now_ms.saturating_sub(lb.receipt_ms) <= 60_000
                    })
                })
            });
        let lb = if let Some(shm_lb) = shm_lb {
            shm_lb
        } else {
            super::venues::fetch_lighter_book_waf_aware(
                http,
                lighter_base_url,
                cfg.lighter_market_id,
                Some(&self.waf_breaker),
                now_ms,
                clock,
            )
            .await?
        };
        let is_buy = before_inv_lt < Decimal::ZERO;
        let raw_px = if is_buy {
            lb.ask_px * (Decimal::ONE + slip)
        } else {
            lb.bid_px * (Decimal::ONE - slip)
        };
        let px_ticks = crate::runtime::live_dispatch::decimal_to_price_ticks(
            raw_px,
            constraints.lighter_tick_size(),
            !is_buy,
        )?;
        let lots = crate::runtime::live_dispatch::decimal_to_size_lots(
            before_inv_lt.abs(),
            constraints.lighter_step_size(),
        )?;
        let norm_px = crate::runtime::live_dispatch::price_ticks_to_decimal(
            px_ticks,
            constraints.lighter_tick_size(),
        )?;
        let norm_qty = crate::runtime::live_dispatch::size_lots_to_decimal(
            lots,
            constraints.lighter_step_size(),
        )?;
        if norm_qty <= Decimal::ZERO {
            return Ok(());
        }
        let mut trace = LatencyTrace::new();
        let coi = match self
            .place_lighter_leg_ws_preferred(
                lt,
                crate::exchange::OrderParams {
                    side: if is_buy {
                        crate::exchange::Side::Buy
                    } else {
                        crate::exchange::Side::Sell
                    },
                    size: norm_qty
                        .to_f64()
                        .ok_or_else(|| anyhow::anyhow!("Lighter qty overflow"))?,
                    price: norm_px
                        .to_f64()
                        .ok_or_else(|| anyhow::anyhow!("Lighter price overflow"))?,
                    order_type: crate::exchange::OrderType::Ioc,
                    reduce_only: true,
                },
                now_ms,
                clock,
                &mut trace,
                |_| Ok(()),
            )
            .await
            .0
        {
            Ok(res) => res.client_order_index,
            Err(PlaceOrderPreSendError::PostSign { identity, err }) => {
                tracing::warn!(
                    error = %err,
                    client_order_index = identity.client_order_index,
                    "Lighter flatten IOC post-sign error; reconciling terminal state"
                );
                identity.client_order_index
            }
            Err(PlaceOrderPreSendError::PreSubmit(err)) => return Err(err),
        };
        let cid = format!("flat-lt-{coi}");
        let conf = self
            .reconcile_lighter_order_ws_or_rest(
                lt,
                &cid,
                coi,
                is_buy,
                before_inv_lt,
                norm_qty,
                None,
                clock,
            )
            .await?;
        lt.confirm_tracker_order_terminal(coi, conf.filled_qty, conf.after_pos)?;
        Ok(())
    }
}
