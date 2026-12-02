use super::budget::{
    HlSubmitOutcomeAdapter, SubmitBudgetUpdate, is_arcus_rate_limit, is_hl_rate_limit,
    update_multi_bucket_submit_budget,
};
use super::live_exec::{
    DispatchLoopStep, ShutdownSignalProbe, XyzTypestateOrder, admit_or_shutdown,
    reserve_and_journal_xyz_intent,
};
use super::live_exec_pair::{PairFinishParams, PairOrderMeta, finish_pair_is_and_halt};
use super::live_reconcile::{
    FinalizeIntentParams, LiveMutableState, LiveStaticCtx, finalize_reconciled_intent,
    record_gateway_latency, verify_single_leg_terminal,
};
use super::venues::{BudgetVenue, Valuation};
use crate::exchanges::arcus::{LimitOrder, Side as ArcusSide, TimeInForce as ArcusTif};
use crate::exchanges::hyperliquid::{OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif};
use crate::order_budget::LinkedLimitWeightPair;
use crate::runtime::live_dispatch::dispatch_journaled_with_transport_async;
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, ArcusSubmitOutcome, BasisJournalEvent, HlLegIntent,
    ImplementationShortfallInput, ImplementationShortfallRecord, SequentialLeg2Decision,
    classify_arcus_submit, classify_hl_submit, plan_sequential_leg2, quantize_arcus_limit_price,
    quantize_hl_base_qty,
};
use crate::strategy::oneleg::BasisVenue;
use aleph_domain::{Clock, LatencyTrace, VenueId, VenueMarketId};
use aleph_exec::ExecutionIntentKind;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;

