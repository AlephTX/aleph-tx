use super::fills::{
    CancelBudgetRef, FillsSyncCtx, PollFillsReq, WsEventCtx, apply_arcus_fill,
    handle_cancel_rpc_outcome, poll_arcus_fills_paginated, release_order,
};
use super::venues::{ArcusFillSnap, ArcusOrderSnap};
use super::{
    FILLS_BACKFILL_MAX_WEIGHT, MAX_FILLS_BUDGET_WAIT_MS, MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS,
    arcus_filled_qty, bail_if_rate_limited, signed_ws_position,
};
use crate::exchanges::arcus::private_ws::{ArcusWsOrder, PrivateOrderSide, PrivateWsEvent};
use crate::order_budget::{
    ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDER,
    ARCUS_IP_WEIGHT_ORDERS_BASE, ARCUS_IP_WEIGHT_ORDERS_MAX, arcus_open_orders_post_flight_weight,
    arcus_orders_post_flight_weight,
};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverEngine, DirectLookup, HistoryLookup,
    MAX_UNRESOLVED_EVIDENCE_ROUNDS, OrderIdentityLookup, OrderSide, ReconcileOrderAction,
    is_terminal_order_status,
};
use aleph_domain::Clock;
use anyhow::{Result, bail, ensure};
use rust_decimal::prelude::ToPrimitive;
use std::time::Duration;

pub(crate) async fn apply_ws_order_update<C: Clock>(
    ctx: &mut WsEventCtx<'_>,
    ord: &ArcusWsOrder,
    now_ms: u64,
    from_recent_closed: bool,
    clock: &C,
) -> Result<()> {
    if ord.market_id != ctx.api.arcus_market_id() {
        return Ok(());
    }
    let up = ord.status.to_ascii_uppercase();
    if matches!(up.as_str(), "OPEN" | "PARTIALLY_FILLED" | "PENDING" | "NEW") {
        if let Some((seq, needs_cancel)) = ctx
            .oms
            .mark_open(ord.client_id.as_deref(), Some(ord.order_id.as_str()))
            && needs_cancel
        {
            ctx.arcus_budget.record_cancel_order();
            let outcome = ctx.api.arcus_cancel_by_order_id(&ord.order_id).await;
            handle_cancel_rpc_outcome(
                seq,
                outcome,
                CancelBudgetRef::ThreePool(ctx.arcus_budget),
                ctx.engine,
                ctx.oms,
                clock.now_unix_ms(),
                "Arcus WS cancel retry",
            )?;
        }
        return Ok(());
    }
    if ord.cancel_reason.as_deref() == Some("MODIFY_CANCELED") || !is_terminal_order_status(&up) {
        return Ok(());
    }
    let seq = match ctx
        .oms
        .lookup_order_identity(ord.client_id.as_deref(), Some(ord.order_id.as_str()))
    {
        OrderIdentityLookup::Matched(seq) => seq,
        OrderIdentityLookup::NotFound => return Ok(()),
        OrderIdentityLookup::Conflict {
            by_client_id,
            by_order_id,
        } => {
            ctx.oms.mark_identity_conflict(by_client_id, by_order_id);
            return Ok(());
        }
        OrderIdentityLookup::RetiredConflict { by_client_id } => {
            ctx.oms.mark_reconcile_conflict(by_client_id);
            return Ok(());
        }
    };
    ctx.oms.set_order_id(seq, &ord.order_id);
    let evidence_ms = if from_recent_closed { 0 } else { now_ms };
    let filled_qty = arcus_filled_qty(ord.original_size, ord.remaining_size);
    if let Some(released) = ctx.oms.on_venue_terminal(seq, &up, filled_qty, evidence_ms) {
        release_order(
            &released,
            &up.to_ascii_lowercase(),
            released.price,
            ctx.engine,
            ctx.journal,
            clock,
        )?;
    }
    Ok(())
}

