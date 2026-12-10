use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::reconcile::{
    LegDispatchError, append_entropy_terminal, tracked_meta,
    verify_hl_expired_unadmitted_zero_fill, verify_hl_resting_cancel_terminal_with_watermark,
};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, ExecutionStatus, OrderLookup, PerpOrder,
    TimeInForce as HlTif, cancel_hl_by_cloid_ws_or_rest,
};
use crate::order_budget::looks_like_rate_limit_error;
use crate::strategy::sequential_basis::SequentialLeg;
use aleph_domain::Clock;
use rust_decimal::Decimal;
use std::time::Duration;

const HL_UNCERTAIN_POLL_STEP: Duration = Duration::from_millis(400);
const HL_UNCERTAIN_MAX_ATTEMPTS: usize = 22;

#[derive(Clone, Copy, PartialEq)]
enum CancelOutcome {
    Acknowledged,
    RateLimited,
    Retry,
}

struct CancelRetryGate {
    next_attempt: Option<usize>,
    backoff_step: usize,
}

impl CancelRetryGate {
    fn new() -> Self {
        Self {
            next_attempt: Some(0),
            backoff_step: 1,
        }
    }

    fn should_attempt(&self, attempt: usize) -> bool {
        self.next_attempt.is_some_and(|next| attempt >= next)
    }

    fn record_attempt(&mut self, attempt: usize, outcome: CancelOutcome) {
        self.next_attempt = match outcome {
            CancelOutcome::Acknowledged | CancelOutcome::RateLimited => None,
            CancelOutcome::Retry => {
                let next = attempt.saturating_add(self.backoff_step);
                self.backoff_step = self.backoff_step.saturating_mul(2).min(8);
                Some(next)
            }
        };
    }
}

fn confirm_single_cancel(statuses: Vec<ExecutionStatus>) -> anyhow::Result<()> {
    match statuses.as_slice() {
        [ExecutionStatus::Canceled] => Ok(()),
        [ExecutionStatus::Rejected { reason }] => anyhow::bail!("{reason}"),
        _ => anyhow::bail!("unexpected response to single HL cancel"),
    }
}

async fn try_cancel_hl_by_cloid(ctx: &mut LiveExecCtx<'_>, client_id: &str) -> CancelOutcome {
    let Ok(wire) = CancelByCloidWire::new(ctx.handles.hl_market.asset_id, client_id) else {
        return CancelOutcome::Retry;
    };
    let Ok(action) = CancelByCloidAction::new(vec![wire]).map(|a| a.with_fast(true)) else {
        return CancelOutcome::Retry;
    };
    let now_ms = ctx.clock.now_unix_ms();
    ctx.engine.budget_mut().record_entropy_dispatch(now_ms, 1);
    if let Err(err) = cancel_hl_by_cloid_ws_or_rest(
        ctx.handles.ws.hl_exec_ws.as_ref(),
        &ctx.handles.hl_trading,
        &action,
    )
    .await
    .and_then(confirm_single_cancel)
    {
        let rate_limited = looks_like_rate_limit_error(&format!("{err:#}"));
        if rate_limited {
            ctx.engine
                .budget_mut()
                .record_rate_limit(SequentialLeg::Entropy, now_ms, None);
        }
        tracing::warn!(
            error = %err,
            client_id,
            rate_limited,
            "best-effort cancelByCloid during uncertain HL reconciliation failed"
        );
        return if rate_limited {
            CancelOutcome::RateLimited
        } else {
            CancelOutcome::Retry
        };
    }
    CancelOutcome::Acknowledged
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

    let mut cancel_gate = CancelRetryGate::new();
    if order.time_in_force == HlTif::Alo {
        let outcome = try_cancel_hl_by_cloid(ctx, order_req.client_id).await;
        cancel_gate.record_attempt(0, outcome);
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
                    if cancel_gate.should_attempt(attempt) {
                        let outcome = try_cancel_hl_by_cloid(ctx, order_req.client_id).await;
                        cancel_gate.record_attempt(attempt, outcome);
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_transport_success_requires_one_cancel_confirmation() {
        assert!(confirm_single_cancel(vec![ExecutionStatus::Canceled]).is_ok());
        assert!(confirm_single_cancel(vec![]).is_err());
        let rejected = ExecutionStatus::Rejected {
            reason: "Too many cumulative requests sent".into(),
        };
        let err = confirm_single_cancel(vec![rejected]).unwrap_err();
        assert!(looks_like_rate_limit_error(&err.to_string()));
        assert!(confirm_single_cancel(vec![ExecutionStatus::Resting { order_id: 1 }]).is_err());
    }

    #[test]
    fn only_unconfirmed_cancels_retry() {
        let mut gate = CancelRetryGate::new();
        let mut sent = Vec::new();
        for attempt in 0..22 {
            if gate.should_attempt(attempt) {
                sent.push(attempt);
                gate.record_attempt(attempt, CancelOutcome::Retry);
            }
        }
        assert_eq!(sent, [0, 1, 3, 7, 15]);
        for outcome in [CancelOutcome::Acknowledged, CancelOutcome::RateLimited] {
            let mut gate = CancelRetryGate::new();
            gate.record_attempt(0, outcome);
            assert!(!(0..22).any(|attempt| gate.should_attempt(attempt)));
        }
    }
}
