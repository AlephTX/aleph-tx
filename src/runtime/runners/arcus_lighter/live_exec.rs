use super::arcus_exec::execute_arcus_leg;
use super::shutdown::LighterStopTrace;
use super::venues::{ArcusLighterHandles, fetch_live_books, fetch_live_refresh_snapshot};
use super::{FlattenOutcome, ShmBookFeed};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::JournalNs;
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
    conservative_projected_exposure_usd, decimal_to_price_ticks, decimal_to_size_lots,
    price_ticks_to_decimal, sanitize_slippage_bps, size_lots_to_decimal,
};
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::runtime::runners::entropy_lighter::live_exec::{
    estimate_leg_fee_usd, flat_tol_for_step, journal_reserved_leg, leg_book_ref_px,
};
use crate::runtime::runners::entropy_lighter::owned_positions::OwnedPositions;
use crate::runtime::runners::entropy_lighter::reconcile_watermark::VenuePositionWatermarkGuard;
use crate::runtime::runners::entropy_lighter::telemetry::{
    OrderLatencyLog, PostFillMarkoutTracker, emit_order_latency,
};
use crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialLeg,
    SequentialLegTerminalInput,
};
use aleph_domain::{Clock, LatencyTrace, SystemClock};
use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct TrackedOrderMeta {
    pub(crate) leg: SequentialLeg,
    pub(crate) client_id: String,
    pub(crate) is_buy: bool,
    pub(crate) qty: Decimal,
    pub(crate) limit_price: Decimal,
    pub(crate) sent_at_ms: u64,
    pub(crate) before_pos: Decimal,
    pub(crate) arc_oid: Option<String>,
    pub(crate) lighter_coi: Option<i64>,
}

pub(crate) struct TrackedReservation {
    pub(crate) dispatched: aleph_exec::DispatchedOrder,
    pub(crate) meta: TrackedOrderMeta,
}

pub(crate) enum LegDispatchError {
    PreSubmit(anyhow::Error),
    Uncertain {
        err: anyhow::Error,
        meta: Box<TrackedOrderMeta>,
    },
}

pub(crate) struct LiveExecCtx<'a> {
    pub(crate) telemetry: Option<crate::telemetry_sink::basis::BasisTelemetry>,
    pub(crate) handles: &'a ArcusLighterHandles,
    pub(crate) owned: OwnedPositions,
    pub(crate) lighter_trading: &'a LighterTrading,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) engine: &'a mut SequentialBasisEngine,
    pub(crate) gateway: &'a LiveVenueGateway<SystemClock>,
    pub(crate) exposure_ledger: &'a Arc<ExposureReservationLedger>,
    pub(crate) active_reservations: &'a mut HashMap<String, TrackedReservation>,
    pub(crate) watermark_guard: &'a mut VenuePositionWatermarkGuard,
    pub(crate) started_mono_ns: u64,
    pub(crate) clock: &'a SystemClock,
}

pub(crate) struct LiveLegOrder<'a> {
    pub(crate) leg: SequentialLeg,
    pub(crate) client_id: &'a str,
    pub(crate) is_buy: bool,
    pub(crate) qty: Decimal,
    pub(crate) limit_price: Decimal,
    pub(crate) ref_px: Decimal,
    pub(crate) reduce_only: bool,
    pub(crate) intent_kind: ExecutionIntentKind,
    pub(crate) time_in_force: OmsTimeInForce,
    pub(crate) now_ms: u64,
    pub(crate) daily_loss_breached: bool,
    pub(crate) dms_valid: bool,
}

pub(crate) struct PassiveArcusMonitor<'a> {
    pub(crate) shm_feed: &'a mut Option<ShmBookFeed>,
    pub(crate) latch: &'a ShutdownLatch,
}

const LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS: u64 = 5_000_000_000;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_synced_daily_loss(
    ctx: &LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    snap_arc_eq: f64,
    snap_lt_eq: f64,
    lt_equity_fresh: bool,
    daily_loss: &mut DailyLossGuard,
    last_lt_eq: &mut f64,
    last_synced_arc_eq: &mut f64,
    last_confirm_mono_ns: &mut u64,
    now_ms: u64,
    mono_now: u64,
) -> Result<()> {
    anyhow::ensure!(
        snap_arc_eq.is_finite()
            && last_lt_eq.is_finite()
            && (!lt_equity_fresh || snap_lt_eq.is_finite()),
        "refusing daily loss check with non-finite equity snapshot"
    );
    let today = utc_day_from_ms(ctx.clock.now_unix_ms());
    if lt_equity_fresh {
        daily_loss.check(snap_arc_eq + snap_lt_eq, today)?;
        *last_lt_eq = snap_lt_eq;
        *last_synced_arc_eq = snap_arc_eq;
        return Ok(());
    }
    let provisional = snap_arc_eq + *last_lt_eq;
    if !daily_loss.would_breach(provisional, today) {
        return Ok(());
    }
    if !ctx.handles.lt_ws.waf_breaker.is_tripped()
        && mono_now.saturating_sub(*last_confirm_mono_ns) >= LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS
    {
        *last_confirm_mono_ns = mono_now;
        if let Ok(confirm) =
            fetch_live_refresh_snapshot(ctx.handles, ctx.lighter_trading, now_ms, *last_lt_eq, true)
                .await
            && confirm.lt_equity_fresh
            && confirm.arc_equity_usd.is_finite()
            && confirm.lt_equity_usd.is_finite()
        {
            daily_loss.check(confirm.arc_equity_usd + confirm.lt_equity_usd, today)?;
            *last_lt_eq = confirm.lt_equity_usd;
            *last_synced_arc_eq = confirm.arc_equity_usd;
            return Ok(());
        }
    }
    let budget_usd = daily_loss.start_equity() * cfg.daily_loss_limit_pct;
    if snap_arc_eq <= 0.0 || (*last_synced_arc_eq - snap_arc_eq) > cfg.max_notional_usd + budget_usd
    {
        daily_loss.check(provisional, today)?;
    } else {
        tracing::warn!(
            provisional,
            arc_eq = snap_arc_eq,
            last_lt_eq = *last_lt_eq,
            "provisional Arcus equity drop crossed daily loss band without fresh Lighter confirm"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_markout_post_fill(
    tracker: &mut PostFillMarkoutTracker,
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &ArcusLighterHandles,
    cfg: &EntropyLighterConfig,
    clock: &SystemClock,
    markout_path: Option<&PathBuf>,
    order_req: &LiveLegOrder<'_>,
    done_ms: u64,
    filled_qty: Decimal,
    avg_px: Decimal,
    prev_books: (NormalizedLegBook, NormalizedLegBook),
) -> (NormalizedLegBook, NormalizedLegBook) {
    tracker.record_if_filled(
        cfg,
        order_req.client_id,
        order_req.leg,
        order_req.is_buy,
        order_req.reduce_only,
        done_ms,
        filled_qty,
        avg_px,
        &prev_books.0,
        &prev_books.1,
        markout_path,
    );
    let Ok(fetched) = fetch_live_books(shm_feed, handles, cfg, done_ms, clock).await else {
        return prev_books;
    };
    let (primary, lighter) = &fetched.books;
    tracker.poll_and_emit(
        clock.now_unix_ms(),
        primary,
        fetched.lighter_has_source_time.then_some(lighter),
        markout_path,
    );
    fetched.books
}

pub(crate) async fn execute_live_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    execute_live_leg_monitored(ctx, order_req, None).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reserve_arcus_lighter_leg_intent<C: Clock>(
    engine: &mut SequentialBasisEngine,
    exposure_ledger: &Arc<ExposureReservationLedger>,
    clock: &C,
    order_req: &LiveLegOrder<'_>,
    market_id: u32,
    tick_size: Decimal,
    lot_size: Decimal,
    norm_px: Decimal,
    norm_qty: Decimal,
    trace: LatencyTrace,
) -> Result<aleph_exec::RiskReservedIntent> {
    let slippage_bps = sanitize_slippage_bps(engine.config().slippage_bps);
    let max_inv = engine.inv_entropy().abs().max(engine.inv_lighter().abs());
    let projected_exposure_usd =
        conservative_projected_exposure_usd(max_inv, norm_qty, norm_px, order_req.ref_px);
    build_and_reserve_intent(
        TypestateDraftParams {
            client_id: order_req.client_id.to_owned(),
            venue_id: engine.venue_id_for(order_req.leg),
            market_id: aleph_domain::VenueMarketId(market_id),
            side: if order_req.is_buy {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            },
            time_in_force: order_req.time_in_force,
            reduce_only: order_req.reduce_only,
            price_ticks: decimal_to_price_ticks(norm_px, tick_size, !order_req.is_buy)?,
            lots: decimal_to_size_lots(norm_qty, lot_size)?,
            tick_size,
            lot_size,
            slippage_bps,
            intent_kind: order_req.intent_kind,
            projected_exposure_usd,
            daily_loss_breached: order_req.daily_loss_breached,
            dms_valid: order_req.dms_valid,
            rate_budget_allowed: !engine.budget().is_any_halted(),
            trace,
        },
        engine.risk_pipeline_mut(),
        exposure_ledger,
        clock,
    )
    .map_err(|(c, reason)| anyhow::anyhow!("pre-trade risk blocked {}: {reason:?}", c.client_id))
}

pub(crate) async fn execute_live_leg_monitored(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    monitor: Option<PassiveArcusMonitor<'_>>,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    dispatch_leg(ctx, order_req, monitor, &mut LighterStopTrace::default()).await
}

async fn dispatch_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    monitor: Option<PassiveArcusMonitor<'_>>,
    stop: &mut LighterStopTrace,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let mut trace = LatencyTrace::new();
    let rel_clock = RelativeMonotonicClock::new(ctx.clock, ctx.started_mono_ns);
    trace.set_strategy_decision(ctx.clock.now_monotonic_ns());

    let (market_id, tick_size, lot_size, norm_px, norm_qty) = match order_req.leg {
        SequentialLeg::Entropy => {
            let arc = &ctx.handles.arc_market;
            let q_qty = ctx
                .handles
                .constraints
                .quantize_leg_qty(SequentialLeg::Entropy, order_req.qty)?;
            let q_px = quantize_arcus_limit_price(order_req.limit_price, arc, order_req.is_buy)?;
            (
                u32::from(arc.market_id),
                arc.tick_size,
                arc.step_size,
                q_px,
                q_qty,
            )
        }
        SequentialLeg::Lighter => {
            let tick = ctx.handles.constraints.lighter_tick_size();
            let lot = ctx.handles.constraints.lighter_step_size();
            let ticks = decimal_to_price_ticks(order_req.limit_price, tick, !order_req.is_buy)?;
            let lots = decimal_to_size_lots(order_req.qty, lot)?;
            (
                u32::try_from(ctx.handles.cfg.lighter_market_id)?,
                tick,
                lot,
                price_ticks_to_decimal(ticks, tick)?,
                size_lots_to_decimal(lots, lot)?,
            )
        }
    };
    if order_req.reduce_only {
        let net = ctx.owned.net(order_req.leg);
        let avail = if order_req.is_buy { -net } else { net };
        anyhow::ensure!(
            norm_qty <= avail,
            "reduce-only size {norm_qty} exceeds locally confirmed inventory {avail}"
        );
    }

    let reserved = reserve_arcus_lighter_leg_intent(
        ctx.engine,
        ctx.exposure_ledger,
        &rel_clock,
        order_req,
        market_id,
        tick_size,
        lot_size,
        norm_px,
        norm_qty,
        trace,
    )?;

    trace.set_risk_admitted(ctx.clock.now_monotonic_ns());
    let journaled = journal_reserved_leg(
        ctx.engine,
        reserved,
        ctx.journal,
        JournalNs(ctx.clock.now_unix_ns()),
    )?;

    let mut transport = "rest";
    let outcome = match order_req.leg {
        SequentialLeg::Entropy => {
            execute_arcus_leg(ctx, order_req, norm_qty, norm_px, &mut trace, monitor).await
        }
        SequentialLeg::Lighter => {
            execute_lighter_leg(
                ctx,
                order_req,
                norm_qty,
                norm_px,
                &mut trace,
                &mut transport,
                stop,
            )
            .await
        }
    };
    let completed = ctx.clock.now_monotonic_ns();
    let dispatched = journaled.into_dispatched(completed);
    if matches!(order_req.leg, SequentialLeg::Lighter) {
        ctx.gateway.record_hedge_stage_trace(&trace);
    } else {
        ctx.gateway.record_stage_trace(&trace);
    }
    let ack = trace.get(aleph_domain::LatencyStage::VenueAck);
    emit_order_latency(OrderLatencyLog {
        venue: if order_req.leg == SequentialLeg::Entropy {
            "arcus"
        } else {
            "lighter_core"
        },
        network: ctx.handles.cfg.network.as_str(),
        transport,
        tif: order_req.time_in_force,
        reduce_only: order_req.reduce_only,
        is_buy: order_req.is_buy,
        trace: &trace,
        ack_to_terminal_ns: (outcome.is_ok() && ack != 0)
            .then(|| completed.0.checked_sub(ack))
            .flatten(),
        terminal_proven: outcome.is_ok(),
    });

    match outcome {
        Ok(res) => {
            if res.0 > Decimal::ZERO {
                ctx.owned.record(order_req.leg, order_req.is_buy, res.0);
            }
            let _ = dispatched.release_terminal("live_leg_terminal");
            Ok(res)
        }
        Err(LegDispatchError::PreSubmit(err)) => {
            stop.finish_pre_submit(ctx, order_req, dispatched)?;
            Err(err)
        }
        Err(LegDispatchError::Uncertain { err, meta }) => {
            let cid = dispatched.client_id.clone();
            ctx.active_reservations.insert(
                cid,
                TrackedReservation {
                    dispatched,
                    meta: *meta,
                },
            );
            Err(err)
        }
    }
}

async fn execute_lighter_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    norm_qty: Decimal,
    norm_px: Decimal,
    trace: &mut LatencyTrace,
    transport: &mut &'static str,
    stop: &mut LighterStopTrace,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let before_ev = ctx
        .handles
        .lt_ws
        .lighter_position_ws_or_rest(ctx.lighter_trading, order_req.now_ms)
        .await
        .map_err(|err| stop.position_read(err))?;
    let side = if order_req.is_buy {
        LighterSide::Buy
    } else {
        LighterSide::Sell
    };
    let qty_f = norm_qty
        .to_f64()
        .context("Lighter qty overflow")
        .map_err(LegDispatchError::PreSubmit)?;
    let px_f = norm_px
        .to_f64()
        .context("Lighter price overflow")
        .map_err(LegDispatchError::PreSubmit)?;
    let lt_type = match order_req.time_in_force {
        OmsTimeInForce::Alo => LighterOrderType::PostOnly,
        OmsTimeInForce::Ioc | OmsTimeInForce::Gtt | OmsTimeInForce::Fok => LighterOrderType::Ioc,
    };
    let lt_err = |err: anyhow::Error, coi: Option<i64>, qty: Decimal, px: Decimal| {
        LegDispatchError::Uncertain {
            err,
            meta: Box::new(TrackedOrderMeta {
                leg: SequentialLeg::Lighter,
                client_id: order_req.client_id.to_owned(),
                is_buy: order_req.is_buy,
                qty,
                limit_price: px,
                sent_at_ms: order_req.now_ms,
                before_pos: before_ev.position,
                arc_oid: None,
                lighter_coi: coi,
            }),
        }
    };
    let journal = &mut *ctx.journal;
    let clock = ctx.clock;
    let (submit_res, lt_transport) = ctx
        .handles
        .lt_ws
        .place_lighter_leg_ws_preferred(
            ctx.lighter_trading,
            LighterOrderParams {
                side,
                size: qty_f,
                price: px_f,
                order_type: lt_type,
                reduce_only: order_req.reduce_only,
            },
            order_req.now_ms,
            clock,
            trace,
            |id| {
                let result = journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(id.tx_hash.clone()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    http_status: None,
                    status: Some(format!(
                        "signed_pre_send:coi={};qty={};price={}",
                        id.client_order_index, id.normalized_size_dec, id.normalized_price_dec
                    )),
                });
                stop.signed_append(result)
            },
        )
        .await;
    *transport = lt_transport;
    match submit_res {
        Ok(res) => {
            let coi = Some(res.client_order_index);
            ctx.engine
                .budget_mut()
                .record_success(SequentialLeg::Lighter);
            ctx.journal
                .append(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(res.tx_hash.clone()),
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    http_status: Some(200),
                    status: Some(format!("submitted:coi={}", res.client_order_index)),
                })
                .map_err(|e| lt_err(e, coi, norm_qty, norm_px))?;
            let confirmed = ctx
                .handles
                .lt_ws
                .reconcile_lighter_order_ws_or_rest(
                    ctx.lighter_trading,
                    order_req.client_id,
                    res.client_order_index,
                    order_req.is_buy,
                    before_ev.position,
                    norm_qty,
                    None,
                    ctx.clock,
                )
                .await
                .map_err(|e| lt_err(e, coi, norm_qty, norm_px))?;
            ctx.lighter_trading
                .confirm_tracker_order_terminal(
                    res.client_order_index,
                    confirmed.filled_qty,
                    confirmed.after_pos,
                )
                .map_err(|e| lt_err(e, coi, norm_qty, norm_px))?;
            ctx.watermark_guard.advance_lighter(
                confirmed
                    .fill_watermark
                    .max(confirmed.position_watermark.unwrap_or(0)),
            );
            if confirmed.filled_qty > Decimal::ZERO
                && let Some(sink) = ctx.telemetry.as_ref()
            {
                crate::runtime::runners::entropy_lighter::hl_fill_telemetry::record_or_enqueue_lighter_fill(
                    sink, order_req.client_id, res.client_order_index, order_req.is_buy,
                    confirmed.filled_qty, &confirmed.fills, ctx.clock.now_unix_ms(),
                );
            }
            ctx.journal
                .append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(res.tx_hash.clone()),
                    status: confirmed.status.clone(),
                    filled_qty: confirmed.filled_qty.to_string(),
                    avg_price: confirmed.avg_fill_px.map(|p| p.to_string()),
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                })
                .map_err(|e| lt_err(e, coi, norm_qty, norm_px))?;
            Ok((
                confirmed.filled_qty,
                confirmed.avg_fill_px.unwrap_or(Decimal::ZERO),
                Some(res.tx_hash),
                confirmed.status,
            ))
        }
        Err(PlaceOrderPreSendError::PreSubmit(err)) => Err(stop.pre_submit(err, trace)),
        Err(PlaceOrderPreSendError::PostSign { err, identity }) => {
            stop.post_sign();
            if looks_like_rate_limit_error(&format!("{err:#}")) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Lighter,
                    order_req.now_ms,
                    Some(60_000),
                );
            }
            let pq = if identity.normalized_size_dec > Decimal::ZERO {
                identity.normalized_size_dec
            } else {
                norm_qty
            };
            let px = if identity.normalized_price_dec > Decimal::ZERO {
                identity.normalized_price_dec
            } else {
                norm_px
            };
            Err(lt_err(err, Some(identity.client_order_index), pq, px))
        }
    }
}

