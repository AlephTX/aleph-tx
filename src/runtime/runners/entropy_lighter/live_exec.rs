use super::venues::{LiveHandles, fetch_live_books, parse_hl_market_position};
use super::{FlattenOutcome, ShmBookFeed};
use crate::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, ExecutionStatus as HlExecutionStatus, OrderAction,
    OrderLookup as HlOrderLookup, OrderWire, PerpMarket as HlPerpMarket, PerpOrder,
    TimeInForce as HlTif,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::JournalNs;
use crate::order_budget::{SharedPortfolioGrossLedger, looks_like_rate_limit_error};
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent, decimal_to_price_ticks,
    decimal_to_size_lots, dispatch_journaled_with_transport_async, sanitize_slippage_bps,
};
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialLeg,
};
use aleph_domain::{Clock, LatencyStage, LatencyTrace, SystemClock};
use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
use anyhow::{Context, Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::sync::Arc;

pub(crate) struct LiveExecCtx<'a> {
    pub(crate) handles: &'a LiveHandles,
    pub(crate) lighter_trading: &'a LighterTrading,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) engine: &'a mut SequentialBasisEngine,
    pub(crate) gateway: &'a LiveVenueGateway<SystemClock>,
    pub(crate) exposure_ledger: &'a Arc<ExposureReservationLedger>,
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
}

pub(crate) fn portfolio_slot_id(cfg: &EntropyLighterConfig) -> String {
    format!("{}:{}", cfg.hl_coin, cfg.lighter_market_id)
}

pub(crate) fn compute_slot_gross_components(
    engine: &SequentialBasisEngine,
    ref_px: f64,
) -> Option<(f64, f64)> {
    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let reserved_qty = engine
        .oms()
        .total_reserved_qty(None, None)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !reserved_qty.is_finite() {
        tracing::error!(
            filled_qty,
            reserved_qty,
            "non-finite slot quantities when computing portfolio gross components; preserving prior ledger slot"
        );
        return None;
    }
    if (filled_qty > 0.0 || reserved_qty > 0.0) && (!ref_px.is_finite() || ref_px <= 0.0) {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            "invalid ref_px while holding filled or reserved exposure; refusing to overwrite portfolio ledger slot with zero"
        );
        return None;
    }
    if filled_qty == 0.0 && reserved_qty == 0.0 {
        return Some((0.0, 0.0));
    }
    let filled_gross_usd = filled_qty * ref_px;
    let in_flight_gross_usd = reserved_qty * ref_px;
    if !filled_gross_usd.is_finite() || !in_flight_gross_usd.is_finite() {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            filled_gross_usd,
            in_flight_gross_usd,
            "non-finite portfolio gross notional; preserving prior ledger slot"
        );
        return None;
    }
    Some((filled_gross_usd, in_flight_gross_usd))
}

pub(crate) fn sync_portfolio_ledger(
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    engine: &SequentialBasisEngine,
    ref_px: f64,
    now_ms: u64,
) {
    let Some((ledger, slot_id, _)) = portfolio else {
        return;
    };
    let Some((filled_gross_usd, in_flight_gross_usd)) =
        compute_slot_gross_components(engine, ref_px)
    else {
        return;
    };
    if let Err(err) = ledger.sync_slot_gross(slot_id, filled_gross_usd, in_flight_gross_usd, now_ms)
    {
        tracing::warn!(error = %err, slot_id, "failed to sync shared portfolio gross ledger");
    }
}

pub(crate) fn check_and_reserve_portfolio_entry(
    portfolio: &(SharedPortfolioGrossLedger, String, f64),
    engine: &SequentialBasisEngine,
    qty: Decimal,
    limit_price: Decimal,
    oracle_price: Decimal,
    now_ms: u64,
) -> Result<Option<&'static str>> {
    let (ledger, slot_id, cap_usd) = portfolio;
    let ref_px = limit_price
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| oracle_price.to_f64().unwrap_or(f64::NAN));
    if !ref_px.is_finite() || ref_px <= 0.0 {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            limit_price = %limit_price,
            oracle_price = %oracle_price,
            "invalid ref_px at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let prior_reserved_qty = (engine.oms().total_reserved_qty(None, None) - qty)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    let candidate_qty = qty.max(Decimal::ZERO).to_f64().unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !prior_reserved_qty.is_finite() || !candidate_qty.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            filled_qty,
            prior_reserved_qty,
            candidate_qty,
            "non-finite quantities at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let current_filled_gross_usd = filled_qty * ref_px;
    let add_gross_usd = (prior_reserved_qty + 2.0 * candidate_qty) * ref_px;
    if !current_filled_gross_usd.is_finite() || !add_gross_usd.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            current_filled_gross_usd,
            add_gross_usd,
            "non-finite portfolio cap reservation notionals; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    if !ledger
        .try_reserve_entry(
            slot_id,
            current_filled_gross_usd,
            add_gross_usd,
            *cap_usd,
            now_ms,
        )?
        .is_allowed()
    {
        return Ok(Some("portfolio_cap_blocked"));
    }

    Ok(None)
}

