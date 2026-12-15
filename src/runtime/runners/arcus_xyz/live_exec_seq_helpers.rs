use super::budget::{
    HlSubmitOutcomeAdapter, SubmitBudgetUpdate, is_arcus_rate_limit, is_hl_rate_limit,
    update_multi_bucket_submit_budget,
};
use super::live_exec::{
    DispatchLoopStep, ShutdownSignalProbe, XyzTypestateOrder, admit_or_shutdown,
    reserve_and_journal_xyz_intent,
};
use super::live_exec_pair::{PairFinishParams, PairOrderMeta, finish_pair_is_and_halt};
use super::live_exec_seq_recovery::UnsentFollowupExpired;
use super::live_reconcile::{
    LiveMutableState, LiveStaticCtx, dispatch_hl_order_action, observe_submission,
};
use super::venues::{BudgetVenue, Valuation};
use crate::exchanges::arcus::{LimitOrder, Side as ArcusSide, TimeInForce as ArcusTif};
use crate::exchanges::hyperliquid::{OrderAction, OrderWire, PerpOrder, TimeInForce as HlTif};
use crate::order_budget::LinkedLimitWeightPair;
use crate::runtime::live_dispatch::conservative_projected_exposure_usd;
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, ArcusSubmitOutcome, BasisJournalEvent, HlLegIntent, HlSubmitOutcome,
    ImplementationShortfallInput, ImplementationShortfallRecord, VerifiedLegTerminal,
    classify_arcus_submit, classify_hl_submit, quantize_arcus_limit_price,
};
use crate::strategy::oneleg::BasisVenue;
use aleph_domain::{Clock, MonotonicNs, VenueId, VenueMarketId};
use aleph_exec::{DispatchedOrder, ExecutionIntentKind};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::future::Future;

pub(super) fn apply_signed_delta(prev: Decimal, is_buy: bool, filled: Decimal) -> Decimal {
    if is_buy { prev + filled } else { prev - filled }
}

pub(super) fn resolve_unwind_from_proof(
    attempted: bool,
    proof: Option<&VerifiedLegTerminal>,
    fallback_px: Option<Decimal>,
) -> (Decimal, Option<Decimal>) {
    if !attempted {
        return (Decimal::ZERO, None);
    }
    let qty = proof.map_or(Decimal::ZERO, |p| p.filled_qty);
    let px = (qty > Decimal::ZERO)
        .then(|| proof.and_then(|p| p.avg_price).or(fallback_px))
        .flatten();
    (qty, px)
}

pub(super) fn log_seq_abort_flatten(
    intent_id: &str,
    reason: &str,
    adverse_move_bps: f64,
    projected_hedge_net_bps: f64,
    flat_qty: Decimal,
    flat_submit: &impl std::fmt::Debug,
) {
    eprintln!(
        "{}",
        json!({
            "mode": "canary_warn",
            "event": "sequential_leg1_abort_flatten",
            "intent_id": intent_id,
            "reason": reason,
            "adverse_move_bps": (adverse_move_bps * 100.0).round() / 100.0,
            "projected_hedge_net_bps": (projected_hedge_net_bps * 100.0).round() / 100.0,
            "flat_qty": flat_qty.to_string(),
            "flat_submit": format!("{flat_submit:?}"),
        })
    );
}

