//! Unified shutdown/exit cleanup shared by signal, kill-switch, halt, and error paths.

use super::live_exec::{
    LiveExecCtx, flat_tol_for_step, flatten_residual_positions_live, settle_oms_order_reconciled,
    sync_portfolio_ledger,
};
use super::reconcile::settle_shutdown_reservations_from_evidence_with_px;
use super::venues::{fetch_fresh_books_for_shutdown_with_lighter_url, parse_hl_market_position};
use super::{FlattenOutcome, ShmBookFeed, can_write_clean_shutdown};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, PerpMarket as HlPerpMarket,
};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use crate::telemetry_sink::basis::BasisTelemetry;
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

fn owned_hl_order(ctx: &LiveExecCtx<'_>, coin: &str, cloid: Option<&str>) -> bool {
    coin == ctx.handles.hl_market.asset.name
        && cloid.is_some_and(|id| {
            ctx.journal.is_unresolved(id)
                || ctx
                    .active_reservations
                    .get(id)
                    .is_some_and(|res| res.meta.leg == SequentialLeg::Entropy)
        })
}

/// Lighter COIs this process owns: reserved legs plus orders registered before local dispatch.
/// The tracker covers an order signed and journaled before its reservation recorded the COI.
pub(crate) fn owned_lighter_cois(
    reserved: impl IntoIterator<Item = i64>,
    tracked: BTreeSet<i64>,
) -> BTreeSet<i64> {
    let mut cois = tracked;
    cois.extend(reserved);
    cois.retain(|coi| *coi > 0);
    cois
}

