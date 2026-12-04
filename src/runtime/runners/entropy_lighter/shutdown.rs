//! Unified shutdown/exit cleanup shared by signal, kill-switch, halt, and error paths.

use super::live_exec::{
    LiveExecCtx, cancel_and_flatten_live, fetch_live_books_for_shutdown, sync_portfolio_ledger,
};
use super::reconcile::{TrackedReservation, settle_shutdown_reservations_from_evidence_with_px};
use super::venues::{LiveHandles, parse_hl_market_position};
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

/// Cancel any open Hyperliquid resting orders belonging to this runner/market
/// (via `cancelByCloid` first, falling back to `cancel` by `oid` when an order
/// lacks a valid 16-byte `cloid`) and cancel all Lighter orders BEFORE
/// disarming Hyperliquid's dead-man's switch.
pub(crate) async fn cancel_open_venue_orders_before_disarm(
    handles: &LiveHandles,
    active_reservations: &HashMap<String, TrackedReservation>,
    lighter_trading: &LighterTrading,
) -> usize {
    let mut cancel_errors = 0usize;
    match handles
        .hl_info
        .open_orders_for_dex(&handles.hl_account, &handles.cfg.hl_dex)
        .await
    {
        Ok(open_orders) => {
            let asset_id = handles.hl_market.asset_id;
            let hl_coin = handles.hl_market.asset.name.as_str();
            let mut cloid_wires = Vec::new();
            let mut oid_wires = Vec::new();
            for ord in open_orders {
                let belongs = ord.coin == hl_coin
                    || ord
                        .cloid
                        .as_deref()
                        .is_some_and(|c| active_reservations.contains_key(c));
                if !belongs {
                    continue;
                }
                if let Some(cloid) = ord.cloid.as_deref()
                    && let Ok(wire) = CancelByCloidWire::new(asset_id, cloid)
                {
                    cloid_wires.push(wire);
                } else {
                    oid_wires.push(CancelWire {
                        a: asset_id,
                        o: ord.oid,
                    });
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
        }
        Err(err) => {
            tracing::error!(error = %err, "shutdown HL open_orders_for_dex query failed");
            cancel_errors += 1;
        }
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
        let raw_hl_time_ms = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_tx_time = lt_pos_ev_res.as_ref().ok().and_then(|p| p.transaction_time);
        match ctx.watermark_guard.accept_refresh_with_positions(
            raw_hl_time_ms,
            Some(inv_e),
            lt_tx_time,
            !ctx.active_reservations.is_empty(),
        ) {
            super::reconcile_watermark::RefreshDecision::Accept {
                entropy_ms,
                lighter_tx_time,
            } => {
                ctx.engine.reconcile_positions(
                    inv_e,
                    inv_l,
                    entropy_ms,
                    lighter_tx_time,
                    verify_ms,
                );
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
) -> FlattenOutcome {
    let flat_tol = Decimal::new(1, 4);
    let non_flat =
        ctx.engine.inv_entropy().abs() > flat_tol || ctx.engine.inv_lighter().abs() > flat_tol;
    let mut outcome = if non_flat {
        match fetch_live_books_for_shutdown(shm_feed, ctx.handles, cfg, now_ms, ctx.clock).await {
            Ok((eb, lb)) => cancel_and_flatten_live(ctx, cfg, &eb, &lb, now_ms).await,
            Err(err) => {
                tracing::error!(error = %err, "book fetch failed during shutdown/kill-switch flatten");
                let cancel_errors = cancel_open_venue_orders_before_disarm(
                    ctx.handles,
                    ctx.active_reservations,
                    ctx.lighter_trading,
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
        )
        .await;
        FlattenOutcome {
            cancel_errors,
            ..FlattenOutcome::default()
        }
    };

    let verify_ms = verify_and_settle_shutdown_venues(ctx, cfg, &mut outcome, now_ms).await;

    if outcome.cancel_errors == 0
        && outcome.flatten_errors == 0
        && outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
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