pub(crate) async fn handle_private_ws_event<C: Clock>(
    ctx: &mut WsEventCtx<'_>,
    event: PrivateWsEvent,
    now_ms: u64,
    max_skew_us: u64,
    clock: &C,
) -> Result<()> {
    let target_market_id = ctx.api.arcus_market_id();
    match event {
        PrivateWsEvent::Connected { connection_epoch } => {
            tracing::info!(connection_epoch, "Arcus private WS event: connected");
            if connection_epoch > 1 {
                ctx.ws_state
                    .mark_stream_interrupted(ctx.cursor.last_fill_ts_us);
            }
        }
        PrivateWsEvent::GracefulReconnect {
            connection_epoch,
            reason,
        } => {
            tracing::info!(
                connection_epoch,
                reason,
                "Arcus private WS event: graceful reconnect"
            );
            ctx.ws_state
                .mark_stream_interrupted(ctx.cursor.last_fill_ts_us);
        }
        PrivateWsEvent::StreamLost {
            connection_epoch,
            reason,
        } => {
            tracing::warn!(
                connection_epoch,
                %reason,
                "Arcus private WS event: stream lost"
            );
            ctx.ws_state
                .mark_stream_interrupted(ctx.cursor.last_fill_ts_us);
        }
        PrivateWsEvent::OrdersSnapshot {
            open_orders,
            recent_closed_orders,
            ..
        } => {
            apply_orders_state(
                ctx,
                open_orders,
                recent_closed_orders,
                false,
                now_ms,
                max_skew_us,
                clock,
            )
            .await?;
        }
        PrivateWsEvent::OrdersReconciled {
            open_orders,
            recent_closed_orders,
            ..
        } => {
            apply_orders_state(
                ctx,
                open_orders,
                recent_closed_orders,
                true,
                now_ms,
                max_skew_us,
                clock,
            )
            .await?;
        }
        PrivateWsEvent::OrderUpdates { orders, .. } => {
            for ord in orders {
                apply_ws_order_update(ctx, &ord, now_ms, false, clock).await?;
            }
        }
        PrivateWsEvent::FillsSnapshot { mut fills, .. } => {
            let fills_len = fills.len();
            fills.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.trade_id.cmp(&b.trade_id))
            });
            for f in fills {
                if f.created_at < ctx.ws_state.session_fill_floor_us {
                    continue;
                }
                ctx.cursor.last_fill_ts_us = ctx.cursor.last_fill_ts_us.max(f.created_at);
                let snap = ArcusFillSnap {
                    trade_id: f.trade_id,
                    order_id: f.order_id,
                    client_id: f.client_id,
                    market_id: f.market_id,
                    side: match f.side {
                        PrivateOrderSide::Buy => OrderSide::Buy,
                        PrivateOrderSide::Sell => OrderSide::Sell,
                    },
                    qty: f.size.to_f64().unwrap_or(f64::NAN),
                    price: f.price.to_f64().unwrap_or(f64::NAN),
                    fee_usd: f.fee.to_f64(),
                    created_at_us: f.created_at,
                };
                apply_arcus_fill(
                    target_market_id,
                    &snap,
                    ctx.engine,
                    ctx.oms,
                    ctx.journal,
                    &mut ctx.cursor.seen_trade_ids,
                    clock,
                )?;
            }
            ctx.ws_state.seen_fills_snapshot = true;
            ctx.ws_state.try_mark_healthy(true);
            tracing::info!(
                fills = fills_len,
                ws_healthy = ctx.ws_state.healthy,
                "Arcus private WS fills snapshot"
            );
        }
        PrivateWsEvent::FillUpdates { mut fills, .. } => {
            fills.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.trade_id.cmp(&b.trade_id))
            });
            for f in fills {
                ctx.cursor.last_fill_ts_us = ctx.cursor.last_fill_ts_us.max(f.created_at);
                let snap = ArcusFillSnap {
                    trade_id: f.trade_id,
                    order_id: f.order_id,
                    client_id: f.client_id,
                    market_id: f.market_id,
                    side: match f.side {
                        PrivateOrderSide::Buy => OrderSide::Buy,
                        PrivateOrderSide::Sell => OrderSide::Sell,
                    },
                    qty: f.size.to_f64().unwrap_or(f64::NAN),
                    price: f.price.to_f64().unwrap_or(f64::NAN),
                    fee_usd: f.fee.to_f64(),
                    created_at_us: f.created_at,
                };
                apply_arcus_fill(
                    target_market_id,
                    &snap,
                    ctx.engine,
                    ctx.oms,
                    ctx.journal,
                    &mut ctx.cursor.seen_trade_ids,
                    clock,
                )?;
            }
        }
        PrivateWsEvent::PositionsUpdate {
            is_snapshot,
            positions,
            sequence_number,
        } => {
            let venue_pos = if is_snapshot {
                Some(
                    positions
                        .iter()
                        .find(|p| p.market_id == target_market_id)
                        .map(signed_ws_position)
                        .unwrap_or(0.0),
                )
            } else {
                positions
                    .iter()
                    .find(|p| p.market_id == target_market_id)
                    .map(signed_ws_position)
            };
            if let Some(vp) = venue_pos {
                let is_stale_seq = sequence_number
                    .zip(ctx.ws_state.latest_pos_seq)
                    .is_some_and(|(pseq, prev)| pseq < prev);
                if !is_stale_seq {
                    if let Some(seq) = sequence_number {
                        ctx.ws_state.latest_pos_seq =
                            Some(ctx.ws_state.latest_pos_seq.map_or(seq, |p| p.max(seq)));
                    }
                    ctx.ws_state.pending_pos_check =
                        Some((vp, sequence_number, now_ms, is_snapshot));
                }
            }
        }
        PrivateWsEvent::ReconciliationRequested { .. }
        | PrivateWsEvent::AccountSnapshot(_)
        | PrivateWsEvent::AccountNoActivity { .. } => {}
    }
    Ok(())
}