pub(crate) fn build_seq_typestate_order(
    ctx: &LiveStaticCtx<'_>,
    state: &LiveMutableState,
    m: &PairOrderMeta,
    leg1_is_arcus: bool,
    limit_price: Decimal,
    sent_at_ms: u64,
) -> XyzTypestateOrder {
    let (
        client_id,
        venue_id,
        market_id,
        is_buy,
        tick_size,
        lot_size,
        touch,
        arcus_client_id,
        hl_cloid,
    ) = if leg1_is_arcus {
        (
            m.arc_cid.clone(),
            VenueId::ARCUS,
            VenueMarketId(u32::from(ctx.handles.arc_market.market_id)),
            m.direction_arcus_buy,
            ctx.handles.arc_market.tick_size,
            ctx.handles.arc_market.step_size,
            m.arc_touch,
            Some(m.arc_cid.clone()),
            None,
        )
    } else {
        (
            m.hl_cloid.clone(),
            VenueId::HYPERLIQUID,
            VenueMarketId(ctx.handles.hl_market.asset_id),
            !m.direction_arcus_buy,
            Decimal::new(1, 6),
            Decimal::new(1, ctx.handles.hl_market.asset.sz_decimals),
            m.hl_touch,
            None,
            Some(m.hl_cloid.clone()),
        )
    };
    let max_pos = state
        .engine
        .inv_arc()
        .abs()
        .max(state.engine.inv_xyz().abs());
    let projected_exposure_usd =
        conservative_projected_exposure_usd(max_pos, m.q, limit_price, touch);
    XyzTypestateOrder {
        client_id,
        venue_id,
        market_id,
        is_buy,
        reduce_only: m.reduce_only,
        limit_price,
        qty: m.q,
        tick_size,
        lot_size,
        intent_kind: if m.reduce_only {
            ExecutionIntentKind::ReduceOnlyExit
        } else {
            ExecutionIntentKind::RiskIncreasingEntry
        },
        projected_exposure_usd,
        open_event: BasisJournalEvent::IntentOpen {
            intent_id: m.intent_id.clone(),
            kind: m.kind.into(),
            arcus_client_id,
            hl_cloid,
            qty: m.q,
            journal_ms: sent_at_ms,
        },
        sent_at_ms,
    }
}

pub(super) struct SeqFollowupSpec {
    pub(super) is_buy: bool,
    pub(super) qty: Decimal,
    pub(super) raw_px: Decimal,
    pub(super) reduce_only: bool,
    pub(super) prev_inv: Decimal,
    pub(super) client_id: String,
    pub(super) budget_source: &'static str,
    pub(super) submit_before_ns: u64,
}

pub(super) async fn submit_arcus_ioc_followup(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    spec: SeqFollowupSpec,
) -> Result<(ArcusLegIntent, ArcusSubmitOutcome, bool, Decimal)> {
    let px = quantize_arcus_limit_price(spec.raw_px, &ctx.handles.arc_market, spec.is_buy)?;
    let side = if spec.is_buy {
        ArcusSide::Buy
    } else {
        ArcusSide::Sell
    };
    let decision_mono = ctx.clock.now_monotonic_ns();
    let prepared = ctx.handles.arc_trading.prepare_limit(
        &ctx.handles.arc_market,
        LimitOrder {
            side,
            quantity: spec.qty,
            price: px,
            time_in_force: ArcusTif::Ioc,
            reduce_only: spec.reduce_only,
            client_id: &spec.client_id,
        },
    )?;
    let signed_mono = ctx.clock.now_monotonic_ns();
    let sent_ms = ctx.clock.now_unix_ms();
    let intent = ArcusLegIntent {
        market_id: ctx.handles.arc_market.market_id,
        client_id: spec.client_id.clone(),
        side,
        qty: spec.qty,
        limit_price: px,
        sent_at_us: sent_ms.saturating_mul(1_000),
        prev_inv_arc: spec.prev_inv,
    };
    if ctx.clock.now_monotonic_ns().0 >= spec.submit_before_ns {
        return Err(UnsentFollowupExpired.into());
    }
    state
        .order_budget
        .record_linked_dispatch(sent_ms, &[LinkedLimitWeightPair::unit("arcus")]);
    let res = observe_submission(
        ctx,
        decision_mono,
        signed_mono,
        ctx.handles.arc_trading.submit_limit(prepared),
    )
    .await;
    let submit = classify_arcus_submit(&res, &spec.client_id);
    let rate_limited = is_arcus_rate_limit(&res, &submit);
    let halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Arcus,
            source: spec.budget_source,
            now_ms: if rate_limited {
                ctx.clock.now_unix_ms()
            } else {
                sent_ms
            },
            submit_ok: res.is_ok(),
            rate_limited,
            order_rate_limited_flag: &mut state.arcus_order_rate_limited,
        },
        &mut state.order_budget,
    );
    Ok((intent, submit, halted, px))
}

