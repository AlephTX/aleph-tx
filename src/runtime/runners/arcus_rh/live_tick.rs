use super::fills::{
    CancelBudgetRef, FillsSyncCtx, PollFillsReq, WsEventCtx, handle_cancel_rpc_outcome,
    poll_arcus_fills_paginated, try_nonblocking_cost_breaker_eval,
};
use super::live::LiveCanaryRuntime;
use super::live_ops::{
    CanaryLoopOptions, HedgeOrderSpec, HedgeVerifyCtx, HedgeVerifyState, LeaseRecoveryCtx,
    PretradeRiskParams, pretrade_risk_input_with_ref_px, recover_cancel_lease,
    verify_rh_hedge_fill,
};
use super::reconcile::{handle_private_ws_event, reconcile_pending_maker_orders};
use super::venues::CanaryVenueApi;
use super::{
    bail_if_rate_limited, classify_rate_limit_error, decimal_from_f64_exact,
    quantize_rh_hedge_params,
};
use crate::daily_loss::utc_day_from_ms;
use crate::exchanges::arcus::{ExecutionError, private_ws::PrivateWsEvent};
use crate::execution::ExecutionJournal;
use crate::order_budget::{ARCUS_IP_WEIGHT_ACCOUNT, ARCUS_IP_WEIGHT_POSITIONS, OrderIntentClass};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent, decimal_to_price_ticks,
    decimal_to_size_lots, dispatch_journaled_with_transport_outcome_async, price_ticks_to_decimal,
    size_lots_to_decimal,
};
use crate::strategy::arcus_rh_turnover::{
    ARCUS_JOURNAL_VENUE, ArcusRhTurnoverConfig, BookStepActions, HaltReason,
    LIGHTER_RH_JOURNAL_VENUE, MakerPlaceSubmit, OrderSide, QuoteActionKind,
    TurnoverIntentOpenInput, format_arcus_client_id, turnover_intent_accepted_record,
    turnover_intent_not_sent_record, turnover_intent_open_record,
};
use aleph_domain::{Bps, Clock, JournalNs, LatencyTrace, VenueId, VenueMarketId};
use aleph_exec::{ExecutionIntentKind, OmsSide, OmsTimeInForce};
use anyhow::{Context, Result, bail};
use rust_decimal::prelude::ToPrimitive;

pub(crate) struct TickContext<'a, C: Clock + 'static> {
    pub(crate) cfg: &'a ArcusRhTurnoverConfig,
    pub(crate) api: &'a dyn CanaryVenueApi,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) opts: &'a CanaryLoopOptions,
    pub(crate) clock: &'a C,
    pub(crate) session_epoch: u16,
    pub(crate) rh_journal_market_id: u32,
    pub(crate) max_skew_us: u64,
    pub(crate) started_mono_ns: u64,
}

pub(crate) async fn maintain_cancel_lease<C: Clock + 'static>(
    rt: &mut LiveCanaryRuntime<C>,
    tctx: &mut TickContext<'_, C>,
) -> Result<()> {
    let lease_mono = clock_to_monotonic_instant(tctx.clock);
    if tctx.cfg.require_arcus_cancel_lease && rt.lease.needs_renewal(lease_mono) {
        match tctx.api.arcus_renew_cancel_lease(&mut rt.lease).await {
            Ok(()) => rt.arcus_budget.record_schedule_cancel(),
            Err(err) => {
                rt.arcus_budget.record_schedule_cancel();
                bail_if_rate_limited(
                    &err,
                    Some(&mut rt.arcus_budget.ip_read),
                    None,
                    &mut rt.engine,
                    tctx.clock.now_unix_ms(),
                    "Arcus schedule_cancel renewal",
                )?;
            }
        }
    }
    if tctx.cfg.require_arcus_cancel_lease
        && rt
            .lease
            .requires_reconciliation(clock_to_monotonic_instant(tctx.clock))
    {
        rt.arcus_budget.record_cancel_all();
        let mut lctx = LeaseRecoveryCtx {
            api: tctx.api,
            cfg: tctx.cfg,
            ip_bucket: &mut rt.arcus_budget.ip_read,
            rh_budget: &mut rt.rh_budget,
            engine: &mut rt.engine,
            oms: &mut rt.oms,
            journal: tctx.journal,
            daily_loss: &mut rt.daily_loss,
            cursor: &mut rt.cursor,
            prev_rh_tx_time: &mut rt.prev_rh_tx_time,
            observed_dual_eq: &mut rt.observed_dual_eq,
            pnl_at_last_refresh: &mut rt.pnl_at_last_refresh,
        };
        rt.lease = recover_cancel_lease(&mut lctx, tctx.clock).await?;
        rt.arcus_budget.record_schedule_cancel();
        rt.prev_rh_pos = rt.engine.metrics().rh_confirmed_pos;
        rt.rh_unverified_zero_fill_pending = false;
        rt.rh_zero_fill_recheck_at_ms = None;
    }
    Ok(())
}

