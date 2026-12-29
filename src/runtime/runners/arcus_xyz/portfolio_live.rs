//! Single-process multi-symbol `Arcus <-> TradeXYZ` portfolio live runner.
//!
//! Shares ONE Arcus/Hyperliquid account lock, ONE persistent `HyperliquidWsExecSession`,
//! ONE `SharedNoncePool`, ONE account-wide Arcus DMS cancel lease, ONE 6s account/metadata
//! refresh batch (`weight 24` total regardless of symbol count), and ONE unified
//! `PortfolioEquityBasis` + `DailyLossGuard`, while scanning all configured SHM symbols every
//! `poll_interval_ms` and delegating execution through the existing audited `dispatch_live_action`.

use super::budget::{
    build_multi_bucket_order_budget, flush_due_markouts, record_multi_bucket_rate_limit,
};
use super::corporate_actions::{CorporateActionTracker, corporate_action_http_client};
use super::live_exec::ShutdownSignalProbe;
use super::live_shutdown::finish_post_lease_result;
use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::portfolio_dispatch::{
    PortfolioSlotStep, dispatch_chosen_portfolio_slot, sync_portfolio_mtm_equity,
};
use super::portfolio_preflight::{
    handle_portfolio_shutdown, load_portfolio_and_preflight, maintain_portfolio_cancel_lease,
};
use super::portfolio_state::{
    PortfolioAccountBatch, PortfolioEquityBasis, PortfolioHeartbeatTracker, PortfolioSlot,
    SharedPortfolioState, add_shm_miss_open, choose_and_release_portfolio_slot,
    fetch_portfolio_account_batch, maybe_emit_portfolio_snapshot, slot_shutdown_ids,
};
use super::preflight::LiveHandles;
use super::risk::{
    MtmStopStore, PersistentHaltGate, open_live_daily_loss, persist_mtm_stop,
    update_dynamic_equity_cap,
};
use super::venues::{
    ARCUS_DMS_TRACK_ID, ShmBookFeed, Valuation, VenueSnapshot, fetch_rest_books, venue_from_error,
};
use super::{append_path_suffix, effective_halt_state_path, parse_networks, utc_day_from_clock};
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
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// Older portfolio sessions mixed signed slot residuals with portfolio totals.
/// Only sessions with this marker guarantee portfolio-wide snapshots.
pub(super) fn portfolio_session_header(session: &SessionInfo) -> impl serde::Serialize {
    #[derive(serde::Serialize)]
    struct Header<'a> {
        #[serde(flatten)]
        session: &'a SessionInfo,
        snapshot_scope: &'static str,
    }
    Header {
        session,
        snapshot_scope: "portfolio",
    }
}

