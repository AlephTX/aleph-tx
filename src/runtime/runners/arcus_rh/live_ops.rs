use super::fills::{FillsCursorState, FillsSyncCtx, mandatory_fills_backfill};
use super::reconcile::verify_canceled_makers;
use super::venues::{ArcusOrderSnap, CanaryVenueApi};
use super::{
    FILLS_BACKFILL_MAX_WEIGHT, MAX_FILLS_BUDGET_WAIT_MS, bail_if_rate_limited,
    build_cancel_lease_policy,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::arcus::CancelLease;
use crate::execution::{
    DefensiveMode, ExecutionIntentKind, ExecutionJournal, MonotonicNs, PreTradeRiskPipeline,
    RiskCheckInput,
};
use crate::order_budget::{
    ARCUS_IP_WEIGHT_ACCOUNT, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX,
    ARCUS_IP_WEIGHT_POSITIONS, IpReadBucketGuard, LighterStandardBudget, OrderIntentClass,
    arcus_open_orders_post_flight_weight,
};
use crate::runtime::live_dispatch::conservative_projected_exposure_f64;
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, HedgeDispatch, OrderSide,
    VenueBook, journal_ns_from_ms,
};
use aleph_domain::{Clock, LatencyTrace};
use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;

#[derive(Debug, Clone)]
pub(crate) struct CanaryLoopOptions {
    pub(crate) fills_min_interval_ms: u64,
    pub(crate) valuation_refresh_interval_ms: u64,
    pub(crate) hedge_verify_initial_delay_ms: Option<u64>,
    pub(crate) hedge_verify_max_attempts: usize,
    pub(crate) hedge_verify_retry_ms: u64,
    pub(crate) max_ticks: Option<u64>,
    pub(crate) private_ws_enabled: bool,
    pub(crate) private_ws_url_override: Option<String>,
}

impl Default for CanaryLoopOptions {
    fn default() -> Self {
        Self {
            fills_min_interval_ms: 3_000,
            valuation_refresh_interval_ms: 60_000,
            hedge_verify_initial_delay_ms: None,
            hedge_verify_max_attempts: 12,
            hedge_verify_retry_ms: 250,
            max_ticks: None,
            private_ws_enabled: true,
            private_ws_url_override: None,
        }
    }
}

pub(crate) struct PretradeRiskParams {
    pub(crate) is_reducing: bool,
    pub(crate) side: OrderSide,
    pub(crate) price: f64,
    pub(crate) since_start_ns: u64,
    pub(crate) daily_loss_breached: bool,
    pub(crate) dms_valid: bool,
    pub(crate) rate_budget_allowed: bool,
    pub(crate) ws_recovery_active: bool,
}

#[must_use]
pub(crate) fn conservative_books_ref_px(arc_book: &VenueBook, rh_book: &VenueBook) -> f64 {
    match (arc_book.is_valid(), rh_book.is_valid()) {
        (true, true) => arc_book.mid().max(rh_book.mid()),
        (true, false) => arc_book.mid(),
        (false, true) => rh_book.mid(),
        (false, false) => f64::INFINITY,
    }
}

#[cfg(test)]
pub(crate) fn pretrade_risk_input(
    engine: &ArcusRhTurnoverEngine,
    params: &PretradeRiskParams,
    pipeline: &mut PreTradeRiskPipeline,
) -> RiskCheckInput {
    pretrade_risk_input_with_ref_px(engine, params, params.price, pipeline)
}

pub(crate) fn pretrade_risk_input_with_ref_px(
    engine: &ArcusRhTurnoverEngine,
    params: &PretradeRiskParams,
    ref_px: f64,
    pipeline: &mut PreTradeRiskPipeline,
) -> RiskCheckInput {
    if params.ws_recovery_active {
        pipeline.set_defensive_mode(DefensiveMode::ReduceOnly);
    } else if pipeline.defensive_mode() == DefensiveMode::ReduceOnly {
        pipeline.reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
    }
    let (worst_long, worst_short) = engine.arc_worst_case_bounds();
    let worst_base = match params.side {
        OrderSide::Buy => worst_long.abs(),
        OrderSide::Sell => worst_short.abs(),
    };
    RiskCheckInput {
        intent: if params.is_reducing {
            ExecutionIntentKind::ReduceOnlyExit
        } else {
            ExecutionIntentKind::RiskIncreasingEntry
        },
        monotonic_ns: MonotonicNs(params.since_start_ns),
        projected_exposure_usd: conservative_projected_exposure_f64(
            worst_base,
            params.price,
            ref_px,
        ),
        daily_loss_breached: params.daily_loss_breached,
        dms_valid: params.dms_valid,
        rate_budget_allowed: params.rate_budget_allowed,
    }
}

