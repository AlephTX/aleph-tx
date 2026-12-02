use super::budget::{
    HlSubmitOutcomeAdapter, PendingMarkoutRecord, SubmitBudgetUpdate, emit_is_record,
    is_arcus_rate_limit, is_hl_rate_limit, update_multi_bucket_submit_budget,
};
use super::live_exec::{
    DispatchLoopStep, ShutdownSignalProbe, XyzTypestateOrder, admit_or_shutdown,
    reserve_and_journal_xyz_intent,
};
use super::live_reconcile::{
    FinalizeIntentParams, LiveMutableState, LiveStaticCtx, finalize_reconciled_intent,
    prepare_pair, record_gateway_latency,
};
use super::live_shutdown::halt_canary_on_budget;
use super::risk::{PersistentHaltGate, persist_mtm_stop};
use super::venues::{BudgetVenue, Valuation};
use crate::exchanges::arcus::{LimitOrder, Side as ArcusSide, TimeInForce as ArcusTif};
use crate::exchanges::hyperliquid::{OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif};
use crate::order_budget::LinkedLimitWeightPair;
use crate::runtime::live_dispatch::dispatch_journaled_with_transport_async;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegIntent, ArcusSubmitOutcome, BasisJournalEvent, HlLegIntent,
    HlSubmitOutcome, ImplementationShortfallInput, ImplementationShortfallRecord,
    classify_arcus_submit, classify_hl_submit,
};
use crate::strategy::oneleg::{
    BasisVenue, LegOrderPlan, OneLegRecoveryDecision, OneLegRecoveryInput,
    OrphanImplementationShortfall, OrphanOutcome, OrphanShortfallInput, evaluate_oneleg_recovery,
};
use aleph_domain::{Clock, LatencyTrace, VenueId, VenueMarketId};
use aleph_exec::ExecutionIntentKind;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;

pub(crate) struct PairOrderMeta {
    pub(crate) direction_arcus_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) q: Decimal,
    pub(crate) arc_cid: String,
    pub(crate) hl_cloid: String,
    pub(crate) intent_id: String,
    pub(crate) kind: &'static str,
    pub(crate) arc_px: Decimal,
    pub(crate) arc_side: ArcusSide,
    pub(crate) arc_touch: Decimal,
    pub(crate) hl_touch: Decimal,
    pub(crate) xyz_limit_px: Decimal,
    pub(crate) leg_plan: LegOrderPlan,
    pub(crate) arcus_fee_rate: f64,
    pub(crate) hl_fee_rate: f64,
    pub(crate) eval_now_ms: u64,
    pub(crate) lease_ok: bool,
}