pub(crate) fn estimate_leg_fee_usd(
    cfg: &EntropyLighterConfig,
    leg: SequentialLeg,
    reduce_only: bool,
    filled_qty: Decimal,
    avg_px: Decimal,
) -> f64 {
    let bps = match (leg, reduce_only) {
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

async fn disarm_and_cancel_venues(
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

pub(crate) async fn cancel_and_flatten_live(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    e_book: &NormalizedLegBook,
    l_book: &NormalizedLegBook,
    now_ms: u64,
) -> FlattenOutcome {
    let mut outcome = FlattenOutcome {
        cancel_errors: disarm_and_cancel_venues(ctx.handles, ctx.lighter_trading).await,
        ..FlattenOutcome::default()
    };
    let flat_tol = Decimal::new(1, 4);
    for (leg, inv, book) in [
        (SequentialLeg::Entropy, ctx.engine.inv_entropy(), e_book),
        (SequentialLeg::Lighter, ctx.engine.inv_lighter(), l_book),
    ] {
        if inv.abs() > flat_tol {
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
        ctx.engine.inv_entropy().abs() > flat_tol || ctx.engine.inv_lighter().abs() > flat_tol;
    outcome
}

pub(crate) fn init_verified_portfolio_slot(
    ledger: &SharedPortfolioGrossLedger,
    slot_id: &str,
    flat_start_verified: bool,
    now_ms: u64,
) -> Result<()> {
    anyhow::ensure!(
        flat_start_verified,
        "refusing to reset SharedPortfolioGrossLedger slot '{slot_id}' without verified flat venues"
    );
    ledger.sync_slot_gross(slot_id, 0.0, 0.0, now_ms)?;
    Ok(())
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
        match fetch_live_books(shm_feed, ctx.handles, cfg, now_ms, ctx.clock).await {
            Ok((eb, lb)) => cancel_and_flatten_live(ctx, cfg, &eb, &lb, now_ms).await,
            Err(err) => {
                tracing::error!(error = %err, "book fetch failed during shutdown/kill-switch flatten");
                let cancel_errors =
                    disarm_and_cancel_venues(ctx.handles, ctx.lighter_trading).await;
                FlattenOutcome {
                    cancel_errors,
                    flatten_errors: 1,
                    residual_non_flat: true,
                    ..FlattenOutcome::default()
                }
            }
        }
    } else {
        let cancel_errors = disarm_and_cancel_venues(ctx.handles, ctx.lighter_trading).await;
        FlattenOutcome {
            cancel_errors,
            ..FlattenOutcome::default()
        }
    };

    let (hl_open_res, lt_open_res, dex_state_res, lt_pos_res) = tokio::join!(
        ctx.handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.get_active_orders(),
        ctx.handles
            .hl_info
            .account_state_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.position_evidence(),
    );
    let hl_pos_res = dex_state_res.and_then(|st| parse_hl_market_position(&st, &cfg.hl_coin));
    let verify_ms = ctx.clock.now_unix_ms().max(now_ms);
    if let Some((inv_e, inv_l)) = verify_shutdown_venue_state(
        hl_open_res.map(|v| v.len()),
        lt_open_res.map(|v| v.len()),
        hl_pos_res,
        lt_pos_res.map(|p| p.position),
        &mut outcome,
    ) {
        ctx.engine
            .reconcile_positions(inv_e, inv_l, verify_ms, verify_ms, verify_ms);
    }

    if outcome.venue_verify_errors == 0 && outcome.unresolved_venue_open_orders == 0 {
        let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
        sync_portfolio_ledger(portfolio, ctx.engine, ref_px, verify_ms);
    }
    outcome
}

pub(crate) async fn execute_live_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let mut trace = LatencyTrace::new();
    let rel_clock = RelativeMonotonicClock::new(ctx.clock, ctx.started_mono_ns);
    let now_mono = ctx.clock.now_monotonic_ns();
    trace.set_strategy_decision(now_mono);
    trace.set_risk_admitted(now_mono);

    let (market_id, tick_size, lot_size) = match order_req.leg {
        SequentialLeg::Entropy => (
            ctx.handles.hl_market.asset_id,
            Decimal::new(1, 6),
            ctx.handles.constraints.entropy_step_size(),
        ),
        SequentialLeg::Lighter => (
            u32::try_from(ctx.handles.cfg.lighter_market_id)?,
            ctx.handles.constraints.lighter_tick_size(),
            ctx.handles.constraints.lighter_step_size(),
        ),
    };
    let price_ticks = decimal_to_price_ticks(order_req.limit_price, tick_size, order_req.is_buy)?;
    let lots = decimal_to_size_lots(order_req.qty, lot_size)?;
    let slippage_bps = sanitize_slippage_bps(ctx.engine.config().slippage_bps);
    let cur_exp = ctx
        .engine
        .inv_entropy()
        .abs()
        .max(ctx.engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(0.0)
        * order_req.limit_price.to_f64().unwrap_or(0.0);
    let add_exp =
        order_req.qty.to_f64().unwrap_or(0.0) * order_req.limit_price.to_f64().unwrap_or(0.0);
    let reserved = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: order_req.client_id.to_owned(),
            venue_id: order_req.leg.venue_id(),
            market_id: aleph_domain::VenueMarketId(market_id),
            side: if order_req.is_buy {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            },
            time_in_force: order_req.time_in_force,
            reduce_only: order_req.reduce_only,
            price_ticks,
            lots,
            tick_size,
            lot_size,
            slippage_bps,
            intent_kind: order_req.intent_kind,
            projected_exposure_usd: cur_exp + add_exp,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: true,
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

    let kind_label = if order_req.reduce_only {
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
    let mut exec_trace = trace;
    let mut leg_trace = exec_trace;
    let leg_fut = async {
        let res = match order_req.leg {
            SequentialLeg::Entropy => execute_entropy_leg(ctx, order_req, &mut leg_trace).await,
            SequentialLeg::Lighter => execute_lighter_leg(ctx, order_req, &mut leg_trace).await,
        };
        if leg_trace.get(LatencyStage::Signed) == 0 {
            leg_trace.set_signed(ctx.clock.now_monotonic_ns());
        }
        if leg_trace.get(LatencyStage::WireSent) == 0 {
            leg_trace.set_wire_sent(ctx.clock.now_monotonic_ns());
        }
        res
    };
    let dispatch_res = dispatch_journaled_with_transport_async(
        journaled,
        Some(gateway),
        &mut exec_trace,
        clock,
        leg_fut,
    )
    .await;

    match dispatch_res {
        Ok((dispatched, val)) => {
            let _ = dispatched.release_terminal("live_leg_terminal");
            Ok(val)
        }
        Err((cancelled, err)) => {
            let _ = cancelled;
            bail!(err)
        }
    }
}

async fn execute_entropy_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    trace: &mut LatencyTrace,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let hl_tif = match order_req.time_in_force {
        OmsTimeInForce::Alo => HlTif::Alo,
        OmsTimeInForce::Ioc | OmsTimeInForce::Gtt | OmsTimeInForce::Fok => HlTif::Ioc,
    };
    let order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
        is_buy: order_req.is_buy,
        limit_price: order_req.limit_price,
        size: order_req.qty,
        reduce_only: order_req.reduce_only,
        time_in_force: hl_tif,
        client_order_id: Some(order_req.client_id.to_owned()),
    })?;
    let wire = OrderWire::new(
        ctx.handles.hl_market.asset_id,
        &ctx.handles.hl_market.asset,
        &order,
    )?;
    let action = OrderAction::new(vec![wire])?;
    let prepared = ctx.handles.hl_trading.prepare_orders(&action, None).await?;
    trace.set_signed(ctx.clock.now_monotonic_ns());
    trace.set_wire_sent(ctx.clock.now_monotonic_ns());
    match prepared.send().await {
        Ok(statuses) => {
            ctx.engine
                .budget_mut()
                .record_success(SequentialLeg::Entropy);
            let st = statuses.into_iter().next().context("missing HL status")?;
            match st {
                HlExecutionStatus::Filled {
                    order_id,
                    total_size,
                    average_price,
                } => {
                    let oid_str = order_id.to_string();
                    ctx.journal
                        .append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: order_req.client_id.to_owned(),
                            order_id: Some(oid_str.clone()),
                            status: "filled".to_owned(),
                            filled_qty: total_size.to_string(),
                            avg_price: Some(average_price.to_string()),
                            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                            positions: Some(ctx.engine.position_audit()),
                        })?;
                    Ok((
                        total_size,
                        average_price,
                        Some(oid_str),
                        "filled".to_owned(),
                    ))
                }
                HlExecutionStatus::Canceled => {
                    ctx.journal
                        .append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: order_req.client_id.to_owned(),
                            order_id: None,
                            status: "canceled".to_owned(),
                            filled_qty: "0".to_owned(),
                            avg_price: None,
                            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                            positions: Some(ctx.engine.position_audit()),
                        })?;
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
                    ctx.journal
                        .append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: order_req.client_id.to_owned(),
                            order_id: None,
                            status: format!("rejected:{reason}"),
                            filled_qty: "0".to_owned(),
                            avg_price: None,
                            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                            positions: Some(ctx.engine.position_audit()),
                        })?;
                    Ok((Decimal::ZERO, Decimal::ZERO, None, "rejected".to_owned()))
                }
                HlExecutionStatus::Resting { order_id } => {
                    let cancel = CancelByCloidAction::new(vec![CancelByCloidWire::new(
                        ctx.handles.hl_market.asset_id,
                        order_req.client_id,
                    )?])?;
                    let _ = ctx.handles.hl_trading.cancel_by_cloid(&cancel).await;
                    let lookup = ctx
                        .handles
                        .hl_info
                        .order_by_client_id(&ctx.handles.hl_account, order_req.client_id)
                        .await?;
                    let filled = match lookup {
                        HlOrderLookup::Found(loc) => {
                            let orig: Decimal = loc
                                .order
                                .original_size
                                .as_deref()
                                .unwrap_or("0")
                                .parse()
                                .unwrap_or(order_req.qty);
                            let rem: Decimal = loc.order.sz.parse().unwrap_or(Decimal::ZERO);
                            (orig - rem).max(Decimal::ZERO)
                        }
                        HlOrderLookup::Unknown => Decimal::ZERO,
                    };
                    let oid_str = order_id.to_string();
                    ctx.journal
                        .append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: order_req.client_id.to_owned(),
                            order_id: Some(oid_str.clone()),
                            status: "resting_canceled".to_owned(),
                            filled_qty: filled.to_string(),
                            avg_price: Some(order_req.limit_price.to_string()),
                            journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                            positions: Some(ctx.engine.position_audit()),
                        })?;
                    Ok((
                        filled,
                        order_req.limit_price,
                        Some(oid_str),
                        "resting_canceled".to_owned(),
                    ))
                }
            }
        }
        Err(err) => {
            let msg = format!("{err:#}");
            if looks_like_rate_limit_error(&msg) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Entropy,
                    order_req.now_ms,
                    None,
                );
            }
            Err(err)
        }
    }
}

