use super::live_reconcile::{LiveMutableState, LiveStaticCtx, MAX_CONSECUTIVE_POLL_ERRORS};
use super::venues::{
    ARCUS_DMS_TRACK_ID, classify_poll_error, reconcile_both_venues_positions_with_retry,
};
use crate::exchanges::hyperliquid::{CancelAction, CancelWire};
use crate::execution::CancelLeaseSupervisor;
use crate::runtime::app_harness::disarm_arcus_dms_lease;
use crate::runtime::panic_guard::LiveLoopPanic;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, BasisJournalEvent, ShutdownDisposition, classify_shutdown,
};
use crate::telemetry_sink::StrategySnapshot;
use aleph_domain::Clock;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

/// Only explicit OS stop signals may disarm Arcus DMS after full flat/empty verification.
/// Error, halt, and panic shutdowns MUST leave DMS armed as a venue-side fail-safe.
pub(crate) fn is_graceful_signal(sig: &str) -> bool {
    matches!(sig, "SIGINT" | "SIGTERM" | "CTRL_C")
}

/// Complete a post-lease live loop exit: on any early `Err` or caught panic where
/// `handle_canary_shutdown` has not yet run, invoke `on_shutdown` with an error/panic reason
/// before returning `Err`.
pub(crate) async fn finish_post_lease_result<F, Fut>(
    loop_res: Result<()>,
    shutdown_done: &AtomicBool,
    on_shutdown: F,
) -> Result<()>
where
    F: FnOnce(&'static str) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    match loop_res {
        Ok(()) => Ok(()),
        Err(err) => {
            if !shutdown_done.load(Ordering::Acquire) {
                let reason = if err.downcast_ref::<LiveLoopPanic>().is_some() {
                    "live_loop_panic"
                } else {
                    "live_loop_error"
                };
                let _ = on_shutdown(reason).await;
            }
            Err(err)
        }
    }
}

const SHUTDOWN_OPEN_ORDER_POLLS: usize = 5;
const SHUTDOWN_OPEN_ORDER_POLL_STEP: std::time::Duration = std::time::Duration::from_millis(200);

pub(super) async fn poll_shutdown_open_orders_settled<F, Fut>(
    max_attempts: usize,
    step: std::time::Duration,
    mut probe: F,
) -> Result<(usize, usize)>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<(usize, usize)>>,
{
    let attempts = max_attempts.max(1);
    crate::runtime::reconcile_lag::poll_until_settled(
        attempts,
        step,
        |attempt| {
            let fut = probe(attempt);
            async move {
                let res = fut.await;
                if attempt + 1 < attempts
                    && step >= std::time::Duration::from_millis(10)
                    && res.as_ref().err().is_some_and(|e| {
                        crate::order_budget::looks_like_rate_limit_error(&format!("{e:#}"))
                    })
                {
                    let extra = std::time::Duration::from_millis(2_000).saturating_sub(step);
                    if !extra.is_zero() {
                        tokio::time::sleep(extra).await;
                    }
                }
                res
            }
        },
        |res| matches!(res, Ok((0, 0))),
    )
    .await
}

