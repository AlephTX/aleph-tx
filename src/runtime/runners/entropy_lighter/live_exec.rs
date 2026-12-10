use super::FlattenOutcome;
use super::passive_entry::{PassiveEntryMonitor, passive_wait_budget_for_order};
use super::reconcile::{
    LegDispatchError, TrackedReservation, handle_entropy_statuses, settle_dispatched_leg_outcome,
    tracked_meta,
};
use super::reconcile_watermark::VenuePositionWatermarkGuard;
#[cfg(test)]
pub(crate) use super::shutdown::verify_shutdown_venue_state;
use super::telemetry::PostFillMarkoutTracker;
use super::venues::LiveHandles;
use crate::daily_loss::DailyLossGuard;
use crate::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use crate::exchanges::hyperliquid::{
    HlOrderDispatchError, OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif,
    submit_hl_orders_ws_or_rest,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::JournalNs;
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent, decimal_to_price_ticks,
    decimal_to_size_lots, price_ticks_to_decimal, sanitize_slippage_bps, size_lots_to_decimal,
};
use crate::runtime::live_gateway::LiveVenueGateway;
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
use std::sync::Arc;

pub(crate) struct LiveExecCtx<'a> {
    pub(crate) handles: &'a LiveHandles,
    pub(crate) owned: super::owned_positions::OwnedPositions,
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
    pub(crate) reduce_only: bool,
    pub(crate) intent_kind: ExecutionIntentKind,
    pub(crate) time_in_force: OmsTimeInForce,
    pub(crate) now_ms: u64,
    pub(crate) daily_loss_breached: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_markout_post_fill(
    tracker: &mut super::telemetry::PostFillMarkoutTracker,
    shm_feed: &mut Option<super::ShmBookFeed>,
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    clock: &SystemClock,
    markout_path: Option<&std::path::PathBuf>,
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
    let post = super::venues::fetch_live_books(shm_feed, handles, cfg, done_ms, clock)
        .await
        .unwrap_or(prev_books);
    tracker.poll_and_emit(done_ms, &post.0, &post.1, markout_path);
    post
}

pub(in crate::runtime::runners) use super::portfolio_slot::{
    check_and_reserve_portfolio_entry, sync_portfolio_ledger,
};
#[cfg(test)]
pub(in crate::runtime::runners) use super::portfolio_slot::{
    compute_slot_gross_components, init_verified_portfolio_slot, portfolio_slot_id,
};

pub(in crate::runtime::runners) fn estimate_leg_fee_usd(
    cfg: &EntropyLighterConfig,
    leg: SequentialLeg,
    reduce_only: bool,
    time_in_force: OmsTimeInForce,
    filled_qty: Decimal,
    avg_px: Decimal,
) -> f64 {
    let maker = cfg
        .entropy_maker_fee_bps
        .filter(|_| time_in_force.is_post_only());
    let bps = match (leg, reduce_only) {
        (SequentialLeg::Entropy, _) if let Some(m) = maker => m,
        (SequentialLeg::Entropy, false) => cfg.entropy_entry_fee_bps,
        (SequentialLeg::Entropy, true) => cfg.entropy_exit_fee_bps,
        (SequentialLeg::Lighter, false) => cfg.lighter_entry_fee_bps,
        (SequentialLeg::Lighter, true) => cfg.lighter_exit_fee_bps,
    };
    let notional = filled_qty.abs().to_f64().unwrap_or(0.0)
        * avg_px.max(Decimal::ZERO).to_f64().unwrap_or(0.0);
    if !notional.is_finite() || !bps.is_finite() {
        return 0.0;
    }
    notional * (bps / 10_000.0)
}

pub(in crate::runtime::runners) fn flat_tol_for_step(step_size: Decimal) -> Decimal {
    if step_size > Decimal::ZERO {
        (step_size / Decimal::from(2)).min(Decimal::new(1, 4))
    } else {
        Decimal::new(1, 8)
    }
}