/// Live multi-symbol portfolio canary runner.
pub async fn run_portfolio_canary(
    config_path: &Path,
    env_path: &Path,
    clock: &SystemClock,
) -> Result<()> {
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in portfolio runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall skipped in portfolio runner");
    }

    let latch = ShutdownLatch::new();
    let shutdown_sig = Arc::new(Mutex::new("SIGINT"));
    let shutdown_notify = Arc::new(Notify::new());
    let panic_guard = LivePanicHookGuard::install("arcus_xyz_portfolio", latch.clone())
        .with_notify(Arc::clone(&shutdown_notify));
    let panic_flag = panic_guard.panic_flag();
    {
        let latch_c = latch.clone();
        let sig_c = Arc::clone(&shutdown_sig);
        let notify_c = Arc::clone(&shutdown_notify);
        let fut = await_shutdown_signal()?;
        tokio::spawn(async move {
            let sig = fut.await;
            if let Ok(mut g) = sig_c.lock() {
                *g = sig;
            }
            latch_c.trigger();
            notify_c.notify_waiters();
        });
    }
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &shutdown_sig,
        panic_flag: panic_flag.as_ref(),
    };

    let p_cfg = ArcusXyzPortfolioConfig::load(config_path)?;
    p_cfg.validate_canary_caps()?;
    let base = &p_cfg.base;
    let journal = BasisJournal::open_and_check_restart(base.journal_path.clone())?;
    let guard_lock_path = append_path_suffix(&base.daily_loss_state_path, ".lock");
    let _guard_lock = ProcessLockGuard::acquire(&guard_lock_path)?;
    let (mut handles, resolved) =
        load_portfolio_and_preflight(&p_cfg, env_path, true, clock).await?;
    let mut halt_gate = PersistentHaltGate::open(Some(effective_halt_state_path(base)))?;
    halt_gate
        .can_resume(clock.now_unix_ms() as i64)
        .map_err(anyhow::Error::msg)?;
    let market_ids: Vec<u16> = resolved.iter().map(|s| s.arc_market.market_id).collect();
    let (basis, basis_is_new) =
        PortfolioEquityBasis::read(&p_cfg, &handles.scopes, handles.hl_equity, &market_ids)?;
    let empty_mids = BTreeMap::new();
    let session_eq = basis.total_equity(handles.hl_equity, &empty_mids)?.0;
    let session_start_equity = session_eq;
    let today = utc_day_from_clock(clock);
    let init_ms = clock.now_unix_ms();
    let daily_loss = open_live_daily_loss(base, &mut halt_gate, session_eq, today, init_ms as i64)?;
    if basis_is_new {
        basis.persist(&p_cfg)?;
    }

    let session = SessionInfo {
        session_id: format!("arcus-xyz-portfolio-{}", clock.now_unix_ms()),
        network: base.network.clone(),
        exchange: "arcus_xyz_portfolio".into(),
        symbol: p_cfg.sorted_scope_key(),
        market_id: 0,
        account: i64::from(handles.arc_account_index),
        hedge_account: Some(handles.hl_account.clone()),
    };
    let telemetry =
        TelemetrySink::from_env_record(&session.session_id, &portfolio_session_header(&session));
    let gateway =
        LiveVenueGateway::http_only(VenueId::ARCUS, *clock, Arc::new(DirectLegGatewayBackend))?;
    let mut dms_supervisor = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: handles.arc_account_index,
        market_id: None,
        policy: base.dms_preset.policy(),
        max_daily_fires: base.dms_max_daily_fires,
        today_utc_day: today,
    })?;
    let (arc_net, _) = parse_networks(&base.network)?;
    let corp_http = corporate_action_http_client()?;
    let mut mtm_store = MtmStopStore::open(base);
    let stored_mtm = mtm_store.load()?;
    let hl_eq_init = handles.hl_equity.to_f64().unwrap_or(0.0);
    let arc_eq_init = handles.arc_equity.to_f64().unwrap_or(0.0);
    let mut slots = Vec::with_capacity(resolved.len());
    for rs in resolved {
        let mut engine = ArcusXyzBasisEngine::new(rs.cfg.clone())?;
        engine.set_constraints(VenueOrderConstraints::from_markets(
            &rs.arc_market,
            &rs.hl_market.asset,
        )?);
        let _ = update_dynamic_equity_cap(&mut engine, &rs.cfg, arc_eq_init, hl_eq_init);
        if let Some(stop) = stored_mtm.as_ref() {
            engine.restore_mtm_stop(stop.clone());
        }
        if engine.update_mtm_equity(session_eq) {
            persist_mtm_stop(&engine, &mut mtm_store)?;
            let reason = format!("mtm_equity_stop_loss_at_startup: session_eq={session_eq:.4}");
            halt_gate.record_sticky_breach(init_ms as i64, reason.clone())?;
            anyhow::bail!("{reason}");
        }
        persist_mtm_stop(&engine, &mut mtm_store)?;
        engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, init_ms, init_ms, init_ms);
        let mut corp_tracker =
            CorporateActionTracker::new(corp_http.clone(), arc_net.base_url(), &rs.cfg);
        if let Err(err) = corp_tracker
            .poll_once(&rs.cfg, &mut engine, init_ms as i64)
            .await
        {
            tracing::warn!(symbol = %rs.cfg.arcus_symbol, error = %err, "initial corporate action poll warning");
            if rs.cfg.corporate_actions.fail_closed_on_fetch_error {
                return Err(err);
            }
        }
        slots.push(PortfolioSlot {
            shm_feed: ShmBookFeed::try_open(&rs.cfg),
            cfg: rs.cfg,
            arc_market: rs.arc_market,
            hl_market: rs.hl_market,
            engine,
            corp_tracker,
            last_arc_snap: None,
            pending_markouts: VecDeque::new(),
        });
    }
    let exposure_ledger = default_live_exposure_ledger();
    let shutdown_done = AtomicBool::new(false);
    let pegs = super::pegs::start_feed(
        base.live_peg_sources_enabled,
        base.tail_risk.max_future_skew_ms,
        *clock,
    )?;

    journal.append(&BasisJournalEvent::SessionStart {
        network: base.network.clone(),
        arcus_symbol: p_cfg.sorted_scope_key(),
        hl_coin: format!("{}:portfolio({})", base.hl_dex, slots.len()),
        dry_run: base.dry_run,
        journal_ms: clock.now_unix_ms(),
    })?;
    if base.require_arcus_cancel_lease
        && let Err(err) = renew_arcus_dms_lease(
            &handles.arc_trading,
            &mut dms_supervisor,
            ARCUS_DMS_TRACK_ID,
            None,
            clock,
            today,
        )
        .await
    {
        let ids = slot_shutdown_ids(&slots);
        let _ = handle_portfolio_shutdown(
            "startup_cancel_lease_failed",
            &p_cfg,
            &handles,
            &ids,
            &journal,
            &exposure_ledger,
            &mut dms_supervisor,
            &shutdown_done,
            clock,
        )
        .await;
        return Err(err);
    }

    let mut shared = SharedPortfolioState {
        basis,
        daily_loss,
        halt_gate,
        mtm_store,
        dms_supervisor,
        order_budget: build_multi_bucket_order_budget(base)?,
        risk_pipeline: PreTradeRiskPipeline::new(p_cfg.portfolio_max_notional_usd)?,
        session_eq,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        last_lease_recovery_mono_ns: None,
        consecutive_residual_rejects: 0,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        process_started_mono_ns: clock.now_monotonic_ns().0,
    };

    let loop_res = catch_unwind_result(
        "arcus_xyz_portfolio",
        &latch,
        run_portfolio_loop(
            &p_cfg,
            &mut handles,
            &mut slots,
            &mut shared,
            &journal,
            &exposure_ledger,
            telemetry.as_ref(),
            session_start_equity,
            &gateway,
            &pegs,
            &probe,
            &shutdown_notify,
            &panic_guard,
            &shutdown_done,
            clock,
        ),
    )
    .await;

    let shutdown_ids = slot_shutdown_ids(&slots);
    let final_res = finish_post_lease_result(loop_res, &shutdown_done, |reason| {
        handle_portfolio_shutdown(
            reason,
            &p_cfg,
            &handles,
            &shutdown_ids,
            &journal,
            &exposure_ledger,
            &mut shared.dms_supervisor,
            &shutdown_done,
            clock,
        )
    })
    .await;
    emit_latency_histogram_summary(
        "arcus_xyz_portfolio",
        &p_cfg.sorted_scope_key(),
        "shutdown",
        gateway.latency_histogram(),
    );
    if let Some(sink) = telemetry.as_ref() {
        let _ = sink.stopped().await;
    }
    final_res
}