pub(crate) async fn execute_sequential_arcus_first(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    m: &PairOrderMeta,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    let decision_mono = ctx.clock.now_monotonic_ns();
    let arc_order = LimitOrder {
        side: m.arc_side,
        quantity: m.q,
        price: m.arc_px,
        time_in_force: ArcusTif::Ioc,
        reduce_only: m.reduce_only,
        client_id: &m.arc_cid,
    };
    ensure!(
        m.q <= ctx.cfg.leg_capacity(
            m.arc_px.max(m.arc_touch),
            state.engine.inv_arc(),
            m.direction_arcus_buy,
            m.reduce_only
        ),
        "normalized leg1 exceeds Arcus order/position cap"
    );
    if !m.reduce_only {
        let ref_px = m
            .arc_px
            .max(m.arc_touch)
            .max(m.hl_touch)
            .to_f64()
            .unwrap_or(0.0);
        let projected_open_usd = (state
            .engine
            .inv_arc()
            .abs()
            .max(state.engine.inv_xyz().abs())
            + m.q)
            .to_f64()
            .unwrap_or(f64::INFINITY)
            * ref_px;
        ensure!(
            state.dynamic_max_notional_usd > 0.0
                && projected_open_usd <= state.dynamic_max_notional_usd + 1e-6,
            "normalized entry exceeds dynamic equity cap ({projected_open_usd:.2} > {:.2})",
            state.dynamic_max_notional_usd
        );
    }
    let arc_prepared = ctx
        .handles
        .arc_trading
        .prepare_limit(&ctx.handles.arc_market, arc_order)?;
    let signed_mono = ctx.clock.now_monotonic_ns();
    let sent_at_ms = ctx.clock.now_unix_ms();
    let arc_intent = ArcusLegIntent {
        market_id: ctx.handles.arc_market.market_id,
        client_id: m.arc_cid.clone(),
        side: m.arc_side,
        qty: m.q,
        limit_price: m.arc_px,
        sent_at_us: sent_at_ms.saturating_mul(1_000),
        prev_inv_arc: state.engine.inv_arc(),
    };
    let journaled = reserve_and_journal_xyz_intent(
        ctx,
        state,
        XyzTypestateOrder {
            client_id: m.arc_cid.clone(),
            venue_id: VenueId::ARCUS,
            market_id: VenueMarketId(u32::from(ctx.handles.arc_market.market_id)),
            is_buy: m.direction_arcus_buy,
            reduce_only: m.reduce_only,
            limit_price: m.arc_px,
            qty: m.q,
            tick_size: ctx.handles.arc_market.tick_size,
            lot_size: ctx.handles.arc_market.step_size,
            intent_kind: if m.reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::RiskIncreasingEntry
            },
            projected_exposure_usd: ((state
                .engine
                .inv_arc()
                .abs()
                .max(state.engine.inv_xyz().abs())
                + m.q)
                .to_f64()
                .unwrap_or(0.0)
                * m.arc_px.max(m.arc_touch).to_f64().unwrap_or(0.0))
            .min(state.dynamic_max_notional_usd.max(0.0)),
            open_event: BasisJournalEvent::IntentOpen {
                intent_id: m.intent_id.clone(),
                kind: m.kind.into(),
                arcus_client_id: Some(m.arc_cid.clone()),
                hl_cloid: None,
                qty: m.q,
                journal_ms: sent_at_ms,
            },
            sent_at_ms,
        },
    )?;
    if let Some(step) = admit_or_shutdown(ctx, state, v, &m.intent_id, m.reduce_only, probe).await?
    {
        let _ = journaled.rollback("admit_or_shutdown");
        drop(arc_prepared);
        return Ok(step);
    }
    state
        .order_budget
        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit("arcus")]);
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(decision_mono);
    trace.set_risk_admitted(decision_mono);
    trace.set_signed(signed_mono);
    trace.set_wire_sent(signed_mono);
    let (dispatched, arc_res) = match dispatch_journaled_with_transport_async(
        journaled,
        Some(ctx.gateway),
        &mut trace,
        ctx.clock,
        async {
            Ok::<_, std::convert::Infallible>(
                ctx.handles.arc_trading.submit_limit(arc_prepared).await,
            )
        },
    )
    .await
    {
        Ok(pair) => pair,
        Err((_cancelled, never)) => match never {},
    };
    let _ = dispatched.release_terminal("seq_arc_leg1_terminal");
    let ack_mono = ctx.clock.now_monotonic_ns();
    record_gateway_latency(ctx, decision_mono, signed_mono, ack_mono);
    let leg1_ms = ack_mono.0.saturating_sub(exec_started_ns) as f64 / 1_000_000.0;
    let arc_submit = classify_arcus_submit(&arc_res, &m.arc_cid);
    let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
    let arc_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Arcus,
            source: m.kind,
            now_ms: if arc_rate_limited {
                ctx.clock.now_unix_ms()
            } else {
                sent_at_ms
            },
            submit_ok: arc_res.is_ok(),
            rate_limited: arc_rate_limited,
            order_rate_limited_flag: &mut state.arcus_order_rate_limited,
        },
        &mut state.order_budget,
    );
    let (arc_proof_opt, _, _) = verify_single_leg_terminal(
        ctx.handles,
        ctx.cfg,
        &m.intent_id,
        Some((&arc_intent, &arc_submit)),
        None,
    )
    .await?;
    let arc_proof = arc_proof_opt.context("missing Leg 1 Arcus terminal proof")?;
    let l1_filled = arc_proof.filled_qty;
    let l1_fill_px = arc_proof.avg_price.unwrap_or(m.arc_px);
    let seq_decision = plan_sequential_leg2(
        ctx.cfg,
        &m.leg_plan,
        l1_filled,
        l1_fill_px,
        &v.arc,
        &v.hl,
        leg1_ms as i64,
    );
    let mut hl_halted = false;
    let mut hl_leg2_ctx: Option<(HlLegIntent, HlSubmitOutcomeAdapterBox)> = None;
    let mut unwind_qty = Decimal::ZERO;
    let mut unwind_px: Option<Decimal> = None;
    match seq_decision {
        SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
        SequentialLeg2Decision::DispatchBoundedHedge {
            hedge_is_buy,
            qty: target_l2,
            hedge_limit_px,
            ..
        } => {
            let q2 = quantize_hl_base_qty(target_l2, ctx.handles.hl_market.asset.sz_decimals)?;
            if q2 > Decimal::ZERO {
                let l2_decision_mono = ctx.clock.now_monotonic_ns();
                let hl_order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
                    is_buy: hedge_is_buy,
                    limit_price: hedge_limit_px,
                    size: q2,
                    reduce_only: m.reduce_only,
                    time_in_force: HlTif::Ioc,
                    client_order_id: Some(m.hl_cloid.clone()),
                })?;
                let wire = OrderWire::new(
                    ctx.handles.hl_market.asset_id,
                    &ctx.handles.hl_market.asset,
                    &hl_order,
                )?;
                let hl_action = OrderAction::new(vec![wire])?;
                let hl_prepared = ctx
                    .handles
                    .hl_trading
                    .prepare_orders(&hl_action, None)
                    .await?;
                let l2_signed_mono = ctx.clock.now_monotonic_ns();
                let l2_sent_ms = ctx.clock.now_unix_ms();
                let hl_intent = HlLegIntent {
                    cloid: m.hl_cloid.clone(),
                    coin: ctx.cfg.hl_coin.clone(),
                    is_buy: hedge_is_buy,
                    qty: q2,
                    limit_price: hl_order.limit_price,
                    sent_at_ms: l2_sent_ms,
                    prev_inv_xyz: state.engine.inv_xyz(),
                };
                state
                    .order_budget
                    .record_linked_dispatch(l2_sent_ms, &[LinkedLimitWeightPair::unit("hl")]);
                let hl_res = hl_prepared.send().await;
                record_gateway_latency(
                    ctx,
                    l2_decision_mono,
                    l2_signed_mono,
                    ctx.clock.now_monotonic_ns(),
                );
                let hl_submit = classify_hl_submit(&hl_res, q2);
                let hl_rl = is_hl_rate_limit(&hl_res, &HlSubmitOutcomeAdapter(&hl_submit));
                hl_halted = update_multi_bucket_submit_budget(
                    SubmitBudgetUpdate {
                        venue: BudgetVenue::Hl,
                        source: "sequential_leg2_hedge",
                        now_ms: if hl_rl {
                            ctx.clock.now_unix_ms()
                        } else {
                            l2_sent_ms
                        },
                        submit_ok: hl_res.is_ok(),
                        rate_limited: hl_rl,
                        order_rate_limited_flag: &mut state.hl_order_rate_limited,
                    },
                    &mut state.order_budget,
                );
                hl_leg2_ctx = Some((hl_intent, HlSubmitOutcomeAdapterBox(hl_submit)));
            }
        }
        SequentialLeg2Decision::AbortAndFlattenLeg1 {
            flatten_is_buy,
            qty: flat_qty,
            flatten_limit_px,
            reason,
            ..
        } => {
            state.engine.record_hedge_miss(sent_at_ms as i64);
            let flat_cid = ctx
                .journal
                .next_arcus_client_order_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|_| format!("axf{}", uuid::Uuid::new_v4().simple()));
            let flat_px = quantize_arcus_limit_price(
                flatten_limit_px,
                &ctx.handles.arc_market,
                flatten_is_buy,
            )?;
            let flat_side = if flatten_is_buy {
                ArcusSide::Buy
            } else {
                ArcusSide::Sell
            };
            let flat_order = LimitOrder {
                side: flat_side,
                quantity: flat_qty,
                price: flat_px,
                time_in_force: ArcusTif::Ioc,
                reduce_only: true,
                client_id: &flat_cid,
            };
            let uw_decision_mono = ctx.clock.now_monotonic_ns();
            let flat_prepared = ctx
                .handles
                .arc_trading
                .prepare_limit(&ctx.handles.arc_market, flat_order)?;
            let uw_signed_mono = ctx.clock.now_monotonic_ns();
            let flat_sent_ms = ctx.clock.now_unix_ms();
            state
                .order_budget
                .record_linked_dispatch(flat_sent_ms, &[LinkedLimitWeightPair::unit("arcus")]);
            let flat_res = ctx.handles.arc_trading.submit_limit(flat_prepared).await;
            record_gateway_latency(
                ctx,
                uw_decision_mono,
                uw_signed_mono,
                ctx.clock.now_monotonic_ns(),
            );
            let flat_submit = classify_arcus_submit(&flat_res, &flat_cid);
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": "sequential_leg1_abort_flatten",
                    "intent_id": m.intent_id,
                    "reason": reason,
                    "flat_qty": flat_qty.to_string(),
                    "flat_submit": format!("{flat_submit:?}"),
                })
            );
            unwind_qty = flat_qty;
            unwind_px = Some(flat_px);
        }
    }
    let exec_ms = ctx
        .clock
        .now_monotonic_ns()
        .0
        .saturating_sub(exec_started_ns) as f64
        / 1_000_000.0;
    let finalized = finalize_reconciled_intent(
        ctx,
        state,
        FinalizeIntentParams {
            lease_ok: m.lease_ok,
            kind: m.kind,
            intent_id: m.intent_id.clone(),
            arc_ctx: Some((&arc_intent, &arc_submit)),
            hl_ctx: hl_leg2_ctx.as_ref().map(|(i, s)| (i, &s.0)),
            exec_ms,
        },
    )
    .await?;
    let l2_q = finalized
        .hl_proof
        .as_ref()
        .map_or(Decimal::ZERO, |p| p.filled_qty);
    let l2_px = finalized.hl_proof.as_ref().and_then(|p| p.avg_price);
    let is_rec = ImplementationShortfallRecord::compute(&ImplementationShortfallInput {
        intent_id: m.intent_id.clone(),
        execution_mode: ctx.cfg.execution_mode,
        direction_arcus_buy: m.direction_arcus_buy,
        leg1_venue: BasisVenue::Arcus,
        leg2_venue: BasisVenue::Hyperliquid,
        leg1_is_buy: m.direction_arcus_buy,
        target_qty: m.q,
        leg1_signal_px: m.arc_touch,
        leg2_signal_px: m.hl_touch,
        leg1_arrival_px: m.arc_touch,
        leg2_arrival_px: m.hl_touch,
        leg1_filled_qty: l1_filled,
        leg1_fill_px: Some(l1_fill_px),
        leg2_filled_qty: l2_q,
        leg2_fill_px: l2_px,
        orphan_unwind_qty: unwind_qty,
        orphan_unwind_px: unwind_px,
        leg1_fee_rate: m.arcus_fee_rate,
        leg2_fee_rate: m.hl_fee_rate,
        orphan_unwind_fee_rate: m.arcus_fee_rate,
        funding_net_usd: 0.0,
        signal_ts_ms: m.eval_now_ms,
        arrival_ts_ms: sent_at_ms,
        recorded_ms: ctx.clock.now_unix_ms(),
    });
    finish_pair_is_and_halt(
        ctx,
        state,
        &PairFinishParams {
            arc_snap: &v.arc,
            is_rec,
            l1_q: l1_filled,
            l1_px: Some(l1_fill_px),
            l2_px,
            leg1_is_buy: m.direction_arcus_buy,
            sent_at_ms,
            lease_ok: m.lease_ok,
            arc_halted,
            hl_halted,
            record_markout: true,
            record_budget_halt_in_gate: true,
        },
    )
    .await
}

