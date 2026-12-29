use super::budget::PendingMarkoutRecord;
use super::live_exec_seq_recovery::UnsentFollowupExpired;
use super::live_shutdown::{emit_basis_snapshot, handle_canary_shutdown};
use super::preflight::LiveHandles;
use super::risk::{EquityBasis, MtmStopStore, PersistentHaltGate};
use super::venues::{
    ARCUS_DMS_TRACK_ID, RECONCILE_BASE_BACKOFF_MS, RECONCILE_MAX_ATTEMPTS, Valuation,
    VenueSnapshot, fetch_arcus_book, query_hl_order_evidence, reconcile_backoff_ms,
    reconcile_both_venues_positions, valuation,
};
use super::{build_xyz_hedge_fill_record, retry_with_backoff, utc_day_from_clock};
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::arcus::{self, HistoryWindow};
#[cfg(test)]
use crate::exchanges::arcus::{ArcusTrading, LimitOrder, Market as ArcusMarket};
use crate::exchanges::hyperliquid::{
    ExecutionStatus as HlExecutionStatus, HlOrderDispatchError, HlWsSubmitError, OrderAction,
    SubmissionError as HlSubmissionError, submit_hl_orders_ws_or_rest,
};
use crate::execution::{CancelLeaseSupervisor, PreTradeRiskPipeline};
use crate::order_budget::{MultiBucketOrderBudget, looks_like_rate_limit_error};
use crate::runtime::app_harness::renew_arcus_dms_lease;
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegIntent, ArcusSubmitOutcome, ArcusXyzBasisConfig,
    ArcusXyzBasisEngine, BasisJournal, BasisJournalEvent, HlLegIntent, HlSubmitOutcome,
    VerifiedLegTerminal, verify_arcus_leg_terminal, verify_hl_leg_terminal,
};
use crate::telemetry_sink::TelemetrySink;
use aleph_domain::{Clock, LatencyStage, LatencyTrace, MonotonicNs, SystemClock};
use aleph_exec::ExposureReservationLedger;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub(crate) const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 12;
pub(crate) const MAX_CONSECUTIVE_LEASE_RECOVERY_FAILURES: u32 = 3;
pub(crate) const MAX_CONSECUTIVE_RESIDUAL_REJECTS: u32 = 3;

pub(crate) struct LiveStaticCtx<'a> {
    pub(crate) handles: &'a LiveHandles,
    pub(crate) cfg: &'a ArcusXyzBasisConfig,
    pub(crate) journal: &'a BasisJournal,
    pub(crate) exposure_ledger: Arc<ExposureReservationLedger>,
    pub(crate) telemetry: Option<&'a TelemetrySink>,
    pub(crate) session_start_equity: f64,
    pub(crate) gateway: &'a LiveVenueGateway<SystemClock>,
    pub(crate) pegs: tokio::sync::watch::Receiver<super::pegs::PegSnapshot>,
    pub(crate) clock: &'a SystemClock,
    pub(crate) shutdown_done: AtomicBool,
    /// When `Some`, [`super::live_shutdown::handle_canary_shutdown`] records the shutdown signal
    /// here and returns immediately so the outer multi-symbol portfolio coordinator executes
    /// full-portfolio cancellation, verification, and account-wide DMS disarm across ALL slots.
    pub(crate) defer_shutdown_to_portfolio: Option<std::sync::Mutex<Option<String>>>,
}

impl LiveStaticCtx<'_> {
    /// A delegated slot shares the fill stream, but only its portfolio coordinator
    /// can publish a session snapshot or close the writer.
    pub(super) fn session_telemetry(&self) -> Option<&TelemetrySink> {
        self.telemetry
            .filter(|_| self.defer_shutdown_to_portfolio.is_none())
    }
}