pub(super) async fn submit_hl_ioc_followup(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    spec: SeqFollowupSpec,
) -> Result<(HlLegIntent, HlSubmitOutcome, bool, Decimal)> {
    let hl_order = ctx.handles.hl_market.asset.normalize_order(PerpOrder {
        is_buy: spec.is_buy,
        limit_price: spec.raw_px,
        size: spec.qty,
        reduce_only: spec.reduce_only,
        time_in_force: HlTif::Ioc,
        client_order_id: Some(spec.client_id.clone()),
    })?;
    let wire = OrderWire::new(
        ctx.handles.hl_market.asset_id,
        &ctx.handles.hl_market.asset,
        &hl_order,
    )?;
    let hl_action = OrderAction::new(vec![wire])?;
    let decision_mono = ctx.clock.now_monotonic_ns();
    if decision_mono.0 >= spec.submit_before_ns {
        return Err(UnsentFollowupExpired.into());
    }
    let sent_ms = ctx.clock.now_unix_ms();
    let intent = HlLegIntent {
        cloid: spec.client_id,
        coin: ctx.cfg.hl_coin.clone(),
        is_buy: spec.is_buy,
        qty: spec.qty,
        limit_price: hl_order.limit_price,
        sent_at_ms: sent_ms,
        prev_inv_xyz: spec.prev_inv,
    };
    let res = dispatch_hl_order_action(
        ctx,
        &hl_action,
        decision_mono,
        true,
        Some(spec.submit_before_ns),
    )
    .await;
    if let Err(ref err) = res
        && err.is::<UnsentFollowupExpired>()
    {
        return Err(UnsentFollowupExpired.into());
    }
    state
        .order_budget
        .record_linked_dispatch(sent_ms, &[LinkedLimitWeightPair::unit("hl")]);
    let submit = classify_hl_submit(&res, spec.qty);
    let rate_limited = is_hl_rate_limit(&res, &HlSubmitOutcomeAdapter(&submit));
    let halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Hl,
            source: spec.budget_source,
            now_ms: if rate_limited {
                ctx.clock.now_unix_ms()
            } else {
                sent_ms
            },
            submit_ok: res.is_ok(),
            rate_limited,
            order_rate_limited_flag: &mut state.hl_order_rate_limited,
        },
        &mut state.order_budget,
    );
    Ok((intent, submit, halted, hl_order.limit_price))
}

pub(super) struct SeqFinishArgs<'a> {
    pub(super) m: &'a PairOrderMeta,
    pub(super) v: &'a Valuation,
    pub(super) leg1_is_arcus: bool,
    pub(super) l1_filled: Decimal,
    pub(super) l1_fill_px: Decimal,
    pub(super) l2_q: Decimal,
    pub(super) l2_px: Option<Decimal>,
    pub(super) unwind_qty: Decimal,
    pub(super) unwind_px: Option<Decimal>,
    pub(super) sent_at_ms: u64,
    pub(super) arc_halted: bool,
    pub(super) hl_halted: bool,
    pub(super) record_markout: bool,
    pub(super) record_budget_halt_in_gate: bool,
}