pub(crate) struct LeaseRecoveryCtx<'a> {
    pub(crate) api: &'a dyn CanaryVenueApi,
    pub(crate) cfg: &'a ArcusRhTurnoverConfig,
    pub(crate) ip_bucket: &'a mut IpReadBucketGuard,
    pub(crate) rh_budget: &'a mut LighterStandardBudget,
    pub(crate) engine: &'a mut ArcusRhTurnoverEngine,
    pub(crate) oms: &'a mut ArcusMakerOms,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) daily_loss: &'a mut DailyLossGuard,
    pub(crate) cursor: &'a mut FillsCursorState,
    pub(crate) prev_rh_tx_time: &'a mut Option<u64>,
    pub(crate) observed_dual_eq: &'a mut f64,
    pub(crate) pnl_at_last_refresh: &'a mut f64,
}

pub(crate) async fn recover_cancel_lease<C: Clock>(
    ctx: &mut LeaseRecoveryCtx<'_>,
    clock: &C,
) -> Result<CancelLease> {
    const CANCEL_ALL_VERIFY_ATTEMPTS: u32 = 5;

    if let Err(err) = ctx.api.arcus_cancel_all().await {
        bail_if_rate_limited(
            &err,
            Some(ctx.ip_bucket),
            None,
            ctx.engine,
            clock.now_unix_ms(),
            "Arcus cancel_all during CancelLease recovery",
        )?;
        return Err(err).context("cancel all Arcus orders during CancelLease recovery");
    }
    let budget_ms = clock.now_unix_ms();
    let recovery_weight = ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX + FILLS_BACKFILL_MAX_WEIGHT;
    match ctx
        .ip_bucket
        .ms_until_acquirable(budget_ms, recovery_weight)
    {
        Some(wait_ms) if wait_ms <= MAX_FILLS_BUDGET_WAIT_MS => {}
        Some(wait_ms) => {
            ctx.engine.latch_external_halt();
            bail!(
                "CancelLease recovery: Arcus IP read bucket needs {wait_ms} ms to fund a fills backfill and open-orders verification"
            );
        }
        None => {
            ctx.engine.latch_external_halt();
            bail!("CancelLease recovery: Arcus IP read bucket cannot fund a fills backfill");
        }
    }
    let arc_open = await_arcus_open_orders_cleared(
        ctx.api,
        ctx.ip_bucket,
        ctx.engine,
        clock,
        "CancelLease recovery",
    )
    .await?;
    ensure!(
        arc_open.is_empty(),
        "Arcus still has {} open order(s) during CancelLease recovery after {CANCEL_ALL_VERIFY_ATTEMPTS} reads",
        arc_open.len()
    );

    {
        let mut fills_ctx = FillsSyncCtx {
            api: ctx.api,
            ip_bucket: ctx.ip_bucket,
            engine: ctx.engine,
            oms: ctx.oms,
            journal: ctx.journal,
            cursor: ctx.cursor,
        };
        mandatory_fills_backfill(&mut fills_ctx, clock, "CancelLease recovery").await?;
        verify_canceled_makers(
            &mut fills_ctx,
            ctx.cfg.max_venue_clock_skew_ms.max(2_000) * 1_000,
            clock,
        )
        .await?;
    }

    let pos_ms = clock.now_unix_ms();
    let _ = ctx.ip_bucket.try_acquire(pos_ms, ARCUS_IP_WEIGHT_POSITIONS);
    let arc_pos = match ctx.api.arcus_positions().await {
        Ok(p) => {
            ctx.ip_bucket.record_success();
            p
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ctx.ip_bucket),
                None,
                ctx.engine,
                clock.now_unix_ms(),
                "Arcus positions during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    let eq_ms = clock.now_unix_ms();
    let _ = ctx.ip_bucket.try_acquire(eq_ms, ARCUS_IP_WEIGHT_ACCOUNT);
    let arc_eq = match ctx.api.arcus_account_equity().await {
        Ok(e) => {
            ctx.ip_bucket.record_success();
            e
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ctx.ip_bucket),
                None,
                ctx.engine,
                clock.now_unix_ms(),
                "Arcus account during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    let rh_rec_ms = clock.now_unix_ms();
    if !ctx
        .rh_budget
        .admit_within_hard_cap(rh_rec_ms, 3)
        .is_allowed()
    {
        ctx.engine.latch_external_halt();
        bail!("Lighter-RH hard-cap/cooldown exhausted during CancelLease recovery");
    }
    ctx.rh_budget.record_dispatch(rh_rec_ms, 3);
    let rh_open_len = match ctx.api.rh_active_orders_count().await {
        Ok(n) => n,
        Err(err) => {
            bail_if_rate_limited(
                &err,
                None,
                Some(ctx.rh_budget),
                ctx.engine,
                clock.now_unix_ms(),
                "Lighter-RH active orders during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    ensure!(
        rh_open_len == 0,
        "Lighter-RH still has {rh_open_len} active order(s) during CancelLease recovery"
    );
    let rh_snap = match ctx.api.rh_position_and_equity(true).await {
        Ok(s) => s,
        Err(err) => {
            bail_if_rate_limited(
                &err,
                None,
                Some(ctx.rh_budget),
                ctx.engine,
                clock.now_unix_ms(),
                "Lighter-RH account during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    if let Some(tx_ts) = rh_snap.transaction_time {
        *ctx.prev_rh_tx_time = Some((*ctx.prev_rh_tx_time).map_or(tx_ts, |p| p.max(tx_ts)));
    }
    let pending_net = ctx.engine.pending_hedge_net_qty();
    let venue_net_after_hedges = arc_pos + rh_snap.position + pending_net;
    let net_tol = (ctx.cfg.lot_size * 0.25).max(1e-9);
    if venue_net_after_hedges.abs() > net_tol {
        ctx.engine.latch_external_halt();
        bail!(
            "CancelLease recovery: venue net position {} (arcus={arc_pos}, rh={}) plus queued hedges {pending_net} leaves {venue_net_after_hedges} unhedged",
            arc_pos + rh_snap.position,
            rh_snap.position
        );
    }
    ctx.engine
        .reconcile_positions(clock.now_unix_ms(), arc_pos, rh_snap.position)?;

    ctx.engine.reset_maker_slots_after_cancel_all();

    if let Some(rh_eq) = rh_snap.equity_usd {
        *ctx.observed_dual_eq = arc_eq + rh_eq;
        *ctx.pnl_at_last_refresh = ctx.engine.total_equity_pnl_usd();
        ctx.daily_loss
            .check(*ctx.observed_dual_eq, utc_day_from_ms(clock.now_unix_ms()))?;
    }

    let mut fresh = CancelLease::new(
        ctx.api.arcus_account().clone(),
        Some(ctx.api.arcus_market_id()),
        build_cancel_lease_policy(ctx.cfg),
    )?;
    if let Err(err) = ctx.api.arcus_renew_cancel_lease(&mut fresh).await {
        bail_if_rate_limited(
            &err,
            Some(ctx.ip_bucket),
            None,
            ctx.engine,
            clock.now_unix_ms(),
            "Arcus schedule_cancel during CancelLease recovery",
        )?;
        return Err(err);
    }
    Ok(fresh)
}

pub(crate) struct HedgeOrderSpec {
    pub(crate) dispatch: HedgeDispatch,
    pub(crate) qty: f64,
    pub(crate) px: f64,
    pub(crate) intent_id: String,
}

pub(crate) struct HedgeVerifyState<'a> {
    pub(crate) prev_rh_pos: &'a mut f64,
    pub(crate) prev_rh_tx_time: &'a mut Option<u64>,
    pub(crate) rh_unverified_zero_fill_pending: &'a mut bool,
    pub(crate) rh_zero_fill_recheck_at_ms: &'a mut Option<u64>,
}

pub(crate) struct HedgeVerifyCtx<'a, C: Clock + 'static> {
    pub(crate) api: &'a dyn CanaryVenueApi,
    pub(crate) cfg: &'a ArcusRhTurnoverConfig,
    pub(crate) rh_budget: &'a mut LighterStandardBudget,
    pub(crate) engine: &'a mut ArcusRhTurnoverEngine,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) gateway: Option<&'a LiveVenueGateway<C>>,
    pub(crate) opts: &'a CanaryLoopOptions,
}

pub(crate) async fn verify_rh_hedge_fill<C: Clock + 'static>(
    ctx: &mut HedgeVerifyCtx<'_, C>,
    spec: HedgeOrderSpec,
    state: &mut HedgeVerifyState<'_>,
    clock: &C,
) -> Result<()> {
    let pos_tol = (ctx.cfg.lot_size * 0.25).max(1e-9);
    let now_ms = clock.now_unix_ms();
    ensure!(
        ctx.rh_budget
            .admit(now_ms, OrderIntentClass::EmergencyHedge, 4)
            .is_allowed()
            && !ctx.rh_budget.is_halted(),
        "Lighter-RH budget halted before hedge dispatch"
    );

    if spec.dispatch.retry_attempt > 0 || *state.rh_unverified_zero_fill_pending {
        let t_pre = clock.now_unix_ms();
        if !ctx.rh_budget.admit_within_hard_cap(t_pre, 1).is_allowed() {
            ctx.engine.latch_external_halt();
            bail!("Lighter-RH hard-cap/cooldown exhausted before retry hedge position check");
        }
        ctx.rh_budget.record_dispatch(t_pre, 1);
        let pre = match ctx.api.rh_position_and_equity(false).await {
            Ok(s) => s,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(ctx.rh_budget),
                    ctx.engine,
                    clock.now_unix_ms(),
                    "Lighter-RH pre-retry position_evidence",
                )?;
                return Err(err);
            }
        };
        if (pre.position - *state.prev_rh_pos).abs() > pos_tol {
            ctx.engine.latch_external_halt();
            bail!(
                "Lighter-RH position moved before retry hedge (late fill of a previous IOC): expected {}, venue {}",
                *state.prev_rh_pos,
                pre.position
            );
        }
        if let Some(ts) = pre.transaction_time {
            *state.prev_rh_tx_time = Some((*state.prev_rh_tx_time).map_or(ts, |p| p.max(ts)));
        }
        *state.rh_unverified_zero_fill_pending = false;
        *state.rh_zero_fill_recheck_at_ms = None;
    }

    let mut trace = LatencyTrace::new();
    let t_decide = clock.now_monotonic_ns();
    trace.set_strategy_decision(t_decide);
    trace.set_risk_admitted(t_decide);
    ctx.rh_budget.record_dispatch(clock.now_unix_ms(), 1);
    let place_res = ctx
        .api
        .rh_place_ioc_hedge(spec.dispatch.side, spec.qty, spec.px, &mut |coi| {
            trace.set_signed(clock.now_monotonic_ns());
            ctx.journal.append(
                &crate::execution::ExecutionJournalRecord::IntentAccepted202 {
                    client_id: spec.intent_id.clone(),
                    order_id: Some(coi.to_string()),
                    status: Some("signed_pre_send".to_owned()),
                    http_status: None,
                    journal_ns: journal_ns_from_ms(clock.now_unix_ms())?,
                },
            )
        })
        .await;
    if place_res.is_ok() {
        trace.set_venue_ack(clock.now_monotonic_ns());
    }
    if let Some(gw) = ctx.gateway {
        gw.record_stage_trace(&trace);
    }
    if let Err(ref err) = place_res {
        bail_if_rate_limited(
            err,
            None,
            Some(ctx.rh_budget),
            ctx.engine,
            clock.now_unix_ms(),
            "Lighter-RH place_order",
        )?;
    }

    let coi = place_res.context("RH IOC submission unresolved; retaining signed intent")?;
    let initial_delay_ms = ctx
        .opts
        .hedge_verify_initial_delay_ms
        .unwrap_or_else(|| ctx.cfg.effective_replay_hedge_delay_ms());
    if initial_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
    }

    let mut verified = None;
    let attempts = ctx.opts.hedge_verify_max_attempts.max(1);
    for attempt in 0..attempts {
        let t_now = clock.now_unix_ms();
        if !ctx.rh_budget.admit_within_hard_cap(t_now, 3).is_allowed() {
            ctx.engine.latch_external_halt();
            bail!("Lighter-RH hard-cap/cooldown exhausted during hedge verification");
        }
        ctx.rh_budget.record_dispatch(t_now, 3);
        let active_cnt = match ctx.api.rh_active_orders_count().await {
            Ok(n) => n,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(ctx.rh_budget),
                    ctx.engine,
                    clock.now_unix_ms(),
                    "Lighter-RH get_active_orders",
                )?;
                return Err(err);
            }
        };
        let snap = match ctx.api.rh_position_and_equity(false).await {
            Ok(s) => s,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(ctx.rh_budget),
                    ctx.engine,
                    clock.now_unix_ms(),
                    "Lighter-RH position_evidence",
                )?;
                return Err(err);
            }
        };
        let terminal_order = if active_cnt == 0 {
            match ctx
                .api
                .rh_terminal_order(coi, ctx.cfg.lighter_rh_market_id)
                .await
            {
                Ok(order) => order,
                Err(err) => {
                    bail_if_rate_limited(
                        &err,
                        None,
                        Some(ctx.rh_budget),
                        ctx.engine,
                        clock.now_unix_ms(),
                        "Lighter-RH terminal_order",
                    )?;
                    return Err(err);
                }
            }
        } else {
            None
        };
        if let Some(order) = terminal_order {
            let filled = rust_decimal::prelude::ToPrimitive::to_f64(&order.filled_base_amount)
                .context("RH fill size overflow")?;
            if filled > spec.qty + 1e-12 {
                ctx.engine.latch_external_halt();
                bail!("RH terminal quantity outside hedge bounds");
            }
            let delta = (snap.position - *state.prev_rh_pos) * spec.dispatch.side.sign();
            let ts_ok = if filled > 0.0 {
                snap.transaction_time.is_some_and(|ts| {
                    ts >= order.transaction_time
                        && state.prev_rh_tx_time.is_none_or(|prev| ts > prev)
                })
            } else {
                // Zero-fill IOC leaves exchange position timestamp unchanged (older than
                // `order.transaction_time` or `None` after WS rollover); require no clock
                // regression and zero position delta, then arm the delayed late-fill recheck.
                state
                    .prev_rh_tx_time
                    .is_none_or(|prev| snap.transaction_time.is_none_or(|ts| ts >= prev))
            };
            if ts_ok && (delta - filled).abs() <= 1e-9 {
                verified = Some((snap, order, filled));
                break;
            }
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(ctx.opts.hedge_verify_retry_ms)).await;
        }
    }

    let (snap, order, filled) = verified.context(
        "RH hedge missing matching terminal order and position transaction_time watermark; retaining reservation",
    )?;
    let avg_px = if order.filled_base_amount.is_zero() {
        None
    } else {
        Some(
            order
                .filled_quote_amount
                .filter(|value| *value > rust_decimal::Decimal::ZERO)
                .context("RH positive fill missing execution notional")?
                / order.filled_base_amount,
        )
    };
    let engine_px = avg_px
        .map(|p| rust_decimal::prelude::ToPrimitive::to_f64(&p).context("RH VWAP overflow"))
        .transpose()?
        .unwrap_or(spec.px);
    let done_ms = clock.now_unix_ms();
    ctx.journal
        .append(&crate::execution::ExecutionJournalRecord::IntentTerminal {
            client_id: spec.intent_id.clone(),
            order_id: Some(coi.to_string()),
            status: order.status,
            filled_qty: order.filled_base_amount.to_string(),
            avg_price: avg_px.map(|p| p.to_string()),
            journal_ns: journal_ns_from_ms(done_ms)?,
            positions: Some(crate::execution::TurnoverPositionAudit {
                arc_pos: Some(ctx.engine.metrics().arc_confirmed_pos.to_string()),
                rh_pos: Some(snap.position.to_string()),
                open_orders_arcus: None,
                open_orders_rh: Some(0),
            }),
        })?;
    let zero_without_clock_advance = filled == 0.0
        && (snap
            .transaction_time
            .is_none_or(|ts| ts < order.transaction_time)
            || snap.transaction_time == *state.prev_rh_tx_time);
    if let Some(ts) = snap.transaction_time {
        *state.prev_rh_tx_time = Some(state.prev_rh_tx_time.map_or(ts, |prev| prev.max(ts)));
    }
    *state.prev_rh_pos = snap.position;
    *state.rh_unverified_zero_fill_pending = zero_without_clock_advance;
    *state.rh_zero_fill_recheck_at_ms =
        zero_without_clock_advance.then(|| done_ms.saturating_add(1_500));
    ctx.rh_budget.record_success();
    ctx.engine
        .on_hedge_complete(done_ms, spec.dispatch.hedge_id, filled, engine_px, false)?;
    Ok(())
}