pub(crate) async fn handle_canary_shutdown(
    sig: &str,
    ctx: &LiveStaticCtx<'_>,
    dms_supervisor: &mut CancelLeaseSupervisor,
) -> Result<()> {
    ctx.shutdown_done.store(true, Ordering::Release);
    if let Some(deferred) = &ctx.defer_shutdown_to_portfolio {
        let mut guard = deferred.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(sig.to_owned());
        }
        return Ok(());
    }
    let cancel_res = ctx
        .handles
        .arc_trading
        .cancel_all_acknowledged(Some(ctx.handles.arc_market.market_id))
        .await;
    if ctx.cfg.oneleg_recovery.hl_leg1_passive_wait_ms > 0
        && let Ok(hl_open) = ctx
            .handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &ctx.cfg.hl_dex)
            .await
    {
        let wires: Vec<CancelWire> = hl_open
            .iter()
            .filter(|o| o.coin == ctx.cfg.hl_coin)
            .map(|o| CancelWire {
                a: ctx.handles.hl_market.asset_id,
                o: o.oid,
            })
            .collect();
        if !wires.is_empty()
            && let Ok(action) = CancelAction::new(wires).map(|a| a.with_fast(true))
            && let Err(err) = ctx.handles.hl_trading.cancel_orders(&action).await
        {
            tracing::warn!(
                error = %err,
                hl_coin = %ctx.cfg.hl_coin,
                "best-effort HL shutdown cancel_orders failed; open-order verifier will enforce fail-closed"
            );
        }
    }
    let open_orders_res = poll_shutdown_open_orders_settled(
        SHUTDOWN_OPEN_ORDER_POLLS,
        SHUTDOWN_OPEN_ORDER_POLL_STEP,
        |_attempt| async {
            let (arc_open, hl_open) = tokio::try_join!(
                ctx.handles.arc_info.complete_market_open_orders(
                    &ctx.handles.arc_account,
                    ctx.handles.arc_market.market_id,
                    1000
                ),
                ctx.handles
                    .hl_info
                    .open_orders_for_dex(&ctx.handles.hl_account, &ctx.cfg.hl_dex),
            )?;
            let (arc_target_open, hl_target_open, arc_foreign_open, hl_foreign_open) =
                super::preflight::count_scoped_open_orders(
                    &arc_open,
                    ctx.handles.arc_market.market_id,
                    &hl_open,
                    &ctx.cfg.hl_coin,
                );
            if arc_foreign_open > 0 || hl_foreign_open > 0 {
                tracing::info!(
                    arc_market_id = ctx.handles.arc_market.market_id,
                    hl_coin = %ctx.cfg.hl_coin,
                    arc_foreign_open,
                    hl_foreign_open,
                    "ignoring foreign-market open orders during shutdown verification"
                );
            }
            Ok((arc_target_open, hl_target_open))
        },
    )
    .await;
    let rec_res = reconcile_both_venues_positions_with_retry(ctx.handles, ctx.cfg)
        .await
        .map(|snap| (snap.inv_arc, snap.inv_xyz));

    let allow_dms_disarm = is_graceful_signal(sig);
    let disp = finish_shutdown_verification(
        classify_shutdown(cancel_res.is_ok(), open_orders_res, rec_res),
        ctx.journal.unresolved_count(),
        ctx.exposure_ledger.reserved_lots().0,
        allow_dms_disarm,
        async {
            if ctx.cfg.require_arcus_cancel_lease {
                disarm_arcus_dms_lease(
                    &ctx.handles.arc_trading,
                    dms_supervisor,
                    ARCUS_DMS_TRACK_ID,
                    Some(ctx.handles.arc_market.market_id),
                )
                .await?;
            }
            Ok(())
        },
    )
    .await;
    let now_ms = ctx.clock.now_unix_ms();
    let res = match disp {
        ShutdownDisposition::Clean => {
            ctx.journal
                .append(&BasisJournalEvent::CleanShutdown { journal_ms: now_ms })?;
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "clean",
                    "cancel_ok": true,
                    "open_orders_arcus": 0,
                    "open_orders_hl": 0,
                    "inv_arc": "0",
                    "inv_xyz": "0",
                    "terminal_flat": true,
                })
            );
            Ok(())
        }
        ShutdownDisposition::ResidualPosition { inv_arc, inv_xyz } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "residual_position",
                    "cancel_ok": true,
                    "open_orders_arcus": 0,
                    "open_orders_hl": 0,
                    "inv_arc": inv_arc.to_string(),
                    "inv_xyz": inv_xyz.to_string(),
                    "terminal_flat": false,
                })
            );
            ctx.journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "residual_position".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(inv_arc),
                inv_xyz: Some(inv_xyz),
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown left residual positions (inv_arc={inv_arc}, inv_xyz={inv_xyz}) after {sig}"
            ))
        }
        ShutdownDisposition::OpenOrdersRemaining {
            open_orders_arcus,
            open_orders_hl,
            inv_arc,
            inv_xyz,
        } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "open_orders_remaining",
                    "cancel_ok": true,
                    "open_orders_arcus": open_orders_arcus,
                    "open_orders_hl": open_orders_hl,
                    "inv_arc": inv_arc.map(|v| v.to_string()),
                    "inv_xyz": inv_xyz.map(|v| v.to_string()),
                    "terminal_flat": false,
                })
            );
            ctx.journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "open_orders_remaining".into(),
                cancel_ok: true,
                open_orders_arcus: Some(open_orders_arcus),
                open_orders_hl: Some(open_orders_hl),
                inv_arc,
                inv_xyz,
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown observed remaining open orders (arcus={open_orders_arcus}, hl={open_orders_hl}) after {sig}"
            ))
        }
        ShutdownDisposition::CancelUnknown {
            cancel_ok,
            open_orders_arcus,
            open_orders_hl,
            inv_arc,
            inv_xyz,
            detail,
        } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "cancel_unknown",
                    "cancel_ok": cancel_ok,
                    "open_orders_arcus": open_orders_arcus,
                    "open_orders_hl": open_orders_hl,
                    "inv_arc": inv_arc.map(|v| v.to_string()),
                    "inv_xyz": inv_xyz.map(|v| v.to_string()),
                    "terminal_flat": false,
                    "detail": detail,
                })
            );
            ctx.journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "cancel_unknown".into(),
                cancel_ok,
                open_orders_arcus,
                open_orders_hl,
                inv_arc,
                inv_xyz,
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown could not prove clean cancel/flat state after {sig}: {detail}"
            ))
        }
    };
    if let Some(sink) = ctx.session_telemetry() {
        let _ = sink.stopped().await;
    }
    res
}

