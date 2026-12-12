use super::budget::{
    HlSubmitOutcomeAdapter, SubmitBudgetUpdate, is_arcus_rate_limit, is_hl_rate_limit,
    update_multi_bucket_submit_budget,
};
use super::live_exec_pair::{PairOrderMeta, execute_concurrent_pair};
use super::live_exec_seq::{execute_sequential_arcus_first, execute_sequential_hl_first};
use super::live_reconcile::{
    FinalizeIntentParams, LiveMutableState, LiveStaticCtx, MAX_CONSECUTIVE_RESIDUAL_REJECTS,
    finalize_reconciled_intent, observe_hedge_submission, observe_submission,
    release_on_verified_terminal,
};
use super::live_shutdown::{emit_basis_snapshot, halt_canary_on_budget, handle_canary_shutdown};
use super::utc_day_from_clock;
use super::venues::{ARCUS_DMS_TRACK_ID, AdmitJournalCtx, BudgetVenue, Valuation};
use crate::exchanges::arcus::{LimitOrder, Side as ArcusSide, TimeInForce as ArcusTif};
use crate::exchanges::hyperliquid::{OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif};
use crate::order_budget::LinkedLimitWeightPair;
use crate::runtime::app_harness::{ShutdownLatch, clock_to_monotonic_instant};
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
    conservative_projected_exposure_usd, decimal_to_price_ticks, decimal_to_size_lots,
    sanitize_slippage_bps,
};
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, BasisAction, BasisExecutionMode, BasisJournalEvent, HL_MIN_ORDER_NOTIONAL_USD,
    HlLegIntent, HlSubmitOutcome, classify_arcus_submit, classify_hl_submit,
    quantize_arcus_limit_price, quantize_hl_base_qty, quantize_shared_base_qty,
};
use crate::strategy::oneleg::BasisVenue;
use aleph_domain::{Clock, JournalNs, LatencyTrace, VenueId, VenueMarketId};
use aleph_exec::{ExecutionIntentKind, JournaledIntent, OmsSide, OmsTimeInForce};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) enum DispatchLoopStep {
    Continue,
    BreakShutdown,
}

pub(crate) struct ShutdownSignalProbe<'a> {
    pub(crate) latch: &'a ShutdownLatch,
    pub(crate) signal_name: &'a Arc<Mutex<&'static str>>,
    pub(crate) panic_flag: &'a AtomicBool,
}

