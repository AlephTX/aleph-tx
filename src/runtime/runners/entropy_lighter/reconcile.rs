use super::FlattenOutcome;
use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::venues::{LiveHandles, parse_hl_market_position};
use crate::exchanges::hyperliquid::{
    self, CancelByCloidAction, CancelByCloidWire, ExecutionStatus as HlExecutionStatus, PerpOrder,
};
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{LighterTrading, OrderDetail, PositionEvidence};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::looks_like_rate_limit_error;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::collections::{BTreeSet, HashMap};

const RECONCILE_MAX_ATTEMPTS: usize = 6;
const RECONCILE_BASE_MS: u64 = 100;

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

pub(crate) async fn disarm_and_cancel_venues(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
) -> usize {
    let mut cancel_errors = 0usize;
    if let Err(err) = handles.hl_trading.schedule_cancel(None).await {
        tracing::error!(error = %err, "failed to disarm Hyperliquid dead-man switch");
        cancel_errors += 1;
    }
    if let Err(err) = lighter_trading.cancel_all().await {
        tracing::error!(error = %err, "failed to cancel all Lighter orders");
        cancel_errors += 1;
    }
    cancel_errors
}

pub(crate) fn verify_shutdown_venue_state(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
    let flat_tol = Decimal::new(1, 4);
    match hl_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Hyperliquid open orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match lt_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Lighter active orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match (hl_pos_res, lt_pos_res) {
        (Ok(inv_e), Ok(inv_l)) => {
            if inv_e.abs() > flat_tol
                || inv_l.abs() > flat_tol
                || outcome.unresolved_venue_open_orders > 0
            {
                outcome.residual_non_flat = true;
            }
            Some((inv_e, inv_l))
        }
        (hl_err, lt_err) => {
            if let Err(err) = hl_err {
                tracing::error!(error = %err, "failed to verify Hyperliquid position on shutdown");
            }
            if let Err(err) = lt_err {
                tracing::error!(error = %err, "failed to verify Lighter position on shutdown");
            }
            outcome.venue_verify_errors += 1;
            outcome.residual_non_flat = true;
            None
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

pub(crate) async fn reconcile_hl_resting_cancel_with_watermark(
    handles: &LiveHandles,
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
    cancel_res: Result<Vec<hyperliquid::ExecutionStatus>>,
) -> Result<Decimal> {
    let cancel_err = cancel_res.err().map(|e| format!("{e:#}"));
    let client_id = identity.cloid;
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
                if let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                    identity,
                    Some(resting_oid),
                    before_pos,
                    &lookup,
                    &open_orders,
                    &dex_state,
                    &handles.hl_market.asset.name,
                )? {
                    return Ok(confirmed);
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
            Err(_) => {}
        }
        if attempt + 1 < RECONCILE_MAX_ATTEMPTS {
            let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
            let delay_ms = RECONCILE_BASE_MS.saturating_mul(1_u64 << shift);
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
    }
    match cancel_err {
        Some(err) => bail!(
            "HL resting cancel failed ({err}) and watermark reconciliation did not confirm terminal fill for {client_id} (oid={resting_oid})"
        ),
        None => bail!(
            "HL resting order {client_id} (oid={resting_oid}) remained open or lacked clearinghouse fill watermark confirmation"
        ),
    }
}

pub(crate) fn verify_lighter_order_terminal_with_watermark(
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
    active_orders: &[OrderDetail],
    history: &[HistoricalOrder],
    after_ev: &PositionEvidence,
) -> Result<Option<(Decimal, String)>> {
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
    Ok(Some((order.filled_base_amount, order.status.clone())))
}

pub(crate) async fn reconcile_lighter_order_with_watermark(
    lighter_trading: &LighterTrading,
    client_id: &str,
    client_order_index: i64,
    is_buy: bool,
    before_pos: Decimal,
    order_qty: Decimal,
) -> Result<(Decimal, String)> {
    ensure!(
        client_order_index > 0,
        "Lighter order {client_id} has invalid client_order_index {client_order_index}"
    );
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let round: Result<Option<(Decimal, String)>> = async {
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
            verify_lighter_order_terminal_with_watermark(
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
        let verified: Option<(Decimal, String)> = match meta.leg {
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
                        Ok(Some(filled)) => Some((filled, "terminal".to_owned())),
                        Ok(None) => None,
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
                        verify_lighter_order_terminal_with_watermark(
                            coi,
                            meta.is_buy,
                            meta.before_pos,
                            meta.qty,
                            open,
                            history,
                            pos_ev,
                        )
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
                                    Ok(Some((order.filled_base_amount, order.status.clone())))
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
        if let Some((filled, status)) = verified {
            if let Err(err) = on_verified(&meta, filled, &status) {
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

pub(crate) async fn verify_and_settle_shutdown_venues(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    outcome: &mut FlattenOutcome,
    now_ms: u64,
) -> u64 {
    let (hl_open_res, lt_open_res) = tokio::join!(
        ctx.handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.get_active_orders(),
    );

    let mut hl_lookups = HashMap::new();
    let mut lt_cois = BTreeSet::new();
    for (cid, res) in ctx.active_reservations.iter() {
        match res.meta.leg {
            SequentialLeg::Entropy => {
                match ctx
                    .handles
                    .hl_info
                    .order_by_client_id(&ctx.handles.hl_account, cid)
                    .await
                {
                    Ok(lookup) => {
                        hl_lookups.insert(cid.clone(), lookup);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, client_id = cid, "shutdown HL order_by_client_id failed; retaining reservation");
                    }
                }
            }
            SequentialLeg::Lighter => {
                if let Some(coi) = res.meta.lighter_coi.filter(|&id| id > 0) {
                    lt_cois.insert(coi);
                }
            }
        }
    }
    let lt_history = if lt_cois.is_empty() {
        Some(Vec::new())
    } else {
        let cois: Vec<i64> = lt_cois.into_iter().collect();
        match ctx
            .lighter_trading
            .account_orders_by_client_ids(&cois)
            .await
        {
            Ok(records) => Some(records),
            Err(err) => {
                tracing::error!(error = %err, "shutdown Lighter accountOrders lookup failed; retaining Lighter reservations");
                None
            }
        }
    };

    let (dex_state_res, lt_pos_ev_res) = tokio::join!(
        ctx.handles
            .hl_info
            .account_state_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.position_evidence(),
    );
    let hl_pos_res = dex_state_res
        .as_ref()
        .map_err(|err| anyhow::anyhow!("{err:#}"))
        .and_then(|st| parse_hl_market_position(st, &cfg.hl_coin));
    let lt_pos_res = lt_pos_ev_res
        .as_ref()
        .map(|p| p.position)
        .map_err(|err| anyhow::anyhow!("{err:#}"));
    let verify_ms = ctx.clock.now_unix_ms().max(now_ms);
    if let Some((inv_e, inv_l)) = verify_shutdown_venue_state(
        hl_open_res
            .as_ref()
            .map(|v| v.len())
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        lt_open_res
            .as_ref()
            .map(|v| v.len())
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        hl_pos_res,
        lt_pos_res,
        outcome,
    ) {
        ctx.engine
            .reconcile_positions(inv_e, inv_l, verify_ms, verify_ms, verify_ms);
    }

    if !ctx.active_reservations.is_empty() {
        let pos_audit = ctx.engine.position_audit();
        let journal = &mut *ctx.journal;
        let clock = ctx.clock;
        let _ = settle_shutdown_reservations_from_evidence(
            ctx.active_reservations,
            &cfg.hl_coin,
            hl_open_res.as_deref().ok(),
            dex_state_res.as_ref().ok(),
            &hl_lookups,
            lt_open_res.as_deref().ok(),
            lt_pos_ev_res.as_ref().ok(),
            lt_history.as_deref(),
            |meta, filled, status| {
                let order_id = match meta.leg {
                    SequentialLeg::Entropy => meta.hl_oid.map(|id| id.to_string()),
                    SequentialLeg::Lighter => meta.lighter_coi.map(|id| id.to_string()),
                };
                journal.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: meta.client_id.clone(),
                    order_id,
                    status: format!("shutdown_reconciled:{status}"),
                    filled_qty: filled.to_string(),
                    avg_price: Some(meta.limit_price.to_string()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    positions: Some(pos_audit.clone()),
                })
            },
        );
    }
    verify_ms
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
    }
}

fn append_entropy_terminal(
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
    let st = statuses
        .into_iter()
        .next()
        .context("missing HL status")
        .map_err(|e| hl_err(e, None))?;
    match st {
        HlExecutionStatus::Filled {
            order_id,
            total_size,
            average_price,
        } => {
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
            let cancel = CancelByCloidAction::new(vec![
                CancelByCloidWire::new(ctx.handles.hl_market.asset_id, order_req.client_id)
                    .map_err(|e| hl_err(e, Some(order_id)))?,
            ])
            .map_err(|e| hl_err(e, Some(order_id)))?;
            let cancel_res = ctx.handles.hl_trading.cancel_by_cloid(&cancel).await;
            let identity = crate::live_hedge::IocIdentity {
                cloid: order_req.client_id,
                coin: &ctx.handles.hl_market.asset.name,
                is_buy: order_req.is_buy,
                size: order.size,
                limit_price: order.limit_price,
                sent_at_ms: order_req.now_ms,
            };
            let filled = reconcile_hl_resting_cancel_with_watermark(
                ctx.handles,
                &identity,
                order_id,
                before_pos,
                cancel_res,
            )
            .await
            .map_err(|e| hl_err(e, Some(order_id)))?;
            let oid_str = order_id.to_string();
            append_entropy_terminal(
                ctx,
                order_req.client_id,
                Some(oid_str.clone()),
                "resting_canceled".to_owned(),
                filled,
                Some(order_req.limit_price),
            )
            .map_err(|e| hl_err(e, Some(order_id)))?;
            Ok((
                filled,
                order_req.limit_price,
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
