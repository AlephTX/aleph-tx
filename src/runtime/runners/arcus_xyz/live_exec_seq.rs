use super::budget::{
    HlSubmitOutcomeAdapter, SubmitBudgetUpdate, is_arcus_rate_limit, is_hl_rate_limit,
    update_multi_bucket_submit_budget,
};
use super::build_xyz_hedge_fill_record;
use super::live_exec::{DispatchLoopStep, ShutdownSignalProbe};
use super::live_exec_hl_alo::{
    hl_alo_passive_price_for_asset, settle_resting_hl_alo, should_use_hl_alo,
};
use super::live_exec_pair::PairOrderMeta;
use super::live_exec_seq_helpers::{
    SeqFinishArgs, SeqFollowupSpec, SeqLeg1Dispatch, SeqLeg1Meta, apply_signed_delta,
    build_seq_typestate_order, clamp_hl_buy_entry_limit_for_caps, dispatch_seq_leg1,
    finish_sequential_is, log_seq_abort_flatten, resolve_unwind_from_proof,
    submit_arcus_ioc_followup, submit_hl_ioc_followup, verify_hl_leg1_caps,
};
use super::live_exec_seq_recovery::{
    SequentialRecovery, UnsentFollowupExpired, plan_verified_followup,
};
use super::live_reconcile::{
    FinalizeIntentParams, LiveMutableState, LiveStaticCtx, dispatch_hl_order_action,
    finalize_reconciled_intent, release_on_verified_terminal, verify_single_leg_terminal,
};
use super::venues::{BudgetVenue, Valuation};
use crate::exchanges::arcus::{LimitOrder, Side as ArcusSide, TimeInForce as ArcusTif};
use crate::exchanges::hyperliquid::{OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif};
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, ArcusSubmitOutcome, HlLegIntent, HlSubmitOutcome, SequentialLeg2Decision,
    classify_arcus_submit, classify_hl_submit, quantize_hl_base_qty,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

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
    let (dispatched, arc_res, exec_started_ns) = match dispatch_seq_leg1(
        ctx,
        state,
        v,
        m,
        probe,
        SeqLeg1Meta {
            order: build_seq_typestate_order(ctx, state, m, true, m.arc_px, sent_at_ms),
            venue_key: "arcus",
            decision_mono,
            signed_mono,
        },
        || ctx.handles.arc_trading.submit_limit(arc_prepared),
    )
    .await?
    {
        SeqLeg1Dispatch::Stop(step) => return Ok(step),
        SeqLeg1Dispatch::Sent {
            dispatched,
            res,
            exec_started_ns,
        } => (dispatched, res, exec_started_ns),
    };
    let arc_submit = classify_arcus_submit(&arc_res, &m.arc_cid);
    let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
    let mut arc_halted = update_multi_bucket_submit_budget(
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
    let (arc_proof_opt, _, arc_snap) = release_on_verified_terminal(
        dispatched,
        verify_single_leg_terminal(
            ctx.handles,
            ctx.cfg,
            &m.intent_id,
            Some((&arc_intent, &arc_submit)),
            None,
        )
        .await,
        "seq_arc_leg1_terminal",
    )?;
    let arc_proof = arc_proof_opt.context("missing Leg 1 Arcus terminal proof")?;
    let l1_filled = arc_proof.filled_qty;
    let l1_fill_px = arc_proof.avg_price.unwrap_or(m.arc_px);
    let mut hl_halted = false;
    let mut hl_leg2_ctx: Option<(HlLegIntent, HlSubmitOutcome)> = None;
    let mut arc_final_ctx: Option<(ArcusLegIntent, ArcusSubmitOutcome)> = None;
    let mut unwind_fallback_px: Option<Decimal> = None;
    let mut recovery = SequentialRecovery::new(exec_started_ns);
    loop {
        match plan_verified_followup(
            ctx,
            state.shm_feed.as_mut(),
            v,
            &m.leg_plan,
            m.reduce_only,
            l1_filled,
            l1_fill_px,
            &mut recovery,
        )
        .await?
        {
            SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
            SequentialLeg2Decision::DispatchBoundedHedge {
                hedge_is_buy,
                qty: target_l2,
                hedge_limit_px,
                ..
            } => {
                let q2 = quantize_hl_base_qty(target_l2, ctx.handles.hl_market.asset.sz_decimals)?;
                if q2 > Decimal::ZERO {
                    let (hl_intent, hl_submit, halted, _) = match submit_hl_ioc_followup(
                        ctx,
                        state,
                        SeqFollowupSpec {
                            is_buy: hedge_is_buy,
                            qty: q2,
                            raw_px: hedge_limit_px,
                            reduce_only: m.reduce_only,
                            prev_inv: state.engine.inv_xyz(),
                            client_id: m.hl_cloid.clone(),
                            budget_source: "sequential_leg2_hedge",
                            submit_before_ns: recovery.submit_before_ns,
                        },
                    )
                    .await
                    {
                        Err(e) if e.is::<UnsentFollowupExpired>() => {
                            if !recovery.allow_hedge {
                                return Err(e);
                            }
                            recovery.allow_hedge = false;
                            continue;
                        }
                        result => result?,
                    };
                    hl_halted = halted;
                    hl_leg2_ctx = Some((hl_intent, hl_submit));
                }
            }
            SequentialLeg2Decision::AbortAndFlattenLeg1 {
                flatten_is_buy,
                qty: flat_qty,
                flatten_limit_px,
                adverse_move_bps,
                projected_hedge_net_bps,
                reason,
                ..
            } => {
                state.engine.record_hedge_miss(sent_at_ms as i64);
                let flat_cid = ctx
                    .journal
                    .next_arcus_client_order_id()
                    .map(|id| id.to_string())
                    .unwrap_or_else(|_| format!("axf{}", uuid::Uuid::new_v4().simple()));
                let after_l1_inv_arc = apply_signed_delta(
                    arc_intent.prev_inv_arc,
                    matches!(arc_intent.side, ArcusSide::Buy),
                    l1_filled,
                );
                let (flat_intent, flat_submit, halted, flat_px) = submit_arcus_ioc_followup(
                    ctx,
                    state,
                    SeqFollowupSpec {
                        is_buy: flatten_is_buy,
                        qty: flat_qty,
                        raw_px: flatten_limit_px,
                        reduce_only: true,
                        prev_inv: after_l1_inv_arc,
                        client_id: flat_cid,
                        budget_source: "sequential_leg1_abort_flatten",
                        submit_before_ns: recovery.submit_before_ns,
                    },
                )
                .await?;
                arc_halted |= halted;
                log_seq_abort_flatten(
                    &m.intent_id,
                    &reason,
                    adverse_move_bps,
                    projected_hedge_net_bps,
                    flat_qty,
                    &flat_submit,
                );
                if l1_filled > Decimal::ZERO {
                    state.basis.arc.record_verified_fill(
                        arc_intent.side,
                        &arc_proof,
                        &ctx.handles.arc_market.quote_asset,
                    )?;
                }
                arc_final_ctx = Some((flat_intent, flat_submit));
                unwind_fallback_px = Some(flat_px);
            }
        }
        break;
    }
    let exec_ms = ctx
        .clock
        .now_monotonic_ns()
        .0
        .saturating_sub(exec_started_ns) as f64
        / 1_000_000.0;
    let arc_ctx_ref = arc_final_ctx
        .as_ref()
        .map_or((&arc_intent, &arc_submit), |(i, s)| (i, s));
    let preverified = if arc_final_ctx.is_none() && hl_leg2_ctx.is_none() {
        Some((Some(arc_proof.clone()), None, arc_snap))
    } else {
        None
    };
    let finalized = finalize_reconciled_intent(
        ctx,
        state,
        FinalizeIntentParams {
            lease_ok: m.lease_ok,
            kind: m.kind,
            intent_id: m.intent_id.clone(),
            arc_ctx: Some(arc_ctx_ref),
            hl_ctx: hl_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
            preverified,
            exec_ms,
        },
    )
    .await?;
    let (unwind_qty, unwind_px) = resolve_unwind_from_proof(
        arc_final_ctx.is_some(),
        finalized.arc_proof.as_ref(),
        unwind_fallback_px,
    );
    let l2_q = finalized
        .hl_proof
        .as_ref()
        .map_or(Decimal::ZERO, |p| p.filled_qty);
    let l2_px = finalized.hl_proof.as_ref().and_then(|p| p.avg_price);
    finish_sequential_is(
        ctx,
        state,
        SeqFinishArgs {
            m,
            v,
            leg1_is_arcus: true,
            l1_filled,
            l1_fill_px,
            l2_q,
            l2_px,
            unwind_qty,
            unwind_px,
            sent_at_ms,
            arc_halted,
            hl_halted,
            record_markout: true,
            record_budget_halt_in_gate: true,
        },
    )
    .await
}