pub(crate) struct LiveMutableState {
    pub(crate) shm_feed: Option<super::venues::ShmBookFeed>,
    pub(crate) engine: ArcusXyzBasisEngine,
    pub(crate) basis: EquityBasis,
    pub(crate) daily_loss: DailyLossGuard,
    pub(crate) halt_gate: PersistentHaltGate,
    pub(crate) mtm_store: MtmStopStore,
    pub(crate) dms_supervisor: CancelLeaseSupervisor,
    pub(crate) order_budget: MultiBucketOrderBudget,
    pub(crate) risk_pipeline: PreTradeRiskPipeline,
    pub(crate) session_eq: f64,
    pub(crate) dynamic_max_notional_usd: f64,
    pub(crate) consecutive_poll_errors: u32,
    pub(crate) consecutive_lease_errors: u32,
    pub(crate) consecutive_residual_rejects: u32,
    pub(crate) last_arc_snap: Option<ArcusBookSnapshot>,
    pub(crate) cached_account: Option<(VenueSnapshot, u64)>,
    pub(crate) arcus_order_rate_limited: bool,
    pub(crate) hl_order_rate_limited: bool,
    pub(crate) pending_markouts: VecDeque<PendingMarkoutRecord>,
    pub(crate) last_snapshot_mono_ns: Option<u64>,
    pub(crate) process_started_mono_ns: u64,
    /// When `true`, `finalize_reconciled_intent` skips single-symbol `EquityBasis::persist`
    /// so the multi-symbol portfolio coordinator persists its unified checkpoint atomically.
    pub(crate) skip_basis_persist: bool,
}

async fn observe_submission_impl<T>(
    ctx: &LiveStaticCtx<'_>,
    decision: MonotonicNs,
    signed: MonotonicNs,
    is_hedge: bool,
    submit: impl Future<Output = Result<T>>,
) -> Result<T> {
    let result = submit.await;
    let trace = submission_latency(decision, signed, ctx.clock.now_monotonic_ns(), &result);
    if is_hedge {
        ctx.gateway.record_hedge_stage_trace(&trace);
    } else {
        ctx.gateway.record_stage_trace(&trace);
    }
    result
}

pub(crate) async fn observe_submission<T>(
    ctx: &LiveStaticCtx<'_>,
    decision: MonotonicNs,
    signed: MonotonicNs,
    submit: impl Future<Output = Result<T>>,
) -> Result<T> {
    observe_submission_impl(ctx, decision, signed, false, submit).await
}

fn record_hl_trace(ctx: &LiveStaticCtx<'_>, is_hedge: bool, trace: &LatencyTrace) {
    if is_hedge {
        ctx.gateway.record_hedge_stage_trace(trace);
    } else {
        ctx.gateway.record_stage_trace(trace);
    }
}

