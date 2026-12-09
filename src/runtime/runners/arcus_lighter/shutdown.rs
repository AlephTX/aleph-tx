use super::live_exec::{LiveExecCtx, flatten_residual_positions_live};
use super::venues::{fetch_fresh_books_for_shutdown, parse_arcus_position};
use super::{FlattenOutcome, ShmBookFeed, can_write_clean_shutdown};
use crate::exchanges::arcus::HistoryWindow;
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::runtime::runners::entropy_lighter::portfolio_slot::sync_portfolio_ledger;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::Clock;
use anyhow::{Result, bail};
use serde_json::json;

pub(crate) async fn finalize_shutdown(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    session_epoch: u16,
    loop_res: Result<&'static str>,
) -> Result<()> {
    let mut outcome = FlattenOutcome::default();
    let handles = ctx.handles;
    if let Some(ref arc_trading) = handles.arc_trading
        && let Err(err) = arc_trading
            .cancel_all_confirmed(Some(handles.arc_market.market_id))
            .await
    {
        outcome.cancel_errors += 1;
        tracing::error!(error = %err, "Arcus cancel_all_confirmed error during shutdown");
    }
    if let Ok(lt_open) = ctx.lighter_trading.get_active_orders().await {
        if !lt_open.is_empty()
            && let Err(err) = handles
                .lt_ws
                .cancel_lighter_orders_ws_or_rest(
                    ctx.lighter_trading,
                    &lt_open,
                    ctx.clock.now_unix_ms(),
                )
                .await
        {
            outcome.cancel_errors += 1;
            tracing::error!(error = %err, "Lighter cancel open orders error during shutdown");
        }
    } else {
        outcome.venue_verify_errors += 1;
    }

    let now_ms = ctx.clock.now_unix_ms();
    let e_tol = flat_tol_for_step(handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(handles.constraints.lighter_step_size());
    let need_arc = ctx
        .owned
        .reducible(SequentialLeg::Entropy, ctx.engine.inv_entropy())
        .abs()
        > e_tol;
    let need_lt = ctx
        .owned
        .reducible(SequentialLeg::Lighter, ctx.engine.inv_lighter())
        .abs()
        > l_tol;
    let (arc_book_opt, lt_book_opt) = fetch_fresh_books_for_shutdown(
        shm_feed, handles, cfg, now_ms, need_arc, need_lt, ctx.clock,
    )
    .await;
    let arc_b = arc_book_opt.transpose().ok().flatten();
    let lt_b = lt_book_opt.transpose().ok().flatten();
    flatten_residual_positions_live(
        ctx,
        cfg,
        arc_b.as_ref(),
        lt_b.as_ref(),
        now_ms,
        &mut outcome,
    )
    .await;

    let win = HistoryWindow {
        limit: Some(500),
        ..HistoryWindow::default()
    };
    let (open_arc_res, open_lt_res, arc_pos_res, lt_pos_res) = tokio::join!(
        handles.arc_info.open_orders_scoped(
            &handles.arc_account,
            &win,
            Some(handles.arc_market.market_id),
        ),
        ctx.lighter_trading.get_active_orders(),
        handles.arc_info.positions(&handles.arc_account),
        ctx.lighter_trading.position_evidence(),
    );
    match open_arc_res {
        Ok(open_arc) => outcome.unresolved_venue_open_orders += open_arc.len(),
        Err(err) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(error = %err, "Arcus open orders shutdown verification failed");
        }
    }
    match open_lt_res {
        Ok(open_lt) => outcome.unresolved_venue_open_orders += open_lt.len(),
        Err(err) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(error = %err, "Lighter open orders shutdown verification failed");
        }
    }
    let verify_ms = ctx.clock.now_unix_ms();
    match (arc_pos_res, lt_pos_res) {
        (Ok(arc_map), Ok(lt_ev)) => {
            let inv_arc = parse_arcus_position(&arc_map, handles.arc_market.market_id);
            let inv_lt = lt_ev.position;
            if inv_arc.abs() > e_tol || inv_lt.abs() > l_tol {
                outcome.residual_non_flat = true;
                tracing::error!(
                    inv_arc = %inv_arc,
                    inv_lighter = %inv_lt,
                    "venue position verification remains non-flat at shutdown"
                );
            }
            ctx.engine.reconcile_positions(
                inv_arc,
                inv_lt,
                verify_ms,
                lt_ev.transaction_time.unwrap_or(verify_ms),
                verify_ms,
            );
        }
        (arc_r, lt_r) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(
                arc_err = ?arc_r.err(),
                lt_err = ?lt_r.err(),
                "venue position shutdown verification failed"
            );
        }
    }

    sync_portfolio_ledger(portfolio, ctx.engine, 0.0, ctx.clock.now_unix_ms());
    let rem = (ctx.engine.oms().active_order_count() + ctx.active_reservations.len())
        .max(ctx.journal.unresolved_count());
    let clean_flat = can_write_clean_shutdown(
        ctx.engine.inv_entropy(),
        ctx.engine.inv_lighter(),
        rem,
        Some(&outcome),
    );
    if clean_flat
        && let Some(ref arc_trading) = handles.arc_trading
        && let Err(err) = arc_trading
            .schedule_cancel(Some(handles.arc_market.market_id), None)
            .await
    {
        tracing::warn!(error = %err, "Arcus DMS schedule_cancel disarm failed on clean shutdown");
    }

    match loop_res {
        Ok("signal_shutdown") if clean_flat => {
            ctx.journal.append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch,
                journal_ns: JournalNs(ctx.clock.now_unix_ns()),
            })?;
            eprintln!("{}", json!({"mode": "canary", "event": "clean_shutdown"}));
            Ok(())
        }
        Ok(other) => {
            let reason = format!("{other} (clean_flat={clean_flat}, outcome={outcome:?})");
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: reason.clone(),
                    unresolved_count: rem,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            bail!("{reason}")
        }
        Err(err) => {
            let reason = format!("{err:#} (clean_flat={clean_flat})");
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason,
                    unresolved_count: rem,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            Err(err)
        }
    }
}