pub(crate) async fn execute_concurrent_pair(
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
    let hl_order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
        is_buy: !m.direction_arcus_buy,
        limit_price: m.xyz_limit_px,
        size: m.q,
        reduce_only: m.reduce_only,
        time_in_force: HlTif::Ioc,
        client_order_id: Some(m.hl_cloid.clone()),
    })?;
    let hl_wire = OrderWire::new(
        ctx.handles.hl_market.asset_id,
        &ctx.handles.hl_market.asset,
        &hl_order,
    )?;
    let hl_action = OrderAction::new(vec![hl_wire])?;
    ensure!(
        m.q <= ctx.cfg.leg_capacity(
            m.arc_px.max(m.arc_touch),
            state.engine.inv_arc(),
            m.direction_arcus_buy,
            m.reduce_only
        ) && m.q
            <= ctx.cfg.leg_capacity(
                hl_order.limit_price.max(m.hl_touch),
                state.engine.inv_xyz(),
                !m.direction_arcus_buy,
                m.reduce_only
            ),
        "normalized pair exceeds order or position cap"
    );
    if !m.reduce_only {
        let ref_px = m
            .arc_px
            .max(m.arc_touch)
            .max(hl_order.limit_price.max(m.hl_touch))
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
    let (arc_prepared, hl_prepared) = prepare_pair(
        &ctx.handles.arc_trading,
        &ctx.handles.arc_market,
        arc_order,
        ctx.handles.hl_trading.prepare_orders(&hl_action, None),
    )
    .await?;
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
        drop((arc_prepared, hl_prepared));
        return Ok(step);
    }
    state.order_budget.record_linked_dispatch(
        sent_at_ms,
        &[
            LinkedLimitWeightPair::unit("arcus"),
            LinkedLimitWeightPair::unit("hl"),
        ],
    );
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let mut trace = LatencyTrace::new();
    trace.set_strategy_decision(decision_mono);
    trace.set_risk_admitted(decision_mono);
    trace.set_signed(signed_mono);
    trace.set_wire_sent(signed_mono);
    let (dispatched, (arc_res, hl_res)) = match dispatch_journaled_with_transport_async(
        journaled,
        Some(ctx.gateway),
        &mut trace,
        ctx.clock,
        async {
            Ok::<_, std::convert::Infallible>(tokio::join!(
                ctx.handles.arc_trading.submit_limit(arc_prepared),
                hl_prepared.send()
            ))
        },
    )
    .await
    {
        Ok(pair) => pair,
        Err((_cancelled, never)) => match never {},
    };
    let _ = dispatched.release_terminal("concurrent_pair_terminal");
    let ack_mono = ctx.clock.now_monotonic_ns();
    record_gateway_latency(ctx, decision_mono, signed_mono, ack_mono);
    let exec_ms = ack_mono.0.saturating_sub(exec_started_ns) as f64 / 1_000_000.0;
    let arc_submit = classify_arcus_submit(&arc_res, &m.arc_cid);
    let hl_submit = classify_hl_submit(&hl_res, m.q);
    let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
    let hl_rate_limited = is_hl_rate_limit(&hl_res, &HlSubmitOutcomeAdapter(&hl_submit));
    let post_ms = if arc_rate_limited || hl_rate_limited {
        ctx.clock.now_unix_ms()
    } else {
        sent_at_ms
    };
    let arc_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Arcus,
            source: m.kind,
            now_ms: post_ms,
            submit_ok: arc_res.is_ok(),
            rate_limited: arc_rate_limited,
            order_rate_limited_flag: &mut state.arcus_order_rate_limited,
        },
        &mut state.order_budget,
    );
    let hl_halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Hl,
            source: m.kind,
            now_ms: post_ms,
            submit_ok: hl_res.is_ok(),
            rate_limited: hl_rate_limited,
            order_rate_limited_flag: &mut state.hl_order_rate_limited,
        },
        &mut state.order_budget,
    );
    log_concurrent_pair_miss(
        state,
        &ConcurrentMissLog {
            v,
            m,
            hl_order_limit_px: hl_order.limit_price,
            arc_submit: &arc_submit,
            hl_submit: &hl_submit,
            arc_rate_limited,
            hl_rate_limited,
            sent_at_ms,
            exec_ms,
        },
    );
    let finalized = finalize_reconciled_intent(
        ctx,
        state,
        FinalizeIntentParams {
            lease_ok: m.lease_ok,
            kind: m.kind,
            intent_id: m.intent_id.clone(),
            arc_ctx: Some((&arc_intent, &arc_submit)),
            hl_ctx: Some((&hl_intent, &hl_submit)),
            exec_ms,
        },
    )
    .await?;
    let (l1_sig, l2_sig, l1_q, l1_px, l2_q, l2_px, l1_fee, l2_fee) = match m.leg_plan.first_leg {
        BasisVenue::Arcus => (
            m.arc_touch,
            m.hl_touch,
            finalized
                .arc_proof
                .as_ref()
                .map_or(Decimal::ZERO, |p| p.filled_qty),
            finalized.arc_proof.as_ref().and_then(|p| p.avg_price),
            finalized
                .hl_proof
                .as_ref()
                .map_or(Decimal::ZERO, |p| p.filled_qty),
            finalized.hl_proof.as_ref().and_then(|p| p.avg_price),
            m.arcus_fee_rate,
            m.hl_fee_rate,
        ),
        BasisVenue::Hyperliquid => (
            m.hl_touch,
            m.arc_touch,
            finalized
                .hl_proof
                .as_ref()
                .map_or(Decimal::ZERO, |p| p.filled_qty),
            finalized.hl_proof.as_ref().and_then(|p| p.avg_price),
            finalized
                .arc_proof
                .as_ref()
                .map_or(Decimal::ZERO, |p| p.filled_qty),
            finalized.arc_proof.as_ref().and_then(|p| p.avg_price),
            m.hl_fee_rate,
            m.arcus_fee_rate,
        ),
    };
    let is_rec = ImplementationShortfallRecord::compute(&ImplementationShortfallInput {
        intent_id: m.intent_id.clone(),
        execution_mode: ctx.cfg.execution_mode,
        direction_arcus_buy: m.direction_arcus_buy,
        leg1_venue: m.leg_plan.first_leg,
        leg2_venue: m.leg_plan.hedge_leg,
        leg1_is_buy: m.leg_plan.first_leg_is_buy,
        target_qty: m.q,
        leg1_signal_px: l1_sig,
        leg2_signal_px: l2_sig,
        leg1_arrival_px: l1_sig,
        leg2_arrival_px: l2_sig,
        leg1_filled_qty: l1_q,
        leg1_fill_px: l1_px,
        leg2_filled_qty: l2_q,
        leg2_fill_px: l2_px,
        orphan_unwind_qty: Decimal::ZERO,
        orphan_unwind_px: None,
        leg1_fee_rate: l1_fee,
        leg2_fee_rate: l2_fee,
        orphan_unwind_fee_rate: l1_fee,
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
            l1_q,
            l1_px,
            l2_px,
            leg1_is_buy: m.leg_plan.first_leg_is_buy,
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

struct ConcurrentMissLog<'a> {
    v: &'a Valuation,
    m: &'a PairOrderMeta,
    hl_order_limit_px: Decimal,
    arc_submit: &'a ArcusSubmitOutcome,
    hl_submit: &'a HlSubmitOutcome,
    arc_rate_limited: bool,
    hl_rate_limited: bool,
    sent_at_ms: u64,
    exec_ms: f64,
}

fn log_concurrent_pair_miss(state: &mut LiveMutableState, log: &ConcurrentMissLog<'_>) {
    if !matches!(
        log.arc_submit,
        ArcusSubmitOutcome::GatewayRejected { .. }
            | ArcusSubmitOutcome::HardRejected { .. }
            | ArcusSubmitOutcome::Ambiguous { .. }
    ) && matches!(
        log.hl_submit,
        HlSubmitOutcome::FilledAck { .. } | HlSubmitOutcome::CanceledAck
    ) {
        return;
    }
    state.engine.record_hedge_miss(log.sent_at_ms as i64);
    let hl_filled = matches!(log.hl_submit, HlSubmitOutcome::FilledAck { .. });
    let arc_ok = matches!(log.arc_submit, ArcusSubmitOutcome::GatewayAccepted { .. });
    if arc_ok != hl_filled {
        let decision = evaluate_oneleg_recovery(
            &state.engine.config().oneleg_recovery,
            &OneLegRecoveryInput {
                first_leg_venue: if arc_ok {
                    BasisVenue::Arcus
                } else {
                    BasisVenue::Hyperliquid
                },
                first_leg_is_buy: if arc_ok {
                    log.m.direction_arcus_buy
                } else {
                    !log.m.direction_arcus_buy
                },
                first_leg_fill_px: if arc_ok {
                    log.m.arc_px
                } else {
                    log.hl_order_limit_px
                },
                first_leg_current_bid: if arc_ok {
                    log.v.arc.bid_px
                } else {
                    log.v.hl.bbo.bid
                },
                first_leg_current_ask: if arc_ok {
                    log.v.arc.ask_px
                } else {
                    log.v.hl.bbo.ask
                },
                hedge_venue_touch_px: if arc_ok {
                    log.m.hl_touch
                } else {
                    log.m.arc_touch
                },
                roundtrip_fee_bps: state.engine.config().total_roundtrip_fee_bps(),
                elapsed_ms: log.exec_ms as i64,
            },
        );
        let outcome = match &decision {
            OneLegRecoveryDecision::PlaceBoundedHedge { .. } => OrphanOutcome::RecoveredWithinBound,
            OneLegRecoveryDecision::AbortAndFlattenFirstLeg { .. } => {
                OrphanOutcome::AbortedAndFlattened
            }
        };
        let shortfall = OrphanImplementationShortfall::compute(OrphanShortfallInput {
            intent_id: &log.m.intent_id,
            first_leg_venue: if arc_ok {
                BasisVenue::Arcus
            } else {
                BasisVenue::Hyperliquid
            },
            recovery_venue: log.m.leg_plan.hedge_leg,
            first_leg_is_buy: log.m.direction_arcus_buy,
            qty: log.m.q,
            decision_first_px: log.m.arc_touch,
            actual_first_fill_px: log.m.arc_px,
            decision_hedge_px: log.m.hl_touch,
            actual_recovery_px: log.hl_order_limit_px,
            expected_paired_edge_bps: state.engine.config().entry_bp,
            fees_paid_bps: state.engine.config().total_roundtrip_fee_bps() * 0.5,
            outcome,
        });
        eprintln!(
            "{{\"mode\":\"canary_warn\",\"event\":\"orphan_shortfall\",\"avoided_arcus_taker\":{},\"decision\":{:?},\"shortfall\":{}}}",
            log.m.leg_plan.avoided_arcus_taker_on_hedge,
            decision,
            shortfall.to_log_json()
        );
    }
    eprintln!(
        "{}",
        json!({
            "mode": "canary_warn",
            "event": "pair_submit_non_ok",
            "intent_id": log.m.intent_id,
            "single_leg_miss": true,
            "arc_outcome": if log.arc_rate_limited {
                "arcus_rate_limited".to_owned()
            } else {
                format!("{:?}", log.arc_submit)
            },
            "hl_outcome": if log.hl_rate_limited {
                "hl_rate_limited".to_owned()
            } else {
                format!("{:?}", log.hl_submit)
            },
        })
    );
}

pub(crate) struct PairFinishParams<'a> {
    pub(crate) arc_snap: &'a ArcusBookSnapshot,
    pub(crate) is_rec: ImplementationShortfallRecord,
    pub(crate) l1_q: Decimal,
    pub(crate) l1_px: Option<Decimal>,
    pub(crate) l2_px: Option<Decimal>,
    pub(crate) leg1_is_buy: bool,
    pub(crate) sent_at_ms: u64,
    pub(crate) lease_ok: bool,
    pub(crate) arc_halted: bool,
    pub(crate) hl_halted: bool,
    pub(crate) record_markout: bool,
    pub(crate) record_budget_halt_in_gate: bool,
}