pub(super) async fn finish_shutdown_verification(
    disposition: ShutdownDisposition,
    unresolved: usize,
    reserved: u64,
    allow_dms_disarm: bool,
    disarm: impl std::future::Future<Output = Result<()>>,
) -> ShutdownDisposition {
    if !matches!(disposition, ShutdownDisposition::Clean) {
        return disposition;
    }
    let detail = if unresolved != 0 || reserved != 0 {
        format!("unresolved intents={unresolved}, reserved lots={reserved}")
    } else if !allow_dms_disarm {
        "error_shutdown_preserves_dms_arm".to_owned()
    } else if let Err(err) = disarm.await {
        format!("dms_disarm_failed: {err:#}")
    } else {
        return ShutdownDisposition::Clean;
    };
    ShutdownDisposition::CancelUnknown {
        cancel_ok: true,
        open_orders_arcus: Some(0),
        open_orders_hl: Some(0),
        inv_arc: Some(Decimal::ZERO),
        inv_xyz: Some(Decimal::ZERO),
        detail,
    }
}

pub(crate) fn emit_basis_snapshot(
    ctx: &LiveStaticCtx<'_>,
    state: &LiveMutableState,
    arc_snap: &ArcusBookSnapshot,
    lease_ok: bool,
    force_halt: bool,
) {
    let Some(sink) = ctx.session_telemetry() else {
        return;
    };
    let mid = ((arc_snap.bid_px + arc_snap.ask_px) * Decimal::new(5, 1))
        .to_f64()
        .unwrap_or(0.0);
    let spread_bps = if mid > 0.0 {
        (arc_snap.ask_px - arc_snap.bid_px)
            .to_f64()
            .map(|diff| diff / mid * 10_000.0)
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let risk_scale = state.daily_loss.risk_scale();
    let defense_regime =
        if force_halt || risk_scale <= 0.0 || state.engine.residual_blocked().is_some() {
            "halt"
        } else if risk_scale < 1.0 || (ctx.cfg.require_arcus_cancel_lease && !lease_ok) {
            "reduce_only"
        } else {
            "normal"
        };
    sink.snapshot(StrategySnapshot {
        equity: state.session_eq,
        session_start_equity: ctx.session_start_equity,
        daily_loss: Some(state.daily_loss.snapshot()),
        exchange_position: state.engine.inv_arc().to_f64().unwrap_or(0.0),
        confirmed_position: (state.engine.inv_arc() + state.engine.inv_xyz())
            .to_f64()
            .unwrap_or(0.0),
        mid,
        mark_source: Some("local_book"),
        mark_sampled_ms: Some(arc_snap.receipt_ms),
        mark_feed_ms: Some(arc_snap.source_ms),
        spread_bps,
        defense_regime: Some(defense_regime),
        ..StrategySnapshot::default()
    });
}

pub(crate) async fn record_poll_error(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    err: &anyhow::Error,
    now_ms: u64,
) -> Result<()> {
    state.consecutive_poll_errors = state.consecutive_poll_errors.saturating_add(1);
    eprintln!(
        "{}",
        json!({
            "mode": "canary_warn",
            "event": "book_poll_error",
            "ms": now_ms,
            "reason": classify_poll_error(err),
            "consecutive_poll_errors": state.consecutive_poll_errors,
        })
    );
    if state.consecutive_poll_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
        let _ = state.halt_gate.record_sticky_breach(
            now_ms as i64,
            format!("consecutive_poll_errors: {}", state.consecutive_poll_errors),
        );
        let _ =
            handle_canary_shutdown("consecutive_poll_errors", ctx, &mut state.dms_supervisor).await;
        bail!(
            "aborting canary after {} consecutive book poll errors",
            state.consecutive_poll_errors
        );
    }
    Ok(())
}

