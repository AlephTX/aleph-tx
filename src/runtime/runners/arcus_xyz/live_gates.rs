use super::budget::{
    DualBudgetOutcome, PreTradeRiskEvalInput, admit_multi_bucket_intent, classify_intent,
    evaluate_pretrade_risk_for_action, linked_pairs_for_action, record_multi_bucket_rate_limit,
};
use super::live_reconcile::{
    LiveMutableState, LiveStaticCtx, MAX_CONSECUTIVE_LEASE_RECOVERY_FAILURES, recover_cancel_lease,
    verify_and_mark_valuation,
};
use super::live_shutdown::{
    emit_basis_snapshot, halt_canary_on_budget, handle_canary_shutdown, record_poll_error,
};
use super::risk::{persist_mtm_stop, update_dynamic_equity_cap};
use super::utc_day_from_clock;
use super::venues::{
    ARCUS_DMS_TRACK_ID, BudgetVenue, OracleFreshness, OracleGateOutcome, RuntimeHlMarketStatus,
    Valuation, VenueSnapshot, adl_delta_blocks_action, evaluate_action_oracle_gate,
    evaluate_runtime_hl_market_policy, reconcile_both_venues, venue_from_error,
};
use crate::execution::{DmsTrackStatus, RiskVerdict};
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::{clock_to_monotonic_instant, renew_arcus_dms_lease};
use crate::strategy::arcus_xyz_basis::{
    BasisAction, arcus_margin_snapshot, hl_margin_snapshot, liquidation_distance_bps,
};
use crate::strategy::tail_risk::{
    AdlDeltaAction, TailRiskAction, TailRiskAssessment, TailRiskConfig,
};
use aleph_domain::Clock;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::time::Duration;

fn sync_reconcile_positions(state: &mut LiveMutableState, v: &Valuation, ts_ms: u64) {
    state.engine.reconcile_positions(
        v.account.inv_arc,
        v.account.inv_xyz,
        v.arc.receipt_ms,
        v.hl_rx,
        ts_ms,
    );
}

