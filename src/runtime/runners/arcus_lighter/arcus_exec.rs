use super::check_kill_switch;
use super::live_exec::{
    LegDispatchError, LiveExecCtx, LiveLegOrder, PassiveArcusMonitor, TrackedOrderMeta,
};
use super::venues::{ArcusLighterHandles, parse_arcus_position};
use crate::exchanges::arcus::{
    ExecutionError as ArcusExecutionError, HistoryWindow, LimitOrder as ArcusLimitOrder,
    Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, ArcusSubmitOutcome, classify_arcus_submit, verify_arcus_leg_terminal,
};
use crate::strategy::sequential_basis::SequentialLeg;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use aleph_domain::{Clock, LatencyTrace, SystemClock};
use aleph_exec::{ExecutionIntentKind, OmsTimeInForce};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

const RECONCILE_MAX_ATTEMPTS: usize = 12;
const RECONCILE_BASE_MS: u64 = 100;
const RECONCILE_MAX_BACKOFF_MS: u64 = 1_000;

struct PassiveWaitTarget<'a> {
    client_id: &'a str,
    order_id: Option<&'a str>,
    is_buy: bool,
    is_entry: bool,
    limit_price: Decimal,
    budget: Duration,
}

/// Returns `true` when Arcus private WS already confirmed a terminal order status.
async fn wait_passive_arcus_order(
    handles: &ArcusLighterHandles,
    target: PassiveWaitTarget<'_>,
    monitor: Option<PassiveArcusMonitor<'_>>,
    clock: &SystemClock,
) -> bool {
    if target.budget.is_zero() {
        return false;
    }
    let started = Instant::now();
    let cfg = &handles.cfg;
    let threshold_and_fees = cfg.passive_leg1_cancel_threshold_and_fees(target.is_entry);
    let book_cfg = cfg.to_basis_core_config();
    let (mut shm_feed, latch) = match monitor {
        Some(m) => (Some(m.shm_feed), Some(m.latch)),
        None => (None, None),
    };
    loop {
        if let Some(ws) = handles.arc_ws.as_ref()
            && ws.is_terminal(target.client_id, target.order_id)
        {
            return true;
        }
        if let Some(l) = latch
            && (l.is_triggered() || check_kill_switch(cfg.kill_switch_path.as_deref()).is_some())
        {
            return false;
        }
        if let (Some((threshold_bp, fees)), Some(Some(feed))) =
            (threshold_and_fees, shm_feed.as_deref_mut())
        {
            let now_ms = clock.now_unix_ms();
            let cancel_edge = match feed.read_books(cfg, now_ms) {
                Some((ref pri, ref hedge))
                    if book_cfg.book_problem(now_ms, pri, hedge).is_none() =>
                {
                    match passive_leg1_net_edge_bps(target.is_buy, target.limit_price, hedge, fees)
                    {
                        Some(edge) => edge < threshold_bp,
                        None => true,
                    }
                }
                _ => true,
            };
            if cancel_edge {
                return false;
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= target.budget {
            return false;
        }
        let step = (target.budget - elapsed)
            .min(Duration::from_millis(cfg.poll_interval_ms.clamp(10, 50)));
        if let Some(ws) = handles.arc_ws.as_ref() {
            tokio::select! {
                _ = ws.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        } else {
            tokio::time::sleep(step).await;
        }
    }
}

pub(crate) async fn execute_arcus_leg(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    norm_qty: Decimal,
    norm_px: Decimal,
    trace: &mut LatencyTrace,
    monitor: Option<PassiveArcusMonitor<'_>>,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let arc_trading = ctx
        .handles
        .arc_trading
        .as_ref()
        .context("missing ArcusTrading")
        .map_err(LegDispatchError::PreSubmit)?;
    let before_positions = ctx
        .handles
        .arc_info
        .positions(&ctx.handles.arc_account)
        .await
        .map_err(LegDispatchError::PreSubmit)?;
    let before_pos = parse_arcus_position(&before_positions, ctx.handles.arc_market.market_id);

    let arc_side = if order_req.is_buy {
        ArcusSide::Buy
    } else {
        ArcusSide::Sell
    };
    let arc_tif = match order_req.time_in_force {
        OmsTimeInForce::Alo => ArcusTif::Alo,
        OmsTimeInForce::Ioc => ArcusTif::Ioc,
        OmsTimeInForce::Fok => ArcusTif::Fok,
        OmsTimeInForce::Gtt => ArcusTif::Gtt,
    };
    let prepared = arc_trading
        .prepare_limit(
            &ctx.handles.arc_market,
            ArcusLimitOrder {
                side: arc_side,
                quantity: norm_qty,
                price: norm_px,
                time_in_force: arc_tif,
                reduce_only: order_req.reduce_only,
                client_id: order_req.client_id,
            },
        )
        .map_err(LegDispatchError::PreSubmit)?;
    trace.set_signed(ctx.clock.now_monotonic_ns());
    let sent_at_ms = ctx.clock.now_unix_ms();
    let submit_res = arc_trading.submit_limit_traced(prepared, trace).await;

    if let Err(ref err) = submit_res
        && err
            .downcast_ref::<ArcusExecutionError>()
            .is_some_and(|e| matches!(e, ArcusExecutionError::RateLimited { .. }))
    {
        let _ = ctx.engine.budget_mut().record_rate_limit(
            SequentialLeg::Entropy,
            order_req.now_ms,
            None,
        );
    }
    let outcome = classify_arcus_submit(&submit_res, order_req.client_id);
    if !matches!(
        outcome,
        ArcusSubmitOutcome::HardRejected { .. } | ArcusSubmitOutcome::Ambiguous { .. }
    ) {
        ctx.engine
            .budget_mut()
            .record_success(SequentialLeg::Entropy);
    }

    let oid_ref = match &outcome {
        ArcusSubmitOutcome::GatewayAccepted { order_id, .. }
        | ArcusSubmitOutcome::GatewayRejected { order_id, .. } => order_id.clone(),
        _ => None,
    };
    let arc_meta = |err: anyhow::Error| LegDispatchError::Uncertain {
        err,
        meta: Box::new(TrackedOrderMeta {
            leg: SequentialLeg::Entropy,
            client_id: order_req.client_id.to_owned(),
            is_buy: order_req.is_buy,
            qty: norm_qty,
            limit_price: norm_px,
            sent_at_ms,
            before_pos,
            arc_oid: oid_ref.clone(),
            lighter_coi: None,
        }),
    };

    if let ArcusSubmitOutcome::GatewayAccepted {
        http_status,
        ref order_id,
    } = outcome
    {
        ctx.journal
            .append(&ExecutionJournalRecord::IntentAccepted202 {
                client_id: order_req.client_id.to_owned(),
                order_id: order_id.clone(),
                journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                http_status: Some(http_status),
                status: Some("accepted".to_owned()),
            })
            .map_err(&arc_meta)?;
    }

    if matches!(outcome, ArcusSubmitOutcome::GatewayAccepted { .. })
        && let Some(wait_budget) = ctx.handles.cfg.passive_order_wait(
            order_req.leg,
            order_req.intent_kind,
            order_req.time_in_force,
        )
    {
        let ws_terminal = wait_passive_arcus_order(
            ctx.handles,
            PassiveWaitTarget {
                client_id: order_req.client_id,
                order_id: oid_ref.as_deref(),
                is_buy: order_req.is_buy,
                is_entry: order_req.intent_kind == ExecutionIntentKind::RiskIncreasingEntry,
                limit_price: norm_px,
                budget: wait_budget,
            },
            monitor,
            ctx.clock,
        )
        .await;
        if !ws_terminal {
            if let Some(ref oid) = oid_ref {
                let _ = arc_trading
                    .cancel_by_order_id(ctx.handles.arc_market.market_id, oid)
                    .await;
            } else {
                let _ = arc_trading
                    .cancel_by_client_id(ctx.handles.arc_market.market_id, order_req.client_id)
                    .await;
            }
        }
    }

    let intent = ArcusLegIntent {
        market_id: ctx.handles.arc_market.market_id,
        client_id: order_req.client_id.to_owned(),
        side: arc_side,
        qty: norm_qty,
        limit_price: norm_px,
        sent_at_us: sent_at_ms.saturating_mul(1_000),
        prev_inv_arc: before_pos,
    };
    let win = HistoryWindow {
        from_us: Some(intent.sent_at_us.saturating_sub(10_000_000)),
        to_us: None,
        limit: Some(500),
    };

    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let round: Result<Option<crate::strategy::arcus_xyz_basis::VerifiedLegTerminal>> = async {
            let direct_fut = async {
                match oid_ref.as_deref() {
                    Some(oid) => {
                        ctx.handles
                            .arc_info
                            .order(&ctx.handles.arc_account, oid)
                            .await
                    }
                    None => Ok(None),
                }
            };
            let (direct_ord, open_ords, hist_ords, fills, positions) = tokio::try_join!(
                direct_fut,
                ctx.handles.arc_info.complete_market_open_orders(
                    &ctx.handles.arc_account,
                    ctx.handles.arc_market.market_id,
                    500,
                ),
                ctx.handles.arc_info.order_history_scoped(
                    &ctx.handles.arc_account,
                    &win,
                    Some(ctx.handles.arc_market.market_id),
                    &[],
                ),
                ctx.handles.arc_info.fills_scoped(
                    &ctx.handles.arc_account,
                    &win,
                    Some(ctx.handles.arc_market.market_id),
                ),
                ctx.handles.arc_info.positions(&ctx.handles.arc_account),
            )?;
            let inv_arc = parse_arcus_position(&positions, ctx.handles.arc_market.market_id);
            if order_req.time_in_force == OmsTimeInForce::Alo
                && open_ords.iter().any(|o| {
                    o.client_id.as_deref() == Some(order_req.client_id)
                        || oid_ref.as_deref().is_some_and(|oid| o.order_id == oid)
                })
            {
                if let Some(ref oid) = oid_ref {
                    let _ = arc_trading
                        .cancel_by_order_id(ctx.handles.arc_market.market_id, oid)
                        .await;
                } else {
                    let _ = arc_trading
                        .cancel_by_client_id(ctx.handles.arc_market.market_id, order_req.client_id)
                        .await;
                }
            }
            ArcusAccountEvidence {
                direct: direct_ord.as_ref(),
                open: &open_ords,
                history: &hist_ords,
                fills: &fills,
                position: inv_arc,
            }
            .verify_terminal(
                &intent,
                &outcome,
                oid_ref.as_deref(),
                &ctx.handles.arc_market.quote_asset,
                ctx.telemetry.as_ref(),
            )
        }
        .await;

        match round {
            Ok(Some(verified)) => {
                let avg_px = verified.avg_price.unwrap_or(Decimal::ZERO);
                ctx.journal
                    .append(&ExecutionJournalRecord::IntentTerminal {
                        client_id: order_req.client_id.to_owned(),
                        order_id: oid_ref.clone(),
                        status: verified.status.clone(),
                        filled_qty: verified.filled_qty.to_string(),
                        avg_price: verified.avg_price.map(|p| p.to_string()),
                        journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                        positions: Some(ctx.engine.position_audit()),
                    })
                    .map_err(&arc_meta)?;
                return Ok((verified.filled_qty, avg_px, oid_ref, verified.status));
            }
            Ok(None) if attempt + 1 < RECONCILE_MAX_ATTEMPTS => {}
            Ok(None) => {
                return Err(arc_meta(anyhow::anyhow!(
                    "Arcus order {} remained non-terminal after {} attempts",
                    order_req.client_id,
                    RECONCILE_MAX_ATTEMPTS
                )));
            }
            Err(err) if attempt + 1 >= RECONCILE_MAX_ATTEMPTS => {
                return Err(arc_meta(err));
            }
            Err(_) => {}
        }
        let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
        let delay = RECONCILE_BASE_MS
            .saturating_mul(1_u64 << shift)
            .min(RECONCILE_MAX_BACKOFF_MS);
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    Err(arc_meta(anyhow::anyhow!(
        "Arcus reconcile loop exited unexpectedly for {}",
        order_req.client_id
    )))
}

pub(super) struct ArcusAccountEvidence<'a> {
    pub(super) direct: Option<&'a crate::exchanges::arcus::Order>,
    pub(super) open: &'a [crate::exchanges::arcus::Order],
    pub(super) history: &'a [crate::exchanges::arcus::Order],
    pub(super) fills: &'a [crate::exchanges::arcus::Fill],
    pub(super) position: Decimal,
}

impl ArcusAccountEvidence<'_> {
    pub(super) fn resolved_order_id<'a>(
        &'a self,
        intent: &ArcusLegIntent,
        receipt_oid: Option<&'a str>,
    ) -> Option<&'a str> {
        receipt_oid
            .or_else(|| self.direct.map(|o| o.order_id.as_str()))
            .or_else(|| {
                self.history
                    .iter()
                    .find(|o| o.client_id.as_deref() == Some(intent.client_id.as_str()))
                    .map(|o| o.order_id.as_str())
            })
            .or_else(|| {
                self.fills
                    .iter()
                    .find(|f| f.client_id.as_deref() == Some(intent.client_id.as_str()))
                    .map(|f| f.order_id.as_str())
            })
    }

    pub(super) fn verify_terminal(
        &self,
        intent: &ArcusLegIntent,
        submit: &ArcusSubmitOutcome,
        receipt_oid: Option<&str>,
        quote_asset: &str,
        telemetry: Option<&crate::telemetry_sink::basis::BasisTelemetry>,
    ) -> Result<Option<crate::strategy::arcus_xyz_basis::VerifiedLegTerminal>> {
        let terminal = verify_arcus_leg_terminal(
            intent,
            submit,
            self.direct,
            self.open,
            self.history,
            self.fills,
            self.position,
        )?;
        if let (Some(verified), Some(sink)) = (&terminal, telemetry)
            && verified.filled_qty > Decimal::ZERO
            && let Some(oid) = self.resolved_order_id(intent, receipt_oid)
        {
            sink.verified_arcus_fills(intent, oid, verified.filled_qty, quote_asset, self.fills);
        }
        Ok(terminal)
    }
}

#[cfg(test)]
#[path = "arcus_fill_tests.rs"]
mod fill_tests;