impl ShutdownSignalProbe<'_> {
    pub(crate) fn active_signal(&self) -> Option<&'static str> {
        if self.panic_flag.load(Ordering::Acquire) {
            return Some("live_loop_panic");
        }
        self.latch
            .is_triggered()
            .then(|| *self.signal_name.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

pub(crate) async fn admit_or_shutdown(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    intent_id: &str,
    reduce_only: bool,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<Option<DispatchLoopStep>> {
    let sig = probe.active_signal();
    let admitted = v.admit_journaled(
        &AdmitJournalCtx {
            cfg: ctx.cfg,
            exposure_lease: (ctx.cfg.require_arcus_cancel_lease && !reduce_only)
                .then_some(&state.dms_supervisor),
            stopping: sig.is_some(),
            journal: ctx.journal,
            intent_id,
            clock: ctx.clock,
        },
        &mut state.engine,
    )?;
    if admitted {
        return Ok(None);
    }
    if let Some(sig) = sig {
        handle_canary_shutdown(sig, ctx, &mut state.dms_supervisor).await?;
        return Ok(Some(DispatchLoopStep::BreakShutdown));
    }
    Ok(Some(DispatchLoopStep::Continue))
}

pub(crate) struct ResidualOrderSpec {
    pub(crate) is_buy: bool,
    pub(crate) qty: Decimal,
    pub(crate) limit_price: Decimal,
    pub(crate) reduce_only: bool,
    pub(crate) eval_now_ms: u64,
    pub(crate) lease_ok: bool,
}

pub(crate) async fn dispatch_live_action(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: BasisAction,
    eval_now_ms: u64,
    lease_ok: bool,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    if !matches!(action, BasisAction::Hold { .. })
        && super::live_gates::check_tail_risk_gate(
            ctx,
            state,
            v,
            &action,
            ctx.clock.now_unix_ms(),
            lease_ok,
            true,
        )
        .await?
    {
        return Ok(DispatchLoopStep::Continue);
    }
    match action {
        BasisAction::Hold { .. } => Ok(DispatchLoopStep::Continue),
        BasisAction::HaltAndFlatten { reason, .. } => {
            let halt_reason: &'static str = if reason == "corporate_action_force_flat" {
                "corporate_action_force_flat"
            } else {
                "engine_halt_and_flatten"
            };
            let _ = state
                .halt_gate
                .record_sticky_breach(eval_now_ms as i64, format!("{halt_reason}: {reason}"));
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": halt_reason,
                    "ms": eval_now_ms,
                    "reason": reason,
                })
            );
            Err(halt_canary_on_budget(halt_reason, ctx, state, Some(&v.arc), lease_ok).await)
        }
        BasisAction::EmergencyReduceArcus {
            is_buy,
            qty,
            limit_price,
            reduce_only,
        } => {
            execute_emergency_reduce_arcus(
                ctx,
                state,
                v,
                &ResidualOrderSpec {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    eval_now_ms,
                    lease_ok,
                },
                probe,
            )
            .await
        }
        BasisAction::HedgeResidualXyz {
            is_buy,
            qty,
            limit_price,
            reduce_only,
        } => {
            execute_hedge_residual_xyz(
                ctx,
                state,
                v,
                &ResidualOrderSpec {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    eval_now_ms,
                    lease_ok,
                },
                probe,
            )
            .await
        }
        BasisAction::EnterPairIoc {
            direction_arcus_buy,
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        }
        | BasisAction::ExitPairIoc {
            direction_arcus_buy,
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        } => {
            state.consecutive_residual_rejects = 0;
            let reduce_only = matches!(action, BasisAction::ExitPairIoc { .. });
            let q = quantize_shared_base_qty(
                qty,
                ctx.handles.arc_market.step_size,
                ctx.handles.hl_market.asset.sz_decimals,
            )?;
            if q <= Decimal::ZERO {
                bail!("pair action quantized to zero size ({qty}) despite preflight guard");
            }
            let arc_cid = ctx
                .journal
                .next_arcus_client_order_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|_| format!("axb{}", uuid::Uuid::new_v4().simple()));
            let hl_cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
            let intent_id = format!("pair-{eval_now_ms}");
            let kind = if reduce_only {
                "exit_pair"
            } else {
                "entry_pair"
            };
            let arc_px = quantize_arcus_limit_price(
                arcus_limit_px,
                &ctx.handles.arc_market,
                direction_arcus_buy,
            )?;
            let arc_side = if direction_arcus_buy {
                ArcusSide::Buy
            } else {
                ArcusSide::Sell
            };
            let arc_touch = if direction_arcus_buy {
                v.arc.ask_px
            } else {
                v.arc.bid_px
            };
            let hl_touch = if direction_arcus_buy {
                v.hl.bbo.bid
            } else {
                v.hl.bbo.ask
            };
            let leg_plan = state.engine.select_leg_plan(direction_arcus_buy);
            let meta = PairOrderMeta {
                direction_arcus_buy,
                reduce_only,
                q,
                arc_cid,
                hl_cloid,
                intent_id,
                kind,
                arc_px,
                arc_side,
                arc_touch,
                hl_touch,
                xyz_limit_px,
                leg_plan,
                arcus_fee_rate: ctx.cfg.arcus_fee_rate(reduce_only),
                hl_fee_rate: ctx.cfg.hl_fee_rate(reduce_only),
                eval_now_ms,
                lease_ok,
            };
            match ctx.cfg.execution_mode {
                BasisExecutionMode::Concurrent => {
                    execute_concurrent_pair(ctx, state, v, &meta, probe).await
                }
                BasisExecutionMode::SequentialBounded => {
                    if meta.leg_plan.first_leg == BasisVenue::Arcus {
                        execute_sequential_arcus_first(ctx, state, v, &meta, probe).await
                    } else {
                        execute_sequential_hl_first(ctx, state, v, &meta, probe).await
                    }
                }
            }
        }
    }
}