pub(super) async fn finish_sequential_is(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    a: SeqFinishArgs<'_>,
) -> Result<DispatchLoopStep> {
    let (l1_venue, l2_venue, l1_is_buy, l1_touch, l2_touch, l1_fee, l2_fee) = if a.leg1_is_arcus {
        (
            BasisVenue::Arcus,
            BasisVenue::Hyperliquid,
            a.m.direction_arcus_buy,
            a.m.arc_touch,
            a.m.hl_touch,
            a.m.arcus_fee_rate,
            a.m.hl_fee_rate,
        )
    } else {
        (
            BasisVenue::Hyperliquid,
            BasisVenue::Arcus,
            !a.m.direction_arcus_buy,
            a.m.hl_touch,
            a.m.arc_touch,
            a.m.hl_fee_rate,
            a.m.arcus_fee_rate,
        )
    };
    let is_rec = ImplementationShortfallRecord::compute(&ImplementationShortfallInput {
        intent_id: a.m.intent_id.clone(),
        execution_mode: ctx.cfg.execution_mode,
        direction_arcus_buy: a.m.direction_arcus_buy,
        leg1_venue: l1_venue,
        leg2_venue: l2_venue,
        leg1_is_buy: l1_is_buy,
        target_qty: a.m.q,
        leg1_signal_px: l1_touch,
        leg2_signal_px: l2_touch,
        leg1_arrival_px: l1_touch,
        leg2_arrival_px: l2_touch,
        leg1_filled_qty: a.l1_filled,
        leg1_fill_px: Some(a.l1_fill_px),
        leg2_filled_qty: a.l2_q,
        leg2_fill_px: a.l2_px,
        orphan_unwind_qty: a.unwind_qty,
        orphan_unwind_px: a.unwind_px,
        leg1_fee_rate: l1_fee,
        leg2_fee_rate: l2_fee,
        orphan_unwind_fee_rate: l1_fee,
        funding_net_usd: 0.0,
        signal_ts_ms: a.m.eval_now_ms,
        arrival_ts_ms: a.sent_at_ms,
        recorded_ms: ctx.clock.now_unix_ms(),
    });
    finish_pair_is_and_halt(
        ctx,
        state,
        &PairFinishParams {
            arc_snap: &a.v.arc,
            is_rec,
            l1_q: a.l1_filled,
            l1_px: Some(a.l1_fill_px),
            l2_px: a.l2_px,
            leg1_is_buy: l1_is_buy,
            sent_at_ms: a.sent_at_ms,
            lease_ok: a.m.lease_ok,
            arc_halted: a.arc_halted,
            hl_halted: a.hl_halted,
            record_markout: a.record_markout,
            record_budget_halt_in_gate: a.record_budget_halt_in_gate,
        },
    )
    .await
}

pub(super) struct SeqLeg1Meta {
    pub(super) order: XyzTypestateOrder,
    pub(super) venue_key: &'static str,
    pub(super) decision_mono: MonotonicNs,
    pub(super) signed_mono: MonotonicNs,
}

pub(super) enum SeqLeg1Dispatch<T> {
    Stop(DispatchLoopStep),
    Sent {
        dispatched: DispatchedOrder,
        res: T,
        exec_started_ns: u64,
    },
}

/// Clamp a widened BUY IOC HL Leg-1 limit so `edge_bounded_leg1_ioc_limit` never accidentally
/// pushes a valid `basis_core` quantity over `clip_usd`, `canary_max_order_usd`, or
/// `dynamic_max_notional_usd`. Never lowers below `m.xyz_limit_px` when `m.q` fits at `m.xyz_limit_px`.
pub(super) fn clamp_hl_buy_entry_limit_for_caps(
    ctx: &LiveStaticCtx<'_>,
    state: &LiveMutableState,
    m: &PairOrderMeta,
    raw_px: Decimal,
) -> Decimal {
    if m.reduce_only || m.q <= Decimal::ZERO || raw_px <= Decimal::ZERO {
        return raw_px;
    }
    let order_cap_usd = ctx.cfg.canary_max_order_usd.min(ctx.cfg.clip_usd);
    let total_cap_usd = ctx
        .cfg
        .max_notional_usd
        .min(ctx.cfg.canary_max_total_notional_usd)
        .min(state.dynamic_max_notional_usd);
    if !(order_cap_usd.is_finite()
        && order_cap_usd > 0.0
        && total_cap_usd.is_finite()
        && total_cap_usd > 0.0)
    {
        return raw_px;
    }
    let max_inv = state
        .engine
        .inv_arc()
        .abs()
        .max(state.engine.inv_xyz().abs());
    let denom_total = max_inv + m.q;
    let Some(order_cap_d) = Decimal::from_f64_retain(order_cap_usd) else {
        return raw_px;
    };
    let Some(total_cap_d) = Decimal::from_f64_retain(total_cap_usd) else {
        return raw_px;
    };
    let max_px_order = order_cap_d / m.q;
    let max_px_total = if denom_total > Decimal::ZERO {
        total_cap_d / denom_total
    } else {
        max_px_order
    };
    let clamped = raw_px.min(max_px_order).min(max_px_total);
    if let Some(decimals) = ctx.handles.hl_market.asset.price_decimals_at(clamped) {
        let floored = clamped
            .round_dp_with_strategy(decimals, rust_decimal::RoundingStrategy::ToNegativeInfinity)
            .normalize();
        if floored > Decimal::ZERO {
            return floored;
        }
    }
    clamped
}