pub(crate) async fn halt_canary_on_budget(
    reason: &'static str,
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    arc_snap: Option<&ArcusBookSnapshot>,
    lease_ok: bool,
) -> anyhow::Error {
    if let Some(snap) = arc_snap {
        emit_basis_snapshot(ctx, state, snap, lease_ok, true);
    }
    let _ = handle_canary_shutdown(reason, ctx, &mut state.dms_supervisor).await;
    anyhow::anyhow!("aborting canary: {reason}")
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use std::cell::Cell;
    #[tokio::test]
    async fn flat_empty_venues_require_local_terminal_proof_before_dms_disarm() {
        for (unresolved, reserved, allow_disarm, expect_disarm) in [
            (1, 0, true, false),
            (0, 5, true, false),
            (0, 0, false, false),
            (0, 0, true, true),
        ] {
            let disarmed = Cell::new(false);
            let disposition = finish_shutdown_verification(
                ShutdownDisposition::Clean,
                unresolved,
                reserved,
                allow_disarm,
                async {
                    disarmed.set(true);
                    Ok(())
                },
            )
            .await;
            assert_eq!(
                matches!(disposition, ShutdownDisposition::Clean),
                expect_disarm
            );
            assert_eq!(disarmed.get(), expect_disarm);
        }
    }

    #[tokio::test]
    async fn post_lease_early_error_and_panic_run_shutdown_and_preserve_dms_arm() {
        use crate::runtime::app_harness::ShutdownLatch;
        use crate::runtime::panic_guard::catch_unwind_result;

        // 1. Early `?` error (e.g. persist_mtm_stop failure) invokes shutdown with
        //    "live_loop_error" and NEVER disarms DMS.
        let shutdown_done = AtomicBool::new(false);
        let shutdown_sig = Cell::new("");
        let dms_disarmed = Cell::new(false);
        let early_err: Result<()> = Err(anyhow::anyhow!("persist_mtm_stop io failure"));
        let res = finish_post_lease_result(early_err, &shutdown_done, |reason| {
            shutdown_done.store(true, Ordering::Release);
            shutdown_sig.set(reason);
            let disarmed_ref = &dms_disarmed;
            async move {
                let disp = finish_shutdown_verification(
                    ShutdownDisposition::Clean,
                    0,
                    0,
                    is_graceful_signal(reason),
                    async {
                        disarmed_ref.set(true);
                        Ok(())
                    },
                )
                .await;
                assert!(matches!(disp, ShutdownDisposition::CancelUnknown { .. }));
                Ok(())
            }
        })
        .await;
        assert!(res.is_err());
        assert_eq!(shutdown_sig.get(), "live_loop_error");
        assert!(
            !dms_disarmed.get(),
            "error shutdown must NEVER disarm Arcus DMS"
        );

        // 2. Unwinding panic trips ShutdownLatch, invokes shutdown with "live_loop_panic",
        //    and preserves DMS arm.
        let latch = ShutdownLatch::new();
        let panic_done = AtomicBool::new(false);
        let panic_sig = Cell::new("");
        let panic_dms_disarmed = Cell::new(false);
        let loop_res: Result<()> = catch_unwind_result("arcus_xyz_basis", &latch, async {
            panic!("unexpected strategy state panic");
        })
        .await;
        let res = finish_post_lease_result(loop_res, &panic_done, |reason| {
            panic_done.store(true, Ordering::Release);
            panic_sig.set(reason);
            let disarmed_ref = &panic_dms_disarmed;
            async move {
                let disp = finish_shutdown_verification(
                    ShutdownDisposition::Clean,
                    0,
                    0,
                    is_graceful_signal(reason),
                    async {
                        disarmed_ref.set(true);
                        Ok(())
                    },
                )
                .await;
                assert!(matches!(disp, ShutdownDisposition::CancelUnknown { .. }));
                Ok(())
            }
        })
        .await;
        assert!(res.is_err());
        assert!(latch.is_triggered(), "panic must trip ShutdownLatch");
        assert_eq!(panic_sig.get(), "live_loop_panic");
        assert!(
            !panic_dms_disarmed.get(),
            "panic shutdown must NEVER disarm Arcus DMS"
        );

        // 3. When shutdown already ran inside the loop, finish_post_lease_result does not double-run.
        let already_done = AtomicBool::new(true);
        let calls = Cell::new(0_usize);
        let res = finish_post_lease_result(
            Err(anyhow::anyhow!("already halted")),
            &already_done,
            |_| {
                calls.set(calls.get() + 1);
                async { Ok(()) }
            },
        )
        .await;
        assert!(res.is_err());
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    async fn shutdown_open_order_poll_retries_transient_lag_and_errors_before_failing_closed() {
        let step = std::time::Duration::from_millis(1);

        // Immediate clean settle takes 1 poll.
        let calls_fast = Cell::new(0_usize);
        let res_fast = poll_shutdown_open_orders_settled(5, step, |_| {
            calls_fast.set(calls_fast.get() + 1);
            async { Ok((0, 0)) }
        })
        .await
        .unwrap();
        assert_eq!(res_fast, (0, 0));
        assert_eq!(calls_fast.get(), 1);

        // Transient probe error + Arcus 202 read lag resolves on attempt 3.
        let calls_lag = Cell::new(0_usize);
        let res_lag = poll_shutdown_open_orders_settled(5, step, |attempt| {
            calls_lag.set(calls_lag.get() + 1);
            async move {
                match attempt {
                    0 => Err(anyhow::anyhow!("transient timeout")),
                    1 => Ok((1, 0)),
                    _ => Ok((0, 0)),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(res_lag, (0, 0));
        assert_eq!(calls_lag.get(), 3);

        // Persistent open orders fail closed after bounded attempts.
        let calls_fail = Cell::new(0_usize);
        let res_fail = poll_shutdown_open_orders_settled(4, step, |_| {
            calls_fail.set(calls_fail.get() + 1);
            async { Ok((1, 0)) }
        })
        .await
        .unwrap();
        assert_eq!(res_fail, (1, 0));
        assert_eq!(calls_fail.get(), 4);
    }
}