pub(crate) async fn sync_ws_and_rest_fills<C: Clock + 'static>(
    rt: &mut LiveCanaryRuntime<C>,
    tctx: &mut TickContext<'_, C>,
    ws_rx: Option<&mut tokio::sync::mpsc::Receiver<PrivateWsEvent>>,
) -> Result<()> {
    let has_ws = ws_rx.is_some();
    if let Some(rx) = ws_rx {
        while let Ok(ev) = rx.try_recv() {
            let ev_now_ms = tctx.clock.now_unix_ms();
            let mut wctx = WsEventCtx {
                api: tctx.api,
                arcus_budget: &mut rt.arcus_budget,
                engine: &mut rt.engine,
                oms: &mut rt.oms,
                journal: tctx.journal,
                cursor: &mut rt.cursor,
                ws_state: &mut rt.ws_state,
            };
            handle_private_ws_event(&mut wctx, ev, ev_now_ms, tctx.max_skew_us, tctx.clock).await?;
        }
    }

    let loop_now_ms = tctx.clock.now_unix_ms();
    let mut tick_fills_complete = false;
    if rt.ws_state.needs_fill_backfill {
        let req = PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: rt.ws_state.disconnect_watermark_us,
        };
        let mut fctx = FillsSyncCtx {
            api: tctx.api,
            ip_bucket: &mut rt.arcus_budget.ip_read,
            engine: &mut rt.engine,
            oms: &mut rt.oms,
            journal: tctx.journal,
            cursor: &mut rt.cursor,
        };
        let polled = poll_arcus_fills_paginated(&mut fctx, loop_now_ms, req, tctx.clock).await?;
        rt.ws_state
            .record_backfill(polled, loop_now_ms, &mut rt.engine)?;
        if polled.is_complete() {
            tick_fills_complete = true;
            rt.ws_state.needs_fill_backfill = false;
            rt.ws_state.disconnect_watermark_us = None;
            rt.ws_state.try_mark_healthy(has_ws);
        }
    } else if !rt.ws_state.healthy {
        let req = PollFillsReq {
            force_poll: false,
            min_interval_ms: tctx.opts.fills_min_interval_ms,
            from_us_override: None,
        };
        let mut fctx = FillsSyncCtx {
            api: tctx.api,
            ip_bucket: &mut rt.arcus_budget.ip_read,
            engine: &mut rt.engine,
            oms: &mut rt.oms,
            journal: tctx.journal,
            cursor: &mut rt.cursor,
        };
        let polled = poll_arcus_fills_paginated(&mut fctx, loop_now_ms, req, tctx.clock).await?;
        tick_fills_complete = polled.is_complete();
    }

    if let Some((venue_pos, _seq, recv_ms, is_snap)) = rt.ws_state.pending_pos_check {
        let pos_tol = (tctx.cfg.lot_size * 0.25).max(1e-6);
        if (venue_pos - rt.engine.metrics().arc_confirmed_pos).abs() <= pos_tol {
            rt.ws_state.clear_position_check();
        } else {
            rt.ws_state.position_mismatch_active = true;
            if is_snap || loop_now_ms.saturating_sub(recv_ms) >= 150 {
                if !tick_fills_complete {
                    let backfill_from = rt.ws_state.disconnect_watermark_us.unwrap_or_else(|| {
                        rt.cursor.last_fill_ts_us.saturating_sub(tctx.max_skew_us)
                    });
                    let req = PollFillsReq {
                        force_poll: true,
                        min_interval_ms: 0,
                        from_us_override: Some(backfill_from),
                    };
                    let mut fctx = FillsSyncCtx {
                        api: tctx.api,
                        ip_bucket: &mut rt.arcus_budget.ip_read,
                        engine: &mut rt.engine,
                        oms: &mut rt.oms,
                        journal: tctx.journal,
                        cursor: &mut rt.cursor,
                    };
                    let polled =
                        poll_arcus_fills_paginated(&mut fctx, loop_now_ms, req, tctx.clock).await?;
                    rt.ws_state
                        .record_backfill(polled, loop_now_ms, &mut rt.engine)?;
                    tick_fills_complete = polled.is_complete();
                }
                if (venue_pos - rt.engine.metrics().arc_confirmed_pos).abs() <= pos_tol {
                    rt.ws_state.clear_position_check();
                } else if tick_fills_complete
                    && rt
                        .arcus_budget
                        .ip_read
                        .try_acquire(loop_now_ms, ARCUS_IP_WEIGHT_POSITIONS)
                        .is_allowed()
                {
                    let rest_pos = match tctx.api.arcus_positions().await {
                        Ok(p) => {
                            rt.arcus_budget.ip_read.record_success();
                            p
                        }
                        Err(err) => {
                            bail_if_rate_limited(
                                &err,
                                Some(&mut rt.arcus_budget.ip_read),
                                None,
                                &mut rt.engine,
                                tctx.clock.now_unix_ms(),
                                "Arcus /v1/positions invariant check",
                            )?;
                            return Err(err);
                        }
                    };
                    if (rest_pos - rt.engine.metrics().arc_confirmed_pos).abs() > pos_tol {
                        rt.engine.latch_external_halt();
                        bail!(
                            "Arcus position drift detected: ws={venue_pos}, rest={rest_pos}, engine={}",
                            rt.engine.metrics().arc_confirmed_pos
                        );
                    }
                    rt.ws_state.clear_position_check();
                }
            }
        }
    }

    {
        let mut fctx = FillsSyncCtx {
            api: tctx.api,
            ip_bucket: &mut rt.arcus_budget.ip_read,
            engine: &mut rt.engine,
            oms: &mut rt.oms,
            journal: tctx.journal,
            cursor: &mut rt.cursor,
        };
        reconcile_pending_maker_orders(
            &mut fctx,
            rt.ws_state.healthy,
            loop_now_ms,
            tctx.max_skew_us,
            tctx.clock,
        )
        .await?;
    }
    let finished_seqs: Vec<u64> = rt
        .active_reservations
        .iter()
        .filter(|(seq, disp)| {
            rt.oms.get(**seq).is_none() && !tctx.journal.is_unresolved(&disp.client_id)
        })
        .map(|(seq, _)| *seq)
        .collect();
    for seq in finished_seqs {
        if let Some(disp) = rt.active_reservations.remove(&seq) {
            let _ = disp.release_terminal("arcus_alo_terminal");
        }
    }

    if loop_now_ms.saturating_sub(rt.last_cost_breaker_eval_ms)
        >= tctx.cfg.cost_breaker_eval_interval_ms
    {
        let mut fctx = FillsSyncCtx {
            api: tctx.api,
            ip_bucket: &mut rt.arcus_budget.ip_read,
            engine: &mut rt.engine,
            oms: &mut rt.oms,
            journal: tctx.journal,
            cursor: &mut rt.cursor,
        };
        let _ = try_nonblocking_cost_breaker_eval(
            &mut fctx,
            &mut rt.last_cost_breaker_eval_ms,
            loop_now_ms,
            tctx.clock,
        )
        .await?;
    }
    rt.engine
        .enforce_cost_breaker_freshness(loop_now_ms, rt.last_cost_breaker_eval_ms);
    Ok(())
}

