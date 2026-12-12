//! Apply private fills and reconcile order receipts before releasing tracked intents.

use super::*;

pub(super) fn apply_drained_fills(
    priv_snap: &PrivateDrainSnapshot,
    cfg: &LighterQueueMmConfig,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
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
                && journal.tracked.remove(&coi).is_some()
            {
                journal.outcome(&ExecutionJournalRecord::IntentTerminal {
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

pub(super) fn resolve_terminal(
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    coi: i64,
    order_index: Option<i64>,
    now_ms: u64,
    status: String,
    (filled_qty, avg_price): (Option<f64>, Option<f64>),
) -> Result<()> {
    let cumulative = oms.on_order_terminal(coi, &status, now_ms);
    if journal.tracked.remove(&coi).is_none() {
        return Ok(());
    }
    let qty = filled_qty
        .unwrap_or_default()
        .max(cumulative.map_or(0.0, |(q, _)| q));
    let avg = avg_price.or_else(|| cumulative.and_then(|(_, p)| p));
    journal.outcome(&ExecutionJournalRecord::IntentTerminal {
        client_id: coi.to_string(),
        order_id: order_index.map(|i| i.to_string()),
        status,
        filled_qty: format!("{qty:.8}"),
        avg_price: avg.map(|p| format!("{p:.8}")),
        journal_ns: journal_ns_from_ms(now_ms)?,
        positions: None,
    });
    Ok(())
}

pub(super) fn resolve_missing(
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    coi: i64,
    now_ms: u64,
    reason: &str,
) -> Result<()> {
    let cum = oms.on_order_terminal(coi, "not_found_on_venue", now_ms);
    if journal.tracked.remove(&coi).is_none() {
        return Ok(());
    }
    let (qty, vwap) = cum.unwrap_or((0.0, None));
    let client_id = coi.to_string();
    let journal_ns = journal_ns_from_ms(now_ms)?;
    let record = if qty > 0.0 {
        ExecutionJournalRecord::IntentTerminal {
            client_id,
            order_id: None,
            status: "not_found_after_partial".to_owned(),
            filled_qty: format!("{qty:.8}"),
            avg_price: vwap.map(|p| format!("{p:.8}")),
            journal_ns,
            positions: None,
        }
    } else {
        ExecutionJournalRecord::IntentCancelledLocally {
            client_id,
            reason: reason.to_owned(),
            journal_ns,
        }
    };
    journal.outcome(&record);
    Ok(())
}

pub(super) async fn reconcile_inflight_orders(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    priv_snap: &PrivateDrainSnapshot,
    now_ms: u64,
) -> Result<()> {
    for side in [QuoteSide::Bid, QuoteSide::Ask] {
        let slot_copy = match side {
            QuoteSide::Bid => oms.bid_slot().clone(),
            QuoteSide::Ask => oms.ask_slot().clone(),
        };
        let (check_coi, sent_at_ms) = match slot_copy {
            SideSlot::PlacePending {
                coi, placed_at_ms, ..
            } if now_ms.saturating_sub(placed_at_ms) >= INFLIGHT_STALE_RECONCILE_MS => {
                (Some(coi), placed_at_ms)
            }
            SideSlot::CancelPending {
                coi,
                cancel_sent_ms,
                placed_at_ms,
                ..
            } if now_ms.saturating_sub(cancel_sent_ms) >= 500 => (Some(coi), placed_at_ms),
            SideSlot::Resting {
                coi, placed_at_ms, ..
            } if priv_snap.ws_ready && !priv_snap.active_orders.iter().any(|o| o.coi == coi) => {
                (Some(coi), placed_at_ms)
            }
            _ => (None, 0),
        };
        if let Some(coi) = check_coi {
            let lookup = api.lookup_order_status(coi, now_ms).await;
            match lookup {
                Ok(OrderLookupStatus::Terminal {
                    status,
                    filled_qty,
                    avg_price,
                }) => {
                    let post_drain = api.drain_private(now_ms).await;
                    apply_drained_fills(&post_drain, cfg, oms, journal, now_ms)?;
                    resolve_terminal(
                        oms,
                        journal,
                        coi,
                        None,
                        now_ms,
                        status,
                        (filled_qty, avg_price),
                    )?;
                }
                Ok(OrderLookupStatus::NotFoundOnVenue)
                    if now_ms.saturating_sub(sent_at_ms) >= INFLIGHT_STALE_RECONCILE_MS =>
                {
                    let post_drain = api.drain_private(now_ms).await;
                    apply_drained_fills(&post_drain, cfg, oms, journal, now_ms)?;
                    resolve_missing(
                        oms,
                        journal,
                        coi,
                        now_ms,
                        "not_found_on_venue_after_reconcile",
                    )?;
                }
                _ => {
                    if let SideSlot::CancelPending {
                        coi: cp_coi,
                        cancel_sent_ms,
                        ..
                    } = slot_copy
                        && now_ms.saturating_sub(cancel_sent_ms) >= 1_000
                    {
                        let live_oi = priv_snap
                            .active_orders
                            .iter()
                            .find(|o| o.coi == cp_coi)
                            .map(|o| o.order_index);
                        oms.revert_cancel_pending_to_active(
                            cp_coi,
                            live_oi,
                            now_ms.saturating_add(CANCEL_RETRY_BACKOFF_MS),
                        );
                    }
                }
            }
        }
    }

    // Reconcile any tracked in-flight reduce-only IOC past Lighter's taker speedbump.
    if let Some(ioc) = oms.inflight_ioc().cloned()
        && now_ms.saturating_sub(ioc.sent_at_ms) >= 500
    {
        match api.lookup_order_status(ioc.coi, now_ms).await {
            Ok(OrderLookupStatus::Terminal {
                status,
                filled_qty,
                avg_price,
            }) => {
                let post_drain = api.drain_private(now_ms).await;
                apply_drained_fills(&post_drain, cfg, oms, journal, now_ms)?;
                resolve_terminal(
                    oms,
                    journal,
                    ioc.coi,
                    None,
                    now_ms,
                    status,
                    (filled_qty, avg_price),
                )?;
            }
            Ok(OrderLookupStatus::NotFoundOnVenue)
                if now_ms.saturating_sub(ioc.sent_at_ms) >= INFLIGHT_STALE_RECONCILE_MS =>
            {
                let post_drain = api.drain_private(now_ms).await;
                apply_drained_fills(&post_drain, cfg, oms, journal, now_ms)?;
                resolve_missing(
                    oms,
                    journal,
                    ioc.coi,
                    now_ms,
                    "ioc_not_found_on_venue_after_reconcile",
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

// A filled IOC can reach the private stream before the REST replica. Only
// retry that inconsistency. Never use elapsed time as proof of a flat account.
pub(super) async fn shutdown_position(
    api: &dyn QueueVenueApi,
    clock: &impl Clock,
    after_ioc: bool,
    expect_flat: bool,
    dust: f64,
) -> Result<f64> {
    let read = || async {
        let pos = api
            .position_and_equity(true, clock.now_unix_ms())
            .await?
            .position_qty;
        ensure!(pos.is_finite(), "non-finite shutdown position");
        Ok(pos)
    };
    if !after_ioc {
        return read().await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result: Result<f64> = read().await;
            let behind = match &result {
                Err(err) => {
                    err.is::<crate::exchanges::lighter::position::PositionBehindWatermark>()
                }
                Ok(pos) => expect_flat && pos.abs() > dust,
            };
            if !behind {
                return result;
            }
            ensure!(
                !api.is_waf_tripped(),
                "REST blocked during shutdown convergence"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("shutdown position did not converge within 2s")?
}

pub(super) struct ShutdownLookups {
    pub quiet: bool,
    pub missing: Vec<i64>,
    pub wait_until_ms: u64,
    pub filled_ioc: bool,
}

pub(super) async fn resolve_tracked_cois_at_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    verify_missing: bool,
    clock: &C,
) -> Result<ShutdownLookups> {
    let mut checks = ShutdownLookups {
        quiet: true,
        missing: Vec::new(),
        wait_until_ms: 0,
        filled_ioc: false,
    };
    let remaining_cois: Vec<(i64, u64)> = journal.tracked.iter().map(|(&c, &ts)| (c, ts)).collect();
    for (coi, created_at_ms) in remaining_cois {
        let t = clock.now_unix_ms();
        match api.lookup_order_status(coi, t).await {
            Ok(OrderLookupStatus::Terminal {
                status,
                filled_qty,
                avg_price,
            }) => {
                let post_drain = api.drain_private(t).await;
                checks.quiet &= quiet_snapshot(&post_drain);
                // A terminal receipt can precede both the WS fill and the REST
                // position update. It can veto a duplicate, never prove flat.
                checks.filled_ioc |= oms.inflight_ioc().is_some_and(|ioc| {
                    ioc.coi == coi
                        && filled_qty.is_some_and(|q| {
                            q.is_finite()
                                && q + cfg.arm.dust_tolerance()
                                    >= ioc.qty.max(oms.position_qty().abs())
                        })
                });
                apply_drained_fills(&post_drain, cfg, oms, journal, t)?;
                resolve_terminal(oms, journal, coi, None, t, status, (filled_qty, avg_price))?;
            }
            Ok(OrderLookupStatus::NotFoundOnVenue) if verify_missing => {
                let deadline = created_at_ms.saturating_add(INFLIGHT_STALE_RECONCILE_MS);
                if t >= deadline {
                    checks.missing.push(coi);
                } else {
                    // One shared wait for all young intents. A second lookup must
                    // start after the deadline, even if this lookup itself was slow.
                    checks.wait_until_ms = checks.wait_until_ms.max(deadline);
                }
            }
            _ => {}
        }
    }
    Ok(checks)
}

pub(super) fn quiet_snapshot(snap: &PrivateDrainSnapshot) -> bool {
    snap.ws_ready && no_private_updates(snap)
}

pub(super) fn no_private_updates(snap: &PrivateDrainSnapshot) -> bool {
    snap.stream_lost_events == 0 && snap.active_orders.is_empty() && snap.new_fills.is_empty()
}