pub(crate) struct XyzTypestateOrder {
    pub(crate) client_id: String,
    pub(crate) venue_id: VenueId,
    pub(crate) market_id: VenueMarketId,
    pub(crate) is_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) limit_price: Decimal,
    pub(crate) qty: Decimal,
    pub(crate) tick_size: Decimal,
    pub(crate) lot_size: Decimal,
    pub(crate) intent_kind: ExecutionIntentKind,
    pub(crate) projected_exposure_usd: f64,
    pub(crate) open_event: BasisJournalEvent,
    pub(crate) sent_at_ms: u64,
}

pub(crate) fn xyz_typestate_gate_flags(
    cfg: &crate::strategy::arcus_xyz_basis::ArcusXyzBasisConfig,
    daily_loss: &crate::daily_loss::DailyLossGuard,
    dms_supervisor: &crate::execution::CancelLeaseSupervisor,
    arcus_order_rate_limited: bool,
    hl_order_rate_limited: bool,
    clock: &impl Clock,
) -> (bool, bool, bool) {
    let daily_loss_breached = daily_loss.risk_scale() <= 0.0;
    let dms_valid = !cfg.require_arcus_cancel_lease
        || dms_supervisor.allows_new_exposure(
            ARCUS_DMS_TRACK_ID,
            clock_to_monotonic_instant(clock),
            utc_day_from_clock(clock),
        );
    let rate_budget_allowed = !arcus_order_rate_limited && !hl_order_rate_limited;
    (daily_loss_breached, dms_valid, rate_budget_allowed)
}

pub(crate) fn reserve_and_journal_xyz_intent(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    order: XyzTypestateOrder,
) -> Result<JournaledIntent> {
    let price_ticks = decimal_to_price_ticks(order.limit_price, order.tick_size, order.is_buy)?;
    let lots = decimal_to_size_lots(order.qty, order.lot_size)?;
    let slippage_bps = sanitize_slippage_bps(ctx.cfg.slippage_bps);
    let mut trace = LatencyTrace::new();
    let mono = ctx.clock.now_monotonic_ns();
    trace.set_strategy_decision(mono);
    trace.set_risk_admitted(mono);
    let rel_clock = RelativeMonotonicClock::new(ctx.clock, state.process_started_mono_ns);
    let (daily_loss_breached, dms_valid, rate_budget_allowed) = xyz_typestate_gate_flags(
        ctx.cfg,
        &state.daily_loss,
        &state.dms_supervisor,
        state.arcus_order_rate_limited,
        state.hl_order_rate_limited,
        ctx.clock,
    );
    let reserved = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: order.client_id,
            venue_id: order.venue_id,
            market_id: order.market_id,
            side: if order.is_buy {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            },
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: order.reduce_only,
            price_ticks,
            lots,
            tick_size: order.tick_size,
            lot_size: order.lot_size,
            slippage_bps,
            intent_kind: order.intent_kind,
            projected_exposure_usd: order.projected_exposure_usd,
            daily_loss_breached,
            dms_valid,
            rate_budget_allowed,
            trace,
        },
        &mut state.risk_pipeline,
        &ctx.exposure_ledger,
        &rel_clock,
    )
    .map_err(|(cancelled, reason)| {
        anyhow::anyhow!(
            "xyz typestate pre-trade risk blocked {}: {reason:?}",
            cancelled.client_id
        )
    })?;
    reserved
        .journal_with(JournalNs(order.sent_at_ms.saturating_mul(1_000)), |_| {
            ctx.journal.append(&order.open_event)
        })
        .map_err(|(_cancelled, err)| err)
}

