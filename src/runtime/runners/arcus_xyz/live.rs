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
    emit_basis_snapshot, halt_canary_on_budget, handle_canary_shutdown, record_poll_error,
};
use super::preflight::load_and_preflight;
use super::risk::{
    EquityBasis, MtmStopStore, PersistentHaltGate, StateBinding, enforce_rts6_startup_gates,
    persist_mtm_stop, update_dynamic_equity_cap,
};
use super::venues::{ARCUS_DMS_TRACK_ID, ShmBookFeed, poll_valuation, venue_from_error};
use super::{
    append_path_suffix, effective_halt_state_path, load_config, parse_networks, utc_day_from_clock,
};
use crate::daily_loss::DailyLossGuard;
use crate::execution::PreTradeRiskPipeline;
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::{
    DmsLeaseSpec, ProcessLockGuard, ShutdownLatch, await_shutdown_signal, build_dms_supervisor,
    clock_to_monotonic_instant, lock_current_memory, pin_current_thread_core,
    renew_arcus_dms_lease,
};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::arcus_xyz_basis::{
    ArcusXyzBasisEngine, BasisAction, BasisJournal, BasisJournalEvent, VenueOrderConstraints,
};
use crate::telemetry_sink::{SessionInfo, TelemetrySink};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{GatewayError, ReconcileSnapshot};
use anyhow::{Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

struct NoopLiveGatewayBackend {
    venue_id: VenueId,
    clock: SystemClock,
}

#[async_trait]
impl LiveGatewayBackend for NoopLiveGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "direct leg executors handle REST dispatch".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let now_ns = self.clock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: self.venue_id,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}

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
    };

    let cfg = load_config(config_path)?;
    cfg.validate_canary_caps()?;
    let journal = BasisJournal::open_and_check_restart(cfg.journal_path.clone())?;
    let guard_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    let _guard_lock = ProcessLockGuard::acquire(&guard_lock_path)?;
    let handles = load_and_preflight(&cfg, env_path, true, clock).await?;
    let binding = StateBinding::check(&cfg, &handles.scopes)?;
    journal.append(&BasisJournalEvent::SessionStart {
        network: cfg.network.clone(),
        arcus_symbol: cfg.arcus_symbol.clone(),
        hl_coin: cfg.hl_coin.clone(),
        dry_run: cfg.dry_run,
        journal_ms: clock.now_unix_ms(),
    })?;

    let basis = EquityBasis::restore(&cfg, &handles.scopes, handles.hl_equity)?;
    let session_eq = basis.equity(handles.hl_equity, Decimal::ZERO)?.0;
    let session_start_equity = session_eq;
    let today = utc_day_from_clock(clock);
    let mut halt_gate = PersistentHaltGate::open(Some(effective_halt_state_path(&cfg)))?;
    let init_ms = clock.now_unix_ms();
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        session_eq.max(f64::MIN_POSITIVE),
        today,
    )?;
    enforce_rts6_startup_gates(
        &cfg,
        &mut daily_loss,
        &mut halt_gate,
        session_eq,
        today,
        init_ms as i64,
    )?;
    if let Some(binding) = binding {
        binding.record()?;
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

    let gateway = LiveVenueGateway::http_only(
        VenueId::ARCUS,
        *clock,
        Arc::new(NoopLiveGatewayBackend {
            venue_id: VenueId::ARCUS,
            clock: *clock,
        }),
    )?;

    let mut dms_supervisor = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: handles.arc_account_index,
        market_id: Some(handles.arc_market.market_id),
        policy: cfg.dms_preset.policy(),
        max_daily_fires: cfg.dms_max_daily_fires,
        today_utc_day: today,
    })?;
    if cfg.require_arcus_cancel_lease {
        renew_arcus_dms_lease(
            &handles.arc_trading,
            &mut dms_supervisor,
            ARCUS_DMS_TRACK_ID,
            Some(handles.arc_market.market_id),
            clock,
            today,
        )
        .await?;
    }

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

    let ctx = LiveStaticCtx {
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        telemetry: telemetry.as_ref(),
        session_start_equity,
        gateway: &gateway,
        clock,
    };

    let (arc_net, _) = parse_networks(&cfg.network)?;
    let mut corp_tracker =
        CorporateActionTracker::new(corporate_action_http_client()?, arc_net.base_url(), &cfg);
    if let Err(err) = corp_tracker
        .poll_once(&cfg, &mut engine, init_ms as i64)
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
            let _ = halt_gate.record_sticky_breach(
                init_ms as i64,
                format!("corporate_actions_fetch_failed: {err:#}"),
            );
            let _ = handle_canary_shutdown(
                "corporate_actions_fetch_failed",
                &ctx,
                Some(&mut dms_supervisor),
            )
            .await;
            return Err(err);
        }
    }
    if let Some(guard) = engine.corporate_action() {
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

    let risk_pipeline =
        PreTradeRiskPipeline::new(cfg.max_notional_usd.min(cfg.canary_max_total_notional_usd))?;
    let order_budget = build_multi_bucket_order_budget(&cfg)?;
    let mut state = LiveMutableState {
        engine,
        basis,
        daily_loss,
        halt_gate,
        mtm_store,
        dms_supervisor,
        order_budget,
        risk_pipeline,
        exposure_ledger: default_live_exposure_ledger(),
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
    };
    let mut shm_feed = ShmBookFeed::try_open(&cfg);

    loop {
        if let Some(sig) = probe.active_signal() {
            handle_canary_shutdown(sig, &ctx, Some(&mut state.dms_supervisor)).await?;
            break;
        }
        maintain_cancel_lease(&ctx, &mut state).await?;

        let valuation_result = poll_valuation(
            ctx.handles,
            ctx.cfg,
            &mut state.cached_account,
            shm_feed.as_mut(),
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
                if looks_like_rate_limit_error(&err_msg)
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
                        &ctx,
                        &mut state,
                        snap.as_ref(),
                        lease_ok_now,
                    )
                    .await);
                }
                record_poll_error(&ctx, &mut state, &err, eval_now_ms).await?;
                if sleep_or_shutdown(&ctx, &mut state, &probe, &shutdown_notify).await? {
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
        verify_and_mark_valuation(&ctx, &mut state, &v, lease_ok).await?;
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
            update_dynamic_equity_cap(&mut state.engine, &cfg, arc_eq_cur, hl_eq_cur);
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
            .refresh_if_due(&cfg, &mut state.engine, eval_now_ms as i64)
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
                    &ctx,
                    &mut state,
                    Some(&snap),
                    lease_ok,
                )
                .await);
            }
        }

        let action = state.engine.on_books(
            eval_now_ms,
            &v.arc,
            &v.hl,
            v.hl_rx,
            &state.daily_loss,
            lease_ok,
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
            emit_basis_snapshot(&ctx, &state, &v.arc, lease_ok, true);
            let _ = handle_canary_shutdown(reason, &ctx, Some(&mut state.dms_supervisor)).await;
            bail!("aborting canary: unhedgeable residual ({reason})");
        }

        let skip_gates =
            check_tail_risk_gate(&ctx, &mut state, &v, &action, eval_now_ms, lease_ok, false)
                .await?
                || check_adl_delta_gate(&ctx, &mut state, &v, &action, eval_now_ms, lease_ok)
                    .await?
                || check_oracle_gate(&ctx, &mut state, &v, &action, eval_now_ms, lease_ok, false)
                    .await?
                || check_hl_policy_gate(
                    &ctx,
                    &mut state,
                    &v,
                    &action,
                    eval_now_ms,
                    lease_ok,
                    false,
                )
                .await?;
        let mut skip_for_budget = if skip_gates {
            true
        } else {
            evaluate_budget_and_risk_gates(&ctx, &mut state, &v, &action, eval_now_ms, lease_ok)
                .await?
        };

        if !skip_for_budget && !matches!(action, BasisAction::Hold { .. }) && !account_fresh {
            match refresh_and_recheck_before_dispatch(
                &ctx,
                &mut state,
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
                    if sleep_or_shutdown(&ctx, &mut state, &probe, &shutdown_notify).await? {
                        break;
                    }
                    continue;
                }
            }
        }

        if !skip_for_budget {
            let step =
                dispatch_live_action(&ctx, &mut state, &v, action, eval_now_ms, lease_ok, &probe)
                    .await?;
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
            emit_basis_snapshot(&ctx, &state, &v.arc, lease_ok, false);
            state.last_snapshot_mono_ns = Some(now_mono_ns);
        }

        if sleep_or_shutdown(&ctx, &mut state, &probe, &shutdown_notify).await? {
            break;
        }
    }
    let _ = gateway.latency_histogram();
    Ok(())
}

async fn sleep_or_shutdown(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    probe: &ShutdownSignalProbe<'_>,
    shutdown_notify: &Notify,
) -> Result<bool> {
    if let Some(sig) = probe.active_signal() {
        handle_canary_shutdown(sig, ctx, Some(&mut state.dms_supervisor)).await?;
        return Ok(true);
    }
    tokio::select! {
        biased;
        _ = shutdown_notify.notified() => {
            let sig = probe.active_signal().unwrap_or("SIGINT");
            handle_canary_shutdown(sig, ctx, Some(&mut state.dms_supervisor)).await?;
            Ok(true)
        }
        _ = tokio::time::sleep(Duration::from_millis(ctx.cfg.poll_interval_ms)) => Ok(false),
    }
}
