use super::live_exec::{
    LiveExecCtx, LiveLegOrder, cancel_and_flatten_live, check_and_reserve_portfolio_entry,
    estimate_leg_fee_usd, execute_live_leg, init_verified_portfolio_slot, portfolio_slot_id,
    shutdown_flatten_if_needed, sync_portfolio_ledger,
};
use super::preflight::run_preflight_checks;
use super::venues::{
    LighterAccountsResp, build_live_funding_clock, fetch_lighter_hourly_funding_bps,
    fetch_live_books, parse_hl_market_position, parse_lighter_equity,
};
use super::{
    ShmBookFeed, append_is_record, can_write_clean_shutdown, check_kill_switch, load_config,
};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::hyperliquid::aggregate_multi_dex_equity;
use crate::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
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
    let mut last_refresh_mono_ns = started_mono_ns;
    let refresh_interval_ns =
        u64::try_from(Duration::from_millis(cfg.account_refresh_interval_ms).as_nanos())
            .unwrap_or(u64::MAX);
    let mut cached_hl_market = handles.hl_market.clone();
    let mut cached_lt_funding_bps: Option<f64> = fetch_lighter_hourly_funding_bps(
        &handles.http,
        handles.lighter_domain.rest_url(),
        cfg.lighter_market_id,
    )
    .await
    .ok()
    .flatten();
    let mut last_lt_funding_ok_ms: u64 = if cached_lt_funding_bps.is_some() {
        clock.now_unix_ms()
    } else {
        0
    };
    let max_funding_stale_ms = cfg
        .account_refresh_interval_ms
        .saturating_mul(5)
        .max(300_000);

    let latch = ShutdownLatch::new();
    let _sig_task = latch.install_signal_handlers()?;
    let exposure_ledger = default_live_exposure_ledger();
    let mut active_reservations: HashMap<String, super::reconcile::TrackedReservation> =
        HashMap::new();
    let mut watermark_guard = super::reconcile_watermark::VenuePositionWatermarkGuard::default();

    let mut exec_ctx = LiveExecCtx {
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

    let loop_res: Result<()> = async {
        loop {
            if latch.is_triggered() {
                let now_ms = clock.now_unix_ms();
                let outcome = shutdown_flatten_if_needed(
                    &mut shm_feed,
                    &mut exec_ctx,
                    &cfg,
                    portfolio_ledger.as_ref(),
                    &cached_hl_market,
                    now_ms,
                )
                .await;
                if can_write_clean_shutdown(
                    exec_ctx.engine.inv_entropy(),
                    exec_ctx.engine.inv_lighter(),
                    exec_ctx.engine.oms().active_order_count() + exec_ctx.active_reservations.len(),
                    Some(&outcome),
                ) {
                    exec_ctx
                        .journal
                        .append(&ExecutionJournalRecord::CleanShutdown {
                            session_epoch,
                            journal_ns: JournalNs(clock.now_unix_ns()),
                        })?;
                    eprintln!("{}", json!({"mode": "canary", "event": "clean_shutdown"}));
                    return Ok(());
                }
                bail!(
                    "shutdown with unverified residual inventory or incomplete flatten: {:?}",
                    outcome
                );
            }

            let now_ms = clock.now_unix_ms();
            if let Some(ks_path) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
                let outcome = shutdown_flatten_if_needed(
                    &mut shm_feed,
                    &mut exec_ctx,
                    &cfg,
                    portfolio_ledger.as_ref(),
                    &cached_hl_market,
                    now_ms,
                )
                .await;
                let clean_flat_verified = can_write_clean_shutdown(
                    exec_ctx.engine.inv_entropy(),
                    exec_ctx.engine.inv_lighter(),
                    exec_ctx.engine.oms().active_order_count() + exec_ctx.active_reservations.len(),
                    Some(&outcome),
                );
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary",
                        "event": "kill_switch_triggered",
                        "path": ks_path.display().to_string(),
                        "clean_flat_verified": clean_flat_verified,
                        "cancel_errors": outcome.cancel_errors,
                        "flatten_errors": outcome.flatten_errors,
                        "residual_non_flat": outcome.residual_non_flat,
                    })
                );
                bail!(
                    "kill switch file detected (clean_flat_verified={clean_flat_verified}): {}",
                    ks_path.display()
                );
            }

            let now_mono_ns = clock.now_monotonic_ns().0;
            if now_mono_ns.saturating_sub(last_refresh_mono_ns) >= refresh_interval_ns {
                let (hl_mkts, core_st, dex_st, lt_pos) = tokio::try_join!(
                    exec_ctx
                        .handles
                        .hl_info
                        .perpetual_markets(Some(&cfg.hl_dex)),
                    exec_ctx
                        .handles
                        .hl_info
                        .account_state(&exec_ctx.handles.hl_account),
                    exec_ctx
                        .handles
                        .hl_info
                        .account_state_for_dex(&exec_ctx.handles.hl_account, &cfg.hl_dex),
                    exec_ctx.lighter_trading.position_evidence(),
                )?;
                let maybe_mkt = hl_mkts.into_iter().find(|m| m.asset.name == cfg.hl_coin);
                if let Some(ref m) = maybe_mkt {
                    cached_hl_market = m.clone();
                }
                exec_ctx
                    .engine
                    .update_entropy_market_policy(maybe_mkt.as_ref());

                let inv_e = parse_hl_market_position(&dex_st, &cfg.hl_coin)?;
                let inv_l = lt_pos.position;
                match exec_ctx.watermark_guard.accept_periodic_refresh(
                    dex_st.time,
                    lt_pos.transaction_time,
                    !exec_ctx.active_reservations.is_empty(),
                ) {
                    super::reconcile_watermark::RefreshDecision::Accept {
                        entropy_ms,
                        lighter_tx_time,
                    } => {
                        exec_ctx
                            .handles
                            .lighter_tracker
                            .force_sync_position(inv_l.to_f64().unwrap_or(0.0));
                        exec_ctx.engine.reconcile_positions(
                            inv_e,
                            inv_l,
                            entropy_ms,
                            lighter_tx_time,
                            now_ms,
                        );
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            exec_ctx.engine,
                            cached_hl_market.oracle_price.to_f64().unwrap_or(0.0),
                            now_ms,
                        );
                    }
                    rejected => {
                        tracing::warn!(
                            ?rejected,
                            hl_time = dex_st.time,
                            lt_tx_time = ?lt_pos.transaction_time,
                            active_reservations = exec_ctx.active_reservations.len(),
                            "skipping stale/unverified periodic position refresh to protect confirmed watermark"
                        );
                    }
                }

                let hl_eq = aggregate_multi_dex_equity(&core_st, &[(&cfg.hl_dex, &dex_st)])?
                    .to_f64()
                    .unwrap_or(0.0);
                let lt_acct_url = format!(
                    "{}/api/v1/account?by=index&value={}",
                    exec_ctx.handles.lighter_domain.rest_url(),
                    exec_ctx.handles.lighter_creds.account_index()
                );
                let lt_acct: LighterAccountsResp = exec_ctx
                    .handles
                    .http
                    .get(lt_acct_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let lt_eq = lt_acct
                    .accounts
                    .into_iter()
                    .find(|a| a.index == exec_ctx.handles.lighter_creds.account_index())
                    .map(|a| parse_lighter_equity(&a))
                    .transpose()?
                    .unwrap_or(0.0);
                daily_loss.check(hl_eq + lt_eq, utc_day_now())?;
                match fetch_lighter_hourly_funding_bps(
                    &exec_ctx.handles.http,
                    exec_ctx.handles.lighter_domain.rest_url(),
                    cfg.lighter_market_id,
                )
                .await
                {
                    Ok(Some(rate_bps)) => {
                        cached_lt_funding_bps = Some(rate_bps);
                        last_lt_funding_ok_ms = now_ms;
                    }
                    Ok(None) | Err(_) => {
                        if now_ms.saturating_sub(last_lt_funding_ok_ms) > max_funding_stale_ms {
                            cached_lt_funding_bps = None;
                        }
                    }
                }
                last_refresh_mono_ns = clock.now_monotonic_ns().0;
            }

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
                    let outcome =
                        cancel_and_flatten_live(&mut exec_ctx, &cfg, &e_book, &l_book, now_ms)
                            .await;
                    sync_portfolio_ledger(
                        portfolio_ledger.as_ref(),
                        exec_ctx.engine,
                        loop_ref_px,
                        clock.now_unix_ms(),
                    );
                    bail!("HaltAndFlatten triggered ({reason}): {:?}", outcome);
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
                    ..
                } => {
                    let tif = aleph_exec::OmsTimeInForce::Ioc;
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
                        let (filled_qty, avg_px, oid_opt, status_lbl) =
                            execute_live_leg(&mut exec_ctx, &req).await?;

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
                        let leg1_fee_usd =
                            estimate_leg_fee_usd(&cfg, leg, reduce_only, filled_qty, avg_px);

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
                            let leg2_fee_usd = estimate_leg_fee_usd(&cfg, leg2, ro2, f2, p2);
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
                                let uw_fee =
                                    estimate_leg_fee_usd(&cfg, uw_leg, uw_ro, uw_filled, uw_avg_px);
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
                    let uw_fee = estimate_leg_fee_usd(&cfg, leg, reduce_only, uw_filled, uw_avg_px);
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

            tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
        }
    }
    .await;

    if let Err(err) = &loop_res {
        let _ = exec_ctx
            .journal
            .append(&ExecutionJournalRecord::ShutdownUnverified {
                session_epoch,
                reason: err.to_string(),
                unresolved_count: exec_ctx.engine.oms().active_order_count()
                    + exec_ctx.active_reservations.len(),
                journal_ns: JournalNs(clock.now_unix_ns()),
                positions: Some(exec_ctx.engine.position_audit()),
            });
    }
    gateway.shutdown().await;
    loop_res
}