pub(crate) async fn execute_sequential_hl_first(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    m: &PairOrderMeta,
    probe: &ShutdownSignalProbe<'_>,
) -> Result<DispatchLoopStep> {
    let decision_mono = ctx.clock.now_monotonic_ns();
    let hl_is_buy = !m.direction_arcus_buy;
    let use_hl_alo = should_use_hl_alo(ctx, v, hl_is_buy, m.reduce_only, m.timed_out);
    let hl_tif = if use_hl_alo { HlTif::Alo } else { HlTif::Ioc };
    let hl_raw_limit_px = if use_hl_alo {
        hl_alo_passive_price_for_asset(ctx, v, hl_is_buy, m.reduce_only)
    } else if !m.reduce_only {
        let bounded = ctx.cfg.oneleg_recovery.edge_bounded_leg1_ioc_limit(
            hl_is_buy,
            m.hl_touch,
            m.arc_touch,
            ctx.cfg.total_roundtrip_fee_bps(),
            m.xyz_limit_px,
        );
        if hl_is_buy {
            clamp_hl_buy_entry_limit_for_caps(ctx, state, m, bounded)
        } else {
            bounded
        }
    } else if !m.timed_out {
        ctx.cfg.oneleg_recovery.edge_bounded_leg1_exit_ioc_limit(
            hl_is_buy,
            m.hl_touch,
            m.arc_touch,
            ctx.cfg.exit_bp,
            m.xyz_limit_px,
        )
    } else {
        m.xyz_limit_px
    };
    let (hl_order, hl_action) = match (|| -> Result<(PerpOrder, OrderAction)> {
        let order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
            is_buy: hl_is_buy,
            limit_price: hl_raw_limit_px,
            size: m.q,
            reduce_only: m.reduce_only,
            time_in_force: hl_tif,
            client_order_id: Some(m.hl_cloid.clone()),
        })?;
        verify_hl_leg1_caps(ctx, state, m, hl_is_buy, &order)?;
        let wire = OrderWire::new(
            ctx.handles.hl_market.asset_id,
            &ctx.handles.hl_market.asset,
            &order,
        )?;
        let action = OrderAction::new(vec![wire])?;
        Ok((order, action))
    })() {
        Ok(pair) => pair,
        Err(err) => {
            state.engine.clear_undispatched_in_flight();
            return Err(err);
        }
    };
    tracing::info!(
        symbol = %ctx.cfg.arcus_symbol,
        hl_is_buy,
        hl_touch = %m.hl_touch,
        arc_touch = %m.arc_touch,
        hl_limit_px = %hl_order.limit_price,
        qty = %m.q,
        tif = ?hl_tif,
        "seq_hl_leg1_dispatch"
    );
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
    let (dispatched, hl_res, exec_started_ns) = match dispatch_seq_leg1(
        ctx,
        state,
        v,
        m,
        probe,
        SeqLeg1Meta {
            order: build_seq_typestate_order(
                ctx,
                state,
                m,
                false,
                hl_order.limit_price,
                sent_at_ms,
            ),
            venue_key: "hl",
            decision_mono,
            signed_mono,
        },
        || dispatch_hl_order_action(ctx, &hl_action, decision_mono, true, None),
    )
    .await?
    {
        SeqLeg1Dispatch::Stop(step) => return Ok(step),
        SeqLeg1Dispatch::Sent {
            dispatched,
            res,
            exec_started_ns,
        } => (dispatched, res, exec_started_ns),
    };
    let hl_submit = classify_hl_submit(&hl_res, m.q);
    let hl_rl = is_hl_rate_limit(&hl_res, &HlSubmitOutcomeAdapter(&hl_submit));
    let mut hl_halted = update_multi_bucket_submit_budget(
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
    let mut alo_settled_resting = false;
    let fast_filled_ack = match (use_hl_alo, &hl_submit) {
        (
            false,
            HlSubmitOutcome::FilledAck {
                total_size,
                average_price,
                ..
            },
        ) if *total_size > Decimal::ZERO
            && *total_size <= m.q
            && *average_price > Decimal::ZERO
            && if hl_is_buy {
                *average_price <= hl_order.limit_price
            } else {
                *average_price >= hl_order.limit_price
            } =>
        {
            Some((*total_size, *average_price))
        }
        _ => None,
    };
    let (
        l1_filled,
        l1_fill_px,
        l1_avg_px,
        preverified_hl,
        deferred_dispatched,
        recovery_started_ns,
    ) = if let Some((filled_qty, avg_px)) = fast_filled_ack {
        // Synchronous matching-engine FilledAck: dispatch Leg-2 hedge immediately without
        // stalling behind HL /info indexing lag, keeping `dispatched` exposure armed until
        // `finalize_reconciled_intent` verifies both legs authoritatively.
        tracing::info!(
            intent_id = %m.intent_id,
            symbol = %ctx.cfg.arcus_symbol,
            filled = %filled_qty,
            avg_px = %avg_px,
            "seq_hl_leg1_filled_ack_fast_hedge"
        );
        (
            filled_qty,
            avg_px,
            Some(avg_px),
            None,
            Some(dispatched),
            exec_started_ns,
        )
    } else if let (true, HlSubmitOutcome::UnexpectedResting { order_id }) = (use_hl_alo, &hl_submit)
    {
        alo_settled_resting = true;
        let alo_res = release_on_verified_terminal(
            dispatched,
            settle_resting_hl_alo(ctx, state, probe, &hl_intent, *order_id, m.reduce_only).await,
            "seq_hl_alo_leg1_terminal",
        )?;
        hl_halted |= alo_res.hl_halted;
        let rest_ms = alo_res
            .fill_observed_mono_ns
            .saturating_sub(exec_started_ns) as f64
            / 1_000_000.0;
        tracing::info!(
            intent_id = %m.intent_id,
            cloid = %hl_intent.cloid,
            resting_oid = *order_id,
            outcome_tag = alo_res.outcome_tag,
            filled = %alo_res.proof.filled_qty,
            rest_ms = (rest_ms * 10.0).round() / 10.0,
            "seq_hl_alo_leg1_settled"
        );
        let fill_px = alo_res.proof.avg_price.unwrap_or(hl_order.limit_price);
        (
            alo_res.proof.filled_qty,
            fill_px,
            alo_res.proof.avg_price,
            Some((alo_res.proof, alo_res.snap)),
            None,
            alo_res.fill_observed_mono_ns,
        )
    } else {
        let (_, hl_proof_opt, hl_snap) = release_on_verified_terminal(
            dispatched,
            verify_single_leg_terminal(
                ctx.handles,
                ctx.cfg,
                &m.intent_id,
                None,
                Some((&hl_intent, &hl_submit)),
            )
            .await,
            "seq_hl_leg1_terminal",
        )?;
        let hl_proof = hl_proof_opt.context("missing Leg 1 HL terminal proof")?;
        let fill_px = hl_proof.avg_price.unwrap_or(hl_order.limit_price);
        (
            hl_proof.filled_qty,
            fill_px,
            hl_proof.avg_price,
            Some((hl_proof, hl_snap)),
            None,
            exec_started_ns,
        )
    };
    let post_res: Result<_> = async {
        let mut arc_halted = false;
        let mut hl_halted_post = false;
        let mut arc_leg2_ctx: Option<(ArcusLegIntent, ArcusSubmitOutcome)> = None;
        let mut hl_final_ctx: Option<(HlLegIntent, HlSubmitOutcome)> = None;
        let mut unwind_fallback_px: Option<Decimal> = None;
        let mut recovery = SequentialRecovery::new(recovery_started_ns);
        loop {
            match plan_verified_followup(
                ctx,
                state.shm_feed.as_mut(),
                v,
                &m.leg_plan,
                m.reduce_only,
                l1_filled,
                l1_fill_px,
                &mut recovery,
            )
            .await?
            {
                SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
                SequentialLeg2Decision::DispatchBoundedHedge {
                    hedge_is_buy,
                    qty: target_l2,
                    hedge_limit_px,
                    ..
                } => {
                    let (arc_intent, arc_submit, halted, _) = match submit_arcus_ioc_followup(
                        ctx,
                        state,
                        SeqFollowupSpec {
                            is_buy: hedge_is_buy,
                            qty: target_l2,
                            raw_px: hedge_limit_px,
                            reduce_only: m.reduce_only,
                            prev_inv: state.engine.inv_arc(),
                            client_id: m.arc_cid.clone(),
                            budget_source: "sequential_leg2_hedge",
                            submit_before_ns: recovery.submit_before_ns,
                        },
                    )
                    .await
                    {
                        Err(e) if e.is::<UnsentFollowupExpired>() => {
                            if !recovery.allow_hedge {
                                return Err(e);
                            }
                            recovery.allow_hedge = false;
                            continue;
                        }
                        result => result?,
                    };
                    arc_halted = halted;
                    arc_leg2_ctx = Some((arc_intent, arc_submit));
                }
                SequentialLeg2Decision::AbortAndFlattenLeg1 {
                    flatten_is_buy,
                    qty: flat_qty,
                    flatten_limit_px,
                    adverse_move_bps,
                    projected_hedge_net_bps,
                    reason,
                    ..
                } => {
                    state.engine.record_hedge_miss(sent_at_ms as i64);
                    let flat_qty =
                        quantize_hl_base_qty(flat_qty, ctx.handles.hl_market.asset.sz_decimals)?;
                    if flat_qty > Decimal::ZERO {
                        let flat_cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
                        let after_l1_inv_xyz =
                            apply_signed_delta(hl_intent.prev_inv_xyz, hl_intent.is_buy, l1_filled);
                        let (flat_intent, flat_submit, halted, flat_px) = submit_hl_ioc_followup(
                            ctx,
                            state,
                            SeqFollowupSpec {
                                is_buy: flatten_is_buy,
                                qty: flat_qty,
                                raw_px: flatten_limit_px,
                                reduce_only: true,
                                prev_inv: after_l1_inv_xyz,
                                client_id: flat_cloid,
                                budget_source: "sequential_leg1_abort_flatten",
                                submit_before_ns: recovery.submit_before_ns,
                            },
                        )
                        .await?;
                        hl_halted_post |= halted;
                        log_seq_abort_flatten(
                            &m.intent_id,
                            &reason,
                            adverse_move_bps,
                            projected_hedge_net_bps,
                            flat_qty,
                            &flat_submit,
                        );
                        if let Some(sink) = ctx.telemetry
                            && l1_filled > Decimal::ZERO
                            && let Some(rec) = build_xyz_hedge_fill_record(
                                hl_intent.cloid.clone(),
                                if hl_intent.is_buy {
                                    l1_filled
                                } else {
                                    -l1_filled
                                },
                                l1_avg_px,
                                hl_intent.limit_price,
                                after_l1_inv_xyz,
                                m.hl_fee_rate,
                            )
                        {
                            sink.hedge_fill(rec);
                        }
                        hl_final_ctx = Some((flat_intent, flat_submit));
                        unwind_fallback_px = Some(flat_px);
                    }
                }
            }
            break;
        }
        let exec_ms = ctx
            .clock
            .now_monotonic_ns()
            .0
            .saturating_sub(exec_started_ns) as f64
            / 1_000_000.0;
        let hl_ctx_ref = hl_final_ctx
            .as_ref()
            .map_or((&hl_intent, &hl_submit), |(i, s)| (i, s));
        let preverified = if hl_final_ctx.is_none() && arc_leg2_ctx.is_none() {
            preverified_hl
                .as_ref()
                .map(|(p, s)| (None, Some(p.clone()), s.clone()))
        } else if alo_settled_resting && hl_final_ctx.is_none() {
            let (hl_proof, _) = preverified_hl
                .as_ref()
                .context("missing ALO preverified proof")?;
            let (arc_proof_opt, _, post_arc_snap) = verify_single_leg_terminal(
                ctx.handles,
                ctx.cfg,
                &m.intent_id,
                arc_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
                None,
            )
            .await?;
            Some((arc_proof_opt, Some(hl_proof.clone()), post_arc_snap))
        } else {
            None
        };
        let finalized = finalize_reconciled_intent(
            ctx,
            state,
            FinalizeIntentParams {
                lease_ok: m.lease_ok,
                kind: m.kind,
                intent_id: m.intent_id.clone(),
                arc_ctx: arc_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
                hl_ctx: Some(hl_ctx_ref),
                preverified,
                exec_ms,
            },
        )
        .await?;
        Ok((
            finalized,
            arc_halted,
            hl_halted_post,
            hl_final_ctx.is_some(),
            unwind_fallback_px,
        ))
    }
    .await;
    let (finalized, arc_halted, hl_halted_post, hl_final_attempted, unwind_fallback_px) =
        match deferred_dispatched {
            Some(d) => release_on_verified_terminal(d, post_res, "seq_hl_leg1_and_leg2_terminal")?,
            None => post_res?,
        };
    hl_halted |= hl_halted_post;
    let (unwind_qty, unwind_px) = resolve_unwind_from_proof(
        hl_final_attempted,
        finalized.hl_proof.as_ref(),
        unwind_fallback_px,
    );
    let l2_q = finalized
        .arc_proof
        .as_ref()
        .map_or(Decimal::ZERO, |p| p.filled_qty);
    let l2_px = finalized.arc_proof.as_ref().and_then(|p| p.avg_price);
    finish_sequential_is(
        ctx,
        state,
        SeqFinishArgs {
            m,
            v,
            leg1_is_arcus: false,
            l1_filled,
            l1_fill_px,
            l2_q,
            l2_px,
            unwind_qty,
            unwind_px,
            sent_at_ms,
            arc_halted,
            hl_halted,
            record_markout: true,
            record_budget_halt_in_gate: true,
        },
    )
    .await
}
