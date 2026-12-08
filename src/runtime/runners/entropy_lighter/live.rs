use super::live_exec::{
    LiveExecCtx, LiveLegOrder, check_and_reserve_portfolio_entry, estimate_leg_fee_usd,
    execute_live_leg, execute_live_leg_monitored, flat_tol_for_step, init_verified_portfolio_slot,
    portfolio_slot_id, sync_portfolio_ledger,
};
use super::passive_entry::PassiveEntryMonitor;
use super::preflight::run_preflight_checks;
use super::shutdown::{LiveLoopExit, finalize_live_shutdown};
use super::venues::{
    build_live_funding_clock, fetch_live_books, fetch_live_refresh_snapshot,
    parse_hl_market_position,
};
use super::{ShmBookFeed, append_is_record, check_kill_switch, load_config};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::execution::journal::ExecutionJournal;
use crate::order_budget::{SharedPortfolioGrossLedger, looks_like_rate_limit_error};
use crate::runtime::app_harness::{
    ProcessLockGuard, ShutdownLatch, lock_current_memory, pin_current_thread_core,
};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp, LiveVenueGateway};
use crate::strategy::basis_core::BasisMarketContext;
use crate::strategy::sequential_basis::{
    SequentialAction, SequentialBasisEngine, SequentialBooksInput, SequentialLeg,
    SequentialLegTerminalInput,
};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{ExecutionIntentKind, GatewayError, ReconcileSnapshot};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MARKET_META_REFRESH_NS: u64 = 30_000_000_000;
const FUNDING_REFRESH_NS: u64 = 60_000_000_000;
const LIGHTER_EQUITY_REST_REFRESH_NS: u64 = 60_000_000_000;
const REFRESH_ERR_BACKOFF_NS: u64 = 5_000_000_000;
const MAX_CONSECUTIVE_REFRESH_ERRORS: u32 = 10;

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
    let cfg = load_config(config_path)?;
    let lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&lock_path)?;
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in live runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in live runner");
    }

    let (handles, _report) = run_preflight_checks(&cfg, env_path, true, clock).await?;
    if let Some(ref warn) = handles.l1_isolation.warning {
        eprintln!(
            "{}",
            json!({"mode": "canary_warn", "event": "l1_isolation_notice", "warning": warn})
        );
    }
    let lighter_trading = handles
        .lighter_trading
        .as_ref()
        .context("missing LighterTrading handle in live mode")?;

    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let session_epoch = journal.session_epoch();
    let start_eq = handles.hl_equity_usd + handles.lighter_equity_usd;
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        start_eq,
        utc_day_now(),
    )?;
    daily_loss.check(start_eq, utc_day_now())?;

    let mut engine = SequentialBasisEngine::new(
        cfg.clone(),
        handles.constraints,
        handles.hl_market.asset_id,
        session_epoch,
    )?;
    engine.use_live_cloid_namespace();
    engine.update_entropy_market_policy(Some(&handles.hl_market));
    journal.append(&engine.session_start_journal_record(session_epoch, clock.now_unix_ns()))?;

    let portfolio_ledger = match (
        &cfg.portfolio_cap.ledger_path,
        cfg.portfolio_cap.max_gross_notional_usd,
    ) {
        (Some(path), Some(cap_usd)) => {
            let ledger = SharedPortfolioGrossLedger::open(path)?;
            let slot_id = portfolio_slot_id(&cfg);
            init_verified_portfolio_slot(
                &ledger,
                &slot_id,
                handles.flat_start_verified,
                clock.now_unix_ms(),
            )?;
            Some((ledger, slot_id, cap_usd))
        }
        _ => None,
    };

    let gateway = LiveVenueGateway::http_only(
        VenueId::ENTROPY,
        *clock,
        Arc::new(NoopLiveGatewayBackend {
            venue_id: VenueId::ENTROPY,
            clock: *clock,
        }),
    )?;

    let mut shm_feed = ShmBookFeed::open_required(&cfg)?;
    let started_mono_ns = clock.now_monotonic_ns().0;
    let refresh_interval_ns =
        u64::try_from(Duration::from_millis(cfg.account_refresh_interval_ms).as_nanos())
            .unwrap_or(u64::MAX);
    let mut next_refresh_mono_ns = started_mono_ns.saturating_add(refresh_interval_ns);
    let mut last_market_meta_mono_ns = started_mono_ns;
    let mut last_funding_fetch_mono_ns = started_mono_ns;
    let mut last_lt_equity_rest_mono_ns = started_mono_ns;
    let mut consecutive_refresh_errors: u32 = 0;
    let mut last_hl_eq = handles.hl_equity_usd;
    let mut last_lt_eq = handles.lighter_equity_usd;
    let mut last_heartbeat_mono_ns: Option<u64> = None;
    let mut cached_hl_market = handles.hl_market.clone();
    let mut cached_lt_funding_bps: Option<f64> =
        super::ws_state::fetch_lighter_funding_waf_aware(&handles, clock.now_unix_ms()).await;
    let mut last_lt_funding_ok_ms = cached_lt_funding_bps.map_or(0, |_| clock.now_unix_ms());
    let max_funding_stale_ms = cfg
        .account_refresh_interval_ms
        .saturating_mul(5)
        .max(300_000);

    let latch = ShutdownLatch::new();
    let _sig_task = latch.install_signal_handlers()?;
    let exposure_ledger = default_live_exposure_ledger();
    let mut active_reservations: HashMap<String, super::reconcile::TrackedReservation> =
        HashMap::new();
    let mut watermark_guard = super::reconcile_watermark::VenuePositionWatermarkGuard::seeded(
        handles.hl_initial_time_ms,
        handles.lighter_transaction_time,
    )
    .with_entropy_lot_size(handles.constraints.entropy_step_size());

    let mut exec_ctx = LiveExecCtx {
        owned: Default::default(),
        handles: &handles,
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

    if cfg.ws_first_execution {
        let ws_ready = exec_ctx
            .handles
            .ws
            .wait_for_lighter_ws_ready(Duration::from_secs(5), clock)
            .await;
        tracing::info!(ws_ready, "initial Lighter WS readiness check complete");
    }

    let mut refresh_entry_ok = true;
    let loop_res: Result<LiveLoopExit> = async {
        loop {
            if latch.is_triggered() {
                return Ok(LiveLoopExit::SignalShutdown);
            }

            let now_ms = clock.now_unix_ms();
            let ws_entry_blocked = exec_ctx.handles.ws.drain_and_gate_entry(now_ms).await;
            if let Some(ks_path) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
                return Ok(LiveLoopExit::KillSwitch(ks_path));
            }

            let now_mono_ns = clock.now_monotonic_ns().0;
            if now_mono_ns >= next_refresh_mono_ns {
                if now_mono_ns.saturating_sub(last_market_meta_mono_ns) >= MARKET_META_REFRESH_NS {
                    last_market_meta_mono_ns = now_mono_ns;
                    match exec_ctx
                        .handles
                        .hl_info
                        .perpetual_markets(Some(&cfg.hl_dex))
                        .await
                    {
                        Ok(hl_mkts) => {
                            let maybe_mkt = hl_mkts.into_iter().find(|m| m.asset.name == cfg.hl_coin);
                            if let Some(ref m) = maybe_mkt {
                                cached_hl_market = m.clone();
                            }
                            exec_ctx
                                .engine
                                .update_entropy_market_policy(maybe_mkt.as_ref());
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "periodic HL perpetual_markets refresh failed; keeping cached policy");
                        }
                    }
                }
                if !exec_ctx.handles.ws.waf_breaker.is_tripped()
                    && now_mono_ns.saturating_sub(last_funding_fetch_mono_ns) >= FUNDING_REFRESH_NS
                {
                    last_funding_fetch_mono_ns = now_mono_ns;
                    if let Some(rate_bps) =
                        super::ws_state::fetch_lighter_funding_waf_aware(exec_ctx.handles, now_ms)
                            .await
                    {
                        cached_lt_funding_bps = Some(rate_bps);
                        last_lt_funding_ok_ms = now_ms;
                    } else if now_ms.saturating_sub(last_lt_funding_ok_ms) > max_funding_stale_ms {
                        cached_lt_funding_bps = None;
                    }
                }
                let refresh_lt_equity_rest = exec_ctx.handles.ws.lighter_ws.is_none()
                    || now_mono_ns.saturating_sub(last_lt_equity_rest_mono_ns)
                        >= LIGHTER_EQUITY_REST_REFRESH_NS;
                if refresh_lt_equity_rest {
                    last_lt_equity_rest_mono_ns = now_mono_ns;
                }
                match fetch_live_refresh_snapshot(
                    exec_ctx.handles,
                    exec_ctx.lighter_trading,
                    now_ms,
                    last_lt_eq,
                    refresh_lt_equity_rest,
                )
                .await
                {
                    Ok(snap) => {
                        consecutive_refresh_errors = 0;
                        next_refresh_mono_ns = clock
                            .now_monotonic_ns()
                            .0
                            .saturating_add(refresh_interval_ns);
                        let inv_e = parse_hl_market_position(&snap.dex_state, &cfg.hl_coin)?;
                        let inv_l = snap.lt_pos.position;
                        match exec_ctx.watermark_guard.accept_refresh_with_positions(
                            snap.dex_state.time,
                            Some(inv_e),
                            snap.lt_pos.transaction_time,
                            !exec_ctx.active_reservations.is_empty(),
                        ) {
                            super::reconcile_watermark::RefreshDecision::Accept { .. } => {
                                let e_tol = flat_tol_for_step(
                                    exec_ctx.handles.constraints.entropy_step_size(),
                                );
                                let l_tol = flat_tol_for_step(
                                    exec_ctx.handles.constraints.lighter_step_size(),
                                );
                                anyhow::ensure!(
                                    exec_ctx.owned.matches_account(inv_e, inv_l, e_tol, l_tol),
                                    "venue net position differs from locally confirmed inventory; halting entries"
                                );
                                refresh_entry_ok = true;
                                exec_ctx
                                    .handles
                                    .lighter_tracker
                                    .force_sync_position(inv_l.to_f64().unwrap_or(0.0));
                                // Always pass local monotonic-aligned `now_ms` so server clocks never lock dual_refresh_ok.
                                exec_ctx
                                    .engine
                                    .reconcile_positions(inv_e, inv_l, now_ms, now_ms, now_ms);
                                sync_portfolio_ledger(
                                    portfolio_ledger.as_ref(),
                                    exec_ctx.engine,
                                    cached_hl_market.oracle_price.to_f64().unwrap_or(0.0),
                                    now_ms,
                                );
                            }
                            rejected => {
                                refresh_entry_ok = false;
                                tracing::warn!(
                                    ?rejected,
                                    hl_time = snap.dex_state.time,
                                    lt_tx_time = ?snap.lt_pos.transaction_time,
                                    active_reservations = exec_ctx.active_reservations.len(),
                                    "skipping stale/unverified periodic position refresh to protect confirmed watermark"
                                );
                            }
                        }
                        daily_loss.check(
                            snap.hl_equity_usd + snap.lt_equity_usd,
                            utc_day_now(),
                        )?;
                        last_hl_eq = snap.hl_equity_usd;
                        last_lt_eq = snap.lt_equity_usd;
                    }
                    Err(err) => {
                        consecutive_refresh_errors += 1;
                        refresh_entry_ok = false;
                        let err_msg = format!("{err:#}");
                        if looks_like_rate_limit_error(&err_msg) {
                            let _ = exec_ctx.engine.budget_mut().record_rate_limit(
                                SequentialLeg::Entropy,
                                now_ms,
                                None,
                            );
                        }
                        next_refresh_mono_ns = clock
                            .now_monotonic_ns()
                            .0
                            .saturating_add(REFRESH_ERR_BACKOFF_NS);
                        tracing::warn!(
                            error = %err,
                            consecutive_refresh_errors,
                            "periodic account refresh failed; pausing entries and backing off 5s"
                        );
                        anyhow::ensure!(
                            consecutive_refresh_errors < MAX_CONSECUTIVE_REFRESH_ERRORS,
                            "periodic account refresh failed {consecutive_refresh_errors} consecutive times: {err:#}"
                        );
                    }
                }
            }

            exec_ctx
                .engine
                .set_entry_admission_enabled(refresh_entry_ok && !ws_entry_blocked);

            let (e_book, l_book) = fetch_live_books(
                &mut shm_feed,
                exec_ctx.handles,
                &cfg,
                clock.now_unix_ms(),
                clock,
            )
            .await?;
            let loop_ref_px = ((e_book.bid_px + e_book.ask_px) * Decimal::new(5, 1))
                .to_f64()
                .unwrap_or_else(|| cached_hl_market.oracle_price.to_f64().unwrap_or(0.0));
            let (hb_e_bid, hb_e_ask, hb_l_bid, hb_l_ask) =
                (e_book.bid_px, e_book.ask_px, l_book.bid_px, l_book.ask_px);
            let eval_now_ms = clock.now_unix_ms();
            let eval_mono_ns = clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);

            let lt_bps_fresh = cached_lt_funding_bps.filter(|_| {
                last_lt_funding_ok_ms > 0
                    && eval_now_ms.saturating_sub(last_lt_funding_ok_ms) <= max_funding_stale_ms
            });
            let live_funding_clock = build_live_funding_clock(
                eval_now_ms,
                cached_hl_market.hourly_funding,
                lt_bps_fresh,
            );
            let action = exec_ctx.engine.on_books_with_context(
                SequentialBooksInput {
                    now_ms: eval_now_ms,
                    mono_ns: eval_mono_ns,
                    entropy_book: &e_book,
                    lighter_book: &l_book,
                    daily_loss: &daily_loss,
                    reference_oracle_px: Some(cached_hl_market.oracle_price),
                },
                BasisMarketContext {
                    funding_clock: live_funding_clock,
                    ..BasisMarketContext::default()
                },
            );

            match action {
                SequentialAction::Hold { .. } => {}
                SequentialAction::HaltAndFlatten { reason, .. } => {
                    bail!("HaltAndFlatten triggered ({reason})");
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
                        reduce_only,
                        intent_kind: if reduce_only {
                            ExecutionIntentKind::ReduceOnlyExit
                        } else {
                            ExecutionIntentKind::EmergencyHedge
                        },
                        time_in_force: aleph_exec::OmsTimeInForce::Ioc,
                        now_ms,
                    };
                    let (filled, _, _, _) = execute_live_leg(&mut exec_ctx, &req).await?;
                    if filled > Decimal::ZERO {
                        let signed = if is_buy { filled } else { -filled };
                        let (mut inv_e, mut inv_l) =
                            (exec_ctx.engine.inv_entropy(), exec_ctx.engine.inv_lighter());
                        match leg {
                            SequentialLeg::Entropy => inv_e += signed,
                            SequentialLeg::Lighter => inv_l += signed,
                        }
                        let ts = clock.now_unix_ms();
                        exec_ctx
                            .engine
                            .reconcile_positions(inv_e, inv_l, ts, ts, ts);
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            exec_ctx.engine,
                            limit_price.to_f64().unwrap_or(0.0),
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
                    reduce_only,
                    time_in_force: tif,
                    ..
                } => {
                    let is_orphan = false;
                    let mut blocked_by_portfolio_cap = false;
                    if !reduce_only
                        && !is_orphan
                        && let Some(portfolio) = &portfolio_ledger
                        && let Some(block_reason) = check_and_reserve_portfolio_entry(
                            portfolio,
                            exec_ctx.engine,
                            qty,
                            limit_price,
                            cached_hl_market.oracle_price,
                            eval_now_ms,
                        )?
                    {
                        blocked_by_portfolio_cap = true;
                        let _ = exec_ctx
                            .engine
                            .on_leg1_terminal(SequentialLegTerminalInput {
                                now_ms: eval_now_ms,
                                mono_ns: eval_mono_ns,
                                client_id: &client_id,
                                venue_order_id: None,
                                filled_qty: Decimal::ZERO,
                                avg_fill_px: Decimal::ZERO,
                                fee_usd: 0.0,
                                status_label: block_reason,
                                entropy_book: &e_book,
                                lighter_book: &l_book,
                                daily_loss: &daily_loss,
                            })?;
                    }
                    if !blocked_by_portfolio_cap {
                        let req = LiveLegOrder {
                            leg,
                            client_id: &client_id,
                            is_buy,
                            qty,
                            limit_price,
                            reduce_only,
                            intent_kind: if reduce_only {
                                ExecutionIntentKind::ReduceOnlyExit
                            } else {
                                ExecutionIntentKind::RiskIncreasingEntry
                            },
                            time_in_force: tif,
                            now_ms: eval_now_ms,
                        };
                        let monitor = PassiveEntryMonitor { shm_feed: &mut shm_feed, latch: &latch };
                        let (filled_qty, avg_px, oid_opt, status_lbl) =
                            execute_live_leg_monitored(&mut exec_ctx, &req, Some(monitor)).await?;

                        let leg1_done_ms = clock.now_unix_ms();
                        let (post_e_book, post_l_book) = fetch_live_books(
                            &mut shm_feed,
                            exec_ctx.handles,
                            &cfg,
                            leg1_done_ms,
                            clock,
                        )
                        .await
                        .unwrap_or((e_book, l_book));
                        let leg1_fee_px = if avg_px > Decimal::ZERO {
                            avg_px
                        } else {
                            req.limit_price
                        };
                        let leg1_fee_usd =
                            estimate_leg_fee_usd(&cfg, leg, reduce_only, tif, filled_qty, leg1_fee_px);

                        let leg1_mono_ns =
                            clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);
                        let leg1_term = SequentialLegTerminalInput {
                            now_ms: leg1_done_ms,
                            mono_ns: leg1_mono_ns,
                            client_id: &client_id,
                            venue_order_id: oid_opt.as_deref(),
                            filled_qty,
                            avg_fill_px: avg_px,
                            fee_usd: leg1_fee_usd,
                            status_label: &status_lbl,
                            entropy_book: &post_e_book,
                            lighter_book: &post_l_book,
                            daily_loss: &daily_loss,
                        };
                        let next_act = if is_orphan {
                            exec_ctx.engine.on_orphan_unwind_terminal(leg1_term)?
                        } else {
                            exec_ctx.engine.on_leg1_terminal(leg1_term)?
                        };

                        if let SequentialAction::DispatchLeg2 {
                            leg: leg2,
                            client_id: cid2,
                            is_buy: buy2,
                            qty: qty2,
                            limit_price: px2,
                            reduce_only: ro2,
                            ..
                        } = next_act
                        {
                            let req2 = LiveLegOrder {
                                leg: leg2,
                                client_id: &cid2,
                                is_buy: buy2,
                                qty: qty2,
                                limit_price: px2,
                                reduce_only: ro2,
                                intent_kind: if ro2 {
                                    ExecutionIntentKind::ReduceOnlyExit
                                } else {
                                    ExecutionIntentKind::EmergencyHedge
                                },
                                time_in_force: aleph_exec::OmsTimeInForce::Ioc,
                                now_ms: clock.now_unix_ms(),
                            };
                            let (f2, p2, oid2, st2) =
                                execute_live_leg(&mut exec_ctx, &req2).await?;
                            let leg2_done_ms = clock.now_unix_ms();
                            let (post2_e_book, post2_l_book) = fetch_live_books(
                                &mut shm_feed,
                                exec_ctx.handles,
                                &cfg,
                                leg2_done_ms,
                                clock,
                            )
                            .await
                            .unwrap_or((post_e_book, post_l_book));
                            let leg2_fee_px = if p2 > Decimal::ZERO {
                                p2
                            } else {
                                req2.limit_price
                            };
                            let leg2_fee_usd =
                                estimate_leg_fee_usd(&cfg, leg2, ro2, req2.time_in_force, f2, leg2_fee_px);
                            let leg2_mono_ns =
                                clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);
                            let mut follow_act =
                                exec_ctx
                                    .engine
                                    .on_leg2_terminal(SequentialLegTerminalInput {
                                        now_ms: leg2_done_ms,
                                        mono_ns: leg2_mono_ns,
                                        client_id: &cid2,
                                        venue_order_id: oid2.as_deref(),
                                        filled_qty: f2,
                                        avg_fill_px: p2,
                                        fee_usd: leg2_fee_usd,
                                        status_label: &st2,
                                        entropy_book: &post2_e_book,
                                        lighter_book: &post2_l_book,
                                        daily_loss: &daily_loss,
                                    })?;
                            let mut cur_e_book = post2_e_book;
                            let mut cur_l_book = post2_l_book;
                            for _ in 0..=cfg.orphan_unwind.max_retries + 1 {
                                let SequentialAction::DispatchOrphanUnwind {
                                    leg: uw_leg,
                                    client_id: uw_cid,
                                    is_buy: uw_buy,
                                    qty: uw_qty,
                                    limit_price: uw_px,
                                    time_in_force: uw_tif,
                                    reduce_only: uw_ro,
                                    ..
                                } = follow_act
                                else {
                                    break;
                                };
                                let uw_req = LiveLegOrder {
                                    leg: uw_leg,
                                    client_id: &uw_cid,
                                    is_buy: uw_buy,
                                    qty: uw_qty,
                                    limit_price: uw_px,
                                    reduce_only: uw_ro,
                                    intent_kind: if uw_ro {
                                        ExecutionIntentKind::ReduceOnlyExit
                                    } else {
                                        ExecutionIntentKind::EmergencyHedge
                                    },
                                    time_in_force: uw_tif,
                                    now_ms: clock.now_unix_ms(),
                                };
                                let (uw_filled, uw_avg_px, uw_oid, uw_status) =
                                    execute_live_leg(&mut exec_ctx, &uw_req).await?;
                                let uw_done_ms = clock.now_unix_ms();
                                (cur_e_book, cur_l_book) = fetch_live_books(
                                    &mut shm_feed,
                                    exec_ctx.handles,
                                    &cfg,
                                    uw_done_ms,
                                    clock,
                                )
                                .await
                                .unwrap_or((cur_e_book, cur_l_book));
                                let uw_fee_px = if uw_avg_px > Decimal::ZERO {
                                    uw_avg_px
                                } else {
                                    uw_req.limit_price
                                };
                                let uw_fee = estimate_leg_fee_usd(
                                    &cfg, uw_leg, uw_ro, uw_tif, uw_filled, uw_fee_px,
                                );
                                let uw_mono_ns =
                                    clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);
                                follow_act = exec_ctx.engine.on_orphan_unwind_terminal(
                                    SequentialLegTerminalInput {
                                        now_ms: uw_done_ms,
                                        mono_ns: uw_mono_ns,
                                        client_id: &uw_cid,
                                        venue_order_id: uw_oid.as_deref(),
                                        filled_qty: uw_filled,
                                        avg_fill_px: uw_avg_px,
                                        fee_usd: uw_fee,
                                        status_label: &uw_status,
                                        entropy_book: &cur_e_book,
                                        lighter_book: &cur_l_book,
                                        daily_loss: &daily_loss,
                                    },
                                )?;
                            }
                        }
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            exec_ctx.engine,
                            loop_ref_px,
                            clock.now_unix_ms(),
                        );
                    }
                }
                SequentialAction::DispatchOrphanUnwind {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force,
                    reduce_only,
                    ..
                } => {
                    let uw_req = LiveLegOrder {
                        leg,
                        client_id: &client_id,
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        intent_kind: if reduce_only {
                            ExecutionIntentKind::ReduceOnlyExit
                        } else {
                            ExecutionIntentKind::EmergencyHedge
                        },
                        time_in_force,
                        now_ms: eval_now_ms,
                    };
                    let (uw_filled, uw_avg_px, uw_oid, uw_status) =
                        execute_live_leg(&mut exec_ctx, &uw_req).await?;
                    let uw_done_ms = clock.now_unix_ms();
                    let (post_e_book, post_l_book) =
                        fetch_live_books(&mut shm_feed, exec_ctx.handles, &cfg, uw_done_ms, clock)
                            .await
                            .unwrap_or((e_book, l_book));
                    let uw_fee_px = if uw_avg_px > Decimal::ZERO {
                        uw_avg_px
                    } else {
                        uw_req.limit_price
                    };
                    let uw_fee = estimate_leg_fee_usd(&cfg, leg, reduce_only, time_in_force, uw_filled, uw_fee_px);
                    let uw_mono_ns = clock.now_monotonic_ns().0.saturating_sub(started_mono_ns);
                    let _ =
                        exec_ctx
                            .engine
                            .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                                now_ms: uw_done_ms,
                                mono_ns: uw_mono_ns,
                                client_id: &client_id,
                                venue_order_id: uw_oid.as_deref(),
                                filled_qty: uw_filled,
                                avg_fill_px: uw_avg_px,
                                fee_usd: uw_fee,
                                status_label: &uw_status,
                                entropy_book: &post_e_book,
                                lighter_book: &post_l_book,
                                daily_loss: &daily_loss,
                            })?;
                }
                SequentialAction::DispatchLeg2 { .. } => {}
            }

            for rec in exec_ctx.engine.drain_is_records() {
                append_is_record(cfg.is_telemetry_path.as_ref(), &rec);
            }

            let hb_mono_ns = clock.now_monotonic_ns().0;
            if last_heartbeat_mono_ns
                .is_none_or(|prev| hb_mono_ns.saturating_sub(prev) >= 60_000_000_000)
            {
                last_heartbeat_mono_ns = Some(hb_mono_ns);
                tracing::info!(
                    hl_coin = %cfg.hl_coin,
                    hl_eq = last_hl_eq,
                    lt_eq = last_lt_eq,
                    inv_entropy = %exec_ctx.engine.inv_entropy(),
                    inv_lighter = %exec_ctx.engine.inv_lighter(),
                    e_bid = %hb_e_bid,
                    e_ask = %hb_e_ask,
                    l_bid = %hb_l_bid,
                    l_ask = %hb_l_ask,
                    shm_verified = exec_ctx.handles.shm_verified,
                    "live canary heartbeat"
                );
            }

            tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    }
    .await;

    let exit_reason = match loop_res {
        Ok(exit) => exit,
        Err(err) => LiveLoopExit::AbnormalError(err),
    };
    let final_res = finalize_live_shutdown(
        &mut shm_feed,
        &mut exec_ctx,
        &cfg,
        portfolio_ledger.as_ref(),
        &cached_hl_market,
        session_epoch,
        exit_reason,
    )
    .await;
    gateway.shutdown().await;
    final_res
}
