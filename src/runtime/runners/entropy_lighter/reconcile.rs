use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::passive_entry::{PassiveEntryMonitor, wait_for_resting_leg};
use super::reconcile_watermark::{
    lighter_order_avg_fill_price, verify_lighter_order_terminal_detail,
};
use super::venues::{LiveHandles, parse_hl_market_position};
use crate::exchanges::hyperliquid::{
    self, CancelByCloidAction, CancelByCloidWire, ExecutionStatus as HlExecutionStatus, PerpOrder,
};
#[cfg(test)]
use crate::exchanges::lighter::trading::LighterTrading;
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{OrderDetail, PositionEvidence};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::looks_like_rate_limit_error;
use crate::strategy::sequential_basis::SequentialLeg;
use aleph_domain::Clock;
use aleph_exec::ExecutionIntentKind;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::collections::HashMap;

const RECONCILE_MAX_ATTEMPTS: usize = 12;
const RECONCILE_BASE_MS: u64 = 100;
const RECONCILE_MAX_BACKOFF_MS: u64 = 1_000;
/// Safety margin past a signed Hyperliquid action's `expiresAfter` before
/// proving non-execution from `OrderLookup::Unknown` + unchanged position.
pub(crate) const HL_EXPIRY_PROOF_SAFETY_MARGIN_MS: u64 = 1_500;

#[derive(Debug, Clone)]
pub(crate) struct TrackedOrderMeta {
    pub(crate) leg: SequentialLeg,
    pub(crate) client_id: String,
    pub(crate) is_buy: bool,
    pub(crate) qty: Decimal,
    pub(crate) limit_price: Decimal,
    pub(crate) sent_at_ms: u64,
    pub(crate) before_pos: Decimal,
    pub(crate) hl_oid: Option<u64>,
    pub(crate) lighter_coi: Option<i64>,
    pub(crate) expires_after_ms: Option<u64>,
}

impl TrackedOrderMeta {
    pub(crate) fn with_expires_after(mut self, expires_after_ms: Option<u64>) -> Self {
        self.expires_after_ms = expires_after_ms;
        self
    }
}

pub(crate) struct TrackedReservation {
    pub(crate) dispatched: aleph_exec::DispatchedOrder,
    pub(crate) meta: TrackedOrderMeta,
}

#[derive(Debug)]
pub(crate) enum LegDispatchError {
    PreSubmit(anyhow::Error),
    Uncertain {
        err: anyhow::Error,
        meta: Box<TrackedOrderMeta>,
    },
}

pub(crate) fn settle_dispatched_leg_outcome<T>(
    dispatched: aleph_exec::DispatchedOrder,
    outcome: std::result::Result<T, LegDispatchError>,
    active_reservations: &mut HashMap<String, TrackedReservation>,
) -> Result<T> {
    match outcome {
        Ok(val) => {
            let _ = dispatched.release_terminal("live_leg_terminal");
            Ok(val)
        }
        Err(LegDispatchError::PreSubmit(err)) => {
            let _ = dispatched.release_terminal("pre_submit_not_sent");
            Err(err)
        }
        Err(LegDispatchError::Uncertain { err, meta }) => {
            let cid = dispatched.client_id.clone();
            let tracked = TrackedReservation {
                dispatched,
                meta: *meta,
            };
            if let Some(mut prior) = active_reservations.insert(cid.clone(), tracked) {
                tracing::error!(
                    client_id = cid,
                    "duplicate uncertain DispatchedOrder replaced prior reservation handle"
                );
                let _ = prior.dispatched.disarm_guard();
            }
            Err(err)
        }
    }
}

