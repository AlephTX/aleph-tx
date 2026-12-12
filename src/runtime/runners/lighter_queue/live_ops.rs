use super::*;

pub(super) fn apply_drained_fills(
    priv_snap: &PrivateDrainSnapshot,
    cfg: &LighterQueueMmConfig,
    oms: &mut LighterQueueOms,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashMap<i64, u64>,
    now_ms: u64,
) -> Result<()> {
    for fill in &priv_snap.new_fills {
        let res = oms.on_fill(
            fill.trade_id,
            fill.coi,
            fill.side,
            fill.price,
            fill.size,
            fill.fee_usd,
            fill.timestamp_ms,
        );
        if res.applied {
            append_telemetry_line(
                cfg.telemetry_path.as_deref(),
                &json!({
                    "event": "fill",
                    "ts_ms": fill.timestamp_ms,
                    "trade_id": fill.trade_id,
                    "coi": fill.coi,
                    "side": match fill.side { QuoteSide::Bid => "bid", QuoteSide::Ask => "ask" },
                    "price": fill.price,
                    "size": fill.size,
                    "fee_usd": fill.fee_usd,
                    "pos_qty": oms.position_qty(),
                    "realized_pnl_usd": oms.realized_pnl_usd(),
                }),
            );
            if let Some((coi, cum_qty, vwap)) = res.completed_order
                && tracked_open_cois.remove(&coi).is_some()
            {
                let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: coi.to_string(),
                    order_id: None,
                    status: "filled".to_owned(),
                    filled_qty: format!("{cum_qty:.8}"),
                    avg_price: Some(format!("{vwap:.8}")),
                    journal_ns: journal_ns_from_ms(now_ms)?,
                    positions: None,
                });
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_command(
    cmd: OmsCommand,
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    budget: &mut LighterStandardBudget,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashMap<i64, u64>,
    now_ms: u64,
) -> Result<()> {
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
                    apply_drained_fills(&post_drain, cfg, oms, journal, tracked_open_cois, now_ms)?;
                    let oms_cum = oms.on_order_terminal(coi, &status, now_ms);
                    let final_qty = filled_qty
                        .unwrap_or(0.0)
                        .max(oms_cum.map(|(q, _)| q).unwrap_or(0.0));
                    let final_avg = avg_price.or_else(|| oms_cum.and_then(|(_, p)| p));
                    if tracked_open_cois.remove(&coi).is_some() {
                        let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: coi.to_string(),
                            order_id: order_index.map(|i| i.to_string()),
                            status,
                            filled_qty: format!("{final_qty:.8}"),
                            avg_price: final_avg.map(|p| format!("{p:.8}")),
                            journal_ns: journal_ns_from_ms(now_ms)?,
                            positions: None,
                        });
                    }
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
                signed_coi = Some(coi);
                journal.append(&ExecutionJournalRecord::IntentPendingCreate {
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
                })
            };
            let outcome = api
                .place_post_only(side, price, qty, reduce_only, now_ms, &mut on_signed)
                .await;
            match outcome {
                PlaceOutcome::Accepted { coi } => {
                    budget.record_success();
                    let _ =
                        oms.record_place_pending(side, coi, price, qty, reduce_only, false, now_ms);
                    tracked_open_cois.insert(coi, now_ms);
                    let _ = journal.append(&ExecutionJournalRecord::IntentAccepted202 {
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
                        let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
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
                        let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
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
                        tracked_open_cois.insert(c, now_ms);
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
                signed_coi = Some(coi);
                journal.append(&ExecutionJournalRecord::IntentPendingCreate {
                    client_id: coi.to_string(),
                    venue: cfg.lighter_domain.clone(),
                    market_id: market_u32,
                    side: side_str.to_owned(),
                    qty: format!("{qty:.8}"),
                    price: format!("{limit_price:.8}"),
                    journal_ns: jns,
                    kind: Some(format!("reduce_only_ioc:{reason}")),
                })
            };
            match api
                .place_reduce_only_ioc(side, limit_price, qty, now_ms, &mut on_signed)
                .await
            {
                PlaceOutcome::Accepted { coi } => {
                    budget.record_success();
                    oms.record_inflight_ioc(coi, side, qty, false, now_ms);
                    tracked_open_cois.insert(coi, now_ms);
                    let _ = journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                        client_id: coi.to_string(),
                        order_id: None,
                        journal_ns: journal_ns_from_ms(now_ms)?,
                        http_status: Some(200),
                        status: Some("ioc_sent".to_owned()),
                    });
                }
                PlaceOutcome::Rejected { coi, message, .. } => {
                    tracing::warn!(?side, qty, limit_price, reason, ?coi, %message, "PlaceReduceOnlyIoc rejected");
                    oms.defer_ioc_retry(now_ms.saturating_add(500));
                    if let Some(c) = coi.or(signed_coi) {
                        let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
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
                        let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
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
                        tracked_open_cois.insert(c, now_ms);
                    }
                }
            }
        }
        OmsCommand::Halt { .. } => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn resolve_tracked_cois_at_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashMap<i64, u64>,
    open_orders_drained: bool,
    clock: &C,
) -> Result<()> {
    let remaining_cois: Vec<(i64, u64)> =
        tracked_open_cois.iter().map(|(&c, &ts)| (c, ts)).collect();
    for (coi, created_at_ms) in remaining_cois {
        let t = clock.now_unix_ms();
        match api.lookup_order_status(coi, t).await {
            Ok(OrderLookupStatus::Terminal {
                status,
                filled_qty,
                avg_price,
            }) => {
                let post_drain = api.drain_private(t).await;
                apply_drained_fills(&post_drain, cfg, oms, journal, tracked_open_cois, t)?;
                let oms_cum = oms.on_order_terminal(coi, &status, t);
                let final_qty = filled_qty
                    .unwrap_or(0.0)
                    .max(oms_cum.map(|(q, _)| q).unwrap_or(0.0));
                let final_avg = avg_price.or_else(|| oms_cum.and_then(|(_, p)| p));
                if tracked_open_cois.remove(&coi).is_some() {
                    let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                        client_id: coi.to_string(),
                        order_id: None,
                        status,
                        filled_qty: format!("{final_qty:.8}"),
                        avg_price: final_avg.map(|p| format!("{p:.8}")),
                        journal_ns: journal_ns_from_ms(t)?,
                        positions: None,
                    });
                }
            }
            Ok(OrderLookupStatus::NotFoundOnVenue)
                if open_orders_drained
                    && t.saturating_sub(created_at_ms) >= INFLIGHT_STALE_RECONCILE_MS =>
            {
                let post_drain = api.drain_private(t).await;
                apply_drained_fills(&post_drain, cfg, oms, journal, tracked_open_cois, t)?;
                let oms_cum = oms.on_order_terminal(coi, "not_found_on_venue", t);
                if tracked_open_cois.remove(&coi).is_some() {
                    let (cum_qty, vwap) = oms_cum.unwrap_or((0.0, None));
                    if cum_qty > 0.0 {
                        let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: coi.to_string(),
                            order_id: None,
                            status: "not_found_after_partial".to_owned(),
                            filled_qty: format!("{cum_qty:.8}"),
                            avg_price: vwap.map(|p| format!("{p:.8}")),
                            journal_ns: journal_ns_from_ms(t)?,
                            positions: None,
                        });
                    } else {
                        let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
                            client_id: coi.to_string(),
                            reason: "shutdown_not_found_on_venue".to_owned(),
                            journal_ns: journal_ns_from_ms(t)?,
                        });
                    }
                }
            }
            _ => {}
        }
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn perform_clean_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashMap<i64, u64>,
    session_epoch: u16,
    clock: &C,
    sleep_step: bool,
) -> Result<()> {
    let now_ms = clock.now_unix_ms();
    if let Err(err) = api.cancel_all(now_ms).await {
        tracing::error!(error = %err, "cancel_all error during shutdown");
    }

    // Wait up to 10 rounds x 250ms (2.5s > 330ms cancel speedbump) for open orders to drain to 0.
    let mut open_orders = usize::MAX;
    for _ in 0..10 {
        let t = clock.now_unix_ms();
        let drain = api.drain_private(t).await;
        apply_drained_fills(&drain, cfg, oms, journal, tracked_open_cois, t)?;
        if let Ok(cnt) = api.active_orders_count(t).await {
            open_orders = cnt;
            if cnt == 0 {
                break;
            }
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    resolve_tracked_cois_at_shutdown(
        cfg,
        api,
        oms,
        journal,
        tracked_open_cois,
        open_orders == 0,
        clock,
    )
    .await?;

    // Check authoritative REST position and flatten any residual with up to 3 bounded reduce-only IOCs.
    let dust = cfg.arm.dust_tolerance();
    let mut final_pos = f64::NAN;
    for attempt in 0..3 {
        let t = clock.now_unix_ms();
        let drain = api.drain_private(t).await;
        apply_drained_fills(&drain, cfg, oms, journal, tracked_open_cois, t)?;
        let snap = match api.position_and_equity(true, t).await {
            Ok(s) => s,
            Err(err) => {
                let reason = format!("shutdown position read failed: {err:#}");
                let _ = journal.write_shutdown_unverified(&reason, journal_ns_from_ms(t)?);
                bail!("{reason}");
            }
        };
        oms.reconcile_venue_position(snap.position_qty, t);
        final_pos = snap.position_qty;
        if final_pos.abs() <= dust {
            break;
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
                    let _ = journal.write_shutdown_unverified(&reason, journal_ns_from_ms(t)?);
                    bail!("{reason}");
                }
            },
        };
        let fresh_mid = 0.5 * (bbo.0 + bbo.1);
        let flatten_band_bps = cfg.max_price_band_bps.max(cfg.arm.ioc_slippage_bps * 2.0);
        api.set_reference_price_band(Some(fresh_mid), flatten_band_bps);
        let max_base = ((cfg.arm.strategy.max_position_notional_usd / fresh_mid)
            .max(final_pos.abs() * 1.1))
            * 1.05;
        api.set_max_worst_case_position(max_base);

        let side = if final_pos > 0.0 {
            QuoteSide::Ask
        } else {
            QuoteSide::Bid
        };
        let limit_px = compute_flatten_limit_price(cfg, side, bbo);
        let qty = quantize_down(final_pos.abs(), cfg.arm.lot_size());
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
            signed_coi = Some(coi);
            journal.append(&ExecutionJournalRecord::IntentPendingCreate {
                client_id: coi.to_string(),
                venue: cfg.lighter_domain.clone(),
                market_id: market_u32,
                side: side_str.to_owned(),
                qty: format!("{qty:.8}"),
                price: format!("{limit_px:.8}"),
                journal_ns: jns,
                kind: Some(format!("shutdown_flatten_{attempt}")),
            })
        };
        let res = api
            .place_reduce_only_ioc(side, limit_px, qty, t, &mut on_signed)
            .await;
        match res {
            PlaceOutcome::Accepted { coi } => {
                oms.record_inflight_ioc(coi, side, qty, false, t);
                tracked_open_cois.insert(coi, t);
                let _ = journal.append(&ExecutionJournalRecord::IntentAccepted202 {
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
                    let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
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
                    tracked_open_cois.insert(c, t);
                }
            }
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let t_post = clock.now_unix_ms();
        let drain_post = api.drain_private(t_post).await;
        apply_drained_fills(&drain_post, cfg, oms, journal, tracked_open_cois, t_post)?;
        resolve_tracked_cois_at_shutdown(cfg, api, oms, journal, tracked_open_cois, false, clock)
            .await?;
    }

    // Final verification pass: BOTH open_orders == 0 AND |final_pos| <= dust AND unresolved == 0.
    let end_ms = clock.now_unix_ms();
    let final_drain = api.drain_private(end_ms).await;
    apply_drained_fills(&final_drain, cfg, oms, journal, tracked_open_cois, end_ms)?;
    if let Ok(cnt) = api.active_orders_count(end_ms).await {
        open_orders = cnt;
    }
    resolve_tracked_cois_at_shutdown(
        cfg,
        api,
        oms,
        journal,
        tracked_open_cois,
        open_orders == 0,
        clock,
    )
    .await?;
    if let Ok(snap) = api.position_and_equity(true, end_ms).await {
        final_pos = snap.position_qty;
        oms.reconcile_venue_position(final_pos, end_ms);
    }

    let _ = session_epoch;
    let flat_ok = final_pos.is_finite() && final_pos.abs() <= dust;
    let unresolved = journal.unresolved_count();
    if open_orders == 0 && flat_ok && unresolved == 0 {
        journal.write_clean_shutdown(journal_ns_from_ms(end_ms)?)?;
        Ok(())
    } else {
        let reason = format!(
            "shutdown unverified: open_orders={open_orders}, final_pos={final_pos}, unresolved_journal={unresolved}"
        );
        let _ = journal.write_shutdown_unverified(&reason, journal_ns_from_ms(end_ms)?);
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
    let api = LiveLighterQueueApi::connect(&cfg, creds).await?;
    let clock = SystemClock;
    let now_ms = clock.now_unix_ms();

    api.cancel_all(now_ms).await?;
    // Wait up to 2.5s (10 x 250ms > 330ms cancel speedbump) for active orders to drain to 0.
    for _ in 0..10 {
        let t = clock.now_unix_ms();
        let _ = api.drain_private(t).await;
        if let Ok(0) = api.active_orders_count(t).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let dust = cfg.arm.dust_tolerance();
    let before_snap = api.position_and_equity(true, clock.now_unix_ms()).await?;
    let before_pos = before_snap.position_qty;
    let mut ioc_attempts = 0_u32;
    let mut last_ioc_error: Option<String> = None;

    for attempt in 0..3 {
        let t = clock.now_unix_ms();
        let snap = api.position_and_equity(true, t).await?;
        if snap.position_qty.abs() <= dust {
            break;
        }
        let bbo = api.latest_bbo_rest(t).await?;
        let fresh_mid = 0.5 * (bbo.0 + bbo.1);
        let flatten_band_bps = cfg.max_price_band_bps.max(cfg.arm.ioc_slippage_bps * 2.0);
        api.set_reference_price_band(Some(fresh_mid), flatten_band_bps);
        let max_base = ((cfg.arm.strategy.max_position_notional_usd / fresh_mid)
            .max(snap.position_qty.abs() * 1.1))
            * 1.05;
        api.set_max_worst_case_position(max_base);

        let side = if snap.position_qty > 0.0 {
            QuoteSide::Ask
        } else {
            QuoteSide::Bid
        };
        let limit_px = compute_flatten_limit_price(&cfg, side, bbo);
        let qty = quantize_down(snap.position_qty.abs(), cfg.arm.lot_size());
        if qty < cfg.arm.lot_size() {
            break;
        }
        let mut noop = |_coi: i64| Ok(());
        ioc_attempts += 1;
        match api
            .place_reduce_only_ioc(side, limit_px, qty, clock.now_unix_ms(), &mut noop)
            .await
        {
            PlaceOutcome::Accepted { .. } => {
                last_ioc_error = None;
            }
            PlaceOutcome::Rejected { message, .. }
            | PlaceOutcome::RateLimited { message, .. }
            | PlaceOutcome::Uncertain { message, .. } => {
                tracing::warn!(attempt, %message, "--flatten-once IOC attempt did not confirm");
                last_ioc_error = Some(message);
            }
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    }

    let end_ms = clock.now_unix_ms();
    let open_orders = api.active_orders_count(end_ms).await?;
    let after = api.position_and_equity(true, end_ms).await?;
    let flat_ok = open_orders == 0 && after.position_qty.abs() <= dust;
    ensure!(
        flat_ok,
        "--flatten-once did not verify flat: open_orders={open_orders}, pos={}, attempts={ioc_attempts}, last_err={:?}",
        after.position_qty,
        last_ioc_error
    );
    Ok(json!({
        "status": "flat_verified",
        "symbol": cfg.arm.symbol,
        "market_id": cfg.arm.market_id,
        "before_pos": before_pos,
        "after_pos": after.position_qty,
        "open_orders": open_orders,
        "ioc_attempts": ioc_attempts,
    }))
}