async fn apply_orders_state<C: Clock>(
    ctx: &mut WsEventCtx<'_>,
    open_orders: Vec<ArcusWsOrder>,
    recent_closed_orders: Vec<ArcusWsOrder>,
    is_reconcile: bool,
    now_ms: u64,
    max_skew_us: u64,
    clock: &C,
) -> Result<()> {
    let open_len = open_orders.len();
    let closed_len = recent_closed_orders.len();
    for ord in open_orders {
        apply_ws_order_update(ctx, &ord, now_ms, false, clock).await?;
    }
    for ord in recent_closed_orders {
        let up = ord.status.to_ascii_uppercase();
        if up == "FILLED" {
            match ctx
                .oms
                .lookup_order_identity(ord.client_id.as_deref(), Some(ord.order_id.as_str()))
            {
                OrderIdentityLookup::Matched(_) => {
                    apply_ws_order_update(ctx, &ord, now_ms, true, clock).await?;
                    ctx.ws_state.needs_fill_backfill = true;
                    let closed_floor = ord
                        .created_at
                        .or(ord.updated_at)
                        .map_or(ctx.cursor.last_fill_ts_us, |ts| {
                            ts.saturating_sub(max_skew_us)
                        });
                    ctx.ws_state.disconnect_watermark_us = Some(
                        ctx.ws_state
                            .disconnect_watermark_us
                            .map_or(closed_floor, |prev| prev.min(closed_floor)),
                    );
                }
                OrderIdentityLookup::Conflict {
                    by_client_id,
                    by_order_id,
                } => {
                    ctx.oms.mark_identity_conflict(by_client_id, by_order_id);
                    ctx.ws_state.needs_fill_backfill = true;
                }
                OrderIdentityLookup::RetiredConflict { by_client_id } => {
                    ctx.oms.mark_reconcile_conflict(by_client_id);
                    ctx.ws_state.needs_fill_backfill = true;
                }
                OrderIdentityLookup::NotFound => {}
            }
        } else if is_terminal_order_status(&up) {
            apply_ws_order_update(ctx, &ord, now_ms, true, clock).await?;
        }
    }
    ctx.ws_state.seen_orders_snapshot = true;
    ctx.ws_state.try_mark_healthy(true);
    if is_reconcile {
        tracing::debug!(
            open_orders = open_len,
            recent_closed = closed_len,
            ws_healthy = ctx.ws_state.healthy,
            "Arcus private WS orders reconciled"
        );
    } else {
        tracing::info!(
            open_orders = open_len,
            recent_closed = closed_len,
            ws_healthy = ctx.ws_state.healthy,
            "Arcus private WS orders snapshot"
        );
    }
    Ok(())
}

pub(crate) fn reconcile_round_weight(due_orders: usize) -> u32 {
    let lookups =
        ARCUS_IP_WEIGHT_ORDER.saturating_mul(u32::try_from(due_orders).unwrap_or(u32::MAX));
    ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
        .saturating_add(lookups)
        .saturating_add(ARCUS_IP_WEIGHT_ORDERS_MAX)
        .saturating_add(FILLS_BACKFILL_MAX_WEIGHT)
}

