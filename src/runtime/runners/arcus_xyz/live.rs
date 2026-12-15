use super::budget::{
    build_multi_bucket_order_budget, flush_due_markouts, record_multi_bucket_rate_limit,
};
use super::corporate_actions::{CorporateActionTracker, corporate_action_http_client};
use super::live_exec::{DispatchLoopStep, ShutdownSignalProbe, dispatch_live_action};
use super::live_gates::{
    PreDispatchOutcome, check_adl_delta_gate, check_hl_policy_gate, check_oracle_gate,
    check_tail_risk_gate, evaluate_budget_and_risk_gates, maintain_cancel_lease,
    refresh_and_recheck_before_dispatch,
};
use super::live_reconcile::{LiveMutableState, LiveStaticCtx, verify_and_mark_valuation};
use super::live_shutdown::{
    emit_basis_snapshot, finish_post_lease_result, halt_canary_on_budget, handle_canary_shutdown,
    record_poll_error,
};
use super::preflight::load_and_preflight;
use super::risk::{
    EquityBasis, MtmStopStore, PersistentHaltGate, StateBinding, open_live_daily_loss,
    persist_mtm_stop, update_dynamic_equity_cap,
};
use super::venues::{ARCUS_DMS_TRACK_ID, ShmBookFeed, poll_valuation, venue_from_error};
use super::{
    append_path_suffix, effective_halt_state_path, load_config, parse_networks, utc_day_from_clock,
};
use crate::execution::PreTradeRiskPipeline;
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::{
    DmsLeaseSpec, ProcessLockGuard, ShutdownLatch, await_shutdown_signal, build_dms_supervisor,
    clock_to_monotonic_instant, lock_current_memory, pin_current_thread_core,
    renew_arcus_dms_lease,
};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{DirectLegGatewayBackend, LiveVenueGateway};
use crate::runtime::panic_guard::{LivePanicHookGuard, catch_unwind_result};
use crate::runtime::runners::entropy_lighter::latency_summary::emit_latency_histogram_summary;
use crate::strategy::arcus_xyz_basis::{
    ArcusXyzBasisEngine, ArcusXyzBooksInput, BasisAction, BasisJournal, BasisJournalEvent,
    VenueOrderConstraints,
};
use crate::strategy::basis_core::BasisMarketContext;
use crate::strategy::rwa_calendar::live_rwa_session_regime_at;
use crate::telemetry_sink::{SessionInfo, TelemetrySink};
use aleph_domain::{Clock, SystemClock, VenueId};
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