pub(crate) async fn maintain_cancel_lease(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
) -> Result<()> {
    if !ctx.cfg.require_arcus_cancel_lease {
        return Ok(());
    }
    let now_mono = clock_to_monotonic_instant(ctx.clock);
    let now_day = utc_day_from_clock(ctx.clock);
    if state
        .dms_supervisor
        .needs_renewal(ARCUS_DMS_TRACK_ID, now_mono)
    {
        match renew_arcus_dms_lease(
            &ctx.handles.arc_trading,
            &mut state.dms_supervisor,
            ARCUS_DMS_TRACK_ID,
            Some(ctx.handles.arc_market.market_id),
            ctx.clock,
            now_day,
        )
        .await
        {
            Ok(()) => {
                state.consecutive_lease_errors = 0;
                state.arcus_order_rate_limited = false;
            }
            Err(err) => {
                let err_msg = format!("{err:#}");
                if looks_like_rate_limit_error(&err_msg) {
                    let rl_ms = ctx.clock.now_unix_ms();
                    state.arcus_order_rate_limited = true;
                    if record_multi_bucket_rate_limit(
                        BudgetVenue::Arcus,
                        "cancel_lease_renew",
                        rl_ms,
                        &mut state.order_budget,
                    ) {
                        let snap = state.last_arc_snap.clone();
                        return Err(halt_canary_on_budget(
                            "arcus_rate_limited",
                            ctx,
                            state,
                            snap.as_ref(),
                            false,
                        )
                        .await);
                    }
                } else {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "cancel_lease_renew_failed",
                            "error": err.to_string(),
                        })
                    );
                }
            }
        }
    }
    let check_mono = clock_to_monotonic_instant(ctx.clock);
    let check_day = utc_day_from_clock(ctx.clock);
    if matches!(
        state
            .dms_supervisor
            .status(ARCUS_DMS_TRACK_ID, check_mono, check_day),
        Some(DmsTrackStatus::RequiresReconciliation | DmsTrackStatus::DailyFireLimitReached)
    ) {
        if let Some(prev_snap) = state.last_arc_snap.clone() {
            emit_basis_snapshot(ctx, state, &prev_snap, false, false);
        }
        match recover_cancel_lease(ctx, state).await {
            Ok(()) => {
                state.cached_account = None;
                state.consecutive_lease_errors = 0;
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_info",
                        "event": "cancel_lease_recovered",
                    })
                );
            }
            Err(err) => {
                if state.daily_loss.risk_scale() <= 0.0 {
                    if let Some(prev_snap) = state.last_arc_snap.clone() {
                        emit_basis_snapshot(ctx, state, &prev_snap, false, true);
                    }
                    let _ = handle_canary_shutdown(
                        "daily_loss_breached",
                        ctx,
                        &mut state.dms_supervisor,
                    )
                    .await;
                    return Err(err);
                }
                let err_msg = format!("{err:#}");
                let rl_venue = if looks_like_rate_limit_error(&err_msg) {
                    let v = venue_from_error(&err).unwrap_or(BudgetVenue::Arcus);
                    let rl_ms = ctx.clock.now_unix_ms();
                    match v {
                        BudgetVenue::Arcus => state.arcus_order_rate_limited = true,
                        BudgetVenue::Hl => state.hl_order_rate_limited = true,
                    }
                    if record_multi_bucket_rate_limit(
                        v,
                        "cancel_lease_recovery",
                        rl_ms,
                        &mut state.order_budget,
                    ) {
                        let snap = state.last_arc_snap.clone();
                        return Err(halt_canary_on_budget(
                            v.label(),
                            ctx,
                            state,
                            snap.as_ref(),
                            false,
                        )
                        .await);
                    }
                    Some(v)
                } else {
                    None
                };
                state.consecutive_lease_errors = state.consecutive_lease_errors.saturating_add(1);
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "cancel_lease_recovery_failed",
                        "consecutive_lease_errors": state.consecutive_lease_errors,
                        "error": if let Some(v) = rl_venue {
                            v.label().to_owned()
                        } else {
                            err.to_string()
                        },
                    })
                );
                if state.consecutive_lease_errors >= MAX_CONSECUTIVE_LEASE_RECOVERY_FAILURES {
                    let _ = state.halt_gate.record_sticky_breach(
                        ctx.clock.now_unix_ms() as i64,
                        format!(
                            "cancel_lease_exhausted: {} consecutive failures",
                            state.consecutive_lease_errors
                        ),
                    );
                    if let Some(prev_snap) = state.last_arc_snap.clone() {
                        emit_basis_snapshot(ctx, state, &prev_snap, false, true);
                    }
                    let _ = handle_canary_shutdown(
                        "cancel_lease_exhausted",
                        ctx,
                        &mut state.dms_supervisor,
                    )
                    .await;
                    bail!(
                        "aborting canary after {} consecutive CancelLease recovery failures",
                        state.consecutive_lease_errors
                    );
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn evaluate_arcus_xyz_live_tail_risk(
    ts_ms: u64,
    account: &VenueSnapshot,
    mid_px: Decimal,
    cfg: &TailRiskConfig,
    pegs: &super::pegs::PegSnapshot,
) -> Result<TailRiskAssessment> {
    let arc_snap = arcus_margin_snapshot(
        account.arc_equity.to_f64().unwrap_or(f64::NAN),
        account.arc_margin_used.to_f64().unwrap_or(f64::NAN),
        None,
    );
    let hl_snap = hl_margin_snapshot(
        account.hl_equity.to_f64().unwrap_or(f64::NAN),
        account.hl_margin_used.to_f64().unwrap_or(f64::NAN),
        liquidation_distance_bps(account.inv_xyz, mid_px, account.hl_liq_px),
    );
    pegs.assess(ts_ms, &[arc_snap, hl_snap], cfg)
}

pub(crate) async fn check_tail_risk_gate(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: &BasisAction,
    ts_ms: u64,
    lease_ok: bool,
    pre_dispatch: bool,
) -> Result<bool> {
    let prefix = if pre_dispatch { "pre_dispatch_" } else { "" };
    let pegs = *ctx.pegs.borrow();
    match evaluate_arcus_xyz_live_tail_risk(ts_ms, &v.account, v.mid(), &ctx.cfg.tail_risk, &pegs) {
        Err(err) => {
            let _ = state
                .halt_gate
                .record_sticky_breach(ts_ms as i64, format!("tail_risk_halt: {err}"));
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": format!("{prefix}tail_risk_halt"),
                    "ms": ts_ms,
                    "error": err.to_string(),
                })
            );
            Err(halt_canary_on_budget("tail_risk_halt", ctx, state, Some(&v.arc), lease_ok).await)
        }
        Ok(assess) if assess.action == TailRiskAction::HaltAndFlatten => {
            let _ = state.halt_gate.record_sticky_breach(
                ts_ms as i64,
                format!("tail_risk_halt: {:?}", assess.reasons),
            );
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": format!("{prefix}tail_risk_halt"),
                    "ms": ts_ms,
                    "reasons": assess.reasons,
                    "max_margin_util": assess.max_margin_util,
                    "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                })
            );
            Err(halt_canary_on_budget("tail_risk_halt", ctx, state, Some(&v.arc), lease_ok).await)
        }
        Ok(assess)
            if assess.action == TailRiskAction::ReduceOnly
                && matches!(action, BasisAction::EnterPairIoc { .. }) =>
        {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": format!("{prefix}entry_tail_risk_blocked"),
                    "ms": ts_ms,
                    "reasons": assess.reasons,
                    "max_margin_util": assess.max_margin_util,
                    "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                })
            );
            sync_reconcile_positions(state, v, ts_ms);
            Ok(true)
        }
        Ok(_) => Ok(false),
    }
}