fn record_unresolved_or_halt(
    oms: &mut ArcusMakerOms,
    engine: &mut ArcusRhTurnoverEngine,
    seq: u64,
    reason: &str,
    now_ms: u64,
) -> Result<()> {
    let rounds = oms.record_unresolved_round(seq, now_ms);
    if rounds >= MAX_UNRESOLVED_EVIDENCE_ROUNDS {
        let client_id = oms
            .get(seq)
            .map(|o| o.client_id.clone())
            .unwrap_or_default();
        engine.latch_external_halt();
        bail!(
            "Arcus order {client_id} unresolved without authoritative evidence after {rounds} reconcile rounds: {reason}"
        );
    }
    Ok(())
}

pub(crate) async fn reconcile_pending_maker_orders<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    private_ws_healthy: bool,
    now_ms: u64,
    max_skew_us: u64,
    clock: &C,
) -> Result<()> {
    let due_seqs = ctx.oms.due_reconcile_seqs(now_ms, private_ws_healthy);
    reconcile_maker_seqs(ctx, due_seqs, now_ms, max_skew_us, clock).await
}

/// Cancel-all admission does not prove an individual maker intent terminal.
pub(crate) async fn verify_canceled_makers<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    max_skew_us: u64,
    clock: &C,
) -> Result<()> {
    const VERIFY_CANCELED_ATTEMPTS: usize = 5;
    const VERIFY_CANCELED_RETRY_MS: u64 = 200;

    let mut state = (ctx, clock);
    crate::runtime::reconcile_lag::poll_with_ctx_until_settled_result(
        &mut state,
        VERIFY_CANCELED_ATTEMPTS,
        Duration::from_millis(VERIFY_CANCELED_RETRY_MS),
        |(ctx, clock), _attempt| {
            Box::pin(async move {
                let seqs: Vec<u64> = ctx.oms.all_orders().map(|ord| ord.order_seq).collect();
                if !seqs.is_empty() || ctx.journal.unresolved_count() > 0 {
                    reconcile_maker_seqs(ctx, seqs, clock.now_unix_ms(), max_skew_us, *clock)
                        .await?;
                }
                Ok::<bool, anyhow::Error>(
                    ctx.oms.is_empty()
                        && ctx.oms.total_reserved_qty().is_zero()
                        && ctx.journal.unresolved_count() == 0,
                )
            })
        },
        |_state, settled| *settled,
    )
    .await?;
    let ctx = state.0;
    ensure!(
        ctx.oms.is_empty()
            && ctx.oms.total_reserved_qty().is_zero()
            && ctx.journal.unresolved_count() == 0,
        "cancel-all left maker reservations or unresolved order intents without terminal evidence"
    );
    Ok(())
}