pub(crate) async fn finish_pair_is_and_halt(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    p: &PairFinishParams<'_>,
) -> Result<DispatchLoopStep> {
    emit_is_record(&p.is_rec);
    if p.record_markout && p.l1_q > Decimal::ZERO {
        state.pending_markouts.push_back(PendingMarkoutRecord {
            record: p.is_rec.clone(),
            leg1_is_buy: p.leg1_is_buy,
            leg1_fill_px: p.l1_px,
            leg2_fill_px: p.l2_px,
            fill_ms: p.sent_at_ms,
        });
    }
    if p.record_markout {
        let mtm_breached = state.engine.update_mtm_equity(state.session_eq);
        persist_mtm_stop(&state.engine, &mut state.mtm_store)?;
        if mtm_breached {
            let _ = state.halt_gate.record_sticky_breach(
                p.sent_at_ms as i64,
                format!("mtm_equity_stop_loss: session_eq={:.4}", state.session_eq),
            );
        }
    }
    state.cached_account = None;
    state.last_snapshot_mono_ns = Some(ctx.clock.now_monotonic_ns().0);
    if p.arc_halted || p.hl_halted {
        let halt_reason = if p.arc_halted {
            "arcus_rate_limited"
        } else {
            "hl_rate_limited"
        };
        if p.record_budget_halt_in_gate {
            let _ = state.halt_gate.record_halt(
                p.sent_at_ms as i64,
                PersistentHaltGate::classify_error(halt_reason),
            );
        }
        return Err(
            halt_canary_on_budget(halt_reason, ctx, state, Some(p.arc_snap), p.lease_ok).await,
        );
    }
    Ok(DispatchLoopStep::Continue)
}