pub(crate) async fn refresh_valuation_and_daily_loss<C: Clock + 'static>(
    rt: &mut LiveCanaryRuntime<C>,
    tctx: &mut TickContext<'_, C>,
    now_ms: u64,
    outer_daily_loss_err: &mut Option<anyhow::Error>,
) -> Result<()> {
    if now_ms.saturating_sub(rt.last_valuation_ms) >= tctx.opts.valuation_refresh_interval_ms
        && rt
            .rh_budget
            .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 2)
            .is_allowed()
        && rt
            .arcus_budget
            .ip_read
            .try_acquire(now_ms, ARCUS_IP_WEIGHT_ACCOUNT)
            .is_allowed()
    {
        rt.last_valuation_ms = now_ms;
        let arc_eq = match tctx.api.arcus_account_equity().await {
            Ok(e) => e,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(&mut rt.arcus_budget.ip_read),
                    None,
                    &mut rt.engine,
                    tctx.clock.now_unix_ms(),
                    "Arcus account valuation",
                )?;
                return Err(err);
            }
        };
        rt.rh_budget.record_dispatch(now_ms, 2);
        let rh_snap = match tctx.api.rh_position_and_equity(true).await {
            Ok(s) => s,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(&mut rt.rh_budget),
                    &mut rt.engine,
                    tctx.clock.now_unix_ms(),
                    "Lighter-RH account valuation",
                )?;
                return Err(err);
            }
        };
        let rh_tol = (tctx.cfg.lot_size * 0.25).max(1e-6);
        let rh_engine_pos = rt.engine.metrics().rh_confirmed_pos;
        if (rh_snap.position - rh_engine_pos).abs() > rh_tol {
            rt.engine.latch_external_halt();
            bail!(
                "Lighter-RH position drift detected: venue={}, engine={rh_engine_pos}",
                rh_snap.position
            );
        }
        if let Some(ts) = rh_snap.transaction_time {
            rt.prev_rh_tx_time = Some(rt.prev_rh_tx_time.map_or(ts, |p| p.max(ts)));
        }
        rt.rh_unverified_zero_fill_pending = false;
        rt.rh_zero_fill_recheck_at_ms = None;
        if let Some(rh_eq) = rh_snap.equity_usd {
            rt.observed_dual_eq = arc_eq + rh_eq;
            rt.pnl_at_last_refresh = rt.engine.total_equity_pnl_usd();
        }
    }

    if rt.rh_unverified_zero_fill_pending
        && rt.rh_zero_fill_recheck_at_ms.is_some_and(|t| now_ms >= t)
        && rt.rh_budget.admit_within_hard_cap(now_ms, 1).is_allowed()
    {
        rt.rh_budget.record_dispatch(now_ms, 1);
        let snap = match tctx.api.rh_position_and_equity(false).await {
            Ok(s) => {
                rt.rh_budget.record_success();
                s
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(&mut rt.rh_budget),
                    &mut rt.engine,
                    tctx.clock.now_unix_ms(),
                    "Lighter-RH zero-fill recheck",
                )?;
                return Err(err);
            }
        };
        let rh_tol = (tctx.cfg.lot_size * 0.25).max(1e-6);
        if (snap.position - rt.prev_rh_pos).abs() > rh_tol {
            rt.engine.latch_external_halt();
            bail!(
                "Lighter-RH delayed zero-fill check detected late fill: expected {}, venue {}",
                rt.prev_rh_pos,
                snap.position
            );
        }
        if let Some(ts) = snap.transaction_time {
            rt.prev_rh_tx_time = Some(rt.prev_rh_tx_time.map_or(ts, |p| p.max(ts)));
        }
        rt.rh_unverified_zero_fill_pending = false;
        rt.rh_zero_fill_recheck_at_ms = None;
    }

    if outer_daily_loss_err.is_none() {
        let unified_eq =
            rt.observed_dual_eq + (rt.engine.total_equity_pnl_usd() - rt.pnl_at_last_refresh);
        if let Err(err) = rt.daily_loss.check(unified_eq, utc_day_from_ms(now_ms)) {
            rt.engine.latch_halt(HaltReason::DailyLossLimit);
            *outer_daily_loss_err = Some(err);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) async fn dispatch_step_actions<C: Clock + 'static>(
    rt: &mut LiveCanaryRuntime<C>,
    tctx: &mut TickContext<'_, C>,
    step: BookStepActions,
    now_ms: u64,
    daily_loss_breached: bool,
) -> Result<()> {
    dispatch_step_actions_with_ref_px(rt, tctx, step, now_ms, daily_loss_breached, 1.0).await
}

