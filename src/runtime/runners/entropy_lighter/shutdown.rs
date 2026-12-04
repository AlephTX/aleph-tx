//! Unified shutdown/exit cleanup shared by signal, kill-switch, halt, and error paths.

use super::live_exec::{
    LiveExecCtx, cancel_and_flatten_live, flat_tol_for_step, flatten_residual_positions_live,
    sync_portfolio_ledger,
};
use super::reconcile::{TrackedReservation, settle_shutdown_reservations_from_evidence_with_px};
use super::venues::{LiveHandles, fetch_live_books_with_lighter_url, parse_hl_market_position};
use super::{FlattenOutcome, ShmBookFeed, can_write_clean_shutdown};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelByCloidAction, CancelByCloidWire, CancelWire, PerpMarket as HlPerpMarket,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

fn hl_session_cloid_prefix(session_epoch: u16) -> String {
    format!("0x{:016x}", u64::from(session_epoch))
}

fn is_owned_hl_order(
    cloid: Option<&str>,
    session_epoch: u16,
    active_reservations: &HashMap<String, TrackedReservation>,
) -> bool {
    let Some(c) = cloid else {
        return false;
    };
    if active_reservations.contains_key(c) {
        return true;
    }
    c.len() == 34 && c.starts_with(&hl_session_cloid_prefix(session_epoch))
}

