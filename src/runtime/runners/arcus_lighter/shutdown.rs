#[path = "shutdown_history.rs"]
mod shutdown_history;
use super::arcus_exec::ArcusAccountEvidence;
use super::live_exec::{LiveExecCtx, TrackedReservation, flatten_residual_positions_live};
use super::venues::{fetch_fresh_books_for_shutdown, parse_arcus_position};
use super::{FlattenOutcome, ShmBookFeed, can_write_clean_shutdown};
use crate::exchanges::arcus::{HistoryWindow, Side as ArcusSide};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::runtime::reconcile_lag::poll_with_ctx_until_settled;
use crate::runtime::runners::entropy_lighter::hl_fill_telemetry::{
    push_settled_lighter_fill, record_shutdown_lighter_fills,
};
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::runtime::runners::entropy_lighter::portfolio_slot::sync_portfolio_ledger;
use crate::runtime::runners::entropy_lighter::reconcile_watermark::{
    RefreshDecision, verify_lighter_order_terminal_detail,
};
use crate::strategy::arcus_xyz_basis::{ArcusLegIntent, ArcusSubmitOutcome};
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::Clock;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

const SHUTDOWN_VERIFY_POLLS: usize = 5;
const POST_FLATTEN_VERIFY_POLLS: usize = 3;
const SHUTDOWN_VERIFY_POLL_STEP: Duration = Duration::from_millis(200);

fn collect_owned_cois(
    reservations: &HashMap<String, TrackedReservation>,
    ctx: &LiveExecCtx<'_>,
) -> BTreeSet<i64> {
    reservations
        .values()
        .filter_map(|r| r.meta.lighter_coi)
        .filter(|&c| c > 0)
        .chain(ctx.handles.lighter_tracker.locally_tracked_recovery_cois())
        .collect()
}

fn settle_reconciled_oms(
    oms: &mut aleph_exec::UnifiedOms,
    meta: &super::live_exec::TrackedOrderMeta,
    oid: Option<&str>,
    filled: Decimal,
    fill_px: Decimal,
    mono_ns: aleph_domain::MonotonicNs,
) {
    let _ = oms.on_gateway_accepted_202(&meta.client_id, oid);
    let id_ref = aleph_exec::OmsOrderIdRef::ClientId(&meta.client_id);
    if filled > Decimal::ZERO
        && let Some(market_id) = oms.get_by_client_id(&meta.client_id).map(|o| o.market_id)
    {
        let _ = oms.on_fill(aleph_exec::OmsFill {
            trade_id: format!("shutdown-{}", meta.client_id),
            order_id: oid.map(str::to_owned),
            client_id: Some(meta.client_id.clone()),
            venue_id: meta.leg.venue_id(),
            market_id,
            side: if meta.is_buy {
                aleph_exec::OmsSide::Buy
            } else {
                aleph_exec::OmsSide::Sell
            },
            fill_qty: filled,
            fill_price: fill_px.max(Decimal::ZERO),
            fee: Decimal::ZERO,
            timestamp_ns: mono_ns.0,
        });
    }
    let _ = oms.on_reconciled_absent(id_ref, filled);
    let _ = oms.confirm_fill_coverage(id_ref, filled);
}

pub(super) fn arcus_shutdown_lookback_us(
    now_ms: u64,
    sent_at_ms: impl IntoIterator<Item = u64>,
) -> u64 {
    let min_sent = sent_at_ms.into_iter().filter(|&ms| ms > 0).min();
    min_sent
        .map(|ms| ms.saturating_sub(60_000))
        .unwrap_or_else(|| now_ms.saturating_sub(300_000))
        .min(now_ms.saturating_sub(300_000))
        .saturating_mul(1_000)
}