async fn reconcile_maker_seqs<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    due_seqs: Vec<u64>,
    now_ms: u64,
    max_skew_us: u64,
    clock: &C,
) -> Result<()> {
    if due_seqs.is_empty() {
        return Ok(());
    }
    if ctx.ip_bucket.is_halted() {
        ctx.engine.latch_external_halt();
        bail!("Arcus IP read bucket halted");
    }
    let round_weight = reconcile_round_weight(due_seqs.len());
    match ctx.ip_bucket.ms_until_acquirable(now_ms, round_weight) {
        Some(0) => {}
        Some(_) => {
            for seq in due_seqs {
                let waited_ms = ctx.oms.defer_for_budget(seq, now_ms);
                if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
                    ctx.engine.latch_external_halt();
                    bail!(
                        "Arcus order reconciliation deferred for {waited_ms} ms without IP budget"
                    );
                }
            }
            return Ok(());
        }
        None => {
            ctx.engine.latch_external_halt();
            bail!(
                "Arcus IP read bucket capacity {} cannot fund a {round_weight}-weight reconcile round",
                ctx.ip_bucket.capacity()
            );
        }
    }
    ensure!(
        ctx.ip_bucket
            .try_acquire(now_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE)
            .is_allowed(),
        "Arcus IP read bucket refused openOrders inside a funded reconcile round"
    );
    let open_orders = match ctx.api.arcus_open_orders().await {
        Ok(v) => {
            ctx.ip_bucket.record_success();
            ctx.ip_bucket
                .consume_post_flight(now_ms, arcus_open_orders_post_flight_weight(v.len()));
            v
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ctx.ip_bucket),
                None,
                ctx.engine,
                clock.now_unix_ms(),
                "Arcus /v1/openOrders",
            )?;
            return Err(err);
        }
    };

    let mut terminal: Vec<(u64, String, Option<f64>)> = Vec::new();
    let mut needs_history: Vec<u64> = Vec::new();
    for &seq in &due_seqs {
        let Some(client_id) = ctx.oms.get(seq).map(|o| o.client_id.clone()) else {
            continue;
        };
        let order_id = ctx.oms.get(seq).and_then(|o| o.order_id.clone());
        let open_match = open_orders.iter().find(|o| {
            o.client_id.as_deref() == Some(client_id.as_str())
                || (order_id.as_deref() == Some(o.order_id.as_str())
                    && o.client_id
                        .as_deref()
                        .is_none_or(|cid| cid == client_id.as_str()))
        });
        if let Some(m) = open_match {
            ctx.oms.set_order_id(seq, &m.order_id);
        }
        let order_id = ctx.oms.get(seq).and_then(|o| o.order_id.clone());
        let direct_snap = match order_id.as_deref() {
            Some(oid)
                if ctx
                    .ip_bucket
                    .try_acquire(now_ms, ARCUS_IP_WEIGHT_ORDER)
                    .is_allowed() =>
            {
                match ctx.api.arcus_order(oid).await {
                    Ok(v) => {
                        ctx.ip_bucket.record_success();
                        Some(v.map(|s| s.to_venue_snapshot()))
                    }
                    Err(err) => {
                        bail_if_rate_limited(
                            &err,
                            Some(ctx.ip_bucket),
                            None,
                            ctx.engine,
                            clock.now_unix_ms(),
                            "Arcus /v1/order",
                        )?;
                        return Err(err);
                    }
                }
            }
            _ => None,
        };
        let direct = match &direct_snap {
            None => DirectLookup::Skipped,
            Some(None) => DirectLookup::NotFound,
            Some(Some(snap)) => DirectLookup::Found(snap),
        };
        let action = ctx
            .oms
            .evaluate_reconciliation(seq, direct, open_match.is_some());
        apply_reconcile_action(
            ctx,
            ReconcileOrderRef {
                seq,
                client_id: &client_id,
                order_id: order_id.as_deref(),
                now_ms,
            },
            action,
            &mut terminal,
            &mut needs_history,
            clock,
        )
        .await?;
    }

    if !needs_history.is_empty() {
        let from_us = needs_history
            .iter()
            .filter_map(|seq| ctx.oms.get(*seq))
            .map(|o| {
                o.created_at_ms
                    .saturating_mul(1_000)
                    .saturating_sub(max_skew_us)
            })
            .min()
            .unwrap_or(0);
        ensure!(
            ctx.ip_bucket
                .try_acquire(now_ms, ARCUS_IP_WEIGHT_ORDERS_BASE)
                .is_allowed(),
            "Arcus IP read bucket refused /v1/orders inside a funded reconcile round"
        );
        let history = match ctx.api.arcus_order_history(from_us).await {
            Ok(v) => {
                ctx.ip_bucket.record_success();
                ctx.ip_bucket
                    .consume_post_flight(now_ms, arcus_orders_post_flight_weight(v.len()));
                v
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ctx.ip_bucket),
                    None,
                    ctx.engine,
                    clock.now_unix_ms(),
                    "Arcus /v1/orders",
                )?;
                return Err(err);
            }
        };
        for seq in std::mem::take(&mut needs_history) {
            let Some((client_id, order_id)) = ctx
                .oms
                .get(seq)
                .map(|o| (o.client_id.clone(), o.order_id.clone()))
            else {
                continue;
            };
            let row = history.iter().find(|h| {
                h.client_id.as_deref() == Some(client_id.as_str())
                    || (order_id.as_deref() == Some(h.order_id.as_str())
                        && h.client_id
                            .as_deref()
                            .is_none_or(|cid| cid == client_id.as_str()))
            });
            if let Some(r) = row {
                ctx.oms.set_order_id(seq, &r.order_id);
            }
            let snap = row.map(ArcusOrderSnap::to_venue_snapshot);
            let lookup = match &snap {
                Some(v) => HistoryLookup::Found(v),
                None => HistoryLookup::NotFound,
            };
            let action = ctx.oms.evaluate_history(seq, lookup);
            let order_id = ctx.oms.get(seq).and_then(|o| o.order_id.clone());
            let mut unused = Vec::new();
            apply_reconcile_action(
                ctx,
                ReconcileOrderRef {
                    seq,
                    client_id: &client_id,
                    order_id: order_id.as_deref(),
                    now_ms,
                },
                action,
                &mut terminal,
                &mut unused,
                clock,
            )
            .await?;
            ensure!(
                unused.is_empty(),
                "history lookup for order {client_id} asked for another history lookup"
            );
        }
    }

    for &seq in &due_seqs {
        if !terminal.iter().any(|(t, ..)| *t == seq) {
            ctx.oms.clear_budget_deferral(seq);
        }
    }
    if terminal.is_empty() {
        return Ok(());
    }

    for (seq, status, venue_filled_qty) in &terminal {
        ctx.oms
            .record_terminal_evidence(*seq, status, *venue_filled_qty, now_ms);
    }
    let from_override = terminal
        .iter()
        .filter_map(|(seq, ..)| ctx.oms.get(*seq))
        .filter(|o| o.has_unapplied_venue_fill())
        .map(|o| {
            o.created_at_ms
                .saturating_mul(1_000)
                .saturating_sub(max_skew_us)
        })
        .min()
        .map(|floor| floor.min(ctx.cursor.last_fill_ts_us));
    let fills_outcome = poll_arcus_fills_paginated(
        ctx,
        now_ms,
        PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: from_override,
        },
        clock,
    )
    .await?;
    for (seq, status, venue_filled_qty) in terminal {
        if ctx.oms.get(seq).is_none() {
            continue;
        }
        if !fills_outcome.is_complete() {
            let waited_ms = ctx.oms.defer_for_budget(seq, now_ms);
            if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
                ctx.engine.latch_external_halt();
                bail!("Arcus reconcile backfill deferred for {waited_ms} ms without IP budget");
            }
            continue;
        }
        ctx.oms.clear_budget_deferral(seq);
        if let Some(released) = ctx
            .oms
            .on_venue_terminal(seq, &status, venue_filled_qty, now_ms)
        {
            release_order(
                &released,
                &status,
                released.price,
                ctx.engine,
                ctx.journal,
                clock,
            )?;
            continue;
        }
        let attempts = ctx.oms.record_unapplied_terminal_fill(seq, now_ms);
        if attempts >= MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS {
            let (client_id, applied, reported) = ctx.oms.get(seq).map_or_else(
                || (String::new(), 0.0, 0.0),
                |o| {
                    (
                        o.client_id.clone(),
                        o.applied_fill_qty(),
                        o.venue_filled_qty,
                    )
                },
            );
            ctx.engine.latch_external_halt();
            bail!(
                "Arcus order {client_id} is {status} with {reported} filled, but /v1/fills has applied only {applied} after {attempts} complete backfills"
            );
        }
    }
    Ok(())
}