pub(crate) async fn check_adl_delta_gate(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: &BasisAction,
    eval_now_ms: u64,
    lease_ok: bool,
) -> Result<bool> {
    match state.engine.evaluate_adl_delta(eval_now_ms) {
        Err(err) => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": "adl_delta_halt",
                    "ms": eval_now_ms,
                    "error": err.to_string(),
                })
            );
            Err(halt_canary_on_budget("adl_delta_halt", ctx, state, Some(&v.arc), lease_ok).await)
        }
        Ok(AdlDeltaAction::HaltAndFlatten {
            net_delta_base,
            elapsed_ms,
            reason,
        }) => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": "adl_delta_halt",
                    "ms": eval_now_ms,
                    "net_delta_base": net_delta_base,
                    "elapsed_ms": elapsed_ms,
                    "reason": reason,
                })
            );
            Err(halt_canary_on_budget("adl_delta_halt", ctx, state, Some(&v.arc), lease_ok).await)
        }
        Ok(
            ref adl @ AdlDeltaAction::EmergencyReduceLeg {
                leg,
                is_buy,
                qty_base,
                reduce_only,
                elapsed_ms,
                within_response_sla,
            },
        ) => {
            if adl_delta_blocks_action(action, adl) {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "entry_adl_delta_blocked",
                        "ms": eval_now_ms,
                        "leg": format!("{leg:?}"),
                        "is_buy": is_buy,
                        "qty_base": qty_base,
                        "reduce_only": reduce_only,
                        "elapsed_ms": elapsed_ms,
                        "within_response_sla": within_response_sla,
                    })
                );
                sync_reconcile_positions(state, v, eval_now_ms);
                Ok(true)
            } else {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "adl_delta_emergency_hedge",
                        "ms": eval_now_ms,
                        "leg": format!("{leg:?}"),
                        "is_buy": is_buy,
                        "qty_base": qty_base,
                        "reduce_only": reduce_only,
                        "elapsed_ms": elapsed_ms,
                        "within_response_sla": within_response_sla,
                    })
                );
                Ok(false)
            }
        }
        Ok(AdlDeltaAction::Balanced { .. }) => Ok(false),
    }
}