async fn reconcile_pending_reservations(
    ctx: &mut LiveExecCtx<'_>,
    now_ms: u64,
    lt_open_ok: Option<&[crate::exchanges::lighter::trading::OrderDetail]>,
    lt_pos_ok: Option<&crate::exchanges::lighter::trading::PositionEvidence>,
    arc_open: Option<&[crate::exchanges::arcus::Order]>,
    arc_inv: Option<Decimal>,
) {
    if ctx.active_reservations.is_empty() {
        return;
    }
    let handles = ctx.handles;
    let cids: Vec<String> = ctx.active_reservations.keys().cloned().collect();
    let lt_cois: Vec<i64> = cids
        .iter()
        .filter_map(|k| ctx.active_reservations.get(k)?.meta.lighter_coi)
        .filter(|&c| c > 0)
        .collect();
    let lt_hist = if !lt_cois.is_empty() {
        handles
            .lt_ws
            .lighter_historical_orders_ws_or_rest(ctx.lighter_trading, &lt_cois, now_ms)
            .await
            .ok()
    } else {
        None
    };

    let lookback_us = arcus_shutdown_lookback_us(
        now_ms,
        cids.iter().filter_map(|k| {
            let tr = ctx.active_reservations.get(k)?;
            (tr.meta.leg == SequentialLeg::Entropy).then_some(tr.meta.sent_at_ms)
        }),
    );
    let win = HistoryWindow {
        from_us: Some(lookback_us),
        to_us: None,
        limit: Some(500),
    };
    let arc_needs = cids.iter().any(|k| {
        ctx.active_reservations
            .get(k)
            .is_some_and(|r| r.meta.leg == SequentialLeg::Entropy)
    });
    let (arc_hist, arc_fills) = if arc_needs && arc_open.is_some() {
        let (h, f) = tokio::join!(
            shutdown_history::complete_window(
                win.clone(),
                |window| async move {
                    handles
                        .arc_info
                        .order_history_scoped(
                            &handles.arc_account,
                            &window,
                            Some(handles.arc_market.market_id),
                            &[],
                        )
                        .await
                },
                |row| row.updated_at
            ),
            shutdown_history::complete_window(
                win,
                |window| async move {
                    handles
                        .arc_info
                        .fills_scoped(
                            &handles.arc_account,
                            &window,
                            Some(handles.arc_market.market_id),
                        )
                        .await
                },
                |row| row.created_at
            ),
        );
        if h.is_err() || f.is_err() {
            tracing::warn!(
                history_complete = h.is_ok(),
                fills_complete = f.is_ok(),
                "Arcus shutdown history incomplete; retaining unresolved reservations"
            );
        }
        (h.ok(), f.ok())
    } else {
        (None, None)
    };

    let mut settled = Vec::new();
    let mut settled_lighter = Vec::new();
    for cid in cids {
        let Some(tr) = ctx.active_reservations.get(&cid) else {
            continue;
        };
        match tr.meta.leg {
            SequentialLeg::Entropy => {
                if let (Some(h), Some(f), Some(inv_a), Some(arc_open)) =
                    (arc_hist.as_deref(), arc_fills.as_deref(), arc_inv, arc_open)
                {
                    let intent = ArcusLegIntent {
                        market_id: handles.arc_market.market_id,
                        client_id: tr.meta.client_id.clone(),
                        side: if tr.meta.is_buy {
                            ArcusSide::Buy
                        } else {
                            ArcusSide::Sell
                        },
                        qty: tr.meta.qty,
                        limit_price: tr.meta.limit_price,
                        sent_at_us: tr.meta.sent_at_ms.saturating_mul(1_000),
                        prev_inv_arc: tr.meta.before_pos,
                    };
                    let submit = match tr.meta.arc_oid {
                        Some(ref oid) => ArcusSubmitOutcome::GatewayAccepted {
                            http_status: 202,
                            order_id: Some(oid.clone()),
                        },
                        None => ArcusSubmitOutcome::Ambiguous {
                            reason: "shutdown reconcile".to_owned(),
                        },
                    };
                    let direct_ord = match tr.meta.arc_oid.as_deref() {
                        Some(oid) => handles
                            .arc_info
                            .order(&handles.arc_account, oid)
                            .await
                            .ok()
                            .flatten(),
                        None => None,
                    };
                    let evidence = ArcusAccountEvidence {
                        direct: direct_ord.as_ref(),
                        open: arc_open,
                        history: h,
                        fills: f,
                        position: inv_a,
                    };
                    if let Ok(Some(v)) = evidence.verify_terminal(
                        &intent,
                        &submit,
                        tr.meta.arc_oid.as_deref(),
                        &handles.arc_market.quote_asset,
                        ctx.telemetry.as_ref(),
                    ) {
                        let resolved_oid = evidence
                            .resolved_order_id(&intent, tr.meta.arc_oid.as_deref())
                            .map(str::to_owned);
                        settled.push((cid, v.filled_qty, v.avg_price, resolved_oid, v.status));
                    }
                }
            }
            SequentialLeg::Lighter => {
                if let (Some(coi), Some(open), Some(hist), Some(ev)) = (
                    tr.meta.lighter_coi.filter(|&c| c > 0),
                    lt_open_ok,
                    lt_hist.as_deref(),
                    lt_pos_ok,
                ) && let Ok(Some(conf)) = verify_lighter_order_terminal_detail(
                    coi,
                    tr.meta.is_buy,
                    tr.meta.before_pos,
                    tr.meta.qty,
                    open,
                    hist,
                    ev,
                ) {
                    if let Err(err) = ctx.lighter_trading.confirm_tracker_order_terminal(
                        coi,
                        conf.filled_qty,
                        conf.after_pos,
                    ) {
                        tracing::warn!(
                            client_id = %cid,
                            coi,
                            error = %err,
                            "shutdown Lighter tracker terminal confirm failed; retaining reservation"
                        );
                        continue;
                    }
                    settled.push((
                        cid,
                        conf.filled_qty,
                        conf.avg_fill_px,
                        Some(coi.to_string()),
                        conf.status,
                    ));
                }
            }
        }
    }

    for (cid, filled, avg_px, oid, status) in settled {
        let Some(tr_ref) = ctx.active_reservations.get(&cid) else {
            continue;
        };
        if let Err(err) = ctx.journal.append(&ExecutionJournalRecord::IntentTerminal {
            client_id: tr_ref.meta.client_id.clone(),
            order_id: oid.clone(),
            status: format!("shutdown_reconciled:{status}"),
            filled_qty: filled.to_string(),
            avg_price: avg_px.map(|p| p.to_string()),
            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
            positions: Some(ctx.engine.position_audit()),
        }) {
            tracing::warn!(
                client_id = %cid,
                error = %err,
                "shutdown IntentTerminal journal append failed; retaining reservation"
            );
            continue;
        }
        if let Some(tr) = ctx.active_reservations.remove(&cid) {
            ctx.owned.record(tr.meta.leg, tr.meta.is_buy, filled);
            if tr.meta.leg == SequentialLeg::Lighter
                && let Some(coi) = tr.meta.lighter_coi.filter(|&c| c > 0)
            {
                push_settled_lighter_fill(
                    &mut settled_lighter,
                    &tr.meta.client_id,
                    Some(coi),
                    tr.meta.is_buy,
                    filled,
                );
            }
            settle_reconciled_oms(
                ctx.engine.oms_mut(),
                &tr.meta,
                oid.as_deref(),
                filled,
                avg_px.unwrap_or(tr.meta.limit_price),
                ctx.clock.now_monotonic_ns(),
            );
            let _ = tr.dispatched.release_terminal("shutdown_reconciled");
        }
    }
    if let Some(sink) = ctx.telemetry.as_ref() {
        record_shutdown_lighter_fills(sink, &settled_lighter, now_ms);
    }
}