/// Submit a Hyperliquid `OrderAction` over the persistent `HyperliquidWsExecSession` when
/// connected, falling back strictly on pre-wire `NotSent` to REST `/exchange`. When
/// `submit_before_ns` is set, aborts with [`UnsentFollowupExpired`] if signing or lock acquisition
/// runs past the monotonic quote deadline before touching the wire.
pub(crate) async fn dispatch_hl_order_action(
    ctx: &LiveStaticCtx<'_>,
    action: &OrderAction,
    decision_mono: MonotonicNs,
    is_hedge: bool,
    submit_before_ns: Option<u64>,
) -> Result<Vec<HlExecutionStatus>> {
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(decision_mono);
    trace.set_risk_admitted(decision_mono);
    if let Some(deadline_ns) = submit_before_ns {
        if let Some(ws_arc) = ctx.handles.hl_ws_exec.as_ref() {
            let rem = deadline_ns.saturating_sub(ctx.clock.now_monotonic_ns().0);
            if rem == 0 {
                return Err(UnsentFollowupExpired.into());
            }
            let mut ws = tokio::time::timeout(Duration::from_nanos(rem), ws_arc.lock())
                .await
                .map_err(|_| UnsentFollowupExpired)?;
            ws.drain_events();
            if ws.is_connected() {
                let ws_exp = ctx.clock.now_unix_ms().saturating_add(5_000);
                let rem = deadline_ns.saturating_sub(ctx.clock.now_monotonic_ns().0);
                if rem == 0 {
                    return Err(UnsentFollowupExpired.into());
                }
                let op = tokio::time::timeout(
                    Duration::from_nanos(rem),
                    ctx.handles
                        .hl_trading
                        .sign_order_ws_op(action, Some(ws_exp)),
                )
                .await
                .map_err(|_| UnsentFollowupExpired)??;
                if ctx.clock.now_monotonic_ns().0 >= deadline_ns {
                    return Err(UnsentFollowupExpired.into());
                }
                trace.set_signed(ctx.clock.now_monotonic_ns());
                match ws
                    .submit_action(
                        op,
                        "order",
                        action.orders.len(),
                        &ctx.handles.hl_trading,
                        Some(&mut trace),
                        Some(ctx.clock),
                    )
                    .await
                {
                    Ok(statuses) => {
                        tracing::info!(orders = action.orders.len(), "hl_ws_post_ok");
                        record_hl_trace(ctx, is_hedge, &trace);
                        return Ok(statuses);
                    }
                    Err(HlWsSubmitError::NotSent(reason)) => {
                        tracing::warn!(
                            error = %reason,
                            "HL WS followup unsent; falling back to REST /exchange"
                        );
                    }
                    Err(HlWsSubmitError::DefiniteReject(err) | HlWsSubmitError::Uncertain(err)) => {
                        record_hl_trace(ctx, is_hedge, &trace);
                        return Err(err);
                    }
                }
            }
        }
        let rem = deadline_ns.saturating_sub(ctx.clock.now_monotonic_ns().0);
        if rem == 0 {
            return Err(UnsentFollowupExpired.into());
        }
        let rest_exp = ctx.clock.now_unix_ms().saturating_add(5_000);
        let prepared = tokio::time::timeout(
            Duration::from_nanos(rem),
            ctx.handles
                .hl_trading
                .prepare_orders(action, Some(rest_exp)),
        )
        .await
        .map_err(|_| UnsentFollowupExpired)??;
        let signed_mono = ctx.clock.now_monotonic_ns();
        if signed_mono.0 >= deadline_ns {
            return Err(UnsentFollowupExpired.into());
        }
        return observe_submission_impl(ctx, decision_mono, signed_mono, is_hedge, prepared.send())
            .await;
    }

    let res = submit_hl_orders_ws_or_rest(
        ctx.handles.hl_ws_exec.as_ref(),
        &ctx.handles.hl_trading,
        action,
        Some(&mut trace),
        Some(ctx.clock),
    )
    .await;
    let out = match res {
        Ok((statuses, _transport)) => Ok(statuses),
        Err(HlOrderDispatchError::PreSubmit(err) | HlOrderDispatchError::Uncertain { err, .. }) => {
            if matches!(
                err.downcast_ref::<HlSubmissionError>(),
                Some(HlSubmissionError::Rejected(_))
            ) && trace
                .stage_delta_ns(LatencyStage::StrategyDecision, LatencyStage::VenueAck)
                .is_none()
            {
                trace.set_venue_ack(ctx.clock.now_monotonic_ns());
            }
            Err(err)
        }
    };
    record_hl_trace(ctx, is_hedge, &trace);
    out
}

pub(crate) fn submission_latency<T>(
    decision_mono: MonotonicNs,
    signed_mono: MonotonicNs,
    returned_mono: MonotonicNs,
    result: &Result<T>,
) -> LatencyTrace {
    use crate::exchanges::{arcus::ExecutionError, hyperliquid::SubmissionError};
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(decision_mono);
    trace.set_risk_admitted(decision_mono);
    trace.set_signed(signed_mono);
    let venue_replied = match result {
        Ok(_) => true,
        Err(err) => {
            matches!(
                err.downcast_ref::<ExecutionError>(),
                Some(
                    ExecutionError::Rejected { .. }
                        | ExecutionError::RateLimited { .. }
                        | ExecutionError::TransmissionFailed { .. }
                )
            ) || matches!(
                err.downcast_ref::<SubmissionError>(),
                Some(SubmissionError::Rejected(_))
            )
        }
    };
    if venue_replied {
        trace.set_venue_ack(returned_mono);
    }
    trace
}