struct ReconcileOrderRef<'a> {
    seq: u64,
    client_id: &'a str,
    order_id: Option<&'a str>,
    now_ms: u64,
}

async fn apply_reconcile_action<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    ord_ref: ReconcileOrderRef<'_>,
    action: ReconcileOrderAction,
    terminal: &mut Vec<(u64, String, Option<f64>)>,
    needs_history: &mut Vec<u64>,
    clock: &C,
) -> Result<()> {
    match action {
        ReconcileOrderAction::NoChange => ctx
            .oms
            .record_reconcile_no_change(ord_ref.seq, ord_ref.now_ms),
        ReconcileOrderAction::NeedsCancelRetry => {
            let outcome = match ord_ref.order_id {
                Some(oid) => ctx.api.arcus_cancel_by_order_id(oid).await,
                None => ctx.api.arcus_cancel_by_client_id(ord_ref.client_id).await,
            };
            handle_cancel_rpc_outcome(
                ord_ref.seq,
                outcome,
                CancelBudgetRef::IpRead(ctx.ip_bucket),
                ctx.engine,
                ctx.oms,
                clock.now_unix_ms(),
                "Arcus cancel retry",
            )?;
        }
        ReconcileOrderAction::Terminal {
            status,
            venue_filled_qty,
        } => terminal.push((ord_ref.seq, status, venue_filled_qty)),
        ReconcileOrderAction::NeedsHistoryLookup => needs_history.push(ord_ref.seq),
        ReconcileOrderAction::Unresolved { reason } => {
            record_unresolved_or_halt(ctx.oms, ctx.engine, ord_ref.seq, &reason, ord_ref.now_ms)?;
        }
    }
    Ok(())
}