async fn execute_lighter_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    trace: &mut LatencyTrace,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let before_ev = ctx.lighter_trading.position_evidence().await?;
    let side = if order_req.is_buy {
        LighterSide::Buy
    } else {
        LighterSide::Sell
    };
    let qty_f = order_req.qty.to_f64().context("Lighter qty overflow")?;
    let px_f = order_req
        .limit_price
        .to_f64()
        .context("Lighter price overflow")?;
    trace.set_signed(ctx.clock.now_monotonic_ns());
    trace.set_wire_sent(ctx.clock.now_monotonic_ns());
    let lt_type = match order_req.time_in_force {
        OmsTimeInForce::Alo => LighterOrderType::PostOnly,
        OmsTimeInForce::Ioc | OmsTimeInForce::Gtt | OmsTimeInForce::Fok => LighterOrderType::Ioc,
    };
    let submit_res = ctx
        .lighter_trading
        .place_order(LighterOrderParams {
            side,
            size: qty_f,
            price: px_f,
            order_type: lt_type,
            reduce_only: order_req.reduce_only,
        })
        .await;
    match submit_res {
        Ok(res) => {
            ctx.engine
                .budget_mut()
                .record_success(SequentialLeg::Lighter);
            ctx.journal
                .append(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(res.tx_hash.clone()),
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    http_status: Some(200),
                    status: Some("submitted".to_owned()),
                })?;
            let after_ev = ctx.lighter_trading.position_evidence().await?;
            let delta = after_ev.position - before_ev.position;
            let expected_sign = if order_req.is_buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            let filled = (delta * expected_sign)
                .max(Decimal::ZERO)
                .min(order_req.qty);
            let status_lbl = if filled > Decimal::ZERO {
                "filled"
            } else {
                "canceled"
            }
            .to_owned();
            ctx.journal
                .append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: order_req.client_id.to_owned(),
                    order_id: Some(res.tx_hash.clone()),
                    status: status_lbl.clone(),
                    filled_qty: filled.to_string(),
                    avg_price: Some(order_req.limit_price.to_string()),
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                })?;
            Ok((filled, order_req.limit_price, Some(res.tx_hash), status_lbl))
        }
        Err(err) => {
            let msg = format!("{err:#}");
            if looks_like_rate_limit_error(&msg) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Lighter,
                    order_req.now_ms,
                    Some(60_000),
                );
            }
            Err(err)
        }
    }
}
