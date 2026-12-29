use super::reconcile::{
    FlattenReceipt, ShutdownFills, no_private_updates, quiet_snapshot, resolve_missing,
    resolve_terminal, resolve_tracked_cois_at_shutdown, shutdown_position,
};
use super::*;

pub(super) async fn dispatch_command(
    cmd: OmsCommand,
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    budget: &mut LighterStandardBudget,
    journal: &mut SessionJournal<'_>,
    clock: &impl Clock,
) -> Result<()> {
    let now_ms = clock.now_unix_ms();
    match cmd {
        OmsCommand::CancelOrder {
            coi,
            order_index,
            reason,
            ..
        } => {
            let decision = budget.try_admit_and_record_tx(
                now_ms,
                OrderIntentClass::Cancel,
                LighterTxType::CancelOrder,
                1,
            )?;
            if !decision.is_allowed() {
                oms.defer_cancel_retry(coi, now_ms.saturating_add(CANCEL_RETRY_BACKOFF_MS));
                return Ok(());
            }
            oms.record_cancel_pending(coi, now_ms);
            match api.cancel_order(coi, order_index, now_ms).await {
                CancelOutcome::Submitted => {
                    budget.record_success();
                }
                CancelOutcome::AlreadyTerminal {
                    status,
                    filled_qty,
                    avg_price,
                } => {
                    let post_drain = api.drain_private(now_ms).await;
                    apply_drained_fills(&post_drain, cfg, oms, journal, now_ms)?;
                    resolve_terminal(
                        oms,
                        journal,
                        coi,
                        order_index,
                        now_ms,
                        status,
                        (filled_qty, avg_price),
                    )?;
                }
                CancelOutcome::RateLimited {
                    retry_after_ms,
                    message,
                } => {
                    let _ = budget.record_rate_limit(now_ms, Some(retry_after_ms));
                    oms.revert_cancel_pending_to_active(
                        coi,
                        order_index,
                        now_ms.saturating_add(retry_after_ms.max(CANCEL_RETRY_BACKOFF_MS)),
                    );
                    tracing::warn!(
                        coi,
                        reason,
                        retry_after_ms,
                        %message,
                        "cancel rate limited; reverted slot with backoff"
                    );
                }
                CancelOutcome::Failed { message } => {
                    oms.revert_cancel_pending_to_active(
                        coi,
                        order_index,
                        now_ms.saturating_add(CANCEL_RETRY_BACKOFF_MS),
                    );
                    tracing::warn!(
                        coi,
                        reason,
                        %message,
                        "cancel failed; reverted slot with backoff"
                    );
                }
            }
        }
        OmsCommand::PlaceAlo {
            side,
            price,
            qty,
            reduce_only,
        } => {
            let class = if reduce_only {
                OrderIntentClass::ReduceOnlyExit
            } else {
                OrderIntentClass::RiskIncreasingEntry
            };
            let decision =
                budget.try_admit_and_record_tx(now_ms, class, LighterTxType::CreateOrder, 1)?;
            if !decision.is_allowed() {
                return Ok(());
            }
            let side_str = match side {
                QuoteSide::Bid => "buy",
                QuoteSide::Ask => "sell",
            };
            let jns = journal_ns_from_ms(now_ms)?;
            let market_u32 = u32::try_from(cfg.arm.market_id).unwrap_or(0);
            let mut signed_coi: Option<i64> = None;
            let mut on_signed = |coi: i64| -> Result<()> {
                journal.persist(&ExecutionJournalRecord::IntentPendingCreate {
                    client_id: coi.to_string(),
                    venue: cfg.lighter_domain.clone(),
                    market_id: market_u32,
                    side: side_str.to_owned(),
                    qty: format!("{qty:.8}"),
                    price: format!("{price:.8}"),
                    journal_ns: jns,
                    kind: Some(if reduce_only {
                        "post_only_reduce".to_owned()
                    } else {
                        "post_only_open".to_owned()
                    }),
                })?;
                signed_coi = Some(coi);
                Ok(())
            };
            let outcome = api
                .place_post_only(side, price, qty, reduce_only, now_ms, &mut on_signed)
                .await;
            match outcome {
                PlaceOutcome::Accepted { coi } => {
                    budget.record_success();
                    let _ =
                        oms.record_place_pending(side, coi, price, qty, reduce_only, false, now_ms);
                    journal.tracked.insert(coi, clock.now_unix_ms());
                    journal.outcome(&ExecutionJournalRecord::IntentAccepted202 {
                        client_id: coi.to_string(),
                        order_id: None,
                        journal_ns: journal_ns_from_ms(now_ms)?,
                        http_status: Some(200),
                        status: Some("accepted".to_owned()),
                    });
                }
                PlaceOutcome::Rejected {
                    coi,
                    is_alo_reject,
                    message,
                } => {
                    tracing::warn!(
                        ?side,
                        reduce_only,
                        is_alo_reject,
                        ?coi,
                        %message,
                        "PlaceAlo rejected"
                    );
                    let resolved_coi = coi.or(signed_coi);
                    oms.on_place_rejected(side, resolved_coi, is_alo_reject, reduce_only, now_ms);
                    if let Some(c) = resolved_coi {
                        journal.outcome(&ExecutionJournalRecord::IntentCancelledLocally {
                            client_id: c.to_string(),
                            reason: message,
                            journal_ns: journal_ns_from_ms(now_ms)?,
                        });
                    }
                }
                PlaceOutcome::RateLimited {
                    coi,
                    retry_after_ms,
                    message,
                } => {
                    let _ = budget.record_rate_limit(now_ms, Some(retry_after_ms));
                    if let Some(c) = coi.or(signed_coi) {
                        journal.outcome(&ExecutionJournalRecord::IntentCancelledLocally {
                            client_id: c.to_string(),
                            reason: message,
                            journal_ns: journal_ns_from_ms(now_ms)?,
                        });
                    }
                }
                PlaceOutcome::Uncertain { coi, message } => {
                    tracing::error!(?coi, %message, "uncertain Lighter order submission");
                    if let Some(c) = coi.or(signed_coi) {
                        let _ = oms.record_place_pending(
                            side,
                            c,
                            price,
                            qty,
                            reduce_only,
                            true,
                            now_ms,
                        );
                        journal.tracked.insert(c, clock.now_unix_ms());
                    }
                }
            }
        }
        OmsCommand::PlaceReduceOnlyIoc {
            side,
            limit_price,
            qty,
            reason,
        } => {
            let decision = budget.try_admit_and_record_tx(
                now_ms,
                OrderIntentClass::ReduceOnlyExit,
                LighterTxType::CreateOrder,
                1,
            )?;
            if !decision.is_allowed() {
                oms.defer_ioc_retry(now_ms.saturating_add(CANCEL_RETRY_BACKOFF_MS));
                return Ok(());
            }
            let side_str = match side {
                QuoteSide::Bid => "buy",
                QuoteSide::Ask => "sell",
            };
            let jns = journal_ns_from_ms(now_ms)?;
            let market_u32 = u32::try_from(cfg.arm.market_id).unwrap_or(0);
            let mut signed_coi: Option<i64> = None;
            let mut on_signed = |coi: i64| -> Result<()> {
                journal.persist(&ExecutionJournalRecord::IntentPendingCreate {
                    client_id: coi.to_string(),
                    venue: cfg.lighter_domain.clone(),
                    market_id: market_u32,
                    side: side_str.to_owned(),
                    qty: format!("{qty:.8}"),
                    price: format!("{limit_price:.8}"),
                    journal_ns: jns,
                    kind: Some(format!("reduce_only_ioc:{reason}")),
                })?;
                signed_coi = Some(coi);
                Ok(())
            };
            match api
                .place_reduce_only_ioc(side, limit_price, qty, now_ms, &mut on_signed)
                .await
            {
                PlaceOutcome::Accepted { coi } => {
                    budget.record_success();
                    oms.record_inflight_ioc(coi, side, qty, false, now_ms);
                    journal.tracked.insert(coi, clock.now_unix_ms());
                    journal.outcome(&ExecutionJournalRecord::IntentAccepted202 {
                        client_id: coi.to_string(),
                        order_id: None,
                        journal_ns: journal_ns_from_ms(now_ms)?,
                        http_status: Some(200),
                        status: Some("ioc_sent".to_owned()),
                    });
                }
                PlaceOutcome::Rejected { coi, message, .. } => {
                    tracing::warn!(?side, qty, limit_price, reason, ?coi, %message, "PlaceReduceOnlyIoc rejected");
                    let backoff_ms = if reason == "sub_min_residual_timeout"
                        || message.contains("invalid order base or quote amount")
                    {
                        30_000
                    } else {
                        500
                    };
                    oms.defer_ioc_retry(now_ms.saturating_add(backoff_ms));
                    if let Some(c) = coi.or(signed_coi) {
                        journal.outcome(&ExecutionJournalRecord::IntentCancelledLocally {
                            client_id: c.to_string(),
                            reason: message,
                            journal_ns: journal_ns_from_ms(now_ms)?,
                        });
                    }
                }
                PlaceOutcome::RateLimited {
                    coi,
                    retry_after_ms,
                    message,
                } => {
                    let _ = budget.record_rate_limit(now_ms, Some(retry_after_ms));
                    oms.defer_ioc_retry(
                        now_ms.saturating_add(retry_after_ms.max(CANCEL_RETRY_BACKOFF_MS)),
                    );
                    if let Some(c) = coi.or(signed_coi) {
                        journal.outcome(&ExecutionJournalRecord::IntentCancelledLocally {
                            client_id: c.to_string(),
                            reason: message,
                            journal_ns: journal_ns_from_ms(now_ms)?,
                        });
                    }
                }
                PlaceOutcome::Uncertain { coi, message } => {
                    tracing::error!(?coi, reason, %message, "uncertain reduce-only IOC");
                    if let Some(c) = coi.or(signed_coi) {
                        oms.record_inflight_ioc(c, side, qty, true, now_ms);
                        journal.tracked.insert(c, clock.now_unix_ms());
                    }
                }
            }
        }
        OmsCommand::Halt { .. } => {}
    }
    Ok(())
}