/// Fail-closed order, position, and dynamic equity cap enforcement for HL-first sequential Leg-1.
pub(super) fn verify_hl_leg1_caps(
    ctx: &LiveStaticCtx<'_>,
    state: &LiveMutableState,
    m: &PairOrderMeta,
    hl_is_buy: bool,
    hl_order: &PerpOrder,
) -> Result<()> {
    ensure!(
        hl_order.size
            <= ctx.cfg.leg_capacity(
                hl_order.limit_price.max(m.hl_touch),
                state.engine.inv_xyz(),
                hl_is_buy,
                m.reduce_only,
            ),
        "normalized leg1 exceeds Hyperliquid order/position cap"
    );
    ensure!(
        hl_order.size
            <= ctx.cfg.leg_capacity(
                m.arc_px.max(m.arc_touch),
                state.engine.inv_arc(),
                m.direction_arcus_buy,
                m.reduce_only,
            ),
        "normalized leg1 exceeds Arcus order/position cap"
    );
    if !m.reduce_only {
        let max_inv = state
            .engine
            .inv_arc()
            .abs()
            .max(state.engine.inv_xyz().abs());
        let projected_open_usd = conservative_projected_exposure_usd(
            max_inv,
            hl_order.size,
            hl_order.limit_price.max(m.arc_px),
            m.hl_touch.max(m.arc_touch),
        );
        ensure!(
            state.dynamic_max_notional_usd > 0.0
                && projected_open_usd <= state.dynamic_max_notional_usd + 1e-6,
            "normalized entry exceeds dynamic equity cap ({projected_open_usd:.2} > {:.2})",
            state.dynamic_max_notional_usd
        );
    }
    Ok(())
}

pub(super) async fn dispatch_seq_leg1<T, Fut>(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    m: &PairOrderMeta,
    probe: &ShutdownSignalProbe<'_>,
    meta: SeqLeg1Meta,
    send_op: impl FnOnce() -> Fut,
) -> Result<SeqLeg1Dispatch<Result<T>>>
where
    Fut: Future<Output = Result<T>>,
{
    let sent_at_ms = meta.order.sent_at_ms;
    let journaled = reserve_and_journal_xyz_intent(ctx, state, meta.order)?;
    if let Some(step) = admit_or_shutdown(ctx, state, v, &m.intent_id, m.reduce_only, probe).await?
    {
        let _ = journaled.rollback("admit_or_shutdown");
        return Ok(SeqLeg1Dispatch::Stop(step));
    }
    state
        .order_budget
        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit(meta.venue_key)]);
    let exec_started_ns = ctx.clock.now_monotonic_ns().0;
    let res = if meta.venue_key == "hl" {
        send_op().await
    } else {
        observe_submission(ctx, meta.decision_mono, meta.signed_mono, send_op()).await
    };
    let dispatched = journaled.into_dispatched(ctx.clock.now_monotonic_ns());
    Ok(SeqLeg1Dispatch::Sent {
        dispatched,
        res,
        exec_started_ns,
    })
}