pub(crate) async fn perform_clean_shutdown<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    cfg: &ArcusRhTurnoverConfig,
    clock: &C,
    sig: &str,
) -> Result<()> {
    ctx.api
        .arcus_cancel_all()
        .await
        .context("cancel all Arcus orders during clean shutdown")?;
    let arc_open_now = await_arcus_open_orders_cleared(
        ctx.api,
        ctx.ip_bucket,
        ctx.engine,
        clock,
        "clean shutdown",
    )
    .await?;
    ensure!(
        arc_open_now.is_empty(),
        "Arcus open orders remain during clean shutdown"
    );
    mandatory_fills_backfill(ctx, clock, "clean shutdown").await?;
    verify_canceled_makers(ctx, cfg.max_venue_clock_skew_ms.max(2_000) * 1_000, clock).await?;
    let rh_open_now = ctx
        .api
        .rh_active_orders_count()
        .await
        .context("verify Lighter-RH open orders empty during clean shutdown")?;
    let arc_pos_now = ctx
        .api
        .arcus_positions()
        .await
        .context("reconcile Arcus position during clean shutdown")?;
    let rh_snap_now = ctx
        .api
        .rh_position_and_equity(false)
        .await
        .context("reconcile Lighter-RH position during clean shutdown")?;
    ctx.engine
        .reconcile_positions(clock.now_unix_ms(), arc_pos_now, rh_snap_now.position)?;
    let m = ctx.engine.metrics();
    ensure!(
        arc_open_now.is_empty()
            && rh_open_now == 0
            && arc_pos_now.abs() <= 1e-9
            && rh_snap_now.position.abs() <= 1e-9
            && m.net_unhedged_pos.abs() <= 1e-9,
        "shutdown unverified after {sig}: arc_open={}, rh_open={}, arc_pos={arc_pos_now}, rh_pos={}",
        arc_open_now.len(),
        rh_open_now,
        rh_snap_now.position
    );

    if cfg.require_arcus_cancel_lease {
        ctx.api
            .arcus_disarm_cancel_lease()
            .await
            .context("disarm Arcus CancelLease during clean shutdown")?;
    }

    ctx.journal
        .write_clean_shutdown(journal_ns_from_ms(clock.now_unix_ms())?)?;
    Ok(())
}