pub(crate) async fn flatten_residual_positions_live(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    e_book: Option<&NormalizedLegBook>,
    l_book: Option<&NormalizedLegBook>,
    now_ms: u64,
    outcome: &mut FlattenOutcome,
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
                Ok(q) if q > Decimal::ZERO => {
                    let cid = ctx.engine.allocate_client_id(leg);
                    let leg_order = LiveLegOrder {
                        leg,
                        client_id: &cid,
                        is_buy: flatten_buy,
                        qty: q,
                        limit_price: px,
                        reduce_only: true,
                        intent_kind: ExecutionIntentKind::ReduceOnlyExit,
                        time_in_force: OmsTimeInForce::Ioc,
                        now_ms: ctx.clock.now_unix_ms(),
                        daily_loss_breached: false,
                    };
                    match execute_live_leg(ctx, &leg_order).await {
                        Ok((filled, _, _, _)) => {
                            if filled > Decimal::ZERO {
                                let signed = if flatten_buy { filled } else { -filled };
                                let (mut inv_e, mut inv_l) =
                                    (ctx.engine.inv_entropy(), ctx.engine.inv_lighter());
                                match leg {
                                    SequentialLeg::Entropy => inv_e += signed,
                                    SequentialLeg::Lighter => inv_l += signed,
                                }
                                let ts = ctx.clock.now_unix_ms().max(now_ms);
                                ctx.engine.reconcile_positions(inv_e, inv_l, ts, ts, ts);
                            }
                        }
                        Err(err) => {
                            tracing::error!(error = %err, leg = leg.as_str(), "flatten leg execution failed");
                            outcome.flatten_errors += 1;
                        }
                    }
                }
                Ok(_) | Err(_) => {
                    tracing::error!(
                        leg = leg.as_str(),
                        inv = %inv,
                        "unable to quantize residual inventory for flatten"
                    );
                    outcome.flatten_errors += 1;
                }
            }
        }
    }
    outcome.residual_non_flat =
        ctx.engine.inv_entropy().abs() > e_tol || ctx.engine.inv_lighter().abs() > l_tol;
}

struct QuantizedLiveLeg {
    market_id: u32,
    tick_size: Decimal,
    lot_size: Decimal,
    price_ticks: aleph_domain::PriceTicks,
    lots: aleph_domain::SizeLots,
    norm_px: Decimal,
    norm_qty: Decimal,
    hl_order: Option<PerpOrder>,
}

fn quantize_live_leg_order(
    ctx: &LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
) -> Result<QuantizedLiveLeg> {
    match order_req.leg {
        SequentialLeg::Entropy => {
            let hl_tif = match order_req.time_in_force {
                OmsTimeInForce::Alo => HlTif::Alo,
                OmsTimeInForce::Ioc | OmsTimeInForce::Gtt | OmsTimeInForce::Fok => HlTif::Ioc,
            };
            let hl_order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
                is_buy: order_req.is_buy,
                limit_price: order_req.limit_price,
                size: order_req.qty,
                reduce_only: order_req.reduce_only,
                time_in_force: hl_tif,
                client_order_id: Some(order_req.client_id.to_owned()),
            })?;
            let tick_size = Decimal::new(1, 6);
            let lot_size = ctx.handles.constraints.entropy_step_size();
            let price_ticks =
                decimal_to_price_ticks(hl_order.limit_price, tick_size, !order_req.is_buy)?;
            let lots = decimal_to_size_lots(hl_order.size, lot_size)?;
            Ok(QuantizedLiveLeg {
                market_id: ctx.handles.hl_market.asset_id,
                tick_size,
                lot_size,
                price_ticks,
                lots,
                norm_px: hl_order.limit_price,
                norm_qty: hl_order.size,
                hl_order: Some(hl_order),
            })
        }
        SequentialLeg::Lighter => {
            let market_id = u32::try_from(ctx.handles.cfg.lighter_market_id)?;
            let tick_size = ctx.handles.constraints.lighter_tick_size();
            let lot_size = ctx.handles.constraints.lighter_step_size();
            let price_ticks =
                decimal_to_price_ticks(order_req.limit_price, tick_size, !order_req.is_buy)?;
            let lots = decimal_to_size_lots(order_req.qty, lot_size)?;
            let norm_px = price_ticks_to_decimal(price_ticks, tick_size)?;
            let norm_qty = size_lots_to_decimal(lots, lot_size)?;
            Ok(QuantizedLiveLeg {
                market_id,
                tick_size,
                lot_size,
                price_ticks,
                lots,
                norm_px,
                norm_qty,
                hl_order: None,
            })
        }
    }
}