pub async fn run_canary_live(
    config_path: &Path,
    env_path: &Path,
    clock: &SystemClock,
) -> Result<()> {
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in live runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in live runner");
    }

    let latch = ShutdownLatch::new();
    let shutdown_sig = Arc::new(Mutex::new("SIGINT"));
    let shutdown_notify = Arc::new(Notify::new());
    let panic_guard = LivePanicHookGuard::install("arcus_xyz_basis", latch.clone())
        .with_notify(Arc::clone(&shutdown_notify));
    let panic_flag = panic_guard.panic_flag();
    {
        let latch_clone = latch.clone();
        let sig_store = Arc::clone(&shutdown_sig);
        let notify_clone = Arc::clone(&shutdown_notify);
        let fut = await_shutdown_signal()?;
        tokio::spawn(async move {
            let sig = fut.await;
            if let Ok(mut guard) = sig_store.lock() {
                *guard = sig;
            }
            latch_clone.trigger();
            notify_clone.notify_waiters();
        });
    }
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &shutdown_sig,
        panic_flag: panic_flag.as_ref(),
    };

    let cfg = load_config(config_path)?;
    cfg.validate_canary_caps()?;
    let journal = BasisJournal::open_and_check_restart(cfg.journal_path.clone())?;
    let guard_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    let _guard_lock = ProcessLockGuard::acquire(&guard_lock_path)?;
    let handles = load_and_preflight(&cfg, env_path, true, clock).await?;
    let binding = StateBinding::check(&cfg, &handles.scopes)?;
    let mut halt_gate = PersistentHaltGate::open(Some(effective_halt_state_path(&cfg)))?;
    halt_gate
        .can_resume(clock.now_unix_ms() as i64)
        .map_err(anyhow::Error::msg)?;
    let (basis, basis_is_new) = EquityBasis::read(&cfg, &handles.scopes, handles.hl_equity)?;
    let session_eq = basis.equity(handles.hl_equity, Decimal::ZERO)?.0;
    let session_start_equity = session_eq;
    let today = utc_day_from_clock(clock);
    let init_ms = clock.now_unix_ms();
    let daily_loss = open_live_daily_loss(&cfg, &mut halt_gate, session_eq, today, init_ms as i64)?;
    if basis_is_new {
        basis.persist(&cfg)?;
    }
    let telemetry = TelemetrySink::from_env(&SessionInfo {
        session_id: format!("arcus-xyz-{}-{}", cfg.arcus_symbol, clock.now_unix_ms()),
        network: cfg.network.clone(),
        exchange: "arcus_xyz_basis".into(),
        symbol: cfg.arcus_symbol.clone(),
        market_id: u64::from(handles.arc_market.market_id),
        account: i64::from(handles.arc_account_index),
        hedge_account: Some(handles.hl_account.clone()),
    });

    let gateway =
        LiveVenueGateway::http_only(VenueId::ARCUS, *clock, Arc::new(DirectLegGatewayBackend))?;

    let mut dms_supervisor = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: handles.arc_account_index,
        market_id: Some(handles.arc_market.market_id),
        policy: cfg.dms_preset.policy(),
        max_daily_fires: cfg.dms_max_daily_fires,
        today_utc_day: today,
    })?;
    let mut engine = ArcusXyzBasisEngine::new(cfg.clone())?;
    engine.set_constraints(VenueOrderConstraints::from_markets(
        &handles.arc_market,
        &handles.hl_market.asset,
    )?);
    let hl_eq_init = handles.hl_equity.to_f64().unwrap_or(0.0);
    let arc_eq_init = handles.arc_equity.to_f64().unwrap_or(0.0);
    let dynamic_max_notional_usd =
        update_dynamic_equity_cap(&mut engine, &cfg, arc_eq_init, hl_eq_init);
    if dynamic_max_notional_usd <= 0.0 {
        eprintln!(
            "{{\"mode\":\"canary_info\",\"event\":\"exit_only_dynamic_cap\",\"dynamic_max_notional_usd\":0.0}}"
        );
    }
    let mut mtm_store = MtmStopStore::open(&cfg);
    if let Some(stop) = mtm_store.load()? {
        engine.restore_mtm_stop(stop);
    }
    if engine.update_mtm_equity(session_eq) {
        persist_mtm_stop(&engine, &mut mtm_store)?;
        let reason = format!("mtm_equity_stop_loss_at_startup: session_eq={session_eq:.4}");
        halt_gate.record_sticky_breach(init_ms as i64, reason.clone())?;
        bail!("{reason}");
    }
    persist_mtm_stop(&engine, &mut mtm_store)?;
    engine.reconcile_positions(handles.inv_arc, handles.inv_xyz, init_ms, init_ms, init_ms);
    let risk_pipeline =
        PreTradeRiskPipeline::new(cfg.max_notional_usd.min(cfg.canary_max_total_notional_usd))?;
    let order_budget = build_multi_bucket_order_budget(&cfg)?;
    let pegs = super::pegs::start_feed(
        cfg.live_peg_sources_enabled,
        cfg.tail_risk.max_future_skew_ms,
        *clock,
    )?;

    let ctx = LiveStaticCtx {
        pegs,
        exposure_ledger: default_live_exposure_ledger(),
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        telemetry: telemetry.as_ref(),
        session_start_equity,
        gateway: &gateway,
        clock,
        shutdown_done: AtomicBool::new(false),
        defer_shutdown_to_portfolio: None,
    };
    // All local startup checks passed; write SessionStart/binding and arm the live cancel lease.
    journal.append(&BasisJournalEvent::SessionStart {
        network: cfg.network.clone(),
        arcus_symbol: cfg.arcus_symbol.clone(),
        hl_coin: cfg.hl_coin.clone(),
        dry_run: cfg.dry_run,
        journal_ms: clock.now_unix_ms(),
    })?;
    if let Some(binding) = binding {
        binding.record()?;
    }
    if cfg.require_arcus_cancel_lease
        && let Err(err) = renew_arcus_dms_lease(
            &handles.arc_trading,
            &mut dms_supervisor,
            ARCUS_DMS_TRACK_ID,
            Some(handles.arc_market.market_id),
            clock,
            today,
        )
        .await
    {
        let _ =
            handle_canary_shutdown("startup_cancel_lease_failed", &ctx, &mut dms_supervisor).await;
        return Err(err);
    }

    let mut state = LiveMutableState {
        shm_feed: ShmBookFeed::try_open(&cfg),
        engine,
        basis,
        daily_loss,
        halt_gate,
        mtm_store,
        dms_supervisor,
        order_budget,
        risk_pipeline,
        session_eq,
        dynamic_max_notional_usd,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        consecutive_residual_rejects: 0,
        last_arc_snap: None,
        cached_account: None,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        pending_markouts: VecDeque::new(),
        last_snapshot_mono_ns: None,
        process_started_mono_ns: clock.now_monotonic_ns().0,
        skip_basis_persist: false,
    };

    let loop_res = catch_unwind_result(
        "arcus_xyz_basis",
        &latch,
        run_canary_live_post_lease(
            &ctx,
            &mut state,
            &probe,
            &shutdown_notify,
            &panic_guard,
            init_ms,
        ),
    )
    .await;
    let final_res = finish_post_lease_result(loop_res, &ctx.shutdown_done, |reason| {
        handle_canary_shutdown(reason, &ctx, &mut state.dms_supervisor)
    })
    .await;
    emit_latency_histogram_summary(
        "arcus_xyz_basis",
        &ctx.cfg.hl_coin,
        "shutdown",
        gateway.latency_histogram(),
    );
    final_res
}