pub(crate) async fn await_arcus_open_orders_cleared<C: Clock>(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    clock: &C,
    ctx_label: &str,
) -> Result<Vec<ArcusOrderSnap>> {
    const CANCEL_ALL_VERIFY_ATTEMPTS: u32 = 5;
    const CANCEL_ALL_VERIFY_RETRY_MS: u64 = 200;

    let mut last = Vec::new();
    for attempt in 0..CANCEL_ALL_VERIFY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(CANCEL_ALL_VERIFY_RETRY_MS)).await;
        }
        let now_ms = clock.now_unix_ms();
        let Some(wait_ms) = ip_bucket.ms_until_acquirable(now_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX)
        else {
            engine.latch_external_halt();
            bail!("{ctx_label}: Arcus IP read bucket cannot fund /v1/openOrders");
        };
        if wait_ms > MAX_FILLS_BUDGET_WAIT_MS {
            engine.latch_external_halt();
            bail!("{ctx_label}: Arcus IP read bucket needs {wait_ms} ms to fund /v1/openOrders");
        }
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        let read_ms = clock.now_unix_ms();
        ensure!(
            ip_bucket
                .try_acquire(read_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE)
                .is_allowed(),
            "{ctx_label}: Arcus IP read bucket refused a funded /v1/openOrders read"
        );
        last = match api.arcus_open_orders().await {
            Ok(v) => {
                ip_bucket.record_success();
                ip_bucket
                    .consume_post_flight(read_ms, arcus_open_orders_post_flight_weight(v.len()));
                v
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ip_bucket),
                    None,
                    engine,
                    clock.now_unix_ms(),
                    "Arcus /v1/openOrders after cancel_all",
                )?;
                return Err(err).with_context(|| format!("{ctx_label}: verify Arcus open orders"));
            }
        };
        if last.is_empty() {
            break;
        }
    }
    Ok(last)
}