struct HlSubmitOutcomeAdapterBox(crate::strategy::arcus_xyz_basis::HlSubmitOutcome);

pub(crate) async fn execute_sequential_hl_first(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    m: &PairOrderMeta,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    let decision_mono = ctx.clock.now_monotonic_ns();
    let hl_order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
        is_buy: !m.direction_arcus_buy,
        limit_price: m.xyz_limit_px,
        size: m.q,
        reduce_only: m.reduce_only,
        time_in_force: HlTif::Ioc,
        client_order_id: Some(m.hl_cloid.clone()),
    })?;
    let wire = OrderWire::new(
        ctx.handles.hl_market.asset_id,
        &ctx.handles.hl_market.asset,
        &hl_order,
    )?;
    let hl_action = OrderAction::new(vec![wire])?;
    let hl_prepared = ctx
        .handles
        .hl_trading
        .prepare_orders(&hl_action, None)
        .await?;
    let signed_mono = ctx.clock.now_monotonic_ns();
    let sent_at_ms = ctx.clock.now_unix_ms();
    let hl_intent = HlLegIntent {
        cloid: m.hl_cloid.clone(),
        coin: ctx.cfg.hl_coin.clone(),
        is_buy: !m.direction_arcus_buy,
        qty: m.q,
        limit_price: hl_order.limit_price,
        sent_at_ms,
        prev_inv_xyz: state.engine.inv_xyz(),
    };
    let journaled = reserve_and_journal_xyz_intent(
        ctx,
        state,
        XyzTypestateOrder {
            client_id: m.hl_cloid.clone(),
            venue_id: VenueId::HYPERLIQUID,
            market_id: VenueMarketId(ctx.handles.hl_market.asset_id),
            is_buy: !m.direction_arcus_buy,
            reduce_only: m.reduce_only,
            limit_price: hl_order.limit_price,
            qty: m.q,
            tick_size: Decimal::new(1, 6),
            lot_size: Decimal::new(1, ctx.handles.hl_market.asset.sz_decimals),
            intent_kind: if m.reduce_only {
                ExecutionIntentKind::ReduceOnlyExit
            } else {
                ExecutionIntentKind::RiskIncreasingEntry
            },
            projected_exposure_usd: ((state
                .engine
                .inv_arc()
                .abs()
                .max(state.engine.inv_xyz().abs())
                + m.q)
                .to_f64()
                .unwrap_or(0.0)
                * hl_order.limit_price.max(m.hl_touch).to_f64().unwrap_or(0.0))
            .min(state.dynamic_max_notional_usd.max(0.0)),
            open_event: BasisJournalEvent::IntentOpen {
                intent_id: m.intent_id.clone(),
                kind: m.kind.into(),
                arcus_client_id: None,
                hl_cloid: Some(m.hl_cloid.clone()),
                qty: m.q,
                journal_ms: sent_at_ms,
            },
            sent_at_ms,
        },
    )?;
    if let Some(step) = admit_or_shutdown(ctx, state, v, &m.intent_id, m.reduce_only, probe).await?
    {
        let _ = journaled.rollback("admit_or_shutdown");
        drop(hl_prepared);
        return Ok(step);
    }
    state
        .order_budget
        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit("hl")]);
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(decision_mono);
    trace.set_risk_admitted(decision_mono);
    trace.set_signed(signed_mono);
    trace.set_wire_sent(signed_mono);
    let (dispatched, hl_res) = match dispatch_journaled_with_transport_async(
        journaled,
        Some(ctx.gateway),
        &mut trace,
        ctx.clock,
        async { Ok::<_, std::convert::Infallible>(hl_prepared.send().await) },
    )
    .await
    {
        Ok(pair) => pair,
        Err((_cancelled, never)) => match never {},
    };
    let _ = dispatched.release_terminal("seq_hl_leg1_terminal");
    let ack_mono = ctx.clock.now_monotonic_ns();
    record_gateway_latency(ctx, decision_mono, signed_mono, ack_mono);
    let leg1_ms = ack_mono.0.saturating_sub(exec_started_ns) as f64 / 1_000_000.0;
    let hl_submit = classify_hl_submit(&hl_res, m.q);
    let hl_rl = is_hl_rate_limit(&hl_res, &HlSubmitOutcomeAdapter(&hl_submit));
    let hl_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Hl,
            source: m.kind,
            now_ms: if hl_rl {
                ctx.clock.now_unix_ms()
            } else {
                sent_at_ms
            },
            submit_ok: hl_res.is_ok(),
            rate_limited: hl_rl,
            order_rate_limited_flag: &mut state.hl_order_rate_limited,
        },
        &mut state.order_budget,
    );
    let (_, hl_proof_opt, _) = verify_single_leg_terminal(
        ctx.handles,
        ctx.cfg,
        &m.intent_id,
        None,
        Some((&hl_intent, &hl_submit)),
    )
    .await?;
    let hl_proof = hl_proof_opt.context("missing Leg 1 HL terminal proof")?;
    let l1_filled = hl_proof.filled_qty;
    let l1_fill_px = hl_proof.avg_price.unwrap_or(hl_order.limit_price);
    let mut arc_halted = false;
    let mut arc_leg2_ctx: Option<(ArcusLegIntent, ArcusSubmitOutcome)> = None;
    if let SequentialLeg2Decision::DispatchBoundedHedge {
        hedge_is_buy,
        qty: target_l2,
        hedge_limit_px,
        ..
    } = plan_sequential_leg2(
        ctx.cfg,
        &m.leg_plan,
        l1_filled,
        l1_fill_px,
        &v.arc,
        &v.hl,
        leg1_ms as i64,
    ) {
        let l2_decision_mono = ctx.clock.now_monotonic_ns();
        let arc_l2_px =
            quantize_arcus_limit_price(hedge_limit_px, &ctx.handles.arc_market, hedge_is_buy)?;
        let arc_l2_side = if hedge_is_buy {
            ArcusSide::Buy
        } else {
            ArcusSide::Sell
        };
        let arc_order = LimitOrder {
            side: arc_l2_side,
            quantity: target_l2,
            price: arc_l2_px,
            time_in_force: ArcusTif::Ioc,
            reduce_only: m.reduce_only,
            client_id: &m.arc_cid,
        };
        let arc_prepared = ctx
            .handles
            .arc_trading
            .prepare_limit(&ctx.handles.arc_market, arc_order)?;
        let l2_signed_mono = ctx.clock.now_monotonic_ns();
        let l2_sent_ms = ctx.clock.now_unix_ms();
        let arc_intent = ArcusLegIntent {
            market_id: ctx.handles.arc_market.market_id,
            client_id: m.arc_cid.clone(),
            side: arc_l2_side,
            qty: target_l2,
            limit_price: arc_l2_px,
            sent_at_us: l2_sent_ms.saturating_mul(1_000),
            prev_inv_arc: state.engine.inv_arc(),
        };
        state
            .order_budget
            .record_linked_dispatch(l2_sent_ms, &[LinkedLimitWeightPair::unit("arcus")]);
        let arc_res = ctx.handles.arc_trading.submit_limit(arc_prepared).await;
        record_gateway_latency(
            ctx,
            l2_decision_mono,
            l2_signed_mono,
            ctx.clock.now_monotonic_ns(),
        );
        let arc_submit = classify_arcus_submit(&arc_res, &m.arc_cid);
        let arc_rl = is_arcus_rate_limit(&arc_res, &arc_submit);
        arc_halted = update_multi_bucket_submit_budget(
            SubmitBudgetUpdate {
                venue: BudgetVenue::Arcus,
                source: "sequential_leg2_hedge",
                now_ms: if arc_rl {
                    ctx.clock.now_unix_ms()
                } else {
                    l2_sent_ms
                },
                submit_ok: arc_res.is_ok(),
                rate_limited: arc_rl,
                order_rate_limited_flag: &mut state.arcus_order_rate_limited,
            },
            &mut state.order_budget,
        );
        arc_leg2_ctx = Some((arc_intent, arc_submit));
    }
    let exec_ms = ctx
        .clock
        .now_monotonic_ns()
        .0
        .saturating_sub(exec_started_ns) as f64
        / 1_000_000.0;
    let finalized = finalize_reconciled_intent(
        ctx,
        state,
        FinalizeIntentParams {
            lease_ok: m.lease_ok,
            kind: m.kind,
            intent_id: m.intent_id.clone(),
            arc_ctx: arc_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
            hl_ctx: Some((&hl_intent, &hl_submit)),
            exec_ms,
        },
    )
    .await?;
    let l2_q = finalized
        .arc_proof
        .as_ref()
        .map_or(Decimal::ZERO, |p| p.filled_qty);
    let l2_px = finalized.arc_proof.as_ref().and_then(|p| p.avg_price);
    let is_rec = ImplementationShortfallRecord::compute(&ImplementationShortfallInput {
        intent_id: m.intent_id.clone(),
        execution_mode: ctx.cfg.execution_mode,
        direction_arcus_buy: m.direction_arcus_buy,
        leg1_venue: BasisVenue::Hyperliquid,
        leg2_venue: BasisVenue::Arcus,
        leg1_is_buy: !m.direction_arcus_buy,
        target_qty: m.q,
        leg1_signal_px: m.hl_touch,
        leg2_signal_px: m.arc_touch,
        leg1_arrival_px: m.hl_touch,
        leg2_arrival_px: m.arc_touch,
        leg1_filled_qty: l1_filled,
        leg1_fill_px: Some(l1_fill_px),
        leg2_filled_qty: l2_q,
        leg2_fill_px: l2_px,
        orphan_unwind_qty: Decimal::ZERO,
        orphan_unwind_px: None,
        leg1_fee_rate: m.hl_fee_rate,
        leg2_fee_rate: m.arcus_fee_rate,
        orphan_unwind_fee_rate: m.hl_fee_rate,
        funding_net_usd: 0.0,
        signal_ts_ms: m.eval_now_ms,
        arrival_ts_ms: sent_at_ms,
        recorded_ms: ctx.clock.now_unix_ms(),
    });
    finish_pair_is_and_halt(
        ctx,
        state,
        &PairFinishParams {
            arc_snap: &v.arc,
            is_rec,
            l1_q: l1_filled,
            l1_px: Some(l1_fill_px),
            l2_px,
            leg1_is_buy: !m.direction_arcus_buy,
            sent_at_ms,
            lease_ok: m.lease_ok,
            arc_halted,
            hl_halted,
            record_markout: false,
            record_budget_halt_in_gate: false,
        },
    )
    .await
}