pub(crate) fn is_fatal_verify_error(hl_submit: &HlSubmitOutcome, msg: &str) -> bool {
    matches!(hl_submit, HlSubmitOutcome::UnexpectedResting { .. })
        || [
            "disagrees",
            "still open",
            "unexpectedly rested",
            "malformed",
            "duplicate",
            "differs",
            "exceeded",
            "conflicting",
            "non-positive",
            "empty trade_id",
            "wrong market",
            "foreign market",
            "mismatch",
        ]
        .iter()
        .any(|kw| msg.contains(kw))
}

async fn query_arcus_order_opt(
    handles: &LiveHandles,
    order_id: Option<&str>,
) -> Result<Option<arcus::Order>> {
    match order_id {
        Some(oid) => handles.arc_info.order(&handles.arc_account, oid).await,
        None => Ok(None),
    }
}

pub(crate) async fn verify_intent_round(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    arc_ctx: Option<(&ArcusLegIntent, &ArcusSubmitOutcome)>,
    hl_ctx: Option<(&HlLegIntent, &HlSubmitOutcome)>,
) -> Result<
    Option<(
        Option<VerifiedLegTerminal>,
        Option<VerifiedLegTerminal>,
        VenueSnapshot,
    )>,
> {
    let hl_evidence = match hl_ctx {
        Some((hl_intent, hl_submit)) => {
            Some(query_hl_order_evidence(handles, cfg, hl_intent, hl_submit).await?)
        }
        None => None,
    };

    let arc_evidence = match arc_ctx {
        Some((arc_intent, arc_submit)) => {
            let oid = match arc_submit {
                ArcusSubmitOutcome::GatewayAccepted { order_id, .. }
                | ArcusSubmitOutcome::GatewayRejected { order_id, .. } => order_id.as_deref(),
                ArcusSubmitOutcome::HardRejected { .. } | ArcusSubmitOutcome::Ambiguous { .. } => {
                    None
                }
            };
            let arc_win = HistoryWindow {
                from_us: Some(arc_intent.sent_at_us.saturating_sub(5_000_000)),
                to_us: None,
                limit: Some(100),
            };
            let (direct_ord, arc_open, arc_hist, arc_fills) = tokio::try_join!(
                query_arcus_order_opt(handles, oid),
                handles.arc_info.complete_market_open_orders(
                    &handles.arc_account,
                    arc_intent.market_id,
                    100
                ),
                handles.arc_info.order_history_scoped(
                    &handles.arc_account,
                    &arc_win,
                    Some(arc_intent.market_id),
                    &[]
                ),
                handles.arc_info.fills_scoped(
                    &handles.arc_account,
                    &arc_win,
                    Some(arc_intent.market_id)
                ),
            )?;
            Some((direct_ord, arc_open, arc_hist, arc_fills))
        }
        None => None,
    };

    let snap = reconcile_both_venues_positions(handles, cfg).await?;
    let hl_proof = match (hl_ctx, hl_evidence.as_ref()) {
        (Some((hl_intent, hl_submit)), Some((hl_lookup, hl_open))) => verify_hl_leg_terminal(
            hl_intent,
            hl_submit,
            hl_lookup,
            hl_open,
            snap.inv_xyz,
            snap.hl_account_time_ms,
        )?
        .map(Some),
        (None, None) => Some(None),
        _ => unreachable!(),
    };
    let arc_proof = match (arc_ctx, arc_evidence.as_ref()) {
        (Some((arc_intent, arc_submit)), Some((direct_ord, arc_open, arc_hist, arc_fills))) => {
            verify_arcus_leg_terminal(
                arc_intent,
                arc_submit,
                direct_ord.as_ref(),
                arc_open,
                arc_hist,
                arc_fills,
                snap.inv_arc,
            )?
            .map(Some)
        }
        (None, None) => Some(None),
        _ => unreachable!(),
    };
    match (arc_proof, hl_proof) {
        (Some(arc_p), Some(hl_p)) => Ok(Some((arc_p, hl_p, snap))),
        (arc_p, hl_p) => {
            tracing::warn!(
                arc_verified = arc_p.is_some(),
                hl_verified = hl_p.is_some(),
                hl_lookup_found = hl_evidence.as_ref().is_some_and(|(l, _)| matches!(
                    l,
                    crate::exchanges::hyperliquid::OrderLookup::Found(_)
                )),
                hl_account_time_ms = snap.hl_account_time_ms,
                inv_arc = %snap.inv_arc,
                inv_xyz = %snap.inv_xyz,
                "reconcile_intent_round_non_terminal"
            );
            Ok(None)
        }
    }
}