pub(crate) fn verify_hl_resting_cancel_terminal_with_watermark(
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: Option<u64>,
    before_pos: Decimal,
    lookup: &hyperliquid::OrderLookup,
    open_orders: &[hyperliquid::OpenOrder],
    dex_state: &hyperliquid::AccountState,
    coin: &str,
) -> Result<Option<Decimal>> {
    if open_orders.iter().any(|o| {
        o.cloid.as_deref() == Some(identity.cloid) || resting_oid.is_some_and(|oid| o.oid == oid)
    }) {
        return Ok(None);
    }
    let located = match lookup {
        hyperliquid::OrderLookup::Found(loc) => loc,
        hyperliquid::OrderLookup::Unknown => return Ok(None),
    };
    ensure!(
        resting_oid.is_none_or(|oid| located.order.oid == oid),
        "Hyperliquid terminal lookup disagrees with the acknowledged order ID"
    );
    let (at_ms, filled) = match crate::live_hedge::classify_lookup(identity, located)? {
        crate::live_hedge::LookupOutcome::Terminal { at_ms, filled } => (at_ms, filled),
        crate::live_hedge::LookupOutcome::Open { .. } => return Ok(None),
    };
    let after_pos = parse_hl_market_position(dex_state, coin)?;
    crate::live_hedge::account_confirmed_fill(
        identity.is_buy,
        before_pos,
        identity.size,
        at_ms,
        filled,
        after_pos,
        dex_state.time,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_hl_expired_unadmitted_zero_fill(
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: Option<u64>,
    before_pos: Decimal,
    expires_after_ms: Option<u64>,
    lookup: &hyperliquid::OrderLookup,
    open_orders: &[hyperliquid::OpenOrder],
    dex_state: &hyperliquid::AccountState,
    coin: &str,
) -> Result<bool> {
    if resting_oid.is_some() {
        return Ok(false);
    }
    let Some(exp_ms) = expires_after_ms else {
        return Ok(false);
    };
    if !matches!(lookup, hyperliquid::OrderLookup::Unknown) {
        return Ok(false);
    }
    if open_orders
        .iter()
        .any(|o| o.cloid.as_deref() == Some(identity.cloid))
    {
        return Ok(false);
    }
    if dex_state.time <= exp_ms.saturating_add(HL_EXPIRY_PROOF_SAFETY_MARGIN_MS) {
        return Ok(false);
    }
    let after_pos = parse_hl_market_position(dex_state, coin)?;
    Ok(after_pos == before_pos)
}

fn hl_reconcile_pending_reason(
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: Option<u64>,
    lookup: &hyperliquid::OrderLookup,
    open_orders: &[hyperliquid::OpenOrder],
    dex_state: &hyperliquid::AccountState,
) -> (&'static str, Option<u64>) {
    if open_orders.iter().any(|o| {
        o.cloid.as_deref() == Some(identity.cloid) || resting_oid.is_some_and(|oid| o.oid == oid)
    }) {
        return ("still_in_open_orders", None);
    }
    let located = match lookup {
        hyperliquid::OrderLookup::Found(loc) => loc,
        hyperliquid::OrderLookup::Unknown => return ("lookup_unknown", None),
    };
    if located.status == "open" {
        return ("lookup_open", Some(located.status_timestamp));
    }
    if dex_state.time < located.status_timestamp {
        return ("account_time_behind", Some(located.status_timestamp));
    }
    ("fill_delta_mismatch", Some(located.status_timestamp))
}

pub(crate) async fn reconcile_hl_resting_cancel_with_watermark(
    handles: &LiveHandles,
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
    cancel_res: Result<Vec<hyperliquid::ExecutionStatus>>,
) -> Result<(Decimal, u64)> {
    let cancel_err = cancel_res.err().map(|e| format!("{e:#}"));
    let client_id = identity.cloid;
    let mut last_pending: Option<(&'static str, u64, Option<u64>)> = None;
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let round = tokio::try_join!(
            handles
                .hl_info
                .order_by_client_id(&handles.hl_account, client_id),
            handles
                .hl_info
                .open_orders_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
            handles
                .hl_info
                .account_state_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
        );
        match round {
            Ok((lookup, open_orders, dex_state)) => {
                let lookup = super::ws_state::resolve_hl_cancel_lookup(
                    &handles.hl_info,
                    &handles.hl_account,
                    handles.ws.hl_ws.as_ref(),
                    client_id,
                    resting_oid,
                    lookup,
                )
                .await;
                if let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                    identity,
                    Some(resting_oid),
                    before_pos,
                    &lookup,
                    &open_orders,
                    &dex_state,
                    &handles.hl_market.asset.name,
                )? {
                    return Ok((confirmed, dex_state.time));
                }
                let (pending_reason, status_ts) = hl_reconcile_pending_reason(
                    identity,
                    Some(resting_oid),
                    &lookup,
                    &open_orders,
                    &dex_state,
                );
                last_pending = Some((pending_reason, dex_state.time, status_ts));
                if attempt >= 2 {
                    tracing::warn!(
                        client_id,
                        resting_oid,
                        attempt = attempt + 1,
                        max_attempts = RECONCILE_MAX_ATTEMPTS,
                        pending_reason,
                        dex_time = dex_state.time,
                        status_timestamp = ?status_ts,
                        open_orders_len = open_orders.len(),
                        "HL resting cancel reconciliation still pending"
                    );
                }
            }
            Err(err) if attempt + 1 >= RECONCILE_MAX_ATTEMPTS => {
                return match cancel_err {
                    Some(ce) => Err(err).context(format!(
                        "HL resting cancel ({ce}) + watermark reconcile failed for {client_id} (oid={resting_oid})"
                    )),
                    None => Err(err).context(format!(
                        "HL resting watermark reconcile failed for {client_id} (oid={resting_oid})"
                    )),
                };
            }
            Err(err) => {
                if attempt >= 2 {
                    tracing::warn!(
                        error = %err,
                        client_id,
                        resting_oid,
                        attempt = attempt + 1,
                        max_attempts = RECONCILE_MAX_ATTEMPTS,
                        "HL resting cancel reconciliation round errored"
                    );
                }
            }
        }
        if attempt + 1 < RECONCILE_MAX_ATTEMPTS {
            let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
            let delay_ms = RECONCILE_BASE_MS
                .saturating_mul(1_u64 << shift)
                .min(RECONCILE_MAX_BACKOFF_MS);
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
    }
    tracing::error!(
        client_id,
        resting_oid,
        ?last_pending,
        cancel_err = ?cancel_err,
        "HL resting cancel reconciliation exhausted"
    );
    match cancel_err {
        Some(err) => bail!(
            "HL resting cancel failed ({err}) and watermark reconciliation did not confirm terminal fill for {client_id} (oid={resting_oid})"
        ),
        None => bail!(
            "HL resting order {client_id} (oid={resting_oid}) remained open or lacked clearinghouse fill watermark confirmation"
        ),
    }
}

#[cfg(test)]
pub(crate) fn verify_lighter_order_terminal_with_watermark(
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
    active_orders: &[OrderDetail],
    history: &[HistoricalOrder],
    after_ev: &PositionEvidence,
) -> Result<Option<(Decimal, String)>> {
    Ok(verify_lighter_order_terminal_detail(
        client_order_index,
        is_buy,
        before_pos,
        order_qty,
        active_orders,
        history,
        after_ev,
    )?
    .map(|c| (c.filled_qty, c.status)))
}

#[cfg(test)]
pub(crate) async fn reconcile_lighter_order_with_watermark(
    lighter_trading: &LighterTrading,
    client_id: &str,
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
) -> Result<(Decimal, String)> {
    let confirmed = super::reconcile_watermark::reconcile_lighter_order_detail(
        lighter_trading,
        client_id,
        client_order_index,
        is_buy,
        before_pos,
        order_qty,
    )
    .await?;
    Ok((confirmed.filled_qty, confirmed.status))
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_shutdown_reservations_from_evidence(
    active_reservations: &mut HashMap<String, TrackedReservation>,
    hl_coin: &str,
    hl_open: Option<&[hyperliquid::OpenOrder]>,
    hl_dex_state: Option<&hyperliquid::AccountState>,
    hl_lookups: &HashMap<String, hyperliquid::OrderLookup>,
    lt_open: Option<&[OrderDetail]>,
    lt_pos_ev: Option<&PositionEvidence>,
    lt_history: Option<&[HistoricalOrder]>,
    mut on_verified: impl FnMut(&TrackedOrderMeta, Decimal, &str) -> Result<()>,
) -> Vec<(String, Decimal, String)> {
    settle_shutdown_reservations_from_evidence_with_px(
        active_reservations,
        hl_coin,
        hl_open,
        hl_dex_state,
        hl_lookups,
        lt_open,
        lt_pos_ev,
        lt_history,
        |meta, filled, _avg_px, status| on_verified(meta, filled, status),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_shutdown_reservations_from_evidence_with_px(
    active_reservations: &mut HashMap<String, TrackedReservation>,
    hl_coin: &str,
    hl_open: Option<&[hyperliquid::OpenOrder]>,
    hl_dex_state: Option<&hyperliquid::AccountState>,
    hl_lookups: &HashMap<String, hyperliquid::OrderLookup>,
    lt_open: Option<&[OrderDetail]>,
    lt_pos_ev: Option<&PositionEvidence>,
    lt_history: Option<&[HistoricalOrder]>,
    mut on_verified: impl FnMut(&TrackedOrderMeta, Decimal, Option<Decimal>, &str) -> Result<()>,
) -> Vec<(String, Decimal, String)> {
    let hl_count = active_reservations
        .values()
        .filter(|r| r.meta.leg == SequentialLeg::Entropy)
        .count();
    let lt_count = active_reservations
        .values()
        .filter(|r| r.meta.leg == SequentialLeg::Lighter)
        .count();
    let candidate_ids: Vec<String> = active_reservations.keys().cloned().collect();
    let mut settled = Vec::new();
    for cid in candidate_ids {
        let Some(meta) = active_reservations.get(&cid).map(|r| r.meta.clone()) else {
            continue;
        };
        let verified: Option<(Decimal, Option<Decimal>, String)> = match meta.leg {
            SequentialLeg::Entropy => {
                if hl_count != 1 {
                    tracing::warn!(
                        client_id = cid,
                        hl_count,
                        "retaining uncertain HL reservation on shutdown: multiple uncertain HL orders prevent isolated fill delta proof"
                    );
                    None
                } else if let (Some(open), Some(dex_state), Some(lookup)) =
                    (hl_open, hl_dex_state, hl_lookups.get(&cid))
                {
                    let identity = crate::live_hedge::IocIdentity {
                        cloid: &meta.client_id,
                        coin: hl_coin,
                        is_buy: meta.is_buy,
                        size: meta.qty,
                        limit_price: meta.limit_price,
                        sent_at_ms: meta.sent_at_ms,
                    };
                    match verify_hl_resting_cancel_terminal_with_watermark(
                        &identity,
                        meta.hl_oid,
                        meta.before_pos,
                        lookup,
                        open,
                        dex_state,
                        hl_coin,
                    ) {
                        Ok(Some(filled)) => Some((filled, None, "terminal".to_owned())),
                        Ok(None) => match verify_hl_expired_unadmitted_zero_fill(
                            &identity,
                            meta.hl_oid,
                            meta.before_pos,
                            meta.expires_after_ms,
                            lookup,
                            open,
                            dex_state,
                            hl_coin,
                        ) {
                            Ok(true) => {
                                Some((Decimal::ZERO, None, "expired_unadmitted".to_owned()))
                            }
                            Ok(false) => None,
                            Err(err) => {
                                tracing::error!(error = %err, client_id = cid, "retaining HL shutdown reservation after expiry proof parse error");
                                None
                            }
                        },
                        Err(err) => {
                            tracing::error!(error = %err, client_id = cid, "retaining HL shutdown reservation after lookup contradiction");
                            None
                        }
                    }
                } else {
                    None
                }
            }
            SequentialLeg::Lighter => {
                let Some(coi) = meta.lighter_coi.filter(|&id| id > 0) else {
                    tracing::warn!(
                        client_id = cid,
                        "retaining Lighter reservation on shutdown: missing client_order_index"
                    );
                    continue;
                };
                if let (Some(open), Some(pos_ev), Some(history)) = (lt_open, lt_pos_ev, lt_history)
                {
                    let check = if lt_count == 1 {
                        verify_lighter_order_terminal_detail(
                            coi,
                            meta.is_buy,
                            meta.before_pos,
                            meta.qty,
                            open,
                            history,
                            pos_ev,
                        )
                        .map(|opt| opt.map(|c| (c.filled_qty, c.avg_fill_px, c.status)))
                    } else if open.iter().any(|o| o.client_order_index == coi) {
                        Ok(None)
                    } else {
                        match order_state(history, coi, pos_ev.account_index, pos_ev.market_id) {
                            Ok(OrderState::Terminal {
                                order,
                                fill_watermark,
                            }) => {
                                if order.filled_base_amount > meta.qty {
                                    Err(anyhow::anyhow!(
                                        "Lighter filled quantity {} exceeds submitted size {}",
                                        order.filled_base_amount,
                                        meta.qty
                                    ))
                                } else if pos_ev.covers(fill_watermark) {
                                    lighter_order_avg_fill_price(order).map(|avg_px| {
                                        Some((
                                            order.filled_base_amount,
                                            avg_px,
                                            order.status.clone(),
                                        ))
                                    })
                                } else {
                                    Ok(None)
                                }
                            }
                            Ok(OrderState::Missing | OrderState::Live(_)) => Ok(None),
                            Err(err) => Err(err.into()),
                        }
                    };
                    match check {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::error!(error = %err, client_id = cid, coi, "retaining Lighter shutdown reservation after verification error");
                            None
                        }
                    }
                } else {
                    None
                }
            }
        };
        if let Some((filled, avg_px, status)) = verified {
            if let Err(err) = on_verified(&meta, filled, avg_px, &status) {
                tracing::error!(
                    error = %err,
                    client_id = cid,
                    "failed to record shutdown terminal settlement; retaining reservation"
                );
                continue;
            }
            if let Some(entry) = active_reservations.remove(&cid) {
                let _ = entry
                    .dispatched
                    .release_terminal("shutdown_order_terminal_verified");
                settled.push((cid, filled, status));
            }
        }
    }
    settled
}

pub(crate) fn tracked_meta(
    order_req: &LiveLegOrder<'_>,
    qty: Decimal,
    limit_price: Decimal,
    before_pos: Decimal,
    hl_oid: Option<u64>,
    lighter_coi: Option<i64>,
) -> TrackedOrderMeta {
    TrackedOrderMeta {
        leg: order_req.leg,
        client_id: order_req.client_id.to_owned(),
        is_buy: order_req.is_buy,
        qty,
        limit_price,
        sent_at_ms: order_req.now_ms,
        before_pos,
        hl_oid,
        lighter_coi,
        expires_after_ms: None,
    }
}

pub(crate) fn append_entropy_terminal(
    ctx: &mut LiveExecCtx<'_>,
    client_id: &str,
    oid: Option<String>,
    status: String,
    filled: Decimal,
    avg: Option<Decimal>,
) -> Result<()> {
    ctx.journal.append(&ExecutionJournalRecord::IntentTerminal {
        client_id: client_id.to_owned(),
        order_id: oid,
        status,
        filled_qty: filled.to_string(),
        avg_price: avg.map(|p| p.to_string()),
        journal_ns: JournalNs(ctx.clock.now_unix_ns()),
        positions: Some(ctx.engine.position_audit()),
    })
}

pub(crate) async fn handle_entropy_statuses(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    order: &PerpOrder,
    before_pos: Decimal,
    statuses: Vec<HlExecutionStatus>,
    monitor: Option<PassiveEntryMonitor<'_>>,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let hl_err = |err: anyhow::Error, hl_oid: Option<u64>| LegDispatchError::Uncertain {
        err,
        meta: Box::new(tracked_meta(
            order_req,
            order.size,
            order.limit_price,
            before_pos,
            hl_oid,
            None,
        )),
    };
    let [st]: [HlExecutionStatus; 1] = statuses.try_into().map_err(|_| {
        hl_err(
            anyhow::anyhow!("expected exactly one HL status for a single order"),
            None,
        )
    })?;
    match st {
        HlExecutionStatus::Filled {
            order_id,
            total_size,
            average_price,
        } => {
            if total_size <= Decimal::ZERO
                || total_size > order.size
                || average_price <= Decimal::ZERO
            {
                return Err(hl_err(
                    anyhow::anyhow!("HL fill conflicts with the signed quantity or price evidence"),
                    Some(order_id),
                ));
            }
            let oid_str = order_id.to_string();
            append_entropy_terminal(
                ctx,
                order_req.client_id,
                Some(oid_str.clone()),
                "filled".to_owned(),
                total_size,
                Some(average_price),
            )
            .map_err(|e| hl_err(e, Some(order_id)))?;
            let expected_after_pos = if order_req.is_buy {
                before_pos + total_size
            } else {
                before_pos - total_size
            };
            ctx.watermark_guard
                .record_unverified_entropy_fill_at_venue_clock(expected_after_pos);
            Ok((
                total_size,
                average_price,
                Some(oid_str),
                "filled".to_owned(),
            ))
        }
        HlExecutionStatus::Canceled => {
            append_entropy_terminal(
                ctx,
                order_req.client_id,
                None,
                "canceled".to_owned(),
                Decimal::ZERO,
                None,
            )
            .map_err(|e| hl_err(e, None))?;
            Ok((Decimal::ZERO, Decimal::ZERO, None, "canceled".to_owned()))
        }
        HlExecutionStatus::Rejected { reason } => {
            if looks_like_rate_limit_error(&reason) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Entropy,
                    order_req.now_ms,
                    None,
                );
            }
            append_entropy_terminal(
                ctx,
                order_req.client_id,
                None,
                format!("rejected:{reason}"),
                Decimal::ZERO,
                None,
            )
            .map_err(|e| hl_err(e, None))?;
            Ok((Decimal::ZERO, Decimal::ZERO, None, "rejected".to_owned()))
        }
        HlExecutionStatus::Resting { order_id } => {
            // The signed ALO limit is the resting price. Use it for the confirmed
            // quantity in attribution and keep the journal's reported VWAP unset.
            let resting_px = |filled: Decimal| {
                if order.time_in_force == hyperliquid::TimeInForce::Alo && filled > Decimal::ZERO {
                    order.limit_price
                } else {
                    Decimal::ZERO
                }
            };
            let identity = crate::live_hedge::IocIdentity {
                cloid: order_req.client_id,
                coin: &ctx.handles.hl_market.asset.name,
                is_buy: order_req.is_buy,
                size: order.size,
                limit_price: order.limit_price,
                sent_at_ms: order_req.now_ms,
            };
            let oid_str = order_id.to_string();
            if let Some(budget) = ctx.handles.cfg.passive_order_wait(
                order_req.leg,
                order_req.intent_kind,
                order_req.time_in_force,
            ) && let Some((filled, verified_hl_ms)) = wait_for_resting_leg(
                ctx,
                &identity,
                order_req.intent_kind == ExecutionIntentKind::RiskIncreasingEntry,
                order_id,
                before_pos,
                budget,
                monitor,
            )
            .await
            .map_err(|e| hl_err(e, Some(order_id)))?
            {
                append_entropy_terminal(
                    ctx,
                    order_req.client_id,
                    Some(oid_str.clone()),
                    "resting_filled".to_owned(),
                    filled,
                    None,
                )
                .map_err(|e| hl_err(e, Some(order_id)))?;
                if verified_hl_ms > 0 {
                    ctx.watermark_guard.advance_entropy_verified(verified_hl_ms);
                } else {
                    let expected_after_pos = if order_req.is_buy {
                        before_pos + filled
                    } else {
                        before_pos - filled
                    };
                    ctx.watermark_guard
                        .record_unverified_entropy_fill_at_venue_clock(expected_after_pos);
                }
                return Ok((
                    filled,
                    resting_px(filled),
                    Some(oid_str),
                    "resting_filled".to_owned(),
                ));
            }
            let cancel = CancelByCloidAction::new(vec![
                CancelByCloidWire::new(ctx.handles.hl_market.asset_id, order_req.client_id)
                    .map_err(|e| hl_err(e, Some(order_id)))?,
            ])
            .map_err(|e| hl_err(e, Some(order_id)))?
            .with_fast(true);
            let cancel_res = crate::exchanges::hyperliquid::cancel_hl_by_cloid_ws_or_rest(
                ctx.handles.ws.hl_exec_ws.as_ref(),
                &ctx.handles.hl_trading,
                &cancel,
            )
            .await;
            let (filled, verified_hl_ms) = reconcile_hl_resting_cancel_with_watermark(
                ctx.handles,
                &identity,
                order_id,
                before_pos,
                cancel_res,
            )
            .await
            .map_err(|e| hl_err(e, Some(order_id)))?;
            append_entropy_terminal(
                ctx,
                order_req.client_id,
                Some(oid_str.clone()),
                "resting_canceled".to_owned(),
                filled,
                None,
            )
            .map_err(|e| hl_err(e, Some(order_id)))?;
            if verified_hl_ms > 0 {
                ctx.watermark_guard.advance_entropy_verified(verified_hl_ms);
            } else if filled > Decimal::ZERO {
                let expected_after_pos = if order_req.is_buy {
                    before_pos + filled
                } else {
                    before_pos - filled
                };
                ctx.watermark_guard
                    .record_unverified_entropy_fill_at_venue_clock(expected_after_pos);
            }
            Ok((
                filled,
                resting_px(filled),
                Some(oid_str),
                "resting_canceled".to_owned(),
            ))
        }
    }
}

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "reconcile_temporal_tests.rs"]
mod temporal_tests;