pub(crate) async fn execute_live_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    execute_live_leg_monitored(ctx, order_req, None).await
}

pub(crate) async fn execute_live_leg_monitored(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    monitor: Option<PassiveEntryMonitor<'_>>,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let mut trace = LatencyTrace::new();
    let rel_clock = RelativeMonotonicClock::new(ctx.clock, ctx.started_mono_ns);
    let now_mono = ctx.clock.now_monotonic_ns();
    trace.set_strategy_decision(now_mono);

    let quantized = quantize_live_leg_order(ctx, order_req)?;
    if order_req.reduce_only {
        let net = ctx.owned.net(order_req.leg);
        let available = if order_req.is_buy { -net } else { net };
        anyhow::ensure!(
            quantized.norm_qty <= available,
            "reduce-only size exceeds locally confirmed inventory"
        );
    }
    let slippage_bps = sanitize_slippage_bps(ctx.engine.config().slippage_bps);
    let cur_exp = ctx
        .engine
        .inv_entropy()
        .abs()
        .max(ctx.engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(0.0)
        * quantized.norm_px.to_f64().unwrap_or(0.0);
    let add_exp =
        quantized.norm_qty.to_f64().unwrap_or(0.0) * quantized.norm_px.to_f64().unwrap_or(0.0);
    let reserved = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: order_req.client_id.to_owned(),
            venue_id: order_req.leg.venue_id(),
            market_id: aleph_domain::VenueMarketId(quantized.market_id),
            side: if order_req.is_buy {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            },
            time_in_force: order_req.time_in_force,
            reduce_only: order_req.reduce_only,
            price_ticks: quantized.price_ticks,
            lots: quantized.lots,
            tick_size: quantized.tick_size,
            lot_size: quantized.lot_size,
            slippage_bps,
            intent_kind: order_req.intent_kind,
            projected_exposure_usd: cur_exp + add_exp,
            daily_loss_breached: order_req.daily_loss_breached,
            dms_valid: true,
            rate_budget_allowed: !ctx.engine.budget().is_any_halted(),
            trace,
        },
        ctx.engine.risk_pipeline_mut(),
        ctx.exposure_ledger,
        &rel_clock,
    )
    .map_err(|(cancelled, reason)| {
        anyhow::anyhow!(
            "typestate pre-trade risk blocked {}: {reason:?}",
            cancelled.client_id
        )
    })?;

    trace.set_risk_admitted(ctx.clock.now_monotonic_ns());
    let kind_label = if order_req.time_in_force.is_post_only() {
        "sequential_alo"
    } else if order_req.reduce_only {
        "reduce_only_ioc"
    } else {
        "sequential_ioc"
    };
    let journaled = reserved
        .journal_with_kind(
            ctx.journal,
            order_req.leg.as_str(),
            JournalNs(ctx.clock.now_unix_ns()),
            Some(kind_label),
        )
        .map_err(|(_cancelled, err)| err)?;

    let gateway = ctx.gateway;
    let clock = ctx.clock;
    let mut transport = "unknown";
    let outcome = async {
        match order_req.leg {
            SequentialLeg::Entropy => {
                let order = quantized
                    .hl_order
                    .context("missing pre-normalized Hyperliquid order")
                    .map_err(LegDispatchError::PreSubmit)?;
                execute_entropy_leg(ctx, order_req, order, &mut trace, &mut transport, monitor)
                    .await
            }
            SequentialLeg::Lighter => {
                execute_lighter_leg(
                    ctx,
                    order_req,
                    quantized.norm_qty,
                    quantized.norm_px,
                    &mut trace,
                    &mut transport,
                )
                .await
            }
        }
    }
    .await;
    let completed = clock.now_monotonic_ns();
    let dispatched = journaled.into_dispatched(completed);
    gateway.record_stage_trace(&trace);
    let venue = match order_req.leg {
        SequentialLeg::Entropy => ctx.handles.cfg.hl_dex.as_str(),
        SequentialLeg::Lighter => "lighter_core",
    };
    let ack = trace.get(aleph_domain::LatencyStage::VenueAck);
    let ack_to_terminal_ns = if outcome.is_ok() && ack != 0 {
        completed.0.checked_sub(ack)
    } else {
        None
    };
    super::telemetry::emit_order_latency(super::telemetry::OrderLatencyLog {
        venue,
        network: ctx.handles.cfg.network.as_str(),
        transport,
        tif: order_req.time_in_force,
        reduce_only: order_req.reduce_only,
        is_buy: order_req.is_buy,
        trace: &trace,
        ack_to_terminal_ns,
        terminal_proven: outcome.is_ok(),
    });

    if let Err(LegDispatchError::PreSubmit(ref err)) = outcome
        && let Err(jerr) = ctx.journal.append(&ExecutionJournalRecord::IntentTerminal {
            client_id: order_req.client_id.to_owned(),
            order_id: None,
            status: format!("pre_submit_aborted:{err}"),
            filled_qty: "0".to_owned(),
            avg_price: None,
            journal_ns: JournalNs(clock.now_unix_ns()),
            positions: Some(ctx.engine.position_audit()),
        })
    {
        tracing::error!(error = %jerr, client_id = order_req.client_id, "failed to journal pre_submit_aborted record");
    }

    match settle_dispatched_leg_outcome(dispatched, outcome, ctx.active_reservations) {
        Ok(val) => {
            ctx.owned.record(order_req.leg, order_req.is_buy, val.0);
            Ok(val)
        }
        Err(err) => Err(err),
    }
}