fn compute_flatten_limit_price(
    cfg: &LighterQueueMmConfig,
    side: QuoteSide,
    bbo: (f64, f64),
) -> f64 {
    let ref_px = match side {
        QuoteSide::Ask => bbo.0,
        QuoteSide::Bid => bbo.1,
    };
    let slip = cfg.arm.ioc_slippage_bps / 1e4;
    let tick = cfg.arm.tick_size();
    match side {
        QuoteSide::Ask => ((ref_px * (1.0 - slip)) / tick).floor() * tick,
        QuoteSide::Bid => ((ref_px * (1.0 + slip)) / tick).ceil() * tick,
    }
}

pub(super) async fn perform_clean_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    clock: &C,
    sleep_step: bool,
    carried: Option<ShutdownFills>,
) -> Result<f64> {
    let mut fills = carried.unwrap_or_else(|| ShutdownFills::new(oms));
    let now_ms = clock.now_unix_ms();
    if let Err(err) = api.cancel_all(now_ms).await {
        tracing::error!(error = %err, "cancel_all error during shutdown");
    }

    // Wait up to 10 rounds x 250ms (2.5s > 330ms cancel speedbump) for open orders to drain to 0.
    let mut drained = false;
    for _ in 0..10 {
        let t = clock.now_unix_ms();
        let drain = api.drain_private(t).await;
        fills.apply(&drain, cfg, oms, journal, t)?;
        if matches!(api.active_orders_count(t).await, Ok(0)) {
            drained = true;
            break;
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    resolve_tracked_cois_at_shutdown(cfg, api, oms, journal, &mut fills, false, clock).await?;

    // Check authoritative REST position and flatten any residual with up to 3 bounded reduce-only IOCs.
    let dust = cfg.arm.dust_tolerance();
    let mut verified_ioc_drain = false;
    let mut unidentified_ioc = false;
    let mut saw_flat = false;
    for attempt in 0..3 {
        let t = clock.now_unix_ms();
        let drain = api.drain_private(t).await;
        fills.apply(&drain, cfg, oms, journal, t)?;
        let expected = fills.expected(&drain, oms.position_qty(), dust)?;
        let position = shutdown_position(api, clock, fills.after_ioc(), expected, dust)
            .await
            .context("shutdown position read failed")?;
        let t = clock.now_unix_ms();
        oms.reconcile_venue_position(position, t);
        if position.abs() <= dust {
            saw_flat = true;
            break;
        }
        // Never replace an unresolved maker or IOC with another full-position
        // flatten. Reconcile first, then size from a new position next round.
        if !drained || !journal.tracked.is_empty() || oms.has_any_order() {
            if sleep_step {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let t = clock.now_unix_ms();
            drained = matches!(api.active_orders_count(t).await, Ok(0));
            resolve_tracked_cois_at_shutdown(cfg, api, oms, journal, &mut fills, false, clock)
                .await?;
            continue;
        }
        // Confirm once via REST before the first IOC, even if WS reported zero.
        if !verified_ioc_drain {
            verified_ioc_drain = matches!(
                api.final_active_orders_count(clock.now_unix_ms()).await,
                Ok(0)
            );
            if !verified_ioc_drain {
                break;
            }
        }
        // Always prefer fresh REST BBO during emergency flatten; fall back to cached SHM BBO only if fresh.
        let bbo = match api.latest_bbo_rest(t).await {
            Ok(b) => b,
            Err(rest_err) => match oms.fresh_target_bbo(t) {
                Some(b) => b,
                None => {
                    let reason = format!(
                        "shutdown flatten BBO unavailable (rest_err={rest_err:#}, no fresh SHM BBO)"
                    );
                    bail!("{reason}");
                }
            },
        };
        let fresh_mid = 0.5 * (bbo.0 + bbo.1);
        let flatten_band_bps = cfg.max_price_band_bps.max(cfg.arm.ioc_slippage_bps * 2.0);
        api.set_reference_price_band(Some(fresh_mid), flatten_band_bps);
        let max_base = ((cfg.arm.strategy.max_position_notional_usd / fresh_mid)
            .max(position.abs() * 1.1))
            * 1.05;
        api.set_max_worst_case_position(max_base);

        let side = if position > 0.0 {
            QuoteSide::Ask
        } else {
            QuoteSide::Bid
        };
        let limit_px = compute_flatten_limit_price(cfg, side, bbo);
        let qty = quantize_down(position.abs(), cfg.arm.lot_size());
        if qty < cfg.arm.lot_size() {
            break;
        }
        let side_str = match side {
            QuoteSide::Bid => "buy",
            QuoteSide::Ask => "sell",
        };
        let jns = journal_ns_from_ms(t)?;
        let market_u32 = u32::try_from(cfg.arm.market_id).unwrap_or(0);
        let mut signed_coi: Option<i64> = None;
        let mut on_signed = |coi: i64| -> Result<()> {
            journal.persist(&ExecutionJournalRecord::IntentPendingCreate {
                client_id: coi.to_string(),
                venue: cfg.lighter_domain.clone(),
                market_id: market_u32,
                side: side_str.to_owned(),
                qty: format!("{qty:.8}"),
                price: format!("{limit_px:.8}"),
                journal_ns: jns,
                kind: Some(format!("shutdown_flatten_{attempt}")),
            })?;
            signed_coi = Some(coi);
            Ok(())
        };
        let res = api
            .place_reduce_only_ioc(side, limit_px, qty, t, &mut on_signed)
            .await;
        let t = clock.now_unix_ms();
        match res {
            PlaceOutcome::Accepted { coi } => {
                oms.record_inflight_ioc(coi, side, qty, false, t);
                journal.tracked.insert(coi, t);
                journal.outcome(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: coi.to_string(),
                    order_id: None,
                    journal_ns: journal_ns_from_ms(clock.now_unix_ms())?,
                    http_status: Some(200),
                    status: Some(format!("shutdown_ioc_sent_{attempt}")),
                });
            }
            PlaceOutcome::Rejected { coi, message, .. }
            | PlaceOutcome::RateLimited { coi, message, .. } => {
                tracing::warn!(attempt, ?side, qty, limit_px, ?coi, %message, "shutdown flatten IOC rejected or rate-limited");
                if let Some(c) = coi.or(signed_coi) {
                    journal.outcome(&ExecutionJournalRecord::IntentCancelledLocally {
                        client_id: c.to_string(),
                        reason: format!("shutdown_flatten_rejected_{attempt}: {message}"),
                        journal_ns: journal_ns_from_ms(clock.now_unix_ms())?,
                    });
                }
            }
            PlaceOutcome::Uncertain { coi, message } => {
                tracing::error!(?coi, attempt, %message, "uncertain shutdown flatten IOC");
                if let Some(c) = coi.or(signed_coi) {
                    oms.record_inflight_ioc(c, side, qty, true, t);
                    journal.tracked.insert(c, t);
                } else {
                    unidentified_ioc = true;
                    break;
                }
            }
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        fills.track_submission(oms);
        let t_post = clock.now_unix_ms();
        let drain_post = api.drain_private(t_post).await;
        fills.apply(&drain_post, cfg, oms, journal, t_post)?;
        resolve_tracked_cois_at_shutdown(cfg, api, oms, journal, &mut fills, false, clock).await?;
    }

    // Discard the entire count/lookup pass if an intent is too young.
    // Never use an earlier zero after waiting, or wait again on a stalled clock.
    let mut waited = false;
    let (open_orders, missing, orders_quiet) = loop {
        let t = clock.now_unix_ms();
        let first = api.drain_private(t).await;
        fills.apply(&first, cfg, oms, journal, t)?;
        let count = api.final_active_orders_count(t).await;
        let after = api.drain_private(clock.now_unix_ms()).await;
        fills.apply(&after, cfg, oms, journal, clock.now_unix_ms())?;
        let lookups = resolve_tracked_cois_at_shutdown(
            cfg,
            api,
            oms,
            journal,
            &mut fills,
            matches!(count, Ok(0)),
            clock,
        )
        .await?;
        let quiet = lookups.quiet
            && first.ws_ready
            && first.stream_lost_events == 0
            && quiet_snapshot(&after)
            && (!waited || quiet_snapshot(&first));
        if waited || !quiet || unidentified_ioc || !saw_flat || lookups.wait_until_ms == 0 {
            break (count, lookups.missing, quiet);
        }
        waited = true;
        let wait_ms = lookups
            .wait_until_ms
            .saturating_sub(clock.now_unix_ms())
            .min(INFLIGHT_STALE_RECONCILE_MS);
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    };
    let orders_empty = matches!(open_orders, Ok(0));
    let final_pos = shutdown_position(
        api,
        clock,
        fills.after_ioc(),
        (fills.full(dust) || saw_flat || oms.position_qty().abs() <= dust).then_some(0.0),
        dust,
    )
    .await;
    let end_ms = clock.now_unix_ms();
    let flat_ok = match final_pos {
        Ok(pos) if pos.is_finite() => {
            oms.reconcile_venue_position(pos, end_ms);
            pos.abs() <= dust
        }
        _ => false,
    };

    let last = api.drain_private(clock.now_unix_ms()).await;
    let end_ms = clock.now_unix_ms();
    fills.apply(&last, cfg, oms, journal, end_ms)?;
    let quiet = !unidentified_ioc
        && !fills.has_new_exposure(dust)
        && !fills.pending_residual()
        && orders_quiet
        && quiet_snapshot(&last)
        && last.position.is_none_or(|p| p.abs() <= dust);
    if quiet {
        for coi in missing {
            resolve_missing(oms, journal, coi, end_ms, "shutdown_not_found_on_venue")?;
        }
    }

    journal.check()?;
    let unresolved = journal.wal.unresolved_count();
    if orders_empty
        && flat_ok
        && quiet
        && unresolved == 0
        && api.confirms_flat_position(&last, dust)
    {
        journal
            .wal
            .write_clean_shutdown(journal_ns_from_ms(end_ms)?)?;
        // The OMS may have deferred drift correction for a pending receipt.
        final_pos
    } else {
        let open_orders = open_orders.map_or_else(|_| "unavailable".to_owned(), |n| n.to_string());
        let final_pos = final_pos.map_or_else(|_| "unavailable".to_owned(), |p| p.to_string());
        let reason = format!(
            "shutdown unverified: open_orders={open_orders}, final_pos={final_pos}, unresolved_journal={unresolved}, private_quiet={quiet}"
        );
        bail!("{reason}")
    }
}

/// Authorized one-shot market-scoped cancel + speedbump drain + bounded reduce-only IOC flatten.
pub async fn run_flatten_once(
    config_path: &Path,
    env_path: &Path,
    confirm_live_canary: bool,
) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    ensure!(
        confirm_live_canary,
        "refusing --flatten-once without explicit --confirm-live-canary"
    );
    let env = read_env_map(env_path)?;
    let creds = parse_lighter_creds_from_env_map(&cfg, &env)?;
    let domain = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;
    let lock_path = Path::new("pids").join(format!(
        "lighter_queue_mm-{}-{}-m{}.lock",
        domain.lock_slug(),
        creds.account_index(),
        cfg.arm.market_id
    ));
    let _lock = ProcessLockGuard::acquire(&lock_path)?;
    let _host_locks = crate::runtime::account_locks::lock_lighter_market_live(
        domain.lock_slug(),
        creds.account_index(),
        &creds.all_api_key_indices(),
        i32::try_from(cfg.arm.market_id).context("lighter market_id out of i32 range")?,
    )?;
    let api = LiveLighterQueueApi::connect(&cfg, creds).await?;
    flatten_once_with_api(&cfg, &api, &SystemClock, true).await
}

pub(in crate::runtime::runners::lighter_queue) async fn flatten_once_with_api(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    clock: &impl Clock,
    sleep_step: bool,
) -> Result<serde_json::Value> {
    let now_ms = clock.now_unix_ms();

    api.cancel_all(now_ms).await?;
    // Wait up to 2.5s (10 x 250ms > 330ms cancel speedbump) for active orders to drain to 0.
    let mut drained = false;
    let mut cold_start = true;
    for _ in 0..10 {
        let t = clock.now_unix_ms();
        let snap = api.drain_private(t).await;
        cold_start &= !snap.ws_ready && no_private_updates(&snap);
        if let Ok(0) = api.active_orders_count(t).await {
            drained = true;
            break;
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    let dust = cfg.arm.dust_tolerance();
    ensure!(
        drained,
        "--flatten-once could not verify order drain before IOC"
    );
    let before_snap = api.position_and_equity(true, clock.now_unix_ms()).await?;
    let before_pos = before_snap.position_qty;
    let mut ioc_attempts = 0_u32;
    let mut after_ioc = false;
    let mut receipt: Option<FlattenReceipt> = None;
    let mut last_ioc_error: Option<String> = None;

    for attempt in 0..3 {
        let t = clock.now_unix_ms();
        let drain = api.drain_private(t).await;
        cold_start &= !drain.ws_ready && no_private_updates(&drain);
        if let Some(previous) = &mut receipt {
            previous.observe(&drain, dust)?;
        }
        let target = receipt.as_ref().map(|r| r.target);
        let pos = shutdown_position(api, clock, after_ioc, target, dust).await?;
        if pos.abs() <= dust {
            break;
        }
        if attempt == 0 {
            ensure!(
                api.final_active_orders_count(clock.now_unix_ms()).await? == 0,
                "--flatten-once open orders before IOC"
            );
        }
        let bbo = api.latest_bbo_rest(clock.now_unix_ms()).await?;
        if let Some(previous) = &mut receipt {
            // Both convergence and the BBO read can have buffered more evidence.
            let fresh = api.drain_private(clock.now_unix_ms()).await;
            cold_start &= !fresh.ws_ready && no_private_updates(&fresh);
            ensure!(
                !cfg.use_lighter_ws || cold_start || fresh.ws_ready,
                "private stream unavailable before flatten retry"
            );
            previous.observe(&fresh, dust)?;
        }
        let fresh_mid = 0.5 * (bbo.0 + bbo.1);
        let flatten_band_bps = cfg.max_price_band_bps.max(cfg.arm.ioc_slippage_bps * 2.0);
        api.set_reference_price_band(Some(fresh_mid), flatten_band_bps);
        let max_base =
            ((cfg.arm.strategy.max_position_notional_usd / fresh_mid).max(pos.abs() * 1.1)) * 1.05;
        api.set_max_worst_case_position(max_base);

        let side = if pos > 0.0 {
            QuoteSide::Ask
        } else {
            QuoteSide::Bid
        };
        let limit_px = compute_flatten_limit_price(cfg, side, bbo);
        let qty = quantize_down(pos.abs(), cfg.arm.lot_size());
        if qty < cfg.arm.lot_size() {
            break;
        }
        let mut signed = None;
        let mut on_signed = |coi: i64| {
            signed = Some(coi);
            Ok(())
        };
        ioc_attempts += 1;
        let pending = match api
            .place_reduce_only_ioc(side, limit_px, qty, clock.now_unix_ms(), &mut on_signed)
            .await
        {
            PlaceOutcome::Accepted { coi } => {
                after_ioc = true;
                last_ioc_error = None;
                Some((coi, false))
            }
            PlaceOutcome::Uncertain { coi, message } => {
                tracing::warn!(attempt, %message, "--flatten-once IOC outcome uncertain");
                after_ioc = true;
                Some((
                    coi.or(signed)
                        .context("uncertain flatten IOC without order id")?,
                    true,
                ))
            }
            PlaceOutcome::Rejected { message, .. } | PlaceOutcome::RateLimited { message, .. } => {
                tracing::warn!(attempt, %message, "--flatten-once IOC attempt did not confirm");
                last_ioc_error = Some(message);
                None
            }
        };
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        let post_drain = api.drain_private(clock.now_unix_ms()).await;
        cold_start &= !post_drain.ws_ready && no_private_updates(&post_drain);
        if let Some((coi, is_uncertain)) = pending {
            match api.lookup_order_status(coi, clock.now_unix_ms()).await? {
                OrderLookupStatus::Terminal {
                    filled_qty: Some(filled),
                    ..
                } => {
                    receipt = Some(FlattenReceipt::new(coi, side, pos, qty, filled, dust)?);
                }
                OrderLookupStatus::NotFoundOnVenue if !is_uncertain => {
                    // No quantity proof. Only independent flat verification remains.
                    receipt = None;
                    break;
                }
                _ => {
                    bail!("--flatten-once cannot verify IOC terminal status");
                }
            }
        }
        if let Some(previous) = &mut receipt {
            previous.observe(&post_drain, dust)?;
        }
    }

    // Consume expected IOC fills before taking the final two authoritative reads.
    let before = api.drain_private(clock.now_unix_ms()).await;
    let open_orders = api.final_active_orders_count(clock.now_unix_ms()).await?;
    if let Some(previous) = &mut receipt {
        previous.observe(&before, dust)?;
    }
    let target = receipt.as_ref().map_or(0.0, |r| r.target);
    let after_pos = shutdown_position(api, clock, after_ioc, Some(target), dust).await?;
    let last = api.drain_private(clock.now_unix_ms()).await;
    // This one-shot session can finish before the first private snapshot. Never
    // downgrade a previously ready or interrupted stream to the cold-start path.
    cold_start &= !before.ws_ready && no_private_updates(&before);
    let private_ok = !cfg.use_lighter_ws
        || ((cold_start || (before.ws_ready && last.ws_ready))
            && before.stream_lost_events == 0
            && no_private_updates(&last)
            && api.confirms_flat_position(&last, dust));
    let flat_ok = target == 0.0 && open_orders == 0 && after_pos.abs() <= dust && private_ok;
    ensure!(
        flat_ok,
        "--flatten-once did not verify flat: open_orders={open_orders}, pos={}, attempts={ioc_attempts}, last_err={:?}",
        after_pos,
        last_ioc_error
    );
    Ok(json!({
        "status": "flat_verified",
        "verification": if cfg.use_lighter_ws && !cold_start { "rest_and_ws" } else { "rest" },
        "symbol": cfg.arm.symbol,
        "market_id": cfg.arm.market_id,
        "before_pos": before_pos,
        "after_pos": after_pos,
        "open_orders": open_orders,
        "ioc_attempts": ioc_attempts,
    }))
}
