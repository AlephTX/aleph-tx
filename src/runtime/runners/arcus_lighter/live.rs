use super::lease_recovery::{LeaseRecoveryState, LeaseSyncState};
use super::live_exec::{
    LiveExecCtx, LiveLegOrder, PassiveArcusMonitor, check_synced_daily_loss,
    drive_live_orphan_unwind, execute_live_leg, execute_live_leg_monitored,
    settle_markout_post_fill,
};
use super::preflight::{PreflightMode, build_arcus_basis_constraints, run_preflight_checks};
use super::shutdown::finalize_shutdown;
use super::venues::{fetch_live_books, fetch_live_refresh_snapshot};
use super::{ShmBookFeed, append_is_record, check_kill_switch, load_config};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::arcus::{CancelLease, CancelLeasePolicy};
use crate::execution::journal::ExecutionJournal;
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::{
    ProcessLockGuard, ShutdownLatch, lock_current_memory, pin_current_thread_core,
};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{DirectLegGatewayBackend, LiveVenueGateway};
use crate::runtime::panic_guard::{LivePanicHookGuard, catch_unwind_result};
use crate::runtime::runners::entropy_lighter::hl_fill_telemetry::{
    drain_pending_lighter_fills, flush_one_lighter_fill,
};
use crate::runtime::runners::entropy_lighter::latency_summary::emit_latency_histogram_summary;
use crate::runtime::runners::entropy_lighter::live_exec::{
    estimate_leg_fee_usd, flat_tol_for_step, leg_book_ref_px,
};
use crate::runtime::runners::entropy_lighter::owned_positions::OwnedPositions;
use crate::runtime::runners::entropy_lighter::portfolio_slot::{
    check_and_reserve_portfolio_entry, open_verified_portfolio_ledger, sync_portfolio_ledger,
};
use crate::runtime::runners::entropy_lighter::reconcile_watermark::{
    RefreshDecision, VenuePositionWatermarkGuard,
};
use crate::runtime::runners::entropy_lighter::telemetry::{
    PostFillMarkoutTracker, emit_canary_heartbeat, markout_telemetry_path,
};
use crate::strategy::basis_core::BasisMarketContext;
use crate::strategy::rwa_calendar::live_rwa_session_regime_at;
use crate::strategy::sequential_basis::{
    SequentialAction, SequentialBasisEngine, SequentialBooksInput, SequentialLeg,
    SequentialLegTerminalInput,
};
use aleph_domain::{Clock, SystemClock};
use aleph_exec::{ExecutionIntentKind, OmsTimeInForce};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LIGHTER_EQUITY_REST_REFRESH_NS: u64 = 60_000_000_000;
const REFRESH_ERR_BACKOFF_NS: u64 = 5_000_000_000;
const MAX_CONSECUTIVE_REFRESH_ERRORS: u32 = 10;