pub(crate) async fn check_oracle_gate(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: &BasisAction,
    ts_ms: u64,
    lease_ok: bool,
    pre_dispatch: bool,
) -> Result<bool> {
    let prefix = if pre_dispatch { "pre_dispatch_" } else { "" };
    match evaluate_action_oracle_gate(
        action,
        v.mid(),
        v.account.hl_oracle_px,
        ctx.cfg.max_oracle_divergence_bps,
        OracleFreshness {
            source_ms: v.account.hl_oracle_request_ms.unwrap_or_default(),
            now_ms: ts_ms,
            max_age_ms: ctx.cfg.max_oracle_age_ms,
            max_future_skew_ms: ctx.cfg.tail_risk.max_future_skew_ms,
        },
    ) {
        OracleGateOutcome::InvalidOracle { error } => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": "oracle_divergence_invalid",
                    "ms": ts_ms,
                    "error": error,
                })
            );
            Err(halt_canary_on_budget(
                "oracle_divergence_invalid",
                ctx,
                state,
                Some(&v.arc),
                lease_ok,
            )
            .await)
        }
        OracleGateOutcome::BlockEntryStaleOracle { age_ms } => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": format!("{prefix}entry_oracle_stale_blocked"),
                    "ms": ts_ms,
                    "oracle_age_ms": age_ms,
                    "max_oracle_age_ms": ctx.cfg.max_oracle_age_ms,
                })
            );
            sync_reconcile_positions(state, v, ts_ms);
            Ok(true)
        }
        OracleGateOutcome::BlockEntryMissingOracle => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": format!("{prefix}entry_oracle_missing_blocked"),
                    "ms": ts_ms,
                    "hl_coin": ctx.cfg.hl_coin,
                })
            );
            sync_reconcile_positions(state, v, ts_ms);
            Ok(true)
        }
        OracleGateOutcome::BlockEntryDiverged { divergence_bps } => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": format!("{prefix}entry_oracle_divergence_blocked"),
                    "ms": ts_ms,
                    "divergence_bps": divergence_bps,
                    "max_oracle_divergence_bps": ctx.cfg.max_oracle_divergence_bps,
                })
            );
            sync_reconcile_positions(state, v, ts_ms);
            Ok(true)
        }
        OracleGateOutcome::Allow => Ok(false),
    }
}

pub(crate) async fn check_hl_policy_gate(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: &BasisAction,
    ts_ms: u64,
    lease_ok: bool,
    pre_dispatch: bool,
) -> Result<bool> {
    let prefix = if pre_dispatch { "pre_dispatch_" } else { "" };
    match evaluate_runtime_hl_market_policy(v.account.hl_market.as_ref(), ctx.cfg) {
        RuntimeHlMarketStatus::HaltAndFlatten { reason } => {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": format!("{prefix}runtime_hl_market_halt"),
                    "ms": ts_ms,
                    "reason": reason,
                })
            );
            Err(
                halt_canary_on_budget("hl_market_delisted", ctx, state, Some(&v.arc), lease_ok)
                    .await,
            )
        }
        RuntimeHlMarketStatus::ReduceOnly { reason }
            if matches!(action, BasisAction::EnterPairIoc { .. }) =>
        {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": format!("{prefix}runtime_hl_fee_or_growth_mode_blocked"),
                    "ms": ts_ms,
                    "reason": reason,
                })
            );
            sync_reconcile_positions(state, v, ts_ms);
            Ok(true)
        }
        RuntimeHlMarketStatus::ReduceOnly { .. } | RuntimeHlMarketStatus::Normal => Ok(false),
    }
}

pub(crate) async fn evaluate_budget_and_risk_gates(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &Valuation,
    action: &BasisAction,
    eval_now_ms: u64,
    lease_ok: bool,
) -> Result<bool> {
    if let Some(intent_class) = classify_intent(action) {
        let pairs = linked_pairs_for_action(action);
        match admit_multi_bucket_intent(&mut state.order_budget, eval_now_ms, intent_class, &pairs)
        {
            DualBudgetOutcome::Allow => {}
            DualBudgetOutcome::SkipEntry { venue, decision } => {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "entry_budget_blocked",
                        "ms": eval_now_ms,
                        "venue": venue,
                        "decision": decision,
                    })
                );
                sync_reconcile_positions(state, v, eval_now_ms);
                return Ok(true);
            }
            DualBudgetOutcome::HaltRequired { venue } => {
                let reason = if venue == "arcus" {
                    "arcus_rate_limited"
                } else {
                    "hl_rate_limited"
                };
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_error",
                        "event": "order_budget_halted",
                        "ms": eval_now_ms,
                        "reason": reason,
                    })
                );
                return Err(
                    halt_canary_on_budget(reason, ctx, state, Some(&v.arc), lease_ok).await,
                );
            }
        }
    }
    let elapsed_ns = ctx
        .clock
        .now_monotonic_ns()
        .0
        .saturating_sub(state.process_started_mono_ns);
    let ref_px = match action {
        BasisAction::EnterPairIoc {
            direction_arcus_buy,
            ..
        }
        | BasisAction::ExitPairIoc {
            direction_arcus_buy,
            ..
        } => {
            let arc_touch = if *direction_arcus_buy {
                v.arc.ask_px
            } else {
                v.arc.bid_px
            };
            let hl_touch = if *direction_arcus_buy {
                v.hl.bbo.bid
            } else {
                v.hl.bbo.ask
            };
            arc_touch.max(hl_touch)
        }
        BasisAction::EmergencyReduceArcus { is_buy, .. } => {
            if *is_buy {
                v.arc.ask_px
            } else {
                v.arc.bid_px
            }
        }
        BasisAction::HedgeResidualXyz { is_buy, .. } => {
            if *is_buy {
                v.hl.bbo.ask
            } else {
                v.hl.bbo.bid
            }
        }
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => Decimal::ZERO,
    };
    let verdict = evaluate_pretrade_risk_for_action(
        &mut state.risk_pipeline,
        &PreTradeRiskEvalInput {
            action,
            inv_arc: state.engine.inv_arc(),
            inv_xyz: state.engine.inv_xyz(),
            ref_px,
            since_start: Duration::from_nanos(elapsed_ns),
            daily_loss_breached: state.daily_loss.risk_scale() <= 0.0,
            dms_valid: lease_ok,
            rate_budget_allowed: !state.arcus_order_rate_limited && !state.hl_order_rate_limited,
            reduce_only_active: false,
        },
    );
    if let RiskVerdict::Blocked(reason) = verdict {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "pretrade_risk_blocked",
                "ms": eval_now_ms,
                "reason": reason,
            })
        );
        sync_reconcile_positions(state, v, eval_now_ms);
        return Ok(true);
    }
    Ok(false)
}

