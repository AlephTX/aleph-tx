use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::reconcile::{
    LegDispatchError, append_entropy_terminal, tracked_meta,
    verify_hl_expired_unadmitted_zero_fill, verify_hl_resting_cancel_terminal_with_watermark,
};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, OrderLookup, PerpOrder, TimeInForce as HlTif,
    cancel_hl_by_cloid_ws_or_rest,
};
use crate::order_budget::looks_like_rate_limit_error;
use crate::strategy::sequential_basis::SequentialLeg;
use rust_decimal::Decimal;
use std::time::Duration;

const HL_UNCERTAIN_POLL_STEP: Duration = Duration::from_millis(400);
const HL_UNCERTAIN_MAX_ATTEMPTS: usize = 22;

async fn try_cancel_hl_by_cloid(ctx: &LiveExecCtx<'_>, client_id: &str) {
    let Ok(wire) = CancelByCloidWire::new(ctx.handles.hl_market.asset_id, client_id) else {
        return;
    };
    let Ok(action) = CancelByCloidAction::new(vec![wire]).map(|a| a.with_fast(true)) else {
        return;
    };
    if let Err(err) = cancel_hl_by_cloid_ws_or_rest(
        ctx.handles.ws.hl_exec_ws.as_ref(),
        &ctx.handles.hl_trading,
        &action,
    )
    .await
    {
        tracing::warn!(
            error = %err,
            client_id,
            "best-effort cancelByCloid during uncertain HL reconciliation failed"
        );
    }
}

pub(crate) async fn reconcile_hl_uncertain_submit(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    order: &PerpOrder,
    before_pos: Decimal,
    orig_err: anyhow::Error,
    expires_after_ms: Option<u64>,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    reconcile_hl_uncertain_submit_with_step(
        ctx,
        order_req,
        order,
        before_pos,
        orig_err,
        expires_after_ms,
        HL_UNCERTAIN_POLL_STEP,
        HL_UNCERTAIN_MAX_ATTEMPTS,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_hl_uncertain_submit_with_step(
    ctx: &mut LiveExecCtx<'_>,
    order_req: &LiveLegOrder<'_>,
    order: &PerpOrder,
    before_pos: Decimal,
    orig_err: anyhow::Error,
    expires_after_ms: Option<u64>,
    step: Duration,
    max_attempts: usize,
) -> std::result::Result<(Decimal, Decimal, Option<String>, String), LegDispatchError> {
    let fail_closed = |err: anyhow::Error| LegDispatchError::Uncertain {
        err,
        meta: Box::new(
            tracked_meta(
                order_req,
                order.size,
                order.limit_price,
                before_pos,
                None,
                None,
            )
            .with_expires_after(expires_after_ms),
        ),
    };

    if looks_like_rate_limit_error(&format!("{orig_err:#}")) {
        return Err(fail_closed(orig_err));
    }
    if ctx
        .active_reservations
        .values()
        .any(|r| r.meta.leg == SequentialLeg::Entropy)
    {
        return Err(fail_closed(orig_err));
    }

    if order.time_in_force == HlTif::Alo {
        try_cancel_hl_by_cloid(ctx, order_req.client_id).await;
    }

    let hl_coin = ctx.handles.hl_market.asset.name.clone();
    let hl_dex = ctx.handles.cfg.hl_dex.clone();
    let hl_account = ctx.handles.hl_account.clone();
    let identity = crate::live_hedge::IocIdentity {
        cloid: order_req.client_id,
        coin: &hl_coin,
        is_buy: order_req.is_buy,
        size: order.size,
        limit_price: order.limit_price,
        sent_at_ms: order_req.now_ms,
    };

    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        let (lookup_res, open_res, state_res) = tokio::join!(
            ctx.handles
                .hl_info
                .order_by_client_id(&hl_account, order_req.client_id),
            ctx.handles
                .hl_info
                .open_orders_for_dex(&hl_account, &hl_dex),
            ctx.handles
                .hl_info
                .account_state_for_dex(&hl_account, &hl_dex),
        );
        match (lookup_res, open_res, state_res) {
            (Ok(lookup), Ok(open_orders), Ok(dex_state)) => {
                if open_orders
                    .iter()
                    .any(|o| o.cloid.as_deref() == Some(order_req.client_id))
                {
                    try_cancel_hl_by_cloid(ctx, order_req.client_id).await;
                } else {
                    match verify_hl_resting_cancel_terminal_with_watermark(
                        &identity,
                        None,
                        before_pos,
                        &lookup,
                        &open_orders,
                        &dex_state,
                        &hl_coin,
                    ) {
                        Ok(Some(filled)) => {
                            let oid_str = match &lookup {
                                OrderLookup::Found(loc) => Some(loc.order.oid.to_string()),
                                OrderLookup::Unknown => None,
                            };
                            let report_px =
                                if order.time_in_force == HlTif::Alo && filled > Decimal::ZERO {
                                    order.limit_price
                                } else {
                                    Decimal::ZERO
                                };
                            let status = "reconciled_uncertain_terminal".to_owned();
                            append_entropy_terminal(
                                ctx,
                                order_req.client_id,
                                oid_str.clone(),
                                status.clone(),
                                filled,
                                None,
                            )
                            .map_err(fail_closed)?;
                            ctx.watermark_guard.advance_entropy_verified(dex_state.time);
                            tracing::warn!(
                                client_id = order_req.client_id,
                                %filled,
                                hl_time = dex_state.time,
                                "recovered uncertain HL submission via /info terminal proof"
                            );
                            return Ok((filled, report_px, oid_str, status));
                        }
                        Err(contradiction) => return Err(fail_closed(contradiction)),
                        Ok(None) => {}
                    }

                    match verify_hl_expired_unadmitted_zero_fill(
                        &identity,
                        None,
                        before_pos,
                        expires_after_ms,
                        &lookup,
                        &open_orders,
                        &dex_state,
                        &hl_coin,
                    ) {
                        Ok(true) => {
                            let status = "reconciled_expired_unadmitted".to_owned();
                            append_entropy_terminal(
                                ctx,
                                order_req.client_id,
                                None,
                                status.clone(),
                                Decimal::ZERO,
                                None,
                            )
                            .map_err(fail_closed)?;
                            ctx.watermark_guard.advance_entropy_verified(dex_state.time);
                            tracing::warn!(
                                client_id = order_req.client_id,
                                hl_time = dex_state.time,
                                ?expires_after_ms,
                                "recovered uncertain HL submission via expiresAfter non-execution proof"
                            );
                            return Ok((Decimal::ZERO, Decimal::ZERO, None, status));
                        }
                        Err(parse_err) => return Err(fail_closed(parse_err)),
                        Ok(false) => {}
                    }
                }
            }
            (lookup_res, open_res, state_res) => {
                tracing::warn!(
                    attempt,
                    client_id = order_req.client_id,
                    lookup_ok = lookup_res.is_ok(),
                    open_ok = open_res.is_ok(),
                    state_ok = state_res.is_ok(),
                    "transient /info fetch failure during uncertain HL reconciliation"
                );
            }
        }
        if attempt + 1 < attempts && !step.is_zero() {
            tokio::time::sleep(step).await;
        }
    }

    Err(fail_closed(orig_err))
}
