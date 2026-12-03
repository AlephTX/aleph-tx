//! Unified shutdown/exit cleanup shared by signal, kill-switch, halt, and error paths.

use super::live_exec::{
    LiveExecCtx, cancel_and_flatten_live, fetch_live_books_for_shutdown, sync_portfolio_ledger,
};
use super::reconcile::verify_and_settle_shutdown_venues;
use super::{FlattenOutcome, ShmBookFeed, can_write_clean_shutdown};
use crate::exchanges::hyperliquid::PerpMarket as HlPerpMarket;
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::sequential_basis::EntropyLighterConfig;
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::path::PathBuf;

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
                let cancel_errors =
                    super::reconcile::disarm_and_cancel_venues(ctx.handles, ctx.lighter_trading)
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
        let cancel_errors =
            super::reconcile::disarm_and_cancel_venues(ctx.handles, ctx.lighter_trading).await;
        FlattenOutcome {
            cancel_errors,
            ..FlattenOutcome::default()
        }
    };

    let verify_ms = verify_and_settle_shutdown_venues(ctx, cfg, &mut outcome, now_ms).await;

    if outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
        && ctx.active_reservations.is_empty()
    {
        let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
        sync_portfolio_ledger(portfolio, ctx.engine, ref_px, verify_ms);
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