pub async fn run_canary_live(
    config_path: &Path,
    env_path: &Path,
    clock: &SystemClock,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&lock_path)?;
    if let Err(err) = pin_current_thread_core(
        std::env::var("ALEPH_PIN_CORE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok()),
    ) {
        tracing::warn!(error = %err, "core affinity pinning skipped");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped");
    }

    let (handles, _report) =
        run_preflight_checks(&cfg, env_path, PreflightMode::CanaryLive, clock).await?;
    let _host_locks = crate::runtime::account_locks::lock_arcus_lighter_live(
        &cfg.network,
        handles.arc_account.address(),
        handles.arc_account.index(),
        handles.lighter_domain.lock_slug(),
        handles.lighter_creds.account_index(),
        &handles.lighter_creds.all_api_key_indices(),
        i32::try_from(cfg.lighter_market_id).context("lighter_market_id out of i32 range")?,
    )?;
    if let Some(ref warn) = handles.l1_isolation.warning {
        tracing::warn!(warning = %warn, "L1 address isolation notice");
    }
    let lighter_trading = handles
        .lighter_trading
        .as_ref()
        .context("missing LighterTrading handle")?;
    let arc_trading = handles
        .arc_trading
        .as_ref()
        .context("missing ArcusTrading handle")?;

    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let session_epoch = journal.session_epoch();
    let start_eq = handles.arc_equity_usd + handles.lighter_equity_usd;
    let today = utc_day_from_ms(clock.now_unix_ms());
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        start_eq,
        today,
    )?;
    daily_loss.check(start_eq, today)?;

    let mut lease = CancelLease::new(
        handles.arc_account.clone(),
        Some(handles.arc_market.market_id),
        CancelLeasePolicy::from_secs(120, 30, 20),
    )?;

    let basis_constraints =
        build_arcus_basis_constraints(&handles.arc_market, &handles.constraints);
    let mut engine = SequentialBasisEngine::with_basis_constraints(
        cfg.clone(),
        handles.constraints,
        basis_constraints,
        u32::from(handles.arc_market.market_id),
        session_epoch,
    )?;
    engine.use_live_cloid_namespace();

    let portfolio_ledger =
        open_verified_portfolio_ledger(&cfg, handles.flat_start_verified, clock.now_unix_ms())?;
    let gateway = LiveVenueGateway::http_only(
        engine.venue_id_for(SequentialLeg::Entropy),
        *clock,
        Arc::new(DirectLegGatewayBackend),
    )?;

    let mut shm_feed = ShmBookFeed::open_required(&cfg)?;
    let mut active_reservations = HashMap::new();
    let mut watermark_guard =
        VenuePositionWatermarkGuard::seeded(clock.now_unix_ms(), handles.lighter_transaction_time)
            .with_entropy_lot_size(handles.constraints.entropy_step_size());
    let exposure_ledger = default_live_exposure_ledger();
    let owned = OwnedPositions::default();
    let started_mono_ns = clock.now_monotonic_ns().0;
    let latch = ShutdownLatch::new();
    let _sig_task = latch.install_signal_handlers()?;
    let panic_guard = LivePanicHookGuard::install("arcus_lighter_basis", latch.clone());
    if let Some(ref ws) = handles.arc_ws {
        ws.attach_shutdown_latch(latch.clone());
    }
    handles.lt_ws.attach_shutdown_latch(latch.clone());

    journal.append(&engine.session_start_journal_record(session_epoch, clock.now_unix_ns()))?;
    arc_trading.renew_cancel_lease(&mut lease).await?;

    let mut exec_ctx = LiveExecCtx {
        telemetry: crate::telemetry_sink::basis::BasisTelemetry::from_env(
            &cfg,
            u32::from(handles.arc_market.market_id),
            Some(handles.arc_account.index()),
            handles.lighter_creds.account_index(),
            start_eq,
        ),
        handles: &handles,
        owned,
        lighter_trading,
        journal: &mut journal,
        engine: &mut engine,
        gateway: &gateway,
        exposure_ledger: &exposure_ledger,
        active_reservations: &mut active_reservations,
        watermark_guard: &mut watermark_guard,
        started_mono_ns,
        clock,
    };

    let mut last_arc_seq = handles.arc_sequence_number;
    let mut last_arc_eq = handles.arc_equity_usd;
    let mut last_synced_arc_eq = handles.arc_equity_usd;
    let mut last_lt_eq = handles.lighter_equity_usd;
    let mut last_lt_confirm_mono_ns = 0_u64;
    let mut last_acct_mono_ns = 0_u64;
    let mut last_lt_eq_mono_ns = 0_u64;
    let mut last_refresh_err_mono_ns: Option<u64> = None;
    let mut consec_refresh_errs = 0_u32;
    let mut refresh_entry_ok = true;
    let mut last_ref_px = 0.0_f64;
    let mut last_hb_mono_ns: Option<u64> = None;
    let mut lease_recovery = LeaseRecoveryState::new();
    let mut markout_tracker = PostFillMarkoutTracker::new();
    let markout_path = markout_telemetry_path(cfg.is_telemetry_path.as_ref());

    eprintln!(
        "{}",
        json!({
            "mode": "arcus_lighter_live",
            "event": "started",
            "arcus_market": cfg.hl_coin,
            "lighter_market_id": cfg.lighter_market_id,
            "entry_bp": cfg.entry_bp,
            "exit_bp": cfg.exit_bp,
            "max_hold_ms": cfg.max_hold_ms,
            "clip_usd": cfg.clip_usd,
            "max_notional_usd": cfg.max_notional_usd,
        })
    );

    let loop_res: Result<&'static str> = catch_unwind_result("arcus_lighter_basis", &latch, async {
        loop {
            if let Some(err) = panic_guard.check_error() {
                return Err(err);
            }
            if let Some(reason) = exec_ctx
                .handles
                .arc_ws
                .as_ref()
                .and_then(|ws| ws.task_panic())
                .or_else(|| exec_ctx.handles.lt_ws.background_panic())
            {
                bail!("{reason}");
            }
            if latch.is_triggered() {
                return Ok("signal_shutdown");
            }
            if let Some(ks) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
                tracing::warn!(path = %ks.display(), "kill switch detected");
                return Ok("kill_switch");
            }

            let mono_now = clock.now_monotonic_ns().0;
            lease_recovery
                .maintain(
                    &mut lease,
                    &mut exec_ctx,
                    arc_trading,
                    &mut LeaseSyncState {
                        cfg: &cfg,
                        daily_loss: &mut daily_loss,
                        refresh_entry_ok: &mut refresh_entry_ok,
                        last_refresh_err_mono_ns: &mut last_refresh_err_mono_ns,
                        consec_refresh_errs: &mut consec_refresh_errs,
                        last_arc_seq: &mut last_arc_seq,
                        last_arc_eq: &mut last_arc_eq,
                        last_lt_eq: &mut last_lt_eq,
                        last_synced_arc_eq: &mut last_synced_arc_eq,
                        last_lt_confirm_mono_ns: &mut last_lt_confirm_mono_ns,
                    },
                    mono_now,
                )
                .await?;

            let refresh_due = mono_now.saturating_sub(last_acct_mono_ns)
                >= cfg.account_refresh_interval_ms.saturating_mul(1_000_000)
                && last_refresh_err_mono_ns
                    .is_none_or(|t| mono_now.saturating_sub(t) >= REFRESH_ERR_BACKOFF_NS);
            if refresh_due {
                let need_lt_eq =
                    mono_now.saturating_sub(last_lt_eq_mono_ns) >= LIGHTER_EQUITY_REST_REFRESH_NS;
                let now_ms = clock.now_unix_ms();
                match fetch_live_refresh_snapshot(
                    exec_ctx.handles,
                    exec_ctx.lighter_trading,
                    now_ms,
                    last_lt_eq,
                    need_lt_eq,
                )
                .await
                {
                    Ok(snap) => {
                        last_acct_mono_ns = mono_now;
                        last_refresh_err_mono_ns = None;
                        consec_refresh_errs = 0;
                        if snap.lt_equity_fresh {
                            last_lt_eq_mono_ns = mono_now;
                        }
                        if snap.arc_sequence_number < last_arc_seq {
                            refresh_entry_ok = false;
                            tracing::warn!(
                                snap_seq = snap.arc_sequence_number,
                                last_arc_seq,
                                "regressed Arcus account sequence during periodic refresh"
                            );
                        } else {
                            last_arc_seq = snap.arc_sequence_number;
                            last_arc_eq = snap.arc_equity_usd;
                            check_synced_daily_loss(
                                &exec_ctx,
                                &cfg,
                                snap.arc_equity_usd,
                                snap.lt_equity_usd,
                                snap.lt_equity_fresh,
                                &mut daily_loss,
                                &mut last_lt_eq,
                                &mut last_synced_arc_eq,
                                &mut last_lt_confirm_mono_ns,
                                now_ms,
                                mono_now,
                            )
                            .await?;

                            match exec_ctx.watermark_guard.accept_refresh_with_positions(
                                now_ms,
                                Some(snap.inv_arc),
                                snap.lt_pos.transaction_time,
                                !exec_ctx.active_reservations.is_empty(),
                            ) {
                                RefreshDecision::Accept { .. } => {
                                    let e_tol = flat_tol_for_step(
                                        exec_ctx.handles.constraints.entropy_step_size(),
                                    );
                                    let l_tol = flat_tol_for_step(
                                        exec_ctx.handles.constraints.lighter_step_size(),
                                    );
                                    ensure!(
                                        exec_ctx.owned.matches_account(
                                            snap.inv_arc,
                                            snap.lt_pos.position,
                                            e_tol,
                                            l_tol
                                        ),
                                        "venue net position differs from confirmed owned inventory (arcus={}, lighter={})",
                                        snap.inv_arc,
                                        snap.lt_pos.position
                                    );
                                    refresh_entry_ok = true;
                                    if let Some(sink) = exec_ctx.telemetry.as_mut() {
                                        sink.observe(clock.now_unix_ms(), snap.inv_arc, snap.lt_pos.position, snap.arc_equity_usd,
                                            snap.lt_equity_fresh.then_some(snap.lt_equity_usd), &daily_loss);
                                    }
                                    exec_ctx.handles.lighter_tracker.force_sync_position(
                                        snap.lt_pos.position.to_f64().unwrap_or(0.0),
                                    );
                                    exec_ctx.engine.reconcile_positions(
                                        snap.inv_arc,
                                        snap.lt_pos.position,
                                        now_ms,
                                        now_ms,
                                        now_ms,
                                    );
                                }
                                rejected => {
                                    refresh_entry_ok = false;
                                    tracing::warn!(
                                        ?rejected,
                                        lt_tx_time = ?snap.lt_pos.transaction_time,
                                        active_reservations = exec_ctx.active_reservations.len(),
                                        "skipping stale/unverified periodic position refresh"
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        consec_refresh_errs += 1;
                        refresh_entry_ok = false;
                        if looks_like_rate_limit_error(&format!("{err:#}")) {
                            let _ = exec_ctx.engine.budget_mut().record_rate_limit(
                                SequentialLeg::Entropy,
                                now_ms,
                                None,
                            );
                        }
                        last_refresh_err_mono_ns = Some(mono_now);
                        tracing::warn!(
                            consec_refresh_errs,
                            error = %err,
                            "account refresh error; pausing new entries"
                        );
                        ensure!(
                            consec_refresh_errs < MAX_CONSECUTIVE_REFRESH_ERRORS,
                            "max consecutive refresh errors ({consec_refresh_errs}) exceeded: {err:#}"
                        );
                    }
                }
            }

            let now_ms = clock.now_unix_ms();
            let fetched =
                match fetch_live_books(&mut shm_feed, exec_ctx.handles, &cfg, now_ms, clock).await {
                    Ok(b) => b,
                    Err(err) => {
                        tracing::warn!(error = %err, "book fetch error; holding");
                        tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
                        continue;
                    }
                };
            let (e_book, l_book) = fetched.books;
            markout_tracker.poll_and_emit(clock.now_unix_ms(), &e_book, fetched.lighter_has_source_time.then_some(&l_book), markout_path.as_ref());
            let (hb_e_bid, hb_e_ask, hb_l_bid, hb_l_ask) =
                (e_book.bid_px, e_book.ask_px, l_book.bid_px, l_book.ask_px);

            let loop_ref_px = ((hb_e_bid + hb_e_ask) / Decimal::from(2))
                .to_f64()
                .unwrap_or(0.0);
            if loop_ref_px.is_finite() && loop_ref_px > 0.0 {
                last_ref_px = loop_ref_px;
            }
            sync_portfolio_ledger(
                portfolio_ledger.as_ref(),
                exec_ctx.engine,
                loop_ref_px,
                now_ms,
            );

            let ws_entry_blocked = exec_ctx.handles.lt_ws.drain_and_gate_entry(now_ms).await;
            let lease_ok = lease.allows_new_exposure(Instant::now()) && !lease.is_faulted();
            let dl_breached = daily_loss.risk_scale() <= 0.0;
            let entry_ok = refresh_entry_ok
                && !ws_entry_blocked
                && exec_ctx.active_reservations.is_empty()
                && lease_ok;
            exec_ctx.engine.set_entry_admission_enabled(entry_ok);

            let eval_mono_ns = clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);
            let action = exec_ctx.engine.on_books_with_context(
                SequentialBooksInput {
                    now_ms,
                    mono_ns: eval_mono_ns,
                    entropy_book: &e_book,
                    lighter_book: &l_book,
                    daily_loss: &daily_loss,
                    reference_oracle_px: None,
                },
                BasisMarketContext {
                    session_regime_override: Some(live_rwa_session_regime_at(now_ms)),
                    hedge_rtt_ms: exec_ctx.gateway.take_last_hedge_rtt_ms(),
                    ..BasisMarketContext::default()
                },
            );

            match action {
                SequentialAction::Hold { .. } | SequentialAction::DispatchLeg2 { .. } => {}
                SequentialAction::HaltAndFlatten {
                    net_delta_base,
                    elapsed_ms,
                    reason,
                } => {
                    bail!(
                        "HaltAndFlatten triggered (delta={net_delta_base}, elapsed_ms={elapsed_ms}): {reason}"
                    );
                }
                SequentialAction::EmergencyReduceLeg {
                    leg,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    let cid = exec_ctx.engine.allocate_client_id(leg);
                    let req = LiveLegOrder {
                        leg,
                        client_id: &cid,
                        is_buy,
                        qty,
                        limit_price,
                        ref_px: leg_book_ref_px(leg, is_buy, &e_book, &l_book),
                        reduce_only,
                        intent_kind: if reduce_only {
                            ExecutionIntentKind::ReduceOnlyExit
                        } else {
                            ExecutionIntentKind::EmergencyHedge
                        },
                        time_in_force: OmsTimeInForce::Ioc,
                        now_ms,
                        daily_loss_breached: dl_breached,
                        dms_valid: lease_ok,
                    };
                    let (filled, avg_px, _, _) = execute_live_leg(&mut exec_ctx, &req).await?;
                    if filled > Decimal::ZERO {
                        let signed = if is_buy { filled } else { -filled };
                        let (mut inv_e, mut inv_l) =
                            (exec_ctx.engine.inv_entropy(), exec_ctx.engine.inv_lighter());
                        match leg {
                            SequentialLeg::Entropy => inv_e += signed,
                            SequentialLeg::Lighter => inv_l += signed,
                        }
                        let ts = clock.now_unix_ms();
                        markout_tracker.record_if_filled(
                            &cfg,
                            &cid,
                            leg,
                            is_buy,
                            reduce_only,
                            ts,
                            filled,
                            avg_px,
                            &e_book,
                            &l_book,
                            markout_path.as_ref(),
                        );
                        exec_ctx.engine.reconcile_positions(inv_e, inv_l, ts, ts, ts);
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            exec_ctx.engine,
                            limit_price.to_f64().unwrap_or(loop_ref_px),
                            ts,
                        );
                    }
                }
                SequentialAction::DispatchLeg1 {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force,
                    reduce_only,
                    ..
                } => {
                    let intent_kind = if reduce_only {
                        ExecutionIntentKind::ReduceOnlyExit
                    } else {
                        ExecutionIntentKind::RiskIncreasingEntry
                    };
                    let mut blocked_portfolio = false;
                    if !reduce_only
                        && let Some(ref p) = portfolio_ledger
                        && let Some(reason) = check_and_reserve_portfolio_entry(
                            p,
                            exec_ctx.engine,
                            qty,
                            limit_price,
                            (hb_e_bid + hb_e_ask) / Decimal::from(2),
                            now_ms,
                        )?
                    {
                        tracing::warn!(reason, "portfolio cap blocked entry");
                        blocked_portfolio = true;
                        let _ = exec_ctx.engine.on_leg1_terminal(SequentialLegTerminalInput {
                            now_ms,
                            mono_ns: eval_mono_ns,
                            client_id: &client_id,
                            venue_order_id: None,
                            filled_qty: Decimal::ZERO,
                            avg_fill_px: Decimal::ZERO,
                            fee_usd: 0.0,
                            status_label: reason,
                            entropy_book: &e_book,
                            lighter_book: &l_book,
                            daily_loss: &daily_loss,
                        })?;
                    }
                    if !blocked_portfolio {
                        let leg1_req = LiveLegOrder {
                            leg,
                            client_id: &client_id,
                            is_buy,
                            qty,
                            limit_price,
                            ref_px: leg_book_ref_px(leg, is_buy, &e_book, &l_book),
                            reduce_only,
                            intent_kind,
                            time_in_force,
                            now_ms,
                            daily_loss_breached: dl_breached,
                            dms_valid: lease_ok,
                        };
                        let mon = PassiveArcusMonitor {
                            shm_feed: &mut shm_feed,
                            latch: &latch,
                        };
                        let (f1, p1, oid1, st1) =
                            execute_live_leg_monitored(&mut exec_ctx, &leg1_req, Some(mon)).await?;
                        let d1_ms = clock.now_unix_ms();
                        let (pe1, pl1) = settle_markout_post_fill(
                            &mut markout_tracker,
                            &mut shm_feed,
                            exec_ctx.handles,
                            &cfg,
                            clock,
                            markout_path.as_ref(),
                            &leg1_req,
                            d1_ms,
                            f1,
                            p1,
                            (e_book, l_book),
                        )
                        .await;
                        let fee_px1 = if p1 > Decimal::ZERO { p1 } else { limit_price };
                        let fee1 =
                            estimate_leg_fee_usd(&cfg, leg, reduce_only, time_in_force, f1, fee_px1);
                        let mut next_follow =
                            exec_ctx.engine.on_leg1_terminal(SequentialLegTerminalInput {
                                now_ms: d1_ms,
                                mono_ns: clock
                                    .now_monotonic_ns()
                                    .0
                                    .saturating_sub(started_mono_ns),
                                client_id: &client_id,
                                venue_order_id: oid1.as_deref(),
                                filled_qty: f1,
                                avg_fill_px: p1,
                                fee_usd: fee1,
                                status_label: &st1,
                                entropy_book: &pe1,
                                lighter_book: &pl1,
                                daily_loss: &daily_loss,
                            })?;
                        let mut cur_books = (pe1, pl1);
                        if let SequentialAction::DispatchLeg2 {
                            leg: l2,
                            client_id: cid2,
                            is_buy: b2,
                            qty: q2,
                            limit_price: px2,
                            reduce_only: ro2,
                            ..
                        } = next_follow
                        {
                            let tif2 = OmsTimeInForce::Ioc;
                            let req2 = LiveLegOrder {
                                leg: l2,
                                client_id: &cid2,
                                is_buy: b2,
                                qty: q2,
                                limit_price: px2,
                                ref_px: leg_book_ref_px(l2, b2, &cur_books.0, &cur_books.1),
                                reduce_only: ro2,
                                intent_kind: if ro2 {
                                    ExecutionIntentKind::ReduceOnlyExit
                                } else {
                                    ExecutionIntentKind::EmergencyHedge
                                },
                                time_in_force: tif2,
                                now_ms: clock.now_unix_ms(),
                                daily_loss_breached: dl_breached,
                                dms_valid: lease_ok,
                            };
                            let (f2, p2, oid2, st2) =
                                execute_live_leg(&mut exec_ctx, &req2).await?;
                            let d2_ms = clock.now_unix_ms();
                            cur_books = settle_markout_post_fill(
                                &mut markout_tracker,
                                &mut shm_feed,
                                exec_ctx.handles,
                                &cfg,
                                clock,
                                markout_path.as_ref(),
                                &req2,
                                d2_ms,
                                f2,
                                p2,
                                cur_books,
                            )
                            .await;
                            let fee_px2 = if p2 > Decimal::ZERO { p2 } else { px2 };
                            let fee2 = estimate_leg_fee_usd(&cfg, l2, ro2, tif2, f2, fee_px2);
                            next_follow =
                                exec_ctx.engine.on_leg2_terminal(SequentialLegTerminalInput {
                                    now_ms: d2_ms,
                                    mono_ns: clock
                                        .now_monotonic_ns()
                                        .0
                                        .saturating_sub(started_mono_ns),
                                    client_id: &cid2,
                                    venue_order_id: oid2.as_deref(),
                                    filled_qty: f2,
                                    avg_fill_px: p2,
                                    fee_usd: fee2,
                                    status_label: &st2,
                                    entropy_book: &cur_books.0,
                                    lighter_book: &cur_books.1,
                                    daily_loss: &daily_loss,
                                })?;
                        }
                        let _ = drive_live_orphan_unwind(
                            &mut exec_ctx,
                            &cfg,
                            &daily_loss,
                            &mut shm_feed,
                            &mut markout_tracker,
                            markout_path.as_ref(),
                            next_follow,
                            cur_books,
                        )
                        .await?;
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            exec_ctx.engine,
                            loop_ref_px,
                            clock.now_unix_ms(),
                        );
                    }
                }
                uw @ SequentialAction::DispatchOrphanUnwind { .. } => {
                    let _ = drive_live_orphan_unwind(
                        &mut exec_ctx,
                        &cfg,
                        &daily_loss,
                        &mut shm_feed,
                        &mut markout_tracker,
                        markout_path.as_ref(),
                        uw,
                        (e_book, l_book),
                    )
                    .await?;
                    sync_portfolio_ledger(
                        portfolio_ledger.as_ref(),
                        exec_ctx.engine,
                        loop_ref_px,
                        clock.now_unix_ms(),
                    );
                }
            }

            for rec in exec_ctx.engine.drain_is_records() {
                append_is_record(cfg.is_telemetry_path.as_ref(), &rec);
            }
            let hb_mono = clock.now_monotonic_ns().0;
            if last_hb_mono_ns.is_none_or(|p| hb_mono.saturating_sub(p) >= 60_000_000_000) {
                last_hb_mono_ns = Some(hb_mono);
                emit_canary_heartbeat(
                    &cfg.hl_coin,
                    last_arc_eq,
                    last_lt_eq,
                    exec_ctx.engine.inv_entropy(),
                    exec_ctx.engine.inv_lighter(),
                    hb_e_bid,
                    hb_e_ask,
                    hb_l_bid,
                    hb_l_ask,
                    exec_ctx.handles.shm_verified,
                );
                emit_latency_histogram_summary("arcus_lighter_basis", &cfg.hl_coin, "heartbeat", exec_ctx.gateway.latency_histogram());
            }
            if let Some(sink) = exec_ctx.telemetry.as_ref() {
                flush_one_lighter_fill(
                    sink, handles.lt_ws.lighter_ws.as_ref(), clock.now_unix_ms(), false,
                );
            }
            tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    })
    .await;
    let loop_res = crate::runtime::panic_guard::override_ok_with_background_panic(
        loop_res,
        &panic_guard,
        exec_ctx
            .handles
            .arc_ws
            .as_ref()
            .and_then(|ws| ws.task_panic())
            .or_else(|| exec_ctx.handles.lt_ws.background_panic()),
    );

    markout_tracker.flush_all(markout_path.as_ref());
    let final_res = finalize_shutdown(
        &mut shm_feed,
        &mut exec_ctx,
        &cfg,
        portfolio_ledger.as_ref(),
        session_epoch,
        last_ref_px,
        loop_res,
    )
    .await;
    let telemetry = exec_ctx.telemetry.take();
    if let Some(sink) = telemetry.as_ref() {
        drain_pending_lighter_fills(sink, handles.lt_ws.lighter_ws.as_ref(), clock.now_unix_ms())
            .await;
    }
    emit_latency_histogram_summary(
        "arcus_lighter_basis",
        &cfg.hl_coin,
        "shutdown",
        gateway.latency_histogram(),
    );
    gateway.shutdown().await;
    if let Some(sink) = telemetry {
        sink.stopped().await;
    }
    final_res
}
