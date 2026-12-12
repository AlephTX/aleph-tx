use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_command(
    cmd: OmsCommand,
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    budget: &mut LighterStandardBudget,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashSet<i64>,
    now_ms: u64,
) -> Result<()> {
    match cmd {
        OmsCommand::CancelOrder {
            coi,
            order_index,
            reason,
            ..
        } => {
            let _ = budget.try_admit_and_record_tx(
                now_ms,
                OrderIntentClass::Cancel,
                LighterTxType::CancelOrder,
                1,
            );
            oms.record_cancel_pending(coi, now_ms);
            match api.cancel_order(coi, order_index, now_ms).await {
                CancelOutcome::Submitted => {
                    budget.record_success();
                }
                CancelOutcome::AlreadyTerminal { status } => {
                    let cum_filled = oms.on_order_terminal(coi, &status, now_ms).unwrap_or(0.0);
                    if tracked_open_cois.remove(&coi) {
                        let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                            client_id: coi.to_string(),
                            order_id: order_index.map(|i| i.to_string()),
                            status,
                            filled_qty: format!("{cum_filled:.8}"),
                            avg_price: None,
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
                    oms.revert_cancel_pending_to_resting(coi, order_index);
                    tracing::warn!(coi, reason, %message, "cancel rate limited; reverted slot to Resting for retry");
                }
                CancelOutcome::Failed { message } => {
                    oms.revert_cancel_pending_to_resting(coi, order_index);
                    tracing::warn!(coi, reason, %message, "cancel failed; reverted slot to Resting for retry");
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
                    let _ = oms.record_place_pending(side, coi, price, qty, reduce_only, now_ms);
                    tracked_open_cois.insert(coi);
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
                    let resolved_coi = coi.or(signed_coi);
                    oms.on_place_rejected(side, resolved_coi, is_alo_reject, now_ms);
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
                        let _ = oms.record_place_pending(side, c, price, qty, reduce_only, now_ms);
                        tracked_open_cois.insert(c);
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
            let _ = budget.try_admit_and_record_tx(
                now_ms,
                OrderIntentClass::ReduceOnlyExit,
                LighterTxType::CreateOrder,
                1,
            );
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
                    tracked_open_cois.insert(coi);
                    let _ = journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                        client_id: coi.to_string(),
                        order_id: None,
                        journal_ns: journal_ns_from_ms(now_ms)?,
                        http_status: Some(200),
                        status: Some("ioc_sent".to_owned()),
                    });
                }
                PlaceOutcome::Rejected { coi, message, .. } => {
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
                        tracked_open_cois.insert(c);
                    }
                }
            }
        }
        OmsCommand::Halt { .. } => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn perform_clean_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut ExecutionJournal,
    tracked_open_cois: &mut HashSet<i64>,
    session_epoch: u16,
    clock: &C,
    sleep_step: bool,
) -> Result<()> {
    let now_ms = clock.now_unix_ms();
    if let Err(err) = api.cancel_all(now_ms).await {
        tracing::error!(error = %err, "cancel_all error during shutdown");
    }

    // Wait up to 10 rounds for open orders to drain to 0.
    let mut open_orders = usize::MAX;
    for _ in 0..10 {
        let t = clock.now_unix_ms();
        let _ = api.drain_private(t).await;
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

    // Resolve any tracked open COIs in the journal.
    let remaining_cois: Vec<i64> = tracked_open_cois.iter().copied().collect();
    for coi in remaining_cois {
        let t = clock.now_unix_ms();
        if let Ok(Some(status)) = api.terminal_order_status(coi, t).await {
            let cum_filled = oms.on_order_terminal(coi, &status, t).unwrap_or(0.0);
            tracked_open_cois.remove(&coi);
            let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                client_id: coi.to_string(),
                order_id: None,
                status,
                filled_qty: format!("{cum_filled:.8}"),
                avg_price: None,
                journal_ns: journal_ns_from_ms(t)?,
                positions: None,
            });
        }
    }

    // Check authoritative position and flatten any residual with up to 3 bounded reduce-only IOCs.
    let dust = cfg.arm.dust_tolerance();
    let mut final_pos = f64::NAN;
    for attempt in 0..3 {
        let t = clock.now_unix_ms();
        let snap = match api.position_and_equity(false, t).await {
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
        let bbo = match oms.last_target_bbo() {
            Some(b) => b,
            None => api.latest_bbo_rest(t).await?,
        };
        let (side, ref_px) = if final_pos > 0.0 {
            (QuoteSide::Ask, bbo.0)
        } else {
            (QuoteSide::Bid, bbo.1)
        };
        let slip = cfg.arm.ioc_slippage_bps / 1e4;
        let tick = cfg.arm.tick_size();
        let raw_limit = match side {
            QuoteSide::Ask => ref_px * (1.0 - slip),
            QuoteSide::Bid => ref_px * (1.0 + slip),
        };
        let limit_px = match side {
            QuoteSide::Ask => (raw_limit / tick).floor() * tick,
            QuoteSide::Bid => (raw_limit / tick).ceil() * tick,
        };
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
        if let PlaceOutcome::Accepted { coi } = res {
            let _ = journal.append(&ExecutionJournalRecord::IntentTerminal {
                client_id: coi.to_string(),
                order_id: None,
                status: "shutdown_ioc_sent".to_owned(),
                filled_qty: format!("{qty:.8}"),
                avg_price: Some(format!("{limit_px:.8}")),
                journal_ns: journal_ns_from_ms(clock.now_unix_ms())?,
                positions: None,
            });
        } else if let Some(coi) = signed_coi {
            let _ = journal.append(&ExecutionJournalRecord::IntentCancelledLocally {
                client_id: coi.to_string(),
                reason: format!("shutdown_flatten_failed_{attempt}"),
                journal_ns: journal_ns_from_ms(clock.now_unix_ms())?,
            });
        }
        if sleep_step {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    // Final verification pass: BOTH open_orders == 0 AND |final_pos| <= dust AND unresolved == 0.
    let end_ms = clock.now_unix_ms();
    if let Ok(cnt) = api.active_orders_count(end_ms).await {
        open_orders = cnt;
    }
    if let Ok(snap) = api.position_and_equity(false, end_ms).await {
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

/// Authorized one-shot cancel-all + reduce-only IOC flatten + flat verification.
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
    let snap = api.position_and_equity(false, now_ms).await?;
    let dust = cfg.arm.dust_tolerance();
    let mut flattened = false;
    if snap.position_qty.abs() > dust {
        let (bid, ask) = api.latest_bbo_rest(clock.now_unix_ms()).await?;
        let (side, ref_px) = if snap.position_qty > 0.0 {
            (QuoteSide::Ask, bid)
        } else {
            (QuoteSide::Bid, ask)
        };
        let slip = cfg.arm.ioc_slippage_bps / 1e4;
        let tick = cfg.arm.tick_size();
        let limit_px = match side {
            QuoteSide::Ask => ((ref_px * (1.0 - slip)) / tick).floor() * tick,
            QuoteSide::Bid => ((ref_px * (1.0 + slip)) / tick).ceil() * tick,
        };
        let qty = quantize_down(snap.position_qty.abs(), cfg.arm.lot_size());
        let mut noop = |_coi: i64| Ok(());
        let _ = api
            .place_reduce_only_ioc(side, limit_px, qty, clock.now_unix_ms(), &mut noop)
            .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        flattened = true;
    }
    let end_ms = clock.now_unix_ms();
    let open_orders = api.active_orders_count(end_ms).await?;
    let after = api.position_and_equity(false, end_ms).await?;
    let flat_ok = open_orders == 0 && after.position_qty.abs() <= dust;
    ensure!(
        flat_ok,
        "--flatten-once did not verify flat: open_orders={open_orders}, pos={}",
        after.position_qty
    );
    Ok(json!({
        "status": "flat_verified",
        "symbol": cfg.arm.symbol,
        "market_id": cfg.arm.market_id,
        "before_pos": snap.position_qty,
        "after_pos": after.position_qty,
        "open_orders": open_orders,
        "ioc_submitted": flattened,
    }))
}