#[allow(clippy::too_many_arguments)]
async fn run_portfolio_loop(
    p_cfg: &ArcusXyzPortfolioConfig,
    handles: &mut LiveHandles,
    slots: &mut [PortfolioSlot],
    shared: &mut SharedPortfolioState,
    journal: &BasisJournal,
    exposure_ledger: &Arc<aleph_exec::ExposureReservationLedger>,
    telemetry: Option<&TelemetrySink>,
    session_start_equity: f64,
    gateway: &LiveVenueGateway<SystemClock>,
    pegs: &tokio::sync::watch::Receiver<super::pegs::PegSnapshot>,
    probe: &ShutdownSignalProbe<'_>,
    shutdown_notify: &Notify,
    panic_guard: &LivePanicHookGuard,
    shutdown_done: &AtomicBool,
    clock: &SystemClock,
) -> Result<()> {
    let base = &p_cfg.base;
    let mut cached_batch: Option<PortfolioAccountBatch> = None;
    let mut last_hb_mono_ns: Option<u64> = None;
    let mut last_snapshot_mono_ns: Option<u64> = None;
    let mut hb_tracker = PortfolioHeartbeatTracker::default();
    let mut mids: BTreeMap<u16, Decimal> = BTreeMap::new();

    loop {
        if let Some(err) = panic_guard.check_error() {
            return Err(err);
        }
        if let Some(sig) = probe.active_signal() {
            let ids = slot_shutdown_ids(slots);
            handle_portfolio_shutdown(
                sig,
                p_cfg,
                handles,
                &ids,
                journal,
                exposure_ledger,
                &mut shared.dms_supervisor,
                shutdown_done,
                clock,
            )
            .await?;
            break;
        }
        if let Some(batch) =
            maintain_portfolio_cancel_lease(p_cfg, handles, slots, shared, &mut mids, clock).await?
        {
            cached_batch = Some(batch);
        }

        let now_mono_ns = clock.now_monotonic_ns().0;
        let need_refresh = cached_batch.as_ref().is_none_or(|b| {
            now_mono_ns.saturating_sub(b.fetched_mono_ns)
                >= base.account_refresh_interval_ms.saturating_mul(1_000_000)
        });
        if need_refresh {
            match fetch_portfolio_account_batch(handles, &base.hl_dex, clock).await {
                Ok(batch) => {
                    shared.consecutive_poll_errors = 0;
                    if !shared.arcus_order_rate_limited {
                        let _ = shared.order_budget.record_success("arcus");
                    }
                    if !shared.hl_order_rate_limited {
                        let _ = shared.order_budget.record_success("hl");
                    }
                    cached_batch = Some(batch);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let is_rl = looks_like_rate_limit_error(&msg);
                    if is_rl && let Some(venue) = venue_from_error(&err) {
                        let _ = record_multi_bucket_rate_limit(
                            venue,
                            "portfolio_account_poll",
                            clock.now_unix_ms(),
                            &mut shared.order_budget,
                        );
                    }
                    shared.consecutive_poll_errors =
                        shared.consecutive_poll_errors.saturating_add(1);
                    tracing::warn!(error = %err, consecutive = shared.consecutive_poll_errors, "portfolio account batch poll error");
                    let wait_ms = if is_rl {
                        let exp = shared.consecutive_poll_errors.saturating_sub(1).min(3);
                        base.poll_interval_ms
                            .max(2_000_u64.saturating_mul(1_u64 << exp).min(15_000))
                    } else {
                        base.poll_interval_ms
                    };
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                        _ = shutdown_notify.notified() => {}
                    }
                    continue;
                }
            }
        }
        let Some(batch) = cached_batch.as_ref() else {
            continue;
        };

        let eval_now_ms = clock.now_unix_ms();
        let lease_ok = !base.require_arcus_cancel_lease
            || shared.dms_supervisor.allows_new_exposure(
                ARCUS_DMS_TRACK_ID,
                clock_to_monotonic_instant(clock),
                utc_day_from_clock(clock),
            );
        let (arc_eq_cur, hl_eq_cur) = (
            batch.arc_equity.to_f64().unwrap_or(0.0),
            batch.hl_equity.to_f64().unwrap_or(0.0),
        );

        let mut slot_valuations: Vec<Option<Valuation>> = Vec::with_capacity(slots.len());
        let mut slot_actions: Vec<Option<BasisAction>> = Vec::with_capacity(slots.len());
        let mut total_notional_usd = 0.0_f64;
        let mut open_slots = 0_usize;
        let last_hedge_rtt_ms = gateway.take_last_hedge_rtt_ms();
        hb_tracker.record_tick();

        for slot in slots.iter_mut() {
            let snap: VenueSnapshot =
                batch.snapshot_for(slot.arc_market.market_id, &slot.cfg.hl_coin)?;
            let slot_pos = snap.inv_arc.abs().max(snap.inv_xyz.abs());
            let books = if let Some(shm) = slot.shm_feed.as_mut() {
                shm.read_books(&slot.cfg, eval_now_ms)
            } else {
                handles.arc_market = slot.arc_market.clone();
                handles.hl_market = slot.hl_market.clone();
                fetch_rest_books(handles, &slot.cfg, clock).await.ok()
            };
            let Some((arc, hl, hl_rx)) = books else {
                hb_tracker.record_shm_miss();
                add_shm_miss_open(slot, &snap, &mut open_slots, &mut total_notional_usd);
                slot_valuations.push(None);
                slot_actions.push(None);
                continue;
            };
            let arc_mid = (arc.bid_px + arc.ask_px) / Decimal::TWO;
            let hl_mid = (hl.bbo.bid + hl.bbo.ask) / Decimal::TWO;
            mids.insert(slot.arc_market.market_id, arc_mid);
            flush_due_markouts(&mut slot.pending_markouts, eval_now_ms, arc_mid, hl_mid);
            slot.last_arc_snap = Some(arc.clone());
            let _ = update_dynamic_equity_cap(&mut slot.engine, &slot.cfg, arc_eq_cur, hl_eq_cur);
            if let Err(err) = slot
                .corp_tracker
                .refresh_if_due(&slot.cfg, &mut slot.engine, eval_now_ms as i64)
                .await
            {
                tracing::warn!(symbol = %slot.cfg.arcus_symbol, error = %err, "corporate action refresh error");
            }
            // Keep engine inventory synchronized with the shared authoritative account batch.
            if slot.engine.inv_arc() != snap.inv_arc || slot.engine.inv_xyz() != snap.inv_xyz {
                slot.engine.reconcile_positions(
                    snap.inv_arc,
                    snap.inv_xyz,
                    arc.receipt_ms,
                    hl_rx,
                    eval_now_ms,
                );
            }
            if !slot_pos.is_zero() {
                open_slots += 1;
                hb_tracker.record_open_slot(
                    &slot.cfg.arcus_symbol,
                    snap.inv_arc,
                    arc.bid_px,
                    arc.ask_px,
                    hl.bbo.bid,
                    hl.bbo.ask,
                );
            }
            total_notional_usd += (slot_pos * arc_mid).to_f64().unwrap_or(0.0);

            let action = slot.engine.on_books_with_context(
                ArcusXyzBooksInput {
                    now_ms: eval_now_ms,
                    arc: &arc,
                    xyz: &hl,
                    xyz_rx_ms: hl_rx,
                    daily_loss: &shared.daily_loss,
                    cancel_lease_ok: lease_ok,
                    reference_oracle_px: None,
                    regime: live_rwa_session_regime_at(eval_now_ms),
                },
                BasisMarketContext {
                    hedge_rtt_ms: last_hedge_rtt_ms,
                    ..BasisMarketContext::default()
                },
            );
            hb_tracker.record_slot_eval(
                &slot.cfg.arcus_symbol,
                arc.bid_px,
                arc.ask_px,
                hl.bbo.bid,
                hl.bbo.ask,
                &action,
            );
            slot_valuations.push(Some(Valuation {
                sampled_mono_ns: clock.now_monotonic_ns().0,
                sampled_ms: eval_now_ms,
                arc,
                hl,
                hl_rx,
                account: snap,
            }));
            slot_actions.push(Some(action));
        }

        if let Ok((eq, _, _)) = shared.basis.total_equity(batch.hl_equity, &mids) {
            shared.session_eq = eq;
            let mtm_breached = sync_portfolio_mtm_equity(
                slots,
                &mut shared.mtm_store,
                &mut shared.halt_gate,
                eq,
                eval_now_ms,
            )?;
            if mtm_breached {
                for slot in slots.iter_mut() {
                    slot.engine.clear_undispatched_in_flight();
                }
                let ids = slot_shutdown_ids(slots);
                let _ = handle_portfolio_shutdown(
                    "mtm_equity_stop_loss",
                    p_cfg,
                    handles,
                    &ids,
                    journal,
                    exposure_ledger,
                    &mut shared.dms_supervisor,
                    shutdown_done,
                    clock,
                )
                .await;
                anyhow::bail!("portfolio MTM equity stop-loss breached: session_eq={eq:.4}");
            }
            if let Err(err) = shared.daily_loss.check(eq, utc_day_from_clock(clock)) {
                let _ = shared.halt_gate.record_sticky_breach(
                    eval_now_ms as i64,
                    format!("portfolio_daily_loss_breached: {err:#}"),
                );
                let ids = slot_shutdown_ids(slots);
                let _ = handle_portfolio_shutdown(
                    "daily_loss_breached",
                    p_cfg,
                    handles,
                    &ids,
                    journal,
                    exposure_ledger,
                    &mut shared.dms_supervisor,
                    shutdown_done,
                    clock,
                )
                .await;
                return Err(err);
            }
        }

        let chosen = choose_and_release_portfolio_slot(
            slots,
            &slot_actions,
            total_notional_usd,
            p_cfg.portfolio_max_notional_usd,
        );
        if let Some(chosen_idx) = chosen
            && let (Some(val), Some(action)) = (
                slot_valuations[chosen_idx].take(),
                slot_actions[chosen_idx].take(),
            )
        {
            match dispatch_chosen_portfolio_slot(
                p_cfg,
                handles,
                slots,
                chosen_idx,
                shared,
                val,
                action,
                &mids,
                total_notional_usd,
                arc_eq_cur,
                hl_eq_cur,
                batch.fetched_mono_ns,
                eval_now_ms,
                lease_ok,
                journal,
                exposure_ledger,
                telemetry,
                session_start_equity,
                gateway,
                pegs,
                probe,
                &mut hb_tracker,
                clock,
            )
            .await?
            {
                PortfolioSlotStep::Continue { positions_changed } => {
                    // Only force an immediate full account batch refresh when a fill changed positions;
                    // zero-fill IOCs keep the 6s refresh cadence to avoid extra /info weight.
                    if positions_changed {
                        cached_batch = None;
                        // Publish the restored portfolio immediately after a fill.
                        last_snapshot_mono_ns = None;
                    }
                }
                PortfolioSlotStep::Shutdown { signal } => {
                    let ids = slot_shutdown_ids(slots);
                    handle_portfolio_shutdown(
                        &signal,
                        p_cfg,
                        handles,
                        &ids,
                        journal,
                        exposure_ledger,
                        &mut shared.dms_supervisor,
                        shutdown_done,
                        clock,
                    )
                    .await?;
                    break;
                }
            }
        }

        let hb_now = clock.now_monotonic_ns().0;
        maybe_emit_portfolio_snapshot(
            telemetry,
            &mut last_snapshot_mono_ns,
            hb_now,
            shared,
            session_start_equity,
            slots,
            base.require_arcus_cancel_lease,
            lease_ok,
        );
        if last_hb_mono_ns.is_none_or(|prev| hb_now.saturating_sub(prev) >= 60_000_000_000) {
            last_hb_mono_ns = Some(hb_now);
            hb_tracker.emit_and_reset(
                slots.len(),
                open_slots,
                lease_ok,
                arc_eq_cur,
                hl_eq_cur,
                shared.session_eq,
                total_notional_usd,
            );
            emit_latency_histogram_summary(
                "arcus_xyz_portfolio",
                &p_cfg.sorted_scope_key(),
                "heartbeat",
                gateway.latency_histogram(),
            );
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(base.poll_interval_ms)) => {}
            _ = shutdown_notify.notified() => {}
        }
    }
    Ok(())
}