pub(crate) async fn verify_single_leg_terminal(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    intent_id: &str,
    arc_ctx: Option<(&ArcusLegIntent, &ArcusSubmitOutcome)>,
    hl_ctx: Option<(&HlLegIntent, &HlSubmitOutcome)>,
) -> Result<(
    Option<VerifiedLegTerminal>,
    Option<VerifiedLegTerminal>,
    VenueSnapshot,
)> {
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let mut is_rate_limit = false;
        match verify_intent_round(handles, cfg, arc_ctx, hl_ctx).await {
            Ok(Some(res)) => return Ok(res),
            Ok(None) if attempt + 1 < RECONCILE_MAX_ATTEMPTS => {}
            Ok(None) => {
                bail!(
                    "authoritative Leg 1 reconciliation remained non-terminal for {intent_id}; keeping restart barrier armed"
                );
            }
            Err(err) => {
                let err_msg = format!("{err:#}");
                is_rate_limit = looks_like_rate_limit_error(&err_msg);
                let is_fatal_verify = hl_ctx
                    .is_some_and(|(_, hl_submit)| is_fatal_verify_error(hl_submit, &err_msg))
                    || arc_ctx.is_some()
                        && is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, &err_msg);
                if is_fatal_verify || attempt + 1 >= RECONCILE_MAX_ATTEMPTS {
                    return Err(err);
                }
            }
        }
        let delay_ms = reconcile_backoff_ms(attempt, is_rate_limit);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    bail!("missing resolved authoritative Leg 1 proof for {intent_id}")
}

pub(crate) fn release_on_verified_terminal<T>(
    mut dispatched: aleph_exec::DispatchedOrder,
    verify_res: Result<T>,
    reason: &str,
) -> Result<T> {
    match verify_res {
        Ok(val) => {
            let _ = dispatched.release_terminal(reason);
            Ok(val)
        }
        Err(err) => {
            let _ = dispatched.disarm_guard();
            Err(err)
        }
    }
}

pub(crate) struct FinalizedIntentResult {
    pub(crate) hl_rejected: bool,
    pub(crate) arc_proof: Option<VerifiedLegTerminal>,
    pub(crate) hl_proof: Option<VerifiedLegTerminal>,
}

pub(crate) struct FinalizeIntentParams<'a> {
    pub(crate) lease_ok: bool,
    pub(crate) kind: &'a str,
    pub(crate) intent_id: String,
    pub(crate) arc_ctx: Option<(&'a ArcusLegIntent, &'a ArcusSubmitOutcome)>,
    pub(crate) hl_ctx: Option<(&'a HlLegIntent, &'a HlSubmitOutcome)>,
    pub(crate) preverified: Option<(
        Option<VerifiedLegTerminal>,
        Option<VerifiedLegTerminal>,
        VenueSnapshot,
    )>,
    pub(crate) exec_ms: f64,
}

