use super::fills::{FillsCursorState, FillsSyncCtx, mandatory_fills_backfill};
use super::venues::{ArcusOrderSnap, CanaryVenueApi, RhAccountSnap};
use super::{
    FILLS_BACKFILL_MAX_WEIGHT, MAX_FILLS_BUDGET_WAIT_MS, bail_if_rate_limited,
    build_cancel_lease_policy,
};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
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
use crate::runtime::live_dispatch::{
    decimal_to_price_ticks, decimal_to_size_lots, price_ticks_to_decimal, sanitize_slippage_bps,
    size_lots_to_decimal,
};
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, HedgeDispatch, OrderSide,
    TurnoverIntentTerminalInput, journal_ns_from_ms, turnover_intent_terminal_record,
};
use aleph_domain::{Clock, LatencyTrace};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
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
            fills_min_interval_ms: 1_000,
            valuation_refresh_interval_ms: 60_000,
            hedge_verify_initial_delay_ms: None,
            hedge_verify_max_attempts: 6,
            hedge_verify_retry_ms: 100,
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

pub(crate) fn pretrade_risk_input(
    engine: &ArcusRhTurnoverEngine,
    params: &PretradeRiskParams,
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
        projected_exposure_usd: worst_base * params.price,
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

    for ord in ctx.oms.drain_all() {
        ctx.journal.append(&turnover_intent_terminal_record(
            TurnoverIntentTerminalInput {
                intent_id: &ord.intent_id,
                order_id: ord.order_id.clone(),
                status: "canceled_lease_recovery",
                filled_qty: ord.applied_fill_qty(),
                avg_px: ord.price,
                arc_pos,
                rh_pos: rh_snap.position,
                journal_ms: clock.now_unix_ms(),
            },
        )?)?;
    }
    ctx.engine.reset_maker_slots_after_cancel_all();

    if let Some(rh_eq) = rh_snap.equity_usd {
        *ctx.observed_dual_eq = arc_eq + rh_eq;
        *ctx.pnl_at_last_refresh = ctx.engine.total_equity_pnl_usd();
        ctx.daily_loss.check(*ctx.observed_dual_eq, utc_day_now())?;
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
            .admit(now_ms, OrderIntentClass::EmergencyHedge, 3)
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
    trace.set_signed(t_decide);
    trace.set_wire_sent(clock.now_monotonic_ns());
    let tick_dec = Decimal::from_f64_retain(ctx.cfg.tick_size).unwrap_or(Decimal::new(1, 2));
    let lot_dec = Decimal::from_f64_retain(ctx.cfg.lot_size).unwrap_or(Decimal::new(1, 3));
    let px_dec = Decimal::from_f64_retain(spec.px).unwrap_or(Decimal::ZERO);
    let qty_dec = Decimal::from_f64_retain(spec.qty).unwrap_or(Decimal::ZERO);
    let _slip_bps = sanitize_slippage_bps(ctx.cfg.hedge_slippage_bps);
    let (eff_qty, eff_px) = match (
        decimal_to_size_lots(qty_dec, lot_dec).and_then(|l| size_lots_to_decimal(l, lot_dec)),
        decimal_to_price_ticks(px_dec, tick_dec, spec.dispatch.side == OrderSide::Buy)
            .and_then(|t| price_ticks_to_decimal(t, tick_dec)),
    ) {
        (Ok(q), Ok(p)) => (
            q.to_f64().unwrap_or(spec.qty),
            p.to_f64().unwrap_or(spec.px),
        ),
        _ => (spec.qty, spec.px),
    };
    ctx.rh_budget.record_dispatch(clock.now_unix_ms(), 1);
    let place_res = ctx
        .api
        .rh_place_ioc_hedge(spec.dispatch.side, eff_qty, eff_px)
        .await;
    trace.set_venue_ack(clock.now_monotonic_ns());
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

    let initial_delay_ms = ctx
        .opts
        .hedge_verify_initial_delay_ms
        .unwrap_or_else(|| ctx.cfg.effective_replay_hedge_delay_ms());
    if initial_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
    }

    let mut verified_snap: Option<(RhAccountSnap, bool)> = None;
    let mut last_active_cnt: Option<usize> = None;
    let mut last_snap: Option<RhAccountSnap> = None;
    let attempts = ctx.opts.hedge_verify_max_attempts.max(1);
    for attempt in 0..attempts {
        let t_now = clock.now_unix_ms();
        if !ctx.rh_budget.admit_within_hard_cap(t_now, 2).is_allowed() {
            ctx.engine.latch_external_halt();
            bail!("Lighter-RH hard-cap/cooldown exhausted during hedge verification");
        }
        ctx.rh_budget.record_dispatch(t_now, 2);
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
        let tx_fresh = snap
            .transaction_time
            .is_some_and(|ts| state.prev_rh_tx_time.is_none_or(|prev| ts > prev));
        last_active_cnt = Some(active_cnt);
        last_snap = Some(snap.clone());
        if active_cnt == 0 && tx_fresh {
            verified_snap = Some((snap, true));
            break;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(ctx.opts.hedge_verify_retry_ms)).await;
        }
    }

    let (snap, tx_fresh) = match verified_snap {
        Some(pair) => pair,
        None => {
            if place_res.is_ok()
                && last_active_cnt == Some(0)
                && let Some(snap) = last_snap
                && (snap.position - *state.prev_rh_pos).abs() <= 1e-12
            {
                (snap, false)
            } else {
                bail!(
                    "Lighter-RH hedge fill verification failed: stale transaction_time watermark or non-empty active orders"
                );
            }
        }
    };
    ctx.rh_budget.record_success();
    if tx_fresh {
        *state.prev_rh_tx_time = snap.transaction_time;
        *state.rh_unverified_zero_fill_pending = false;
        *state.rh_zero_fill_recheck_at_ms = None;
    } else {
        *state.rh_unverified_zero_fill_pending = true;
        *state.rh_zero_fill_recheck_at_ms = Some(clock.now_unix_ms().saturating_add(1_500));
    }
    let after_pos = snap.position;
    let delta = (after_pos - *state.prev_rh_pos) * spec.dispatch.side.sign();
    if delta < -pos_tol || delta > spec.qty + pos_tol {
        ctx.engine.latch_external_halt();
        bail!(
            "Lighter-RH position change {delta} outside hedge bounds [0, {}]: prev={}, venue={after_pos}",
            spec.qty,
            *state.prev_rh_pos
        );
    }
    let filled = delta.clamp(0.0, spec.qty);
    *state.prev_rh_pos = after_pos;
    let failed = place_res.is_err() && filled <= 1e-12;
    let done_ms = clock.now_unix_ms();
    ctx.engine
        .on_hedge_complete(done_ms, spec.dispatch.hedge_id, filled, spec.px, failed)?;
    ctx.journal.append(&turnover_intent_terminal_record(
        TurnoverIntentTerminalInput {
            intent_id: &spec.intent_id,
            order_id: None,
            status: if failed { "failed" } else { "completed" },
            filled_qty: filled,
            avg_px: spec.px,
            arc_pos: ctx.engine.metrics().arc_confirmed_pos,
            rh_pos: after_pos,
            journal_ms: done_ms,
        },
    )?)?;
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
    if let Err(err) = mandatory_fills_backfill(ctx, clock, "clean shutdown").await {
        tracing::warn!(error = %err, "fills backfill failed during clean shutdown");
    }
    let arc_open_now = await_arcus_open_orders_cleared(
        ctx.api,
        ctx.ip_bucket,
        ctx.engine,
        clock,
        "clean shutdown",
    )
    .await?;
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

    for ord in ctx.oms.drain_all() {
        ctx.journal.append(&turnover_intent_terminal_record(
            TurnoverIntentTerminalInput {
                intent_id: &ord.intent_id,
                order_id: ord.order_id.clone(),
                status: "canceled",
                filled_qty: ord.applied_fill_qty(),
                avg_px: ord.price,
                arc_pos: arc_pos_now,
                rh_pos: rh_snap_now.position,
                journal_ms: clock.now_unix_ms(),
            },
        )?)?;
    }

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