async fn verify_round_once(
    ctx: &mut LiveExecCtx<'_>,
    outcome: &mut FlattenOutcome,
    verify_ms: u64,
) -> (Decimal, Decimal) {
    let handles = ctx.handles;
    let (open_arc_res, open_lt_res, arc_pos_res, lt_pos_res) = tokio::join!(
        handles.arc_info.complete_market_open_orders(
            &handles.arc_account,
            handles.arc_market.market_id,
            500,
        ),
        handles
            .lt_ws
            .lighter_open_orders_ws_or_rest(ctx.lighter_trading, verify_ms),
        handles.arc_info.positions(&handles.arc_account),
        handles
            .lt_ws
            .lighter_position_ws_or_rest(ctx.lighter_trading, verify_ms),
    );
    let arc_inv = arc_pos_res
        .as_ref()
        .ok()
        .map(|m| parse_arcus_position(m, handles.arc_market.market_id));
    reconcile_pending_reservations(
        ctx,
        verify_ms,
        open_lt_res.as_deref().ok(),
        lt_pos_res.as_ref().ok(),
        open_arc_res.as_deref().ok(),
        arc_inv,
    )
    .await;

    let owned_cois = collect_owned_cois(ctx.active_reservations, ctx);
    match &open_arc_res {
        Ok(open_arc) => {
            outcome.unresolved_venue_open_orders +=
                super::lease_recovery::count_arcus_open_orders_for_market(
                    open_arc,
                    handles.arc_market.market_id,
                );
        }
        Err(err) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(error = %err, "Arcus open orders shutdown verification failed");
        }
    }
    match &open_lt_res {
        Ok(open_lt) => {
            let owned_cnt = open_lt
                .iter()
                .filter(|o| o.client_order_index > 0 && owned_cois.contains(&o.client_order_index))
                .count();
            outcome.unresolved_venue_open_orders += owned_cnt;
        }
        Err(err) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(error = %err, "Lighter open orders shutdown verification failed");
        }
    }

    let e_tol = flat_tol_for_step(handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(handles.constraints.lighter_step_size());
    match (arc_pos_res, lt_pos_res) {
        (Ok(arc_map), Ok(lt_ev)) => {
            let inv_a = parse_arcus_position(&arc_map, handles.arc_market.market_id);
            let inv_l = lt_ev.position;
            if inv_a.abs() > e_tol || inv_l.abs() > l_tol {
                outcome.residual_non_flat = true;
            }
            match ctx.watermark_guard.accept_refresh_with_positions(
                verify_ms,
                Some(inv_a),
                lt_ev.transaction_time,
                !ctx.active_reservations.is_empty(),
            ) {
                RefreshDecision::Accept { .. } => {
                    ctx.handles
                        .lighter_tracker
                        .force_sync_position(inv_l.to_f64().unwrap_or(0.0));
                    ctx.engine
                        .reconcile_positions(inv_a, inv_l, verify_ms, verify_ms, verify_ms);
                }
                rejected => {
                    outcome.venue_verify_errors += 1;
                    outcome.residual_non_flat = true;
                    tracing::error!(
                        ?rejected,
                        verify_ms,
                        lt_tx_time = ?lt_ev.transaction_time,
                        "shutdown venue snapshot rejected by watermark guard"
                    );
                }
            }
            (inv_a, inv_l)
        }
        (ar, lr) => {
            outcome.venue_verify_errors += 1;
            tracing::error!(
                arc_err = ?ar.err(),
                lt_err = ?lr.err(),
                "venue position shutdown verification failed"
            );
            (ctx.engine.inv_entropy(), ctx.engine.inv_lighter())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_shutdown(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    session_epoch: u16,
    last_ref_px: f64,
    loop_res: Result<&'static str>,
) -> Result<()> {
    let mut cancel_errors = 0_usize;
    let handles = ctx.handles;
    if let Some(ref arc_trading) = handles.arc_trading
        && let Err(err) = arc_trading
            .cancel_all_acknowledged(Some(handles.arc_market.market_id))
            .await
    {
        cancel_errors += 1;
        tracing::error!(error = %err, "Arcus cancel_all_acknowledged error during shutdown");
    }
    let cancel_ms = ctx.clock.now_unix_ms();
    let owned_cois = collect_owned_cois(ctx.active_reservations, ctx);
    match handles
        .lt_ws
        .lighter_open_orders_ws_or_rest(ctx.lighter_trading, cancel_ms)
        .await
    {
        Ok(lt_open) => {
            let owned_orders: Vec<_> = lt_open
                .into_iter()
                .filter(|o| o.client_order_index > 0 && owned_cois.contains(&o.client_order_index))
                .collect();
            if !owned_orders.is_empty()
                && let Err(err) = handles
                    .lt_ws
                    .cancel_lighter_orders_ws_or_rest(ctx.lighter_trading, &owned_orders, cancel_ms)
                    .await
            {
                cancel_errors += 1;
                tracing::error!(error = %err, "Lighter cancel owned orders error during shutdown");
            }
        }
        Err(err) => {
            cancel_errors += 1;
            tracing::error!(error = %err, "Lighter open orders enumerate error during shutdown");
        }
    }

    let mut state = (ctx, cancel_ms);
    let mut pre_outcome = poll_with_ctx_until_settled(
        &mut state,
        SHUTDOWN_VERIFY_POLLS,
        SHUTDOWN_VERIFY_POLL_STEP,
        |(c, ms), attempt| {
            Box::pin(async move {
                if attempt > 0 {
                    *ms = c.clock.now_unix_ms().max(*ms);
                }
                let mut r = FlattenOutcome {
                    cancel_errors,
                    ..FlattenOutcome::default()
                };
                let _ = verify_round_once(c, &mut r, *ms).await;
                r
            })
        },
        |(c, _), r| {
            r.venue_verify_errors == 0
                && r.unresolved_venue_open_orders == 0
                && c.active_reservations.is_empty()
        },
    )
    .await;
    pre_outcome.cancel_errors = cancel_errors;

    let (ctx, settle_ms) = state;
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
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

    let mut flatten_ref_px = last_ref_px;
    let mut final_outcome = pre_outcome.clone();
    let ctx = if need_arc || need_lt {
        let (arc_book_opt, lt_book_opt) = fetch_fresh_books_for_shutdown(
            shm_feed,
            ctx.handles,
            cfg,
            settle_ms,
            need_arc,
            need_lt,
            ctx.clock,
        )
        .await;
        let arc_b = match arc_book_opt {
            Some(Ok(b)) => Some(b),
            Some(Err(err)) => {
                final_outcome.flatten_errors += 1;
                final_outcome.residual_non_flat = true;
                tracing::error!(error = %err, "Arcus shutdown BBO fetch failed");
                None
            }
            None => None,
        };
        let lt_b = match lt_book_opt {
            Some(Ok(b)) => Some(b),
            Some(Err(err)) => {
                final_outcome.flatten_errors += 1;
                final_outcome.residual_non_flat = true;
                tracing::error!(error = %err, "Lighter shutdown BBO fetch failed");
                None
            }
            None => None,
        };
        if let Some(mid) = arc_b
            .as_ref()
            .or(lt_b.as_ref())
            .and_then(|b| ((b.bid_px + b.ask_px) / Decimal::from(2)).to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            flatten_ref_px = mid;
        }
        flatten_residual_positions_live(
            ctx,
            cfg,
            arc_b.as_ref(),
            lt_b.as_ref(),
            settle_ms,
            &mut final_outcome,
        )
        .await;
        let ferr = final_outcome.flatten_errors;
        let mut post_state = (ctx, settle_ms);
        final_outcome = poll_with_ctx_until_settled(
            &mut post_state,
            POST_FLATTEN_VERIFY_POLLS,
            SHUTDOWN_VERIFY_POLL_STEP,
            |(c, ms), attempt| {
                Box::pin(async move {
                    if attempt > 0 {
                        *ms = c.clock.now_unix_ms().max(*ms);
                    }
                    let mut r = FlattenOutcome {
                        cancel_errors,
                        flatten_errors: ferr,
                        ..FlattenOutcome::default()
                    };
                    let _ = verify_round_once(c, &mut r, *ms).await;
                    r
                })
            },
            |(c, _), r| {
                !r.residual_non_flat
                    && r.venue_verify_errors == 0
                    && r.unresolved_venue_open_orders == 0
                    && c.active_reservations.is_empty()
            },
        )
        .await;
        final_outcome.cancel_errors = cancel_errors;
        final_outcome.flatten_errors = ferr;
        post_state.0
    } else {
        ctx
    };

    let is_flat_now =
        ctx.engine.inv_entropy().abs() <= e_tol && ctx.engine.inv_lighter().abs() <= l_tol;
    let ledger_px = if is_flat_now { 0.0 } else { flatten_ref_px };
    sync_portfolio_ledger(portfolio, ctx.engine, ledger_px, ctx.clock.now_unix_ms());

    let rem = (ctx.engine.oms().active_order_count() + ctx.active_reservations.len())
        .max(ctx.journal.unresolved_count());
    let clean_flat = can_write_clean_shutdown(
        ctx.engine.inv_entropy(),
        ctx.engine.inv_lighter(),
        rem,
        Some(&final_outcome),
    );
    if clean_flat
        && let Some(ref arc_trading) = ctx.handles.arc_trading
        && let Err(err) = arc_trading
            .schedule_cancel(Some(ctx.handles.arc_market.market_id), None)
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
            let reason = format!("{other} (clean_flat={clean_flat}, outcome={final_outcome:?})");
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