pub(crate) async fn execute_emergency_reduce_arcus(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    spec: &ResidualOrderSpec,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    let decision_mono = ctx.clock.now_monotonic_ns();
    let arc_cid = ctx
        .journal
        .next_arcus_client_order_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|_| format!("axr{}", uuid::Uuid::new_v4().simple()));
    let intent_id = format!("res-arc-{}", spec.eval_now_ms);
    let arc_px =
        quantize_arcus_limit_price(spec.limit_price, &ctx.handles.arc_market, spec.is_buy)?;
    let arc_side = if spec.is_buy {
        ArcusSide::Buy
    } else {
        ArcusSide::Sell
    };
    let arc_order = LimitOrder {
        side: arc_side,
        quantity: spec.qty,
        price: arc_px,
        time_in_force: ArcusTif::Ioc,
        reduce_only: spec.reduce_only,
        client_id: &arc_cid,
    };
    let arc_prepared = ctx
        .handles
        .arc_trading
        .prepare_limit(&ctx.handles.arc_market, arc_order)?;
    let signed_mono = ctx.clock.now_monotonic_ns();
    let sent_at_ms = ctx.clock.now_unix_ms();
    let arc_intent = ArcusLegIntent {
        market_id: ctx.handles.arc_market.market_id,
        client_id: arc_cid.clone(),
        side: arc_side,
        qty: spec.qty,
        limit_price: arc_px,
        sent_at_us: sent_at_ms.saturating_mul(1_000),
        prev_inv_arc: state.engine.inv_arc(),
    };
    let arc_touch = if spec.is_buy {
        v.arc.ask_px
    } else {
        v.arc.bid_px
    };
    let max_inv = state
        .engine
        .inv_arc()
        .abs()
        .max(state.engine.inv_xyz().abs());
    let journaled = reserve_and_journal_xyz_intent(
        ctx,
        state,
        XyzTypestateOrder {
            client_id: arc_cid.clone(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(u32::from(ctx.handles.arc_market.market_id)),
            is_buy: spec.is_buy,
            reduce_only: spec.reduce_only,
            limit_price: arc_px,
            qty: spec.qty,
            tick_size: ctx.handles.arc_market.tick_size,
            lot_size: ctx.handles.arc_market.step_size,
            intent_kind: if spec.reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::EmergencyHedge
            },
            projected_exposure_usd: conservative_projected_exposure_usd(
                max_inv, spec.qty, arc_px, arc_touch,
            ),
            open_event: BasisJournalEvent::IntentOpen {
                intent_id: intent_id.clone(),
                kind: "residual_arcus_reduce".into(),
                arcus_client_id: Some(arc_cid.clone()),
                hl_cloid: None,
                qty: spec.qty,
                journal_ms: sent_at_ms,
            },
            sent_at_ms,
        },
    )?;
    if let Some(step) =
        admit_or_shutdown(ctx, state, v, &intent_id, spec.reduce_only, probe).await?
    {
        let _ = journaled.rollback("admit_or_shutdown");
        drop(arc_prepared);
        return Ok(step);
    }
    state
        .order_budget
        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit("arcus")]);
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let arc_res = observe_submission(
        ctx,
        decision_mono,
        signed_mono,
        ctx.handles.arc_trading.submit_limit(arc_prepared),
    )
    .await;
    let dispatched = journaled.into_dispatched(ctx.clock.now_monotonic_ns());
    let ack_mono = ctx.clock.now_monotonic_ns();
    let exec_ms = ack_mono.0.saturating_sub(exec_started_ns) as f64 / 1_000_000.0;
    let arc_submit = classify_arcus_submit(&arc_res, &arc_cid);
    let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
    let rl_ms = if arc_rate_limited {
        ctx.clock.now_unix_ms()
    } else {
        sent_at_ms
    };
    let arc_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Arcus,
            source: "residual_arcus_reduce",
            now_ms: rl_ms,
            submit_ok: arc_res.is_ok(),
            rate_limited: arc_rate_limited,
            order_rate_limited_flag: &mut state.arcus_order_rate_limited,
        },
        &mut state.order_budget,
    );
    let _ = release_on_verified_terminal(
        dispatched,
        finalize_reconciled_intent(
            ctx,
            state,
            FinalizeIntentParams {
                lease_ok: spec.lease_ok,
                kind: "residual_arcus_reduce",
                intent_id,
                arc_ctx: Some((&arc_intent, &arc_submit)),
                hl_ctx: None,
                exec_ms,
            },
        )
        .await,
        "residual_arcus_terminal",
    )?;
    state.cached_account = None;
    state.last_snapshot_mono_ns = Some(ctx.clock.now_monotonic_ns().0);
    if arc_halted {
        return Err(halt_canary_on_budget(
            "arcus_rate_limited",
            ctx,
            state,
            Some(&v.arc),
            spec.lease_ok,
        )
        .await);
    }
    Ok(DispatchLoopStep::Continue)
}