pub(crate) async fn finalize_reconciled_intent(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    params: FinalizeIntentParams<'_>,
) -> Result<FinalizedIntentResult> {
    let rec_started_ns = ctx.clock.now_monotonic_ns().0;
    let mut resolved = params.preverified;
    if resolved.is_none() {
        for attempt in 0..RECONCILE_MAX_ATTEMPTS {
            let mut is_rate_limit = false;
            match verify_intent_round(ctx.handles, ctx.cfg, params.arc_ctx, params.hl_ctx).await {
                Ok(Some(res)) => {
                    resolved = Some(res);
                    break;
                }
                Ok(None) if attempt + 1 < RECONCILE_MAX_ATTEMPTS => {}
                Ok(None) => {
                    if let Some(sink) = ctx.session_telemetry() {
                        let _ = sink.stopped().await;
                    }
                    bail!(
                        "authoritative reconciliation remained non-terminal for {}; keeping restart barrier armed",
                        params.intent_id
                    );
                }
                Err(err) => {
                    let err_msg = format!("{err:#}");
                    is_rate_limit = looks_like_rate_limit_error(&err_msg);
                    let is_fatal_verify = params
                        .hl_ctx
                        .is_some_and(|(_, hl_submit)| is_fatal_verify_error(hl_submit, &err_msg))
                        || params.arc_ctx.is_some()
                            && is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, &err_msg);
                    if is_fatal_verify || attempt + 1 >= RECONCILE_MAX_ATTEMPTS {
                        if let Some(sink) = ctx.session_telemetry() {
                            let _ = sink.stopped().await;
                        }
                        return Err(err);
                    }
                }
            }
            let delay_ms = reconcile_backoff_ms(attempt, is_rate_limit);
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
    let (arc_proof, hl_proof, snap) = resolved
        .context("missing resolved authoritative intent proof; keeping restart barrier armed")?;

    let reconcile_ms = ctx
        .clock
        .now_monotonic_ns()
        .0
        .saturating_sub(rec_started_ns) as f64
        / 1_000_000.0;
    let terminal_status = if params.arc_ctx.is_some() && params.hl_ctx.is_some() {
        "reconciled_verified_pair"
    } else {
        "reconciled_verified_residual"
    };
    let is_exit = params.kind == "exit_pair";
    let hl_fee_rate = ctx.cfg.hl_fee_rate(is_exit);
    if let Some(hl_p) = &hl_proof
        && let Some((hl_intent, _)) = params.hl_ctx
    {
        let signed_hl_fill = if hl_intent.is_buy {
            hl_p.filled_qty
        } else {
            -hl_p.filled_qty
        };
        if let Some(sink) = ctx.telemetry
            && let Some(rec) = build_xyz_hedge_fill_record(
                hl_intent.cloid.clone(),
                signed_hl_fill,
                hl_p.avg_price,
                hl_intent.limit_price,
                snap.inv_xyz,
                hl_fee_rate,
            )
        {
            sink.hedge_fill(rec);
        }
    }
    if let Some(arc_p) = &arc_proof
        && let Some((arc_i, _)) = params.arc_ctx
        && arc_p.filled_qty > Decimal::ZERO
    {
        state.basis.arc.record_verified_fill(
            arc_i.side,
            arc_p,
            &ctx.handles.arc_market.quote_asset,
        )?;
    }
    ensure!(
        state.basis.arc.position() == snap.inv_arc,
        "fill ledger differs from authoritative Arcus position"
    );
    let (arc_snap, hl_rx) = if let Some((arc, _, hl_rx)) = state
        .shm_feed
        .as_mut()
        .and_then(|feed| feed.read_books(ctx.cfg, ctx.clock.now_unix_ms()))
    {
        (arc, hl_rx)
    } else {
        let arc = retry_with_backoff(RECONCILE_MAX_ATTEMPTS, RECONCILE_BASE_BACKOFF_MS, || {
            fetch_arcus_book(ctx.handles, ctx.cfg, ctx.clock)
        })
        .await?;
        let hl_rx = snap.hl_account_time_ms.max(arc.receipt_ms);
        (arc, hl_rx)
    };
    let mid = (arc_snap.bid_px + arc_snap.ask_px) * Decimal::new(5, 1);
    let (equity, hl_delta, arc_est_pnl) = state.basis.equity(snap.hl_equity, mid)?;
    state.session_eq = equity;
    if !state.skip_basis_persist {
        state.basis.persist(ctx.cfg)?;
    }
    if let Some((cached, refreshed_mono)) = state.cached_account.take() {
        let mut merged = snap.clone();
        merged.hl_market = cached.hl_market;
        merged.hl_oracle_px = cached.hl_oracle_px;
        merged.hl_oracle_request_ms = cached.hl_oracle_request_ms;
        state.cached_account = Some((merged, refreshed_mono));
    }
    let loss_check = state
        .daily_loss
        .check(equity, utc_day_from_clock(ctx.clock));
    let now_ms = ctx.clock.now_unix_ms();
    state.engine.reconcile_positions(
        snap.inv_arc,
        snap.inv_xyz,
        arc_snap.receipt_ms,
        hl_rx,
        now_ms,
    );
    if let Err(err) = loss_check {
        let _ = state
            .halt_gate
            .record_sticky_breach(now_ms as i64, format!("daily_loss_breached: {err:#}"));
        emit_basis_snapshot(ctx, state, &arc_snap, params.lease_ok, true);
        let _ = handle_canary_shutdown("daily_loss_breached", ctx, &mut state.dms_supervisor).await;
        return Err(err);
    }
    ctx.journal.append(&BasisJournalEvent::IntentTerminal {
        intent_id: params.intent_id.clone(),
        status: terminal_status.into(),
        inv_arc: snap.inv_arc,
        inv_xyz: snap.inv_xyz,
        journal_ms: ctx.clock.now_unix_ms(),
        arcus_status: arc_proof.as_ref().map(|p| p.status.clone()),
        arcus_filled_qty: arc_proof.as_ref().map(|p| p.filled_qty),
        hl_status: hl_proof.as_ref().map(|p| p.status.clone()),
        hl_filled_qty: hl_proof.as_ref().map(|p| p.filled_qty),
        hl_terminal_at_ms: hl_proof.as_ref().and_then(|p| p.terminal_at_ms),
        hl_account_time_ms: hl_proof.as_ref().and_then(|p| p.account_time_ms),
    })?;
    emit_basis_snapshot(ctx, state, &arc_snap, params.lease_ok, false);
    let hl_submit_detail = params.hl_ctx.and_then(|(_, s)| match s {
        HlSubmitOutcome::DefinitiveRejected { reason } | HlSubmitOutcome::Ambiguous { reason } => {
            Some(reason.as_str())
        }
        _ => None,
    });
    let arc_submit_detail = params.arc_ctx.and_then(|(_, s)| match s {
        ArcusSubmitOutcome::GatewayRejected { reason, .. }
        | ArcusSubmitOutcome::HardRejected { reason }
        | ArcusSubmitOutcome::Ambiguous { reason } => Some(reason.as_str()),
        ArcusSubmitOutcome::GatewayAccepted { .. } => None,
    });
    println!(
        "{}",
        json!({
            "mode": "cycle_exec",
            "kind": params.kind,
            "intent_id": params.intent_id,
            "arc_status": arc_proof.as_ref().map(|p| p.status.as_str()),
            "arc_filled": arc_proof.as_ref().map(|p| p.filled_qty.to_string()),
            "arc_submit_detail": arc_submit_detail,
            "hl_status": hl_proof.as_ref().map(|p| p.status.as_str()),
            "hl_filled": hl_proof.as_ref().map(|p| p.filled_qty.to_string()),
            "hl_submit_detail": hl_submit_detail,
            "hl_account_time_ms": hl_proof.as_ref().and_then(|p| p.account_time_ms),
            "hl_reported_equity_delta_usd": (hl_delta * 10_000.0).round() / 10_000.0,
            "arcus_estimated_pnl_usd": (arc_est_pnl * 10_000.0).round() / 10_000.0,
            "arcus_pnl_resynced": state.basis.arc.resynced(),
            "combined_guard_equity_usd": (state.session_eq * 10_000.0).round() / 10_000.0,
            "exec_ms": (params.exec_ms * 10.0).round() / 10.0,
            "reconcile_ms": (reconcile_ms * 10.0).round() / 10.0,
            "inv_arc": snap.inv_arc.to_string(),
            "inv_xyz": snap.inv_xyz.to_string(),
            "status": terminal_status,
        })
    );
    let hl_rejected = params
        .hl_ctx
        .zip(hl_proof.as_ref())
        .is_some_and(|((_, hl_submit), hl_p)| {
            matches!(hl_submit, HlSubmitOutcome::DefinitiveRejected { .. })
                && hl_p.filled_qty == Decimal::ZERO
        });
    Ok(FinalizedIntentResult {
        hl_rejected,
        arc_proof,
        hl_proof,
    })
}

pub(crate) async fn recover_cancel_lease(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
) -> Result<()> {
    ctx.handles
        .arc_trading
        .cancel_all_acknowledged(Some(ctx.handles.arc_market.market_id))
        .await
        .map_err(|e| super::venues::tag_venue_err(super::venues::BudgetVenue::Arcus, e))
        .context("cancel all Arcus orders during lease recovery")?;
    let arc_open = ctx
        .handles
        .arc_info
        .complete_market_open_orders(
            &ctx.handles.arc_account,
            ctx.handles.arc_market.market_id,
            100,
        )
        .await
        .map_err(|e| super::venues::tag_venue_err(super::venues::BudgetVenue::Arcus, e))
        .context("verify Arcus open orders cleared during lease recovery")?;
    ensure!(
        arc_open.is_empty(),
        "Arcus still has {} open order(s) during CancelLease recovery",
        arc_open.len()
    );
    let v = valuation(ctx.handles, ctx.cfg, ctx.clock).await?;
    v.verify_positions(state.engine.inv_arc(), state.engine.inv_xyz())?;
    state.session_eq = state.basis.equity(v.account.hl_equity, v.mid())?.0;
    let today = utc_day_from_clock(ctx.clock);
    state.daily_loss.check(state.session_eq, today)?;
    state.dms_supervisor.mark_reconciled(ARCUS_DMS_TRACK_ID)?;
    renew_arcus_dms_lease(
        &ctx.handles.arc_trading,
        &mut state.dms_supervisor,
        ARCUS_DMS_TRACK_ID,
        Some(ctx.handles.arc_market.market_id),
        ctx.clock,
        today,
    )
    .await
    .map_err(|e| super::venues::tag_venue_err(super::venues::BudgetVenue::Arcus, e))?;
    Ok(())
}

/// Both signing paths finish before the caller receives anything it can dispatch.
#[cfg(test)]
pub(crate) async fn prepare_pair<H>(
    arc: &ArcusTrading,
    market: &ArcusMarket,
    order: LimitOrder<'_>,
    prepare_hedge: impl Future<Output = Result<H>>,
) -> Result<(arcus::PreparedLimit, H)> {
    let primary = arc.prepare_limit(market, order)?;
    Ok((primary, prepare_hedge.await?))
}

pub(crate) async fn verify_and_mark_valuation(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    lease_ok: bool,
) -> Result<()> {
    let halt_reason =
        if let Err(err) = v.verify_positions(state.engine.inv_arc(), state.engine.inv_xyz()) {
            Some(("position_mismatch", err))
        } else {
            match state.basis.equity(v.account.hl_equity, v.mid()) {
                Ok((eq, _, _)) => {
                    state.session_eq = eq;
                    state
                        .daily_loss
                        .check(state.session_eq, utc_day_from_clock(ctx.clock))
                        .err()
                        .map(|err| ("daily_loss_breached", err))
                }
                Err(err) => Some(("valuation_error", err)),
            }
        };
    if let Some((reason, err)) = halt_reason {
        if reason == "daily_loss_breached" {
            let now_ms = ctx.clock.now_unix_ms() as i64;
            let _ = state
                .halt_gate
                .record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"));
        }
        emit_basis_snapshot(ctx, state, &v.arc, lease_ok, true);
        let _ = handle_canary_shutdown(reason, ctx, &mut state.dms_supervisor).await;
        return Err(err);
    }
    Ok(())
}