pub(super) async fn flatten_residual_positions_live(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    e_book: Option<&NormalizedLegBook>,
    l_book: Option<&NormalizedLegBook>,
    now_ms: u64,
    outcome: &mut FlattenOutcome,
    stop: &mut LighterStopTrace,
) {
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    for (leg, inv, tol, book) in [
        (
            SequentialLeg::Entropy,
            ctx.owned
                .reducible(SequentialLeg::Entropy, ctx.engine.inv_entropy()),
            e_tol,
            e_book,
        ),
        (
            SequentialLeg::Lighter,
            ctx.owned
                .reducible(SequentialLeg::Lighter, ctx.engine.inv_lighter()),
            l_tol,
            l_book,
        ),
    ] {
        if let (true, Some(book)) = (inv.abs() > tol, book) {
            let flatten_buy = inv < Decimal::ZERO;
            let touch = if flatten_buy {
                book.ask_px
            } else {
                book.bid_px
            };
            let slip = Decimal::from_f64_retain(cfg.orphan_unwind.flatten_slippage_bps / 10_000.0)
                .unwrap_or(Decimal::ZERO);
            let px = if flatten_buy {
                touch * (Decimal::ONE + slip)
            } else {
                touch * (Decimal::ONE - slip)
            };
            match ctx.handles.constraints.quantize_leg_qty(leg, inv.abs()) {
                Ok(q)
                    if q > Decimal::ZERO
                        && (leg != SequentialLeg::Entropy
                            || q >= ctx.handles.arc_market.min_order_size) =>
                {
                    let cid = ctx.engine.allocate_client_id(leg);
                    let leg_order = LiveLegOrder {
                        leg,
                        client_id: &cid,
                        is_buy: flatten_buy,
                        qty: q,
                        limit_price: px,
                        ref_px: leg_book_ref_px(leg, flatten_buy, book, book),
                        reduce_only: true,
                        intent_kind: ExecutionIntentKind::ReduceOnlyExit,
                        time_in_force: OmsTimeInForce::Ioc,
                        now_ms: ctx.clock.now_unix_ms(),
                        daily_loss_breached: false,
                        dms_valid: true,
                    };
                    match dispatch_leg(ctx, &leg_order, None, stop).await {
                        Ok((filled, _, _, _)) => {
                            if filled > Decimal::ZERO {
                                let signed = if flatten_buy { filled } else { -filled };
                                let (mut inv_e, mut inv_l) =
                                    (ctx.engine.inv_entropy(), ctx.engine.inv_lighter());
                                match leg {
                                    SequentialLeg::Entropy => inv_e += signed,
                                    SequentialLeg::Lighter => inv_l += signed,
                                }
                                let ts_now = ctx.clock.now_unix_ms();
                                ctx.engine
                                    .reconcile_positions(inv_e, inv_l, ts_now, ts_now, ts_now);
                            }
                            if filled + tol < q {
                                outcome.residual_non_flat = true;
                            }
                        }
                        Err(err) => {
                            outcome.flatten_errors += 1;
                            stop.log_failure(leg, &err);
                        }
                    }
                }
                Ok(q) => {
                    if q > Decimal::ZERO {
                        tracing::warn!(
                            leg = ?leg,
                            qty = %q,
                            min_order_size = %ctx.handles.arc_market.min_order_size,
                            "Residual below Arcus min_order_size during shutdown flatten; leaving residual_non_flat"
                        );
                    }
                    outcome.residual_non_flat = true;
                    tracing::warn!(leg = ?leg, inv = %inv, "residual below lot step cannot be quantized");
                }
                Err(err) => {
                    outcome.flatten_errors += 1;
                    tracing::error!(leg = ?leg, error = %err, "shutdown flatten quantize error");
                }
            }
        } else if inv.abs() > tol {
            outcome.flatten_errors += 1;
            outcome.residual_non_flat = true;
            tracing::error!(
                leg = ?leg,
                inv = %inv,
                now_ms,
                "missing fresh book to flatten non-flat leg during shutdown"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_live_orphan_unwind(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    daily_loss: &DailyLossGuard,
    shm_feed: &mut Option<ShmBookFeed>,
    markout_tracker: &mut PostFillMarkoutTracker,
    markout_path: Option<&PathBuf>,
    mut action: SequentialAction,
    mut books: (NormalizedLegBook, NormalizedLegBook),
) -> Result<(NormalizedLegBook, NormalizedLegBook)> {
    for _ in 0..=cfg.orphan_unwind.max_retries + 1 {
        let SequentialAction::DispatchOrphanUnwind {
            leg,
            client_id,
            is_buy,
            qty,
            limit_price,
            time_in_force,
            reduce_only,
            ..
        } = action
        else {
            break;
        };
        let req = LiveLegOrder {
            leg,
            client_id: &client_id,
            is_buy,
            qty,
            limit_price,
            ref_px: leg_book_ref_px(leg, is_buy, &books.0, &books.1),
            reduce_only,
            intent_kind: if reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::EmergencyHedge
            },
            time_in_force,
            now_ms: ctx.clock.now_unix_ms(),
            daily_loss_breached: daily_loss.risk_scale() <= 0.0,
            dms_valid: true,
        };
        let (filled, avg_px, oid, status) = execute_live_leg(ctx, &req).await?;
        let done_ms = ctx.clock.now_unix_ms();
        books = settle_markout_post_fill(
            markout_tracker,
            shm_feed,
            ctx.handles,
            cfg,
            ctx.clock,
            markout_path,
            &req,
            done_ms,
            filled,
            avg_px,
            books,
        )
        .await;
        let fee_px = if avg_px > Decimal::ZERO {
            avg_px
        } else {
            limit_price
        };
        let fee = estimate_leg_fee_usd(cfg, leg, reduce_only, time_in_force, filled, fee_px);
        let done_mono_ns = ctx
            .clock
            .now_monotonic_ns()
            .0
            .saturating_sub(ctx.started_mono_ns);
        action = ctx
            .engine
            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                now_ms: done_ms,
                mono_ns: done_mono_ns,
                client_id: &client_id,
                venue_order_id: oid.as_deref(),
                filled_qty: filled,
                avg_fill_px: avg_px,
                fee_usd: fee,
                status_label: &status,
                entropy_book: &books.0,
                lighter_book: &books.1,
                daily_loss,
            })?;
    }
    Ok(books)
}