/// Cancel only Hyperliquid resting orders belonging to this runner (`active_reservations`
/// or this `session_epoch`'s 34-char cloid prefix, including locally uncertain orders
/// not yet visible in a single `openOrders` snapshot) plus all Lighter orders BEFORE
/// disarming Hyperliquid's dead-man's switch.
pub(crate) async fn cancel_open_venue_orders_before_disarm(
    handles: &LiveHandles,
    active_reservations: &HashMap<String, TrackedReservation>,
    lighter_trading: &LighterTrading,
    session_epoch: u16,
) -> usize {
    let mut cancel_errors = 0usize;
    let asset_id = handles.hl_market.asset_id;
    let mut seen_cloids = BTreeSet::new();
    let mut cloid_wires = Vec::new();
    let mut oid_wires = Vec::new();

    for (cid, res) in active_reservations {
        if res.meta.leg == SequentialLeg::Entropy
            && seen_cloids.insert(cid.clone())
            && let Ok(wire) = CancelByCloidWire::new(asset_id, cid)
        {
            cloid_wires.push(wire);
        }
    }

    match handles
        .hl_info
        .open_orders_for_dex(&handles.hl_account, &handles.cfg.hl_dex)
        .await
    {
        Ok(open_orders) => {
            for ord in open_orders {
                if !is_owned_hl_order(ord.cloid.as_deref(), session_epoch, active_reservations) {
                    continue;
                }
                if let Some(cloid) = ord.cloid.as_deref()
                    && seen_cloids.insert(cloid.to_owned())
                {
                    if let Ok(wire) = CancelByCloidWire::new(asset_id, cloid) {
                        cloid_wires.push(wire);
                    } else {
                        oid_wires.push(CancelWire {
                            a: asset_id,
                            o: ord.oid,
                        });
                    }
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "shutdown HL open_orders_for_dex query failed");
            cancel_errors += 1;
        }
    }
    for chunk in cloid_wires.chunks(100) {
        match CancelByCloidAction::new(chunk.to_vec()) {
            Ok(act) => {
                if let Err(err) = handles.hl_trading.cancel_by_cloid(&act).await {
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
    for chunk in oid_wires.chunks(100) {
        match CancelAction::new(chunk.to_vec()) {
            Ok(act) => {
                if let Err(err) = handles.hl_trading.cancel_orders(&act).await {
                    tracing::error!(error = %err, "shutdown HL oid cancel failed");
                    cancel_errors += 1;
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to build HL CancelAction");
                cancel_errors += 1;
            }
        }
    }
    if let Err(err) = lighter_trading.cancel_all().await {
        tracing::error!(error = %err, "failed to cancel all Lighter orders");
        cancel_errors += 1;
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
    verify_and_settle_shutdown_venues_with_epoch(ctx, cfg, outcome, now_ms, 1).await
}

pub(crate) async fn verify_and_settle_shutdown_venues_with_epoch(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    outcome: &mut FlattenOutcome,
    now_ms: u64,
    session_epoch: u16,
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
    if !ctx.active_reservations.is_empty() {
        let pos_audit = ctx.engine.position_audit();
        let journal = &mut *ctx.journal;
        let clock = ctx.clock;
        let handles = ctx.handles;
        let lighter_trading = ctx.lighter_trading;
        let wm_guard = &mut *ctx.watermark_guard;
        let hl_state_time = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_pos_ok = lt_pos_ev_res.as_ref().ok();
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
                let order_id = match meta.leg {
                    SequentialLeg::Entropy => {
                        if hl_state_time > 0 {
                            wm_guard.advance_entropy_verified(hl_state_time);
                        }
                        meta.hl_oid.map(|id| id.to_string())
                    }
                    SequentialLeg::Lighter => {
                        if let (Some(coi), Some(pos_ev)) =
                            (meta.lighter_coi.filter(|&id| id > 0), lt_pos_ok)
                        {
                            lighter_trading.confirm_tracker_order_terminal(
                                coi,
                                filled,
                                pos_ev.position,
                            );
                            if let (Some(f), Some(p)) = (filled.to_f64(), pos_ev.position.to_f64())
                            {
                                let _ = handles
                                    .lighter_tracker
                                    .confirm_rest_order_terminal(coi, f, p);
                            }
                            if let Some(t) = pos_ev.transaction_time {
                                wm_guard.advance_lighter(t);
                            }
                        }
                        meta.lighter_coi.map(|id| id.to_string())
                    }
                };
                journal.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: meta.client_id.clone(),
                    order_id,
                    status: format!("shutdown_reconciled:{status}"),
                    filled_qty: filled.to_string(),
                    avg_price: avg_px.map(|p| p.to_string()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    positions: Some(pos_audit.clone()),
                })
            },
        );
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
    let owned_hl_open = hl_open_res.as_ref().map(|orders| {
        let mut owned = 0usize;
        let mut foreign = 0usize;
        for ord in orders {
            if is_owned_hl_order(ord.cloid.as_deref(), session_epoch, ctx.active_reservations) {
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
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    if let Some((inv_e, inv_l)) = verify_shutdown_venue_state_with_tol(
        owned_hl_open.map_err(|e| anyhow::anyhow!("{e:#}")),
        lt_open_res
            .as_ref()
            .map(|v| v.len())
            .map_err(|e| anyhow::anyhow!("{e:#}")),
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

pub(crate) async fn shutdown_flatten_if_needed(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    now_ms: u64,
    session_epoch: u16,
) -> FlattenOutcome {
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    let non_flat = ctx.engine.inv_entropy().abs() > e_tol || ctx.engine.inv_lighter().abs() > l_tol;
    let mut outcome = if non_flat {
        match fetch_live_books_with_lighter_url(
            shm_feed,
            ctx.handles,
            ctx.lighter_trading.rest_base_url(),
            cfg,
            now_ms,
            ctx.clock,
        )
        .await
        {
            Ok((eb, lb)) => {
                cancel_and_flatten_live(ctx, cfg, &eb, &lb, now_ms, session_epoch).await
            }
            Err(err) => {
                tracing::error!(error = %err, "book fetch failed during shutdown/kill-switch flatten");
                let cancel_errors = cancel_open_venue_orders_before_disarm(
                    ctx.handles,
                    ctx.active_reservations,
                    ctx.lighter_trading,
                    session_epoch,
                )
                .await;
                FlattenOutcome {
                    cancel_errors,
                    flatten_errors: 1,
                    residual_non_flat: true,
                    ..FlattenOutcome::default()
                }
            }
        }
    } else {
        let cancel_errors = cancel_open_venue_orders_before_disarm(
            ctx.handles,
            ctx.active_reservations,
            ctx.lighter_trading,
            session_epoch,
        )
        .await;
        FlattenOutcome {
            cancel_errors,
            ..FlattenOutcome::default()
        }
    };

    let mut verify_ms =
        verify_and_settle_shutdown_venues_with_epoch(ctx, cfg, &mut outcome, now_ms, session_epoch)
            .await;

    let post_verify_non_flat =
        ctx.engine.inv_entropy().abs() > e_tol || ctx.engine.inv_lighter().abs() > l_tol;
    if outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
        && ctx.active_reservations.is_empty()
        && post_verify_non_flat
    {
        match fetch_live_books_with_lighter_url(
            shm_feed,
            ctx.handles,
            ctx.lighter_trading.rest_base_url(),
            cfg,
            verify_ms,
            ctx.clock,
        )
        .await
        {
            Ok((eb, lb)) => {
                flatten_residual_positions_live(ctx, cfg, &eb, &lb, verify_ms, &mut outcome).await;
                let prev_residual = outcome.residual_non_flat;
                outcome.residual_non_flat = false;
                outcome.unresolved_venue_open_orders = 0;
                verify_ms = verify_and_settle_shutdown_venues_with_epoch(
                    ctx,
                    cfg,
                    &mut outcome,
                    verify_ms,
                    session_epoch,
                )
                .await;
                if prev_residual && outcome.flatten_errors > 0 {
                    outcome.residual_non_flat = true;
                }
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "book fetch failed when flattening newly settled residual exposure on shutdown"
                );
                outcome.flatten_errors += 1;
                outcome.residual_non_flat = true;
            }
        }
    }

    if outcome.cancel_errors == 0
        && outcome.flatten_errors == 0
        && outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
        && !outcome.residual_non_flat
        && ctx.active_reservations.is_empty()
    {
        if let Err(err) = ctx.handles.hl_trading.schedule_cancel(None).await {
            tracing::error!(error = %err, "failed to disarm Hyperliquid dead-man switch after shutdown verification");
            outcome.cancel_errors += 1;
            outcome.residual_non_flat = true;
        } else {
            let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
            sync_portfolio_ledger(portfolio, ctx.engine, ref_px, verify_ms);
        }
    }
    outcome
}

/// Unified live shutdown/exit handler shared identically by signal shutdown,
/// kill-switch activation, HaltAndFlatten, lost acks, and loop errors.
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
    let outcome = shutdown_flatten_if_needed(
        shm_feed,
        ctx,
        cfg,
        portfolio,
        cached_hl_market,
        ctx.clock.now_unix_ms(),
        session_epoch,
    )
    .await;
    let remaining_unresolved =
        ctx.engine.oms().active_order_count() + ctx.active_reservations.len();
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