pub(crate) enum PreDispatchOutcome {
    Proceed,
    Skip,
    PollErrorSleep,
}

pub(crate) async fn refresh_and_recheck_before_dispatch(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    v: &mut Valuation,
    action: &BasisAction,
    eval_now_ms: u64,
    lease_ok: bool,
) -> Result<PreDispatchOutcome> {
    match reconcile_both_venues(ctx.handles, ctx.cfg, ctx.clock).await {
        Ok(fresh_account) => {
            v.account = fresh_account;
            state.cached_account = Some((v.account.clone(), ctx.clock.now_monotonic_ns().0));
        }
        Err(err) => {
            state.cached_account = None;
            let now_ms = ctx.clock.now_unix_ms();
            sync_reconcile_positions(state, v, now_ms);
            let err_msg = format!("{err:#}");
            if looks_like_rate_limit_error(&err_msg)
                && let Some(venue) = venue_from_error(&err)
                && record_multi_bucket_rate_limit(
                    venue,
                    "pre_dispatch_reconcile",
                    now_ms,
                    &mut state.order_budget,
                )
            {
                return Err(halt_canary_on_budget(
                    venue.label(),
                    ctx,
                    state,
                    Some(&v.arc),
                    lease_ok,
                )
                .await);
            }
            record_poll_error(ctx, state, &err, now_ms).await?;
            return Ok(PreDispatchOutcome::PollErrorSleep);
        }
    }
    verify_and_mark_valuation(ctx, state, v, lease_ok).await?;
    let (arc_eq_cur, hl_eq_cur) = v.account.leg_equities_usd();
    state.dynamic_max_notional_usd =
        update_dynamic_equity_cap(&mut state.engine, ctx.cfg, arc_eq_cur, hl_eq_cur);
    let mtm_breached = state.engine.update_mtm_equity(state.session_eq);
    persist_mtm_stop(&state.engine, &mut state.mtm_store)?;
    if mtm_breached {
        let _ = state.halt_gate.record_sticky_breach(
            eval_now_ms as i64,
            format!("mtm_equity_stop_loss: session_eq={:.4}", state.session_eq),
        );
    }
    let fresh_now_ms = ctx.clock.now_unix_ms();
    if check_hl_policy_gate(ctx, state, v, action, fresh_now_ms, lease_ok, true).await?
        || check_oracle_gate(ctx, state, v, action, fresh_now_ms, lease_ok, true).await?
    {
        return Ok(PreDispatchOutcome::Skip);
    }
    let brake_tightened = matches!(
        action,
        BasisAction::EnterPairIoc { brake_scale, .. } if state.daily_loss.risk_scale() < *brake_scale
    );
    if v.fresh(ctx.cfg, fresh_now_ms).is_err() || brake_tightened {
        sync_reconcile_positions(state, v, fresh_now_ms);
        return Ok(PreDispatchOutcome::Skip);
    }
    Ok(PreDispatchOutcome::Proceed)
}