pub(crate) async fn execute_hedge_residual_xyz(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    spec: &ResidualOrderSpec,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    let decision_mono = ctx.clock.now_monotonic_ns();
    let q = quantize_hl_base_qty(spec.qty, ctx.handles.hl_market.asset.sz_decimals)?;
    let min_ntl = state.engine.constraints().hl_min_order_notional_usd;
    let cons_ntl = (q * spec.limit_price).to_f64().unwrap_or(0.0);
    if q <= Decimal::ZERO
        || (!spec.reduce_only && cons_ntl < min_ntl.min(HL_MIN_ORDER_NOTIONAL_USD))
    {
        emit_basis_snapshot(ctx, state, &v.arc, spec.lease_ok, true);
        let _ =
            handle_canary_shutdown("residual_below_hl_min", ctx, &mut state.dms_supervisor).await;
        bail!("aborting canary: residual quantized below Hyperliquid minimum lot/notional");
    }
    let cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
    let intent_id = format!("res-{}", spec.eval_now_ms);
    let order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
        is_buy: spec.is_buy,
        limit_price: spec.limit_price,
        size: q,
        reduce_only: spec.reduce_only,
        time_in_force: HlTif::Ioc,
        client_order_id: Some(cloid.clone()),
    })?;
    let wire = OrderWire::new(
        ctx.handles.hl_market.asset_id,
        &ctx.handles.hl_market.asset,
        &order,
    )?;
    let hl_action = OrderAction::new(vec![wire])?;
    let touch = if spec.is_buy {
        v.hl.bbo.ask
    } else {
        v.hl.bbo.bid
    };
    ensure!(
        q <= ctx.cfg.leg_capacity(
            order.limit_price.max(touch),
            state.engine.inv_xyz(),
            spec.is_buy,
            spec.reduce_only
        ),
        "normalized residual exceeds cap"
    );
    let hl_prepared = ctx
        .handles
        .hl_trading
        .prepare_orders(&hl_action, None)
        .await?;
    let signed_mono = ctx.clock.now_monotonic_ns();
    let sent_at_ms = ctx.clock.now_unix_ms();
    let hl_intent = HlLegIntent {
        cloid: cloid.clone(),
        coin: ctx.cfg.hl_coin.clone(),
        is_buy: spec.is_buy,
        qty: q,
        limit_price: order.limit_price,
        sent_at_ms,
        prev_inv_xyz: state.engine.inv_xyz(),
    };
    let journaled = reserve_and_journal_xyz_intent(
        ctx,
        state,
        XyzTypestateOrder {
            client_id: cloid.clone(),
            venue_id: VenueId::HYPERLIQUID,
            market_id: VenueMarketId(ctx.handles.hl_market.asset_id),
            is_buy: spec.is_buy,
            reduce_only: spec.reduce_only,
            limit_price: order.limit_price,
            qty: q,
            tick_size: Decimal::new(1, 6),
            lot_size: Decimal::new(1, ctx.handles.hl_market.asset.sz_decimals),
            intent_kind: if spec.reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::EmergencyHedge
            },
            projected_exposure_usd: conservative_projected_exposure_usd(
                state
                    .engine
                    .inv_arc()
                    .abs()
                    .max(state.engine.inv_xyz().abs()),
                q,
                order.limit_price,
                touch,
            ),
            open_event: BasisJournalEvent::IntentOpen {
                intent_id: intent_id.clone(),
                kind: "residual_hedge".into(),
                arcus_client_id: None,
                hl_cloid: Some(cloid),
                qty: q,
                journal_ms: sent_at_ms,
            },
            sent_at_ms,
        },
    )?;
    if let Some(step) =
        admit_or_shutdown(ctx, state, v, &intent_id, spec.reduce_only, probe).await?
    {
        let _ = journaled.rollback("admit_or_shutdown");
        drop(hl_prepared);
        return Ok(step);
    }
    state
        .order_budget
        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit("hl")]);
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let hl_submit_res =
        observe_hedge_submission(ctx, decision_mono, signed_mono, hl_prepared.send()).await;
    let dispatched = journaled.into_dispatched(ctx.clock.now_monotonic_ns());
    let ack_mono = ctx.clock.now_monotonic_ns();
    let exec_ms = ack_mono.0.saturating_sub(exec_started_ns) as f64 / 1_000_000.0;
    let hl_submit = classify_hl_submit(&hl_submit_res, q);
    let hl_rate_limited = is_hl_rate_limit(&hl_submit_res, &HlSubmitOutcomeAdapter(&hl_submit));
    let rl_ms = if hl_rate_limited {
        ctx.clock.now_unix_ms()
    } else {
        sent_at_ms
    };
    let hl_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Hl,
            source: "residual_hedge",
            now_ms: rl_ms,
            submit_ok: hl_submit_res.is_ok(),
            rate_limited: hl_rate_limited,
            order_rate_limited_flag: &mut state.hl_order_rate_limited,
        },
        &mut state.order_budget,
    );
    if !matches!(
        hl_submit,
        HlSubmitOutcome::FilledAck { .. } | HlSubmitOutcome::CanceledAck
    ) {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "residual_submit_non_ok",
                "intent_id": intent_id,
                "hl_outcome": if hl_rate_limited {
                    "hl_rate_limited".to_owned()
                } else {
                    format!("{hl_submit:?}")
                },
            })
        );
    }
    let finalized = release_on_verified_terminal(
        dispatched,
        finalize_reconciled_intent(
            ctx,
            state,
            FinalizeIntentParams {
                lease_ok: spec.lease_ok,
                kind: "residual_hedge",
                intent_id,
                arc_ctx: None,
                hl_ctx: Some((&hl_intent, &hl_submit)),
                exec_ms,
            },
        )
        .await,
        "residual_hl_terminal",
    )?;
    state.cached_account = None;
    if hl_halted {
        return Err(halt_canary_on_budget(
            "hl_rate_limited",
            ctx,
            state,
            Some(&v.arc),
            spec.lease_ok,
        )
        .await);
    }
    if finalized.hl_rejected
        && (state.engine.inv_arc() + state.engine.inv_xyz()).abs() > Decimal::new(1, 6)
    {
        state.consecutive_residual_rejects = state.consecutive_residual_rejects.saturating_add(1);
        if state.consecutive_residual_rejects >= MAX_CONSECUTIVE_RESIDUAL_REJECTS {
            emit_basis_snapshot(ctx, state, &v.arc, spec.lease_ok, true);
            let _ =
                handle_canary_shutdown("residual_hedge_rejected", ctx, &mut state.dms_supervisor)
                    .await;
            bail!(
                "aborting canary after {} consecutive HL residual hedge rejections",
                state.consecutive_residual_rejects
            );
        }
    } else {
        state.consecutive_residual_rejects = 0;
    }
    state.last_snapshot_mono_ns = Some(ctx.clock.now_monotonic_ns().0);
    Ok(DispatchLoopStep::Continue)
}