async fn execute_entropy_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    order: PerpOrder,
    trace: &mut LatencyTrace,
    transport: &mut &'static str,
    monitor: Option<PassiveEntryMonitor<'_>>,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let mkt = &ctx.handles.hl_market;
    let wire =
        OrderWire::new(mkt.asset_id, &mkt.asset, &order).map_err(LegDispatchError::PreSubmit)?;
    let action = OrderAction::new(vec![wire]).map_err(LegDispatchError::PreSubmit)?;
    let before_pos = ctx.engine.inv_entropy();
    let (statuses, hl_transport) = match submit_hl_orders_ws_or_rest(
        ctx.handles.ws.hl_exec_ws.as_ref(),
        &ctx.handles.hl_trading,
        &action,
        Some(trace),
        Some(ctx.clock),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            let inner = match &err {
                HlOrderDispatchError::PreSubmit(e)
                | HlOrderDispatchError::Uncertain { err: e, .. } => e,
            };
            if looks_like_rate_limit_error(&format!("{inner:#}")) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Entropy,
                    order_req.now_ms,
                    None,
                );
            }
            match err {
                HlOrderDispatchError::PreSubmit(e) => return Err(LegDispatchError::PreSubmit(e)),
                HlOrderDispatchError::Uncertain {
                    err: e,
                    expires_after_ms,
                } => {
                    *transport = if ctx.handles.ws.hl_exec_ws.is_some() {
                        "ws_or_rest_uncertain"
                    } else {
                        "rest_uncertain"
                    };
                    return super::hl_uncertain::reconcile_hl_uncertain_submit(
                        ctx,
                        order_req,
                        &order,
                        before_pos,
                        e,
                        expires_after_ms,
                    )
                    .await;
                }
            }
        }
    };
    *transport = hl_transport;
    ctx.engine
        .budget_mut()
        .record_success(SequentialLeg::Entropy);
    handle_entropy_statuses(ctx, order_req, &order, before_pos, statuses, monitor).await
}