/// Use exact local order identities. Both venue accounts can contain orders from other runners.
pub(crate) async fn cancel_owned_venue_orders(ctx: &LiveExecCtx<'_>) -> usize {
    let handles = ctx.handles;
    let mut cancel_errors = 0usize;
    let asset_id = handles.hl_market.asset_id;
    let mut cloids: BTreeSet<&str> = ctx
        .journal
        .unresolved_client_ids()
        .filter(|id| crate::execution::types::HyperliquidCloid::parse(id).is_ok())
        .collect();
    cloids.extend(
        ctx.active_reservations
            .iter()
            .filter(|(_, order)| order.meta.leg == SequentialLeg::Entropy)
            .map(|(id, _)| id.as_str()),
    );

    let mut cloid_wires = Vec::with_capacity(cloids.len());
    for cid in cloids {
        match CancelByCloidWire::new(asset_id, cid) {
            Ok(wire) => cloid_wires.push(wire),
            Err(err) => {
                tracing::error!(error = %err, "invalid local CLOID during shutdown");
                cancel_errors += 1;
            }
        }
    }
    for chunk in cloid_wires.chunks(100) {
        match CancelByCloidAction::new(chunk.to_vec()).map(|a| a.with_fast(true)) {
            Ok(act) => {
                if let Err(err) = crate::exchanges::hyperliquid::cancel_hl_by_cloid_ws_or_rest(
                    handles.ws.hl_exec_ws.as_ref(),
                    &handles.hl_trading,
                    &act,
                )
                .await
                {
                    tracing::error!(error = %err, "shutdown HL cancelByCloid failed");
                    cancel_errors += 1;
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to build HL CancelByCloidAction");
                cancel_errors += 1;
            }
        }
    }
    let owned_cois = owned_lighter_cois(
        ctx.active_reservations
            .values()
            .filter(|res| res.meta.leg == SequentialLeg::Lighter)
            .filter_map(|res| res.meta.lighter_coi),
        ctx.handles.lighter_tracker.locally_tracked_recovery_cois(),
    );
    let now_ms = ctx.clock.now_unix_ms();
    match ctx
        .handles
        .ws
        .lighter_open_orders_ws_or_rest(ctx.lighter_trading, now_ms)
        .await
    {
        Ok(orders) => {
            let owned: Vec<_> = orders
                .into_iter()
                .filter(|o| o.client_order_index > 0 && owned_cois.contains(&o.client_order_index))
                .collect();
            if let Err(err) = ctx
                .handles
                .ws
                .cancel_lighter_orders_ws_or_rest(ctx.lighter_trading, &owned, now_ms)
                .await
            {
                tracing::error!(error = %err, "failed to cancel owned Lighter orders");
                cancel_errors += 1;
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to enumerate Lighter orders on shutdown");
            cancel_errors += 1;
        }
    }
    cancel_errors
}

#[cfg(test)]
pub(crate) fn verify_shutdown_venue_state(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
    let default_tol = Decimal::new(1, 4);
    verify_shutdown_venue_state_with_tol(
        hl_open_res,
        lt_open_res,
        hl_pos_res,
        lt_pos_res,
        default_tol,
        default_tol,
        outcome,
    )
}

pub(crate) fn verify_shutdown_venue_state_with_tol(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    hl_tol: Decimal,
    lt_tol: Decimal,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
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
            if inv_e.abs() > hl_tol
                || inv_l.abs() > lt_tol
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

#[cfg(test)]
pub(crate) async fn verify_and_settle_shutdown_venues(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    outcome: &mut FlattenOutcome,
    now_ms: u64,
) -> u64 {
    verify_and_settle_shutdown_venues_with_telemetry(ctx, cfg, outcome, now_ms, None).await
}

pub(crate) async fn verify_and_settle_shutdown_venues_with_telemetry(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    outcome: &mut FlattenOutcome,
    now_ms: u64,
    telemetry: Option<&BasisTelemetry>,
) -> u64 {
    let (hl_open_res, lt_open_res) = tokio::join!(
        ctx.handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.handles
            .ws
            .lighter_open_orders_ws_or_rest(ctx.lighter_trading, now_ms),
    );

    let owned_hl_open = hl_open_res.as_ref().map(|orders| {
        let mut owned = 0usize;
        let mut foreign = 0usize;
        for ord in orders {
            if owned_hl_order(ctx, &ord.coin, ord.cloid.as_deref()) {
                owned += 1;
            } else {
                foreign += 1;
            }
        }
        if foreign > 0 {
            tracing::warn!(
                foreign,
                hl_coin = %cfg.hl_coin,
                "foreign HL open orders observed on shared account during shutdown; leaving untouched"
            );
        }
        owned
    });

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
            .handles
            .ws
            .lighter_historical_orders_ws_or_rest(ctx.lighter_trading, &cois, now_ms)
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
        ctx.handles
            .ws
            .lighter_position_ws_or_rest(ctx.lighter_trading, now_ms),
    );
    if !ctx.active_reservations.is_empty() {
        let engine = &mut *ctx.engine;
        let journal = &mut *ctx.journal;
        let owned = &mut ctx.owned;
        let clock = ctx.clock;
        let lighter_trading = ctx.lighter_trading;
        let wm_guard = &mut *ctx.watermark_guard;
        let hl_ws = ctx.handles.ws.hl_ws.as_ref();
        let hl_state_time = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_pos_ok = lt_pos_ev_res.as_ref().ok();
        let mut settled_lighter = Vec::new();
        let _ = settle_shutdown_reservations_from_evidence_with_px(
            ctx.active_reservations,
            &cfg.hl_coin,
            hl_open_res.as_deref().ok(),
            dex_state_res.as_ref().ok(),
            &hl_lookups,
            lt_open_res.as_deref().ok(),
            lt_pos_ok,
            lt_history.as_deref(),
            |meta, filled, avg_px, status| {
                let mut hl_oid_for_fill = None;
                let order_id = match meta.leg {
                    SequentialLeg::Entropy => {
                        if hl_state_time > 0 {
                            wm_guard.advance_entropy_verified(hl_state_time);
                        }
                        hl_oid_for_fill = super::hl_fill_telemetry::resolved_hl_oid(
                            meta.hl_oid,
                            hl_lookups.get(&meta.client_id),
                        );
                        hl_oid_for_fill.map(|id| id.to_string())
                    }
                    SequentialLeg::Lighter => {
                        if let (Some(coi), Some(pos_ev)) =
                            (meta.lighter_coi.filter(|&id| id > 0), lt_pos_ok)
                        {
                            lighter_trading.confirm_tracker_order_terminal(
                                coi,
                                filled,
                                pos_ev.position,
                            )?;
                            if let Some(t) = pos_ev.transaction_time {
                                wm_guard.advance_lighter(t);
                            }
                        }
                        meta.lighter_coi.map(|id| id.to_string())
                    }
                };
                journal.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: meta.client_id.clone(),
                    order_id: order_id.clone(),
                    status: format!("shutdown_reconciled:{status}"),
                    filled_qty: filled.to_string(),
                    avg_price: avg_px.map(|p| p.to_string()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    positions: Some(engine.position_audit()),
                })?;
                owned.record(meta.leg, meta.is_buy, filled);
                settle_oms_order_reconciled(
                    engine.oms_mut(),
                    meta.leg,
                    &meta.client_id,
                    order_id.as_deref(),
                    meta.is_buy,
                    filled,
                    avg_px.unwrap_or(meta.limit_price),
                    clock.now_monotonic_ns(),
                );
                super::hl_fill_telemetry::record_shutdown_settled_leg_fill(
                    telemetry,
                    hl_ws,
                    &mut settled_lighter,
                    &cfg.hl_coin,
                    meta,
                    hl_oid_for_fill,
                    filled,
                    clock.now_unix_ms(),
                );
                Ok(())
            },
        );
        if let Some(sink) = telemetry {
            super::hl_fill_telemetry::record_shutdown_lighter_fills(
                sink,
                ctx.handles.ws.lighter_ws.as_ref(),
                &settled_lighter,
                ctx.clock.now_unix_ms(),
            )
            .await;
        }
    }

    let hl_pos_res = dex_state_res
        .as_ref()
        .map_err(|err| anyhow::anyhow!("{err:#}"))
        .and_then(|st| parse_hl_market_position(st, &cfg.hl_coin));
    let lt_pos_res = lt_pos_ev_res
        .as_ref()
        .map(|p| p.position)
        .map_err(|err| anyhow::anyhow!("{err:#}"));
    let verify_ms = ctx.clock.now_unix_ms().max(now_ms);
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    let owned_cois = owned_lighter_cois(
        ctx.active_reservations
            .values()
            .filter(|res| res.meta.leg == SequentialLeg::Lighter)
            .filter_map(|res| res.meta.lighter_coi),
        ctx.handles.lighter_tracker.locally_tracked_recovery_cois(),
    );
    let owned_lt_open = lt_open_res.as_ref().map(|orders| {
        let mut owned = 0usize;
        let mut foreign = 0usize;
        for ord in orders {
            if ord.client_order_index > 0 && owned_cois.contains(&ord.client_order_index) {
                owned += 1;
            } else {
                foreign += 1;
            }
        }
        if foreign > 0 {
            tracing::warn!(
                foreign,
                market_id = cfg.lighter_market_id,
                "foreign Lighter open orders observed on shared account during shutdown; leaving untouched"
            );
        }
        owned
    });
    if let Some((inv_e, inv_l)) = verify_shutdown_venue_state_with_tol(
        owned_hl_open.map_err(|e| anyhow::anyhow!("{e:#}")),
        owned_lt_open.map_err(|e| anyhow::anyhow!("{e:#}")),
        hl_pos_res,
        lt_pos_res,
        e_tol,
        l_tol,
        outcome,
    ) {
        let raw_hl_time_ms = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_tx_time = lt_pos_ev_res.as_ref().ok().and_then(|p| p.transaction_time);
        match ctx.watermark_guard.accept_refresh_with_positions(
            raw_hl_time_ms,
            Some(inv_e),
            lt_tx_time,
            !ctx.active_reservations.is_empty(),
        ) {
            super::reconcile_watermark::RefreshDecision::Accept { .. } => {
                ctx.engine
                    .reconcile_positions(inv_e, inv_l, verify_ms, verify_ms, verify_ms);
            }
            rejected => {
                tracing::error!(
                    ?rejected,
                    hl_time = raw_hl_time_ms,
                    lt_tx_time = ?lt_tx_time,
                    "shutdown venue snapshot rejected by watermark guard; preserving confirmed exposure and withholding clean_shutdown"
                );
                outcome.venue_verify_errors += 1;
                outcome.residual_non_flat = true;
            }
        }
    }
    verify_ms
}

pub(crate) enum LiveLoopExit {
    SignalShutdown,
    KillSwitch(PathBuf),
    AbnormalError(anyhow::Error),
}

const SHUTDOWN_VERIFY_POLLS: usize = 5;
const SHUTDOWN_HL_EXPIRY_VERIFY_POLLS: usize = 40;
const POST_FLATTEN_VERIFY_POLLS: usize = 3;
const SHUTDOWN_VERIFY_POLL_STEP: std::time::Duration = std::time::Duration::from_millis(200);

async fn verify_and_settle_shutdown_with_poll(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    max_polls: usize,
    step: std::time::Duration,
    require_flat: bool,
    telemetry: Option<&BasisTelemetry>,
) -> (FlattenOutcome, u64) {
    let mut state = (ctx, now_ms);
    let outcome = crate::runtime::reconcile_lag::poll_with_ctx_until_settled(
        &mut state,
        max_polls,
        step,
        |(ctx, verify_ms), attempt| {
            Box::pin(async move {
                if attempt > 0 && !step.is_zero() {
                    *verify_ms = ctx.clock.now_unix_ms().max(*verify_ms);
                }
                let mut round = FlattenOutcome::default();
                *verify_ms = verify_and_settle_shutdown_venues_with_telemetry(
                    ctx, cfg, &mut round, *verify_ms, telemetry,
                )
                .await;
                round
            })
        },
        |(ctx, _verify_ms), round| {
            round.venue_verify_errors == 0
                && round.unresolved_venue_open_orders == 0
                && ctx.active_reservations.is_empty()
                && (!require_flat || !round.residual_non_flat)
        },
    )
    .await;
    (outcome, state.1)
}

#[cfg(test)]
pub(crate) async fn shutdown_flatten_if_needed(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    now_ms: u64,
) -> FlattenOutcome {
    shutdown_flatten_if_needed_with_telemetry(
        shm_feed,
        ctx,
        cfg,
        portfolio,
        cached_hl_market,
        now_ms,
        None,
    )
    .await
}

pub(crate) async fn shutdown_flatten_if_needed_with_telemetry(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    now_ms: u64,
    telemetry: Option<&BasisTelemetry>,
) -> FlattenOutcome {
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    let cancel_errors = cancel_owned_venue_orders(ctx).await;
    let awaiting_hl_expiry = ctx.active_reservations.values().any(|r| {
        r.meta.leg == SequentialLeg::Entropy
            && r.meta.hl_oid.is_none()
            && r.meta.expires_after_ms.is_some()
    });
    let initial_polls = if awaiting_hl_expiry {
        SHUTDOWN_HL_EXPIRY_VERIFY_POLLS
    } else {
        SHUTDOWN_VERIFY_POLLS
    };
    let (settled_round, mut verify_ms) = verify_and_settle_shutdown_with_poll(
        ctx,
        cfg,
        now_ms,
        initial_polls,
        SHUTDOWN_VERIFY_POLL_STEP,
        false,
        telemetry,
    )
    .await;
    let mut outcome = FlattenOutcome {
        cancel_errors,
        flatten_errors: 0,
        residual_non_flat: settled_round.residual_non_flat,
        unresolved_venue_open_orders: settled_round.unresolved_venue_open_orders,
        venue_verify_errors: settled_round.venue_verify_errors,
    };
    for _ in 0..2 {
        let reducible_e = ctx
            .owned
            .reducible(SequentialLeg::Entropy, ctx.engine.inv_entropy());
        let reducible_l = ctx
            .owned
            .reducible(SequentialLeg::Lighter, ctx.engine.inv_lighter());
        if outcome.venue_verify_errors != 0
            || outcome.cancel_errors != 0
            || outcome.flatten_errors != 0
            || outcome.unresolved_venue_open_orders != 0
            || !ctx.active_reservations.is_empty()
            || ctx.journal.unresolved_count() != 0
            || (reducible_e.abs() <= e_tol && reducible_l.abs() <= l_tol)
        {
            break;
        }
        let need_e = reducible_e.abs() > e_tol;
        let need_l = reducible_l.abs() > l_tol;
        let (eb_res, lb_res) = fetch_fresh_books_for_shutdown_with_lighter_url(
            shm_feed,
            ctx.handles,
            ctx.lighter_trading.rest_base_url(),
            cfg,
            verify_ms,
            need_e,
            need_l,
            ctx.clock,
        )
        .await;
        let eb = match eb_res {
            Some(Ok(book)) => Some(book),
            Some(Err(err)) => {
                tracing::error!(error = %err, "HL book fetch failed during verified shutdown flatten");
                outcome.flatten_errors += 1;
                None
            }
            None => None,
        };
        let lb = match lb_res {
            Some(Ok(book)) => Some(book),
            Some(Err(err)) => {
                tracing::error!(error = %err, "Lighter book fetch failed during verified shutdown flatten");
                outcome.flatten_errors += 1;
                None
            }
            None => None,
        };
        if eb.is_some() || lb.is_some() {
            flatten_residual_positions_live(
                ctx,
                cfg,
                eb.as_ref(),
                lb.as_ref(),
                verify_ms,
                &mut outcome,
                telemetry,
            )
            .await;
            let (post_round, next_ms) = verify_and_settle_shutdown_with_poll(
                ctx,
                cfg,
                verify_ms,
                POST_FLATTEN_VERIFY_POLLS,
                SHUTDOWN_VERIFY_POLL_STEP,
                true,
                telemetry,
            )
            .await;
            verify_ms = next_ms;
            outcome.venue_verify_errors = post_round.venue_verify_errors;
            outcome.unresolved_venue_open_orders = post_round.unresolved_venue_open_orders;
            outcome.residual_non_flat = post_round.residual_non_flat;
        }
    }
    if ctx.owned.net(SequentialLeg::Entropy).abs() > e_tol
        || ctx.owned.net(SequentialLeg::Lighter).abs() > l_tol
    {
        outcome.residual_non_flat = true;
    }

    if outcome.cancel_errors == 0
        && outcome.flatten_errors == 0
        && outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
        && !outcome.residual_non_flat
        && ctx.active_reservations.is_empty()
        && ctx.journal.unresolved_count() == 0
    {
        let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
        sync_portfolio_ledger(portfolio, ctx.engine, ref_px, verify_ms);
    }
    outcome
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_live_shutdown(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    session_epoch: u16,
    exit_reason: LiveLoopExit,
) -> Result<()> {
    finalize_live_shutdown_with_telemetry(
        shm_feed,
        ctx,
        cfg,
        portfolio,
        cached_hl_market,
        session_epoch,
        exit_reason,
        None,
    )
    .await
}

/// Unified live shutdown/exit handler shared identically by signal shutdown,
/// kill-switch activation, HaltAndFlatten, lost acks, and loop errors.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_live_shutdown_with_telemetry(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    session_epoch: u16,
    exit_reason: LiveLoopExit,
    telemetry: Option<&BasisTelemetry>,
) -> Result<()> {
    let outcome = shutdown_flatten_if_needed_with_telemetry(
        shm_feed,
        ctx,
        cfg,
        portfolio,
        cached_hl_market,
        ctx.clock.now_unix_ms(),
        telemetry,
    )
    .await;
    let remaining_unresolved = (ctx.engine.oms().active_order_count()
        + ctx.active_reservations.len())
    .max(ctx.journal.unresolved_count());
    let clean_flat_verified = can_write_clean_shutdown(
        ctx.engine.inv_entropy(),
        ctx.engine.inv_lighter(),
        remaining_unresolved,
        Some(&outcome),
    );
    match exit_reason {
        LiveLoopExit::SignalShutdown if clean_flat_verified => {
            ctx.journal.append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch,
                journal_ns: JournalNs(ctx.clock.now_unix_ns()),
            })?;
            eprintln!(
                "{}",
                serde_json::json!({"mode": "canary", "event": "clean_shutdown"})
            );
            Ok(())
        }
        LiveLoopExit::SignalShutdown => {
            let reason = format!(
                "shutdown with unverified residual inventory or incomplete flatten: {outcome:?}"
            );
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: reason.clone(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            anyhow::bail!("{reason}")
        }
        LiveLoopExit::KillSwitch(ks_path) => {
            let reason = format!(
                "kill switch file detected (clean_flat_verified={clean_flat_verified}): {}",
                ks_path.display()
            );
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: reason.clone(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            eprintln!(
                "{}",
                serde_json::json!({
                    "mode": "canary",
                    "event": "kill_switch_triggered",
                    "path": ks_path.display().to_string(),
                    "clean_flat_verified": clean_flat_verified,
                    "cancel_errors": outcome.cancel_errors,
                    "flatten_errors": outcome.flatten_errors,
                    "residual_non_flat": outcome.residual_non_flat,
                })
            );
            anyhow::bail!("{reason}")
        }
        LiveLoopExit::AbnormalError(err) => {
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: err.to_string(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            Err(err)
        }
    }
}