#[cfg(test)]
mod p02_ref_price_tests {
    use super::*;
    use crate::execution::{RiskBlockReason, RiskVerdict};

    fn book(bid_px: f64, ask_px: f64) -> VenueBook {
        VenueBook {
            bid_px,
            ask_px,
            bid_sz: 5.0,
            ask_sz: 5.0,
            source_ms: 1_000,
            receipt_ms: 1_000,
        }
    }

    fn params(is_reducing: bool, side: OrderSide, price: f64, ns: u64) -> PretradeRiskParams {
        PretradeRiskParams {
            is_reducing,
            side,
            price,
            since_start_ns: ns,
            daily_loss_breached: is_reducing,
            dms_valid: !is_reducing,
            rate_budget_allowed: !is_reducing,
            ws_recovery_active: is_reducing,
        }
    }

    #[test]
    fn arcus_rh_fat_finger_low_price_uses_ref_px_and_reduce_only_stays_exempt() {
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        engine.reconcile_positions(1_000, 2.0, -2.0).unwrap();
        let mut pipe = PreTradeRiskPipeline::new(150.0).unwrap();

        let ref_px = conservative_books_ref_px(&book(99.5, 100.5), &book(100.0, 102.0));
        assert!((ref_px - 101.0).abs() < 1e-9);

        // Fat-finger $1 limit price with 2.0 base pos values at ref_px=$101 => $202 > $150 cap.
        let entry = pretrade_risk_input_with_ref_px(
            &engine,
            &params(false, OrderSide::Buy, 1.0, 1_000),
            ref_px,
            &mut pipe,
        );
        assert!(entry.projected_exposure_usd >= 200.0);
        assert_eq!(
            pipe.evaluate(&entry),
            RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
        );

        // Invalid books fail closed to +inf and block entries.
        let bad_ref = conservative_books_ref_px(&book(0.0, 0.0), &book(0.0, 0.0));
        assert!(bad_ref.is_infinite());
        let bad = pretrade_risk_input_with_ref_px(
            &engine,
            &params(false, OrderSide::Buy, 10.0, 2_000),
            bad_ref,
            &mut pipe,
        );
        assert!(bad.projected_exposure_usd.is_infinite());
        assert_eq!(
            pipe.evaluate(&bad),
            RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
        );

        // ReduceOnlyExit stays exempt even when ref_px exposure exceeds cap or is +inf.
        let exit = pretrade_risk_input_with_ref_px(
            &engine,
            &params(true, OrderSide::Sell, 1.0, 3_000),
            bad_ref,
            &mut pipe,
        );
        assert_eq!(pipe.evaluate(&exit), RiskVerdict::Allowed);
    }
}