pub(crate) async fn dispatch_step_actions_with_ref_px<C: Clock + 'static>(
    rt: &mut LiveCanaryRuntime<C>,
    tctx: &mut TickContext<'_, C>,
    step: BookStepActions,
    now_ms: u64,
    daily_loss_breached: bool,
    ref_px: f64,
) -> Result<()> {
    if let Some(dispatch) = step.hedge_dispatch {
        let intent_id = format!("rh-{:04x}-{:012x}", tctx.session_epoch, dispatch.hedge_id);
        let (qty, px) = match quantize_rh_hedge_params(
            dispatch.qty,
            dispatch.limit_price,
            tctx.cfg.lot_size,
            tctx.cfg.tick_size,
            dispatch.side,
        ) {
            Ok((qty_dec, px_dec)) => (
                qty_dec.to_f64().context("RH hedge qty overflow")?,
                px_dec.to_f64().context("RH hedge price overflow")?,
            ),
            Err(err) => {
                rt.engine.latch_external_halt();
                return Err(err).context("failed to quantize Lighter-RH hedge order");
            }
        };
        if qty + 1e-12 < tctx.cfg.min_order_size || qty <= 0.0 {
            rt.engine.latch_external_halt();
            bail!(
                "refusing Lighter-RH hedge {} of {} (lot-rounded {qty}) below min_order_size {}",
                dispatch.hedge_id,
                dispatch.qty,
                tctx.cfg.min_order_size
            );
        }
        tctx.journal
            .append(&turnover_intent_open_record(TurnoverIntentOpenInput {
                intent_id: &intent_id,
                venue: LIGHTER_RH_JOURNAL_VENUE,
                market_id: tctx.rh_journal_market_id,
                kind: "lighter_rh_ioc_hedge",
                side: dispatch.side,
                qty,
                price: px,
                journal_ms: tctx.clock.now_unix_ms(),
            })?)?;
        let mut hctx = HedgeVerifyCtx {
            api: tctx.api,
            cfg: tctx.cfg,
            rh_budget: &mut rt.rh_budget,
            engine: &mut rt.engine,
            journal: tctx.journal,
            gateway: Some(&rt.gateway),
            opts: tctx.opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut rt.prev_rh_pos,
            prev_rh_tx_time: &mut rt.prev_rh_tx_time,
            rh_unverified_zero_fill_pending: &mut rt.rh_unverified_zero_fill_pending,
            rh_zero_fill_recheck_at_ms: &mut rt.rh_zero_fill_recheck_at_ms,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch,
                qty,
                px,
                intent_id,
            },
            &mut hstate,
            tctx.clock,
        )
        .await?;
    }

    let rh_ws_blocked = tctx.api.rh_drain_ws_entry_blocked(now_ms).await;
    rt.last_rh_ws_blocked = rh_ws_blocked;
    let lease_ok = !tctx.cfg.require_arcus_cancel_lease
        || rt
            .lease
            .allows_new_exposure(clock_to_monotonic_instant(tctx.clock));
    for act in step.quote_slice().iter().flatten() {
        match *act {
            QuoteActionKind::Cancel { side: _, order_seq } => {
                let Some(ord) = rt
                    .oms
                    .request_cancel(order_seq, tctx.clock.now_unix_ms())
                    .cloned()
                else {
                    continue;
                };
                let mut trace = LatencyTrace::new();
                let t_dec = tctx.clock.now_monotonic_ns();
                trace.set_strategy_decision(t_dec);
                trace.set_risk_admitted(t_dec);
                rt.arcus_budget.record_cancel_order();
                let outcome = if let Some(oid) = ord.order_id.as_deref() {
                    tctx.api.arcus_cancel_by_order_id(oid).await
                } else {
                    tctx.api.arcus_cancel_by_client_id(&ord.client_id).await
                };
                // Rate-limit and not-found classifications can also come from local error text.
                if matches!(
                    outcome,
                    crate::strategy::arcus_rh_turnover::CancelRpcOutcome::Accepted202
                        | crate::strategy::arcus_rh_turnover::CancelRpcOutcome::GatewayTerminal { .. }
                ) {
                    trace.set_venue_ack(tctx.clock.now_monotonic_ns());
                }
                rt.gateway.record_stage_trace(&trace);
                handle_cancel_rpc_outcome(
                    order_seq,
                    outcome,
                    CancelBudgetRef::ThreePool(&mut rt.arcus_budget),
                    &mut rt.engine,
                    &mut rt.oms,
                    tctx.clock.now_unix_ms(),
                    "Arcus cancel",
                )?;
            }
            QuoteActionKind::PlacePostOnly {
                side,
                price,
                qty,
                order_seq,
            } => {
                let arc_pos_now = rt.engine.metrics().arc_confirmed_pos;
                let is_reducing = (arc_pos_now > 1e-9 && side == OrderSide::Sell)
                    || (arc_pos_now < -1e-9 && side == OrderSide::Buy);
                let intent_class = if is_reducing {
                    OrderIntentClass::ReduceOnlyExit
                } else {
                    OrderIntentClass::RiskIncreasingEntry
                };
                let arc_ws_unhealthy = rt.ws_state.ws_configured && !rt.ws_state.healthy;
                let ws_blocks_entry = !is_reducing
                    && (rt.ws_state.needs_fill_backfill
                        || rt.ws_state.position_mismatch_active
                        || arc_ws_unhealthy
                        || rh_ws_blocked);
                let arc_order_ok = rt
                    .arcus_budget
                    .admit_order_write(now_ms, intent_class)
                    .is_allowed();
                let rh_entry_ok = rt.rh_budget.admit(now_ms, intent_class, 3).is_allowed();
                let since_start_ns = tctx
                    .clock
                    .now_monotonic_ns()
                    .0
                    .saturating_sub(tctx.started_mono_ns);
                let pretrade_input = pretrade_risk_input_with_ref_px(
                    &rt.engine,
                    &PretradeRiskParams {
                        is_reducing,
                        side,
                        price,
                        since_start_ns,
                        daily_loss_breached: daily_loss_breached || rt.daily_loss.brake_tier() >= 4,
                        dms_valid: lease_ok,
                        rate_budget_allowed: arc_order_ok && rh_entry_ok,
                        ws_recovery_active: ws_blocks_entry,
                    },
                    ref_px,
                    &mut rt.pretrade,
                );
                let pretrade_ok = rt.pretrade.evaluate(&pretrade_input).is_allowed();
                if !lease_ok
                    || ws_blocks_entry
                    || !arc_order_ok
                    || !rh_entry_ok
                    || !pretrade_ok
                    || rt.arcus_budget.ip_read.is_halted()
                {
                    if !is_reducing && rh_ws_blocked {
                        rt.quotes_blocked_rh_ws = rt.quotes_blocked_rh_ws.saturating_add(1);
                    } else {
                        rt.quotes_blocked_other = rt.quotes_blocked_other.saturating_add(1);
                    }
                    if now_ms.saturating_sub(rt.last_block_warn_ms) >= 30_000 {
                        rt.last_block_warn_ms = now_ms;
                        tracing::warn!(
                            ?side,
                            is_reducing,
                            lease_ok,
                            arc_backfill = rt.ws_state.needs_fill_backfill,
                            arc_ws_unhealthy,
                            arc_pos_mismatch = rt.ws_state.position_mismatch_active,
                            rh_ws_blocked,
                            arc_order_ok,
                            rh_entry_ok,
                            pretrade_ok,
                            ip_halted = rt.arcus_budget.ip_read.is_halted(),
                            "Arcus PlacePostOnly blocked by live risk/WS gate"
                        );
                    }
                    rt.engine
                        .on_cancel_ack(tctx.clock.now_unix_ms(), side, Some(order_seq))?;
                    continue;
                }
                let cid = format_arcus_client_id(tctx.session_epoch, order_seq)?;
                let intent_id = cid.clone();
                let qty_dec = decimal_from_f64_exact(qty)?;
                let px_dec = decimal_from_f64_exact(price)?;
                let tick_dec = decimal_from_f64_exact(tctx.cfg.tick_size)?;
                let lot_dec = decimal_from_f64_exact(tctx.cfg.lot_size)?;
                let price_ticks =
                    decimal_to_price_ticks(px_dec, tick_dec, side == OrderSide::Sell)?;
                let lots = decimal_to_size_lots(qty_dec, lot_dec)?;
                let exec_px_dec = price_ticks_to_decimal(price_ticks, tick_dec)?;
                let exec_qty_dec = size_lots_to_decimal(lots, lot_dec)?;
                let exec_qty_f64 = exec_qty_dec.to_f64().context("Arcus ALO qty overflow")?;
                let exec_px_f64 = exec_px_dec.to_f64().context("Arcus ALO price overflow")?;
                let mut trace = LatencyTrace::new();
                let t_dec = tctx.clock.now_monotonic_ns();
                trace.set_strategy_decision(t_dec);
                trace.set_risk_admitted(t_dec);
                let rel_clock = RelativeMonotonicClock::new(tctx.clock, tctx.started_mono_ns);
                let intent_kind = if is_reducing {
                    ExecutionIntentKind::ReduceOnlyExit
                } else {
                    ExecutionIntentKind::RiskIncreasingEntry
                };
                let reserved = match build_and_reserve_intent(
                    TypestateDraftParams {
                        client_id: cid.clone(),
                        venue_id: VenueId::ARCUS,
                        market_id: VenueMarketId(u32::from(tctx.api.arcus_market_id())),
                        side: match side {
                            OrderSide::Buy => OmsSide::Buy,
                            OrderSide::Sell => OmsSide::Sell,
                        },
                        time_in_force: OmsTimeInForce::Alo,
                        reduce_only: is_reducing,
                        price_ticks,
                        lots,
                        tick_size: tick_dec,
                        lot_size: lot_dec,
                        slippage_bps: Bps::ZERO,
                        intent_kind,
                        projected_exposure_usd: pretrade_input.projected_exposure_usd,
                        daily_loss_breached: pretrade_input.daily_loss_breached,
                        dms_valid: pretrade_input.dms_valid,
                        rate_budget_allowed: pretrade_input.rate_budget_allowed,
                        trace,
                    },
                    &mut rt.pretrade,
                    &rt.exposure_ledger,
                    &rel_clock,
                ) {
                    Ok(r) => r,
                    Err((_cancelled, block_reason)) => {
                        rt.quotes_blocked_other = rt.quotes_blocked_other.saturating_add(1);
                        if now_ms.saturating_sub(rt.last_block_warn_ms) >= 30_000 {
                            rt.last_block_warn_ms = now_ms;
                            tracing::warn!(
                                ?side,
                                is_reducing,
                                ?block_reason,
                                "Arcus PlacePostOnly blocked by PreTradeRiskPipeline"
                            );
                        }
                        rt.engine
                            .on_cancel_ack(tctx.clock.now_unix_ms(), side, Some(order_seq))?;
                        continue;
                    }
                };
                let journal_ms = tctx.clock.now_unix_ms();
                let open_rec = turnover_intent_open_record(TurnoverIntentOpenInput {
                    intent_id: &intent_id,
                    venue: ARCUS_JOURNAL_VENUE,
                    market_id: u32::from(tctx.api.arcus_market_id()),
                    kind: "arcus_alo_maker",
                    side,
                    qty: exec_qty_f64,
                    price: exec_px_f64,
                    journal_ms,
                })?;
                let journaled = reserved
                    .journal_with(JournalNs(tctx.clock.now_unix_ns()), |_| {
                        tctx.journal.append(&open_rec)
                    })
                    .map_err(|(_cancelled, err)| err)?;
                rt.oms.on_place_submit(MakerPlaceSubmit {
                    order_seq,
                    side,
                    client_id: cid.clone(),
                    intent_id: intent_id.clone(),
                    price: exec_px_f64,
                    qty: exec_qty_f64,
                    now_ms: journal_ms,
                });
                let mut trace = LatencyTrace::new();
                trace.set_strategy_decision(t_dec);
                trace.set_risk_admitted(t_dec);
                rt.arcus_budget.record_order_write();
                let (dispatched, dispatch_res) = dispatch_journaled_with_transport_outcome_async(
                    journaled,
                    Some(&rt.gateway),
                    &mut trace,
                    tctx.clock,
                    tctx.api
                        .arcus_place_alo(side, exec_qty_dec, exec_px_dec, is_reducing, &cid),
                )
                .await;
                match dispatch_res {
                    Ok(r)
                        if (r.http_status == 202 || r.http_status == 200)
                            && r.rejection_reason.is_none() =>
                    {
                        rt.quotes_submitted_total = rt.quotes_submitted_total.saturating_add(1);
                        rt.active_reservations.insert(order_seq, dispatched);
                        rt.oms.on_place_receipt(
                            order_seq,
                            r.http_status,
                            r.order_id.clone(),
                            &r.status,
                        );
                        tctx.journal.append(&turnover_intent_accepted_record(
                            &intent_id,
                            r.order_id,
                            r.http_status,
                            r.status,
                            tctx.clock.now_unix_ms(),
                        )?)?;
                    }
                    Ok(r) => {
                        let _ = dispatched.release_terminal("arcus_alo_rejected");
                        rt.oms.on_place_rejected(order_seq);
                        tctx.journal.append(&turnover_intent_not_sent_record(
                            &intent_id,
                            r.rejection_reason.unwrap_or(r.status),
                            tctx.clock.now_unix_ms(),
                        )?)?;
                        rt.engine
                            .on_cancel_ack(tctx.clock.now_unix_ms(), side, Some(order_seq))?;
                    }
                    Err(err) => {
                        let definite_not_sent = matches!(
                            err.downcast_ref::<ExecutionError>(),
                            Some(
                                ExecutionError::Rejected { .. }
                                    | ExecutionError::TransmissionFailed { .. }
                            )
                        );
                        if definite_not_sent {
                            let _ = dispatched.release_terminal("arcus_alo_not_sent");
                        } else {
                            rt.active_reservations.insert(order_seq, dispatched);
                        }
                        if let Some(retry_after) = classify_rate_limit_error(&err) {
                            let _ = rt
                                .arcus_budget
                                .record_write_rate_limit(tctx.clock.now_unix_ms(), retry_after);
                        }
                        bail_if_rate_limited(
                            &err,
                            Some(&mut rt.arcus_budget.ip_read),
                            None,
                            &mut rt.engine,
                            tctx.clock.now_unix_ms(),
                            "Arcus place_limit",
                        )?;
                        if definite_not_sent {
                            rt.oms.on_place_rejected(order_seq);
                            tctx.journal.append(&turnover_intent_not_sent_record(
                                &intent_id,
                                err.to_string(),
                                tctx.clock.now_unix_ms(),
                            )?)?;
                            rt.engine.on_cancel_ack(
                                tctx.clock.now_unix_ms(),
                                side,
                                Some(order_seq),
                            )?;
                        } else {
                            rt.oms.request_cancel(order_seq, tctx.clock.now_unix_ms());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