async fn execute_lighter_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    norm_qty: Decimal,
    norm_px: Decimal,
    trace: &mut LatencyTrace,
    transport: &mut &'static str,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let before_ev = ctx
        .handles
        .ws
        .lighter_position_ws_or_rest(ctx.lighter_trading, order_req.now_ms)
        .await
        .map_err(LegDispatchError::PreSubmit)?;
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
    let lt_err = |err: anyhow::Error,
                  lighter_coi: Option<i64>,
                  qty: Decimal,
                  limit_price: Decimal| LegDispatchError::Uncertain {
        err,
        meta: Box::new(tracked_meta(
            order_req,
            qty,
            limit_price,
            before_ev.position,
            None,
            lighter_coi,
        )),
    };
    let journal = &mut *ctx.journal;
    let clock = ctx.clock;
    let (submit_res, lt_transport) = ctx
        .handles
        .ws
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
                journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(id.tx_hash.clone()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    http_status: None,
                    status: Some(format!(
                        "signed_pre_send:coi={};qty={};price={}",
                        id.client_order_index, id.normalized_size_dec, id.normalized_price_dec
                    )),
                })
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
                .map_err(|e| lt_err(e, coi, order_req.qty, order_req.limit_price))?;
            let passive_budget = passive_wait_budget_for_order(ctx, order_req);
            let confirmed = ctx
                .handles
                .ws
                .reconcile_lighter_order_ws_or_rest(
                    ctx.lighter_trading,
                    order_req.client_id,
                    res.client_order_index,
                    order_req.is_buy,
                    before_ev.position,
                    norm_qty,
                    passive_budget,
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
        Err(PlaceOrderPreSendError::PreSubmit(err)) => Err(LegDispatchError::PreSubmit(err)),
        Err(PlaceOrderPreSendError::PostSign { err, identity }) => {
            let msg = format!("{err:#}");
            if looks_like_rate_limit_error(&msg) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Lighter,
                    order_req.now_ms,
                    Some(60_000),
                );
            }
            let post_sign_qty = if identity.normalized_size_dec > Decimal::ZERO {
                identity.normalized_size_dec
            } else {
                norm_qty
            };
            let post_sign_px = if identity.normalized_price_dec > Decimal::ZERO {
                identity.normalized_price_dec
            } else {
                norm_px
            };
            Err(lt_err(
                err,
                Some(identity.client_order_index),
                post_sign_qty,
                post_sign_px,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_live_orphan_unwind(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    daily_loss: &DailyLossGuard,
    shm_feed: &mut Option<super::ShmBookFeed>,
    markout_tracker: &mut PostFillMarkoutTracker,
    markout_path: Option<&std::path::PathBuf>,
    mut action: SequentialAction,
    mut books: (NormalizedLegBook, NormalizedLegBook),
) -> Result<()> {
    for _ in 0..=cfg.orphan_unwind.max_retries + 1 {
        let SequentialAction::DispatchOrphanUnwind {
            leg,
            client_id,
            is_buy,
            qty,
            limit_price: px,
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
            limit_price: px,
            reduce_only,
            intent_kind: if reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::EmergencyHedge
            },
            time_in_force,
            now_ms: ctx.clock.now_unix_ms(),
            daily_loss_breached: daily_loss.risk_scale() <= 0.0,
        };
        let (filled, avg_px, oid, status) = execute_live_leg(ctx, &req).await?;
        let done_ms = ctx.clock.now_unix_ms();
        let now_mono = ctx.clock.now_monotonic_ns().0;
        let done_mono_ns = now_mono.saturating_sub(ctx.started_mono_ns);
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
        let fee_px = if avg_px > Decimal::ZERO { avg_px } else { px };
        let fee = estimate_leg_fee_usd(cfg, leg, reduce_only, time_in_force, filled, fee_px);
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
    resolve_orphan_tail(action)
}

/// Fail closed on any follow-up the orphan unwind chain leaves behind, so no engine
/// variant (notably `HaltAndFlatten`) is silently dropped.
pub(super) fn resolve_orphan_tail(action: SequentialAction) -> Result<()> {
    match action {
        SequentialAction::Hold { reason } => {
            tracing::debug!(reason, "orphan unwind chain settled");
            Ok(())
        }
        SequentialAction::HaltAndFlatten { reason, .. } => {
            anyhow::bail!("HaltAndFlatten triggered ({reason})");
        }
        other => anyhow::bail!("unexpected action after orphan unwind chain: {other:?}"),
    }
}