async fn run_canary_live_post_lease(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    probe: &ShutdownSignalProbe<'_>,
    shutdown_notify: &Notify,
    panic_guard: &LivePanicHookGuard,
    init_ms: u64,
) -> Result<()> {
    let cfg = ctx.cfg;
    let clock = ctx.clock;
    let gateway = ctx.gateway;
    let (arc_net, _) = parse_networks(&cfg.network)?;
    let mut corp_tracker =
        CorporateActionTracker::new(corporate_action_http_client()?, arc_net.base_url(), cfg);
    if let Err(err) = corp_tracker
        .poll_once(cfg, &mut state.engine, init_ms as i64)
        .await
    {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "corporate_actions_poll_error",
                "ms": init_ms,
                "error": err.to_string(),
            })
        );
        if cfg.corporate_actions.fail_closed_on_fetch_error {
            let _ = state.halt_gate.record_sticky_breach(
                init_ms as i64,
                format!("corporate_actions_fetch_failed: {err:#}"),
            );
            let _ = handle_canary_shutdown(
                "corporate_actions_fetch_failed",
                ctx,
                &mut state.dms_supervisor,
            )
            .await;
            return Err(err);
        }
    }
    if let Some(guard) = state.engine.corporate_action() {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "corporate_action_guard_active",
                "ms": init_ms,
                "symbol": guard.symbol,
                "action_kind": guard.action_kind,
                "announced_at_ms": guard.announced_at_ms,
                "force_flat_at_ms": guard.force_flat_at_ms,
            })
        );
    }

    let mut last_latency_hb_mono_ns: Option<u64> = None;

    loop {
        if let Some(err) = panic_guard.check_error() {
            return Err(err);
        }
        if let Some(sig) = probe.active_signal() {
            handle_canary_shutdown(sig, ctx, &mut state.dms_supervisor).await?;
            break;
        }
        maintain_cancel_lease(ctx, state).await?;

        let valuation_result = poll_valuation(
            ctx.handles,
            ctx.cfg,
            &mut state.cached_account,
            state.shm_feed.as_mut(),
            ctx.clock,
        )
        .await;
        let eval_now_ms = clock.now_unix_ms();
        let (mut v, account_fresh) = match valuation_result {
            Ok(res) => {
                state.consecutive_poll_errors = 0;
                if !state.arcus_order_rate_limited {
                    let _ = state.order_budget.record_success("arcus");
                }
                if !state.hl_order_rate_limited {
                    let _ = state.order_budget.record_success("hl");
                }
                res
            }
            Err(err) => {
                let err_msg = format!("{err:#}");
                let is_rate_limit = looks_like_rate_limit_error(&err_msg);
                if is_rate_limit
                    && let Some(venue) = venue_from_error(&err)
                    && record_multi_bucket_rate_limit(
                        venue,
                        "book_poll",
                        eval_now_ms,
                        &mut state.order_budget,
                    )
                {
                    let lease_ok_now = !cfg.require_arcus_cancel_lease
                        || state.dms_supervisor.allows_new_exposure(
                            ARCUS_DMS_TRACK_ID,
                            clock_to_monotonic_instant(clock),
                            utc_day_from_clock(clock),
                        );
                    let _ = state.halt_gate.record_halt(
                        eval_now_ms as i64,
                        PersistentHaltGate::classify_error(&err_msg),
                    );
                    let snap = state.last_arc_snap.clone();
                    return Err(halt_canary_on_budget(
                        venue.label(),
                        ctx,
                        state,
                        snap.as_ref(),
                        lease_ok_now,
                    )
                    .await);
                }
                record_poll_error(ctx, state, &err, eval_now_ms).await?;
                let backoff_ms = if is_rate_limit {
                    cfg.poll_interval_ms.max(2_000)
                } else {
                    cfg.poll_interval_ms
                };
                if sleep_ms_or_shutdown(ctx, state, probe, shutdown_notify, backoff_ms).await? {
                    break;
                }
                continue;
            }
        };

        let lease_ok = !cfg.require_arcus_cancel_lease
            || state.dms_supervisor.allows_new_exposure(
                ARCUS_DMS_TRACK_ID,
                clock_to_monotonic_instant(clock),
                utc_day_from_clock(clock),
            );
        verify_and_mark_valuation(ctx, state, &v, lease_ok).await?;
        let arc_mid_cur = (v.arc.bid_px + v.arc.ask_px) / Decimal::TWO;
        let hl_mid_cur = (v.hl.bbo.bid + v.hl.bbo.ask) / Decimal::TWO;
        flush_due_markouts(
            &mut state.pending_markouts,
            eval_now_ms,
            arc_mid_cur,
            hl_mid_cur,
        );
        let (arc_eq_cur, hl_eq_cur) = v.account.leg_equities_usd();
        state.dynamic_max_notional_usd =
            update_dynamic_equity_cap(&mut state.engine, cfg, arc_eq_cur, hl_eq_cur);
        let mtm_breached = state.engine.update_mtm_equity(state.session_eq);
        persist_mtm_stop(&state.engine, &mut state.mtm_store)?;
        if mtm_breached {
            let _ = state.halt_gate.record_sticky_breach(
                eval_now_ms as i64,
                format!("mtm_equity_stop_loss: session_eq={:.4}", state.session_eq),
            );
        }
        state.last_arc_snap = Some(v.arc.clone());
        if let Err(err) = corp_tracker
            .refresh_if_due(cfg, &mut state.engine, eval_now_ms as i64)
            .await
        {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": "corporate_actions_poll_error",
                    "ms": eval_now_ms,
                    "error": err.to_string(),
                })
            );
            if cfg.corporate_actions.fail_closed_on_fetch_error {
                let _ = state.halt_gate.record_sticky_breach(
                    eval_now_ms as i64,
                    format!("corporate_actions_fetch_failed: {err:#}"),
                );
                let snap = v.arc.clone();
                return Err(halt_canary_on_budget(
                    "corporate_actions_fetch_failed",
                    ctx,
                    state,
                    Some(&snap),
                    lease_ok,
                )
                .await);
            }
        }

        let action = state.engine.on_books_with_context(
            ArcusXyzBooksInput {
                now_ms: eval_now_ms,
                arc: &v.arc,
                xyz: &v.hl,
                xyz_rx_ms: v.hl_rx,
                daily_loss: &state.daily_loss,
                cancel_lease_ok: lease_ok,
                reference_oracle_px: None,
                regime: live_rwa_session_regime_at(eval_now_ms),
            },
            BasisMarketContext {
                hedge_rtt_ms: gateway.take_last_hedge_rtt_ms(),
                ..BasisMarketContext::default()
            },
        );
        if let Some(reason) = state.engine.residual_blocked() {
            let _ = state.halt_gate.record_sticky_breach(
                eval_now_ms as i64,
                format!("unhedgeable_residual_halt: {reason}"),
            );
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": "unhedgeable_residual_halt",
                    "reason": reason,
                    "inv_arc": state.engine.inv_arc().to_string(),
                    "inv_xyz": state.engine.inv_xyz().to_string(),
                })
            );
            emit_basis_snapshot(ctx, state, &v.arc, lease_ok, true);
            let _ = handle_canary_shutdown(reason, ctx, &mut state.dms_supervisor).await;
            bail!("aborting canary: unhedgeable residual ({reason})");
        }

        let skip_gates =
            check_tail_risk_gate(ctx, state, &v, &action, eval_now_ms, lease_ok, false).await?
                || check_adl_delta_gate(ctx, state, &v, &action, eval_now_ms, lease_ok).await?
                || check_oracle_gate(ctx, state, &v, &action, eval_now_ms, lease_ok, false).await?
                || check_hl_policy_gate(ctx, state, &v, &action, eval_now_ms, lease_ok, false)
                    .await?;
        let mut skip_for_budget = if skip_gates {
            true
        } else {
            evaluate_budget_and_risk_gates(ctx, state, &v, &action, eval_now_ms, lease_ok).await?
        };

        if !skip_for_budget
            && !matches!(action, BasisAction::Hold { .. })
            && !account_fresh
            && state.shm_feed.is_none()
        {
            match refresh_and_recheck_before_dispatch(
                ctx,
                state,
                &mut v,
                &action,
                eval_now_ms,
                lease_ok,
            )
            .await?
            {
                PreDispatchOutcome::Proceed => {}
                PreDispatchOutcome::Skip => continue,
                PreDispatchOutcome::PollErrorSleep => {
                    if sleep_or_shutdown(ctx, state, probe, shutdown_notify).await? {
                        break;
                    }
                    continue;
                }
            }
        }

        if !skip_for_budget {
            let step =
                dispatch_live_action(ctx, state, &v, action, eval_now_ms, lease_ok, probe).await?;
            if matches!(step, DispatchLoopStep::BreakShutdown) {
                break;
            }
        }
        let _ = &mut skip_for_budget;

        let now_mono_ns = clock.now_monotonic_ns().0;
        if state
            .last_snapshot_mono_ns
            .is_none_or(|prev| now_mono_ns.saturating_sub(prev) >= 5_000_000_000)
        {
            emit_basis_snapshot(ctx, state, &v.arc, lease_ok, false);
            state.last_snapshot_mono_ns = Some(now_mono_ns);
        }

        if last_latency_hb_mono_ns
            .is_none_or(|prev| now_mono_ns.saturating_sub(prev) >= 60_000_000_000)
        {
            last_latency_hb_mono_ns = Some(now_mono_ns);
            emit_latency_histogram_summary(
                "arcus_xyz_basis",
                &ctx.cfg.hl_coin,
                "heartbeat",
                gateway.latency_histogram(),
            );
        }

        if sleep_or_shutdown(ctx, state, probe, shutdown_notify).await? {
            break;
        }
    }
    Ok(())
}

async fn sleep_or_shutdown(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    probe: &ShutdownSignalProbe<'_>,
    shutdown_notify: &Notify,
) -> Result<bool> {
    sleep_ms_or_shutdown(ctx, state, probe, shutdown_notify, ctx.cfg.poll_interval_ms).await
}

async fn sleep_ms_or_shutdown(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    probe: &ShutdownSignalProbe<'_>,
    shutdown_notify: &Notify,
    sleep_ms: u64,
) -> Result<bool> {
    if let Some(sig) = probe.active_signal() {
        handle_canary_shutdown(sig, ctx, &mut state.dms_supervisor).await?;
        return Ok(true);
    }
    tokio::select! {
        biased;
        _ = shutdown_notify.notified() => {
            let sig = probe.active_signal().unwrap_or("SIGINT");
            handle_canary_shutdown(sig, ctx, &mut state.dms_supervisor).await?;
            Ok(true)
        }
        _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => Ok(false),
    }
}
