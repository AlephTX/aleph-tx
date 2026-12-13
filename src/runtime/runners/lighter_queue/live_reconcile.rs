//! Apply private fills and reconcile order receipts before releasing tracked intents.

use super::super::{oms::InflightIoc, venue::QueueFillEvent};
use super::*;
use crate::exchanges::lighter::position::{PositionBehindWatermark, transaction_time_ms};

pub(super) fn apply_drained_fills(
    priv_snap: &PrivateDrainSnapshot,
    cfg: &LighterQueueMmConfig,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    now_ms: u64,
) -> Result<()> {
    apply_fills(priv_snap, cfg, oms, journal, now_ms, |_| {})
}

fn apply_fills(
    priv_snap: &PrivateDrainSnapshot,
    cfg: &LighterQueueMmConfig,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    now_ms: u64,
    mut applied: impl FnMut(&QueueFillEvent),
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
            applied(fill);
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
) -> Result<Option<ShutdownFills>> {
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
                let mut fills = ShutdownFills::new(oms);
                let dust = cfg.arm.dust_tolerance();
                fills.observe_receipt(oms, ioc.coi, filled_qty, dust);
                fills.apply(&post_drain, cfg, oms, journal, now_ms)?;
                resolve_terminal(
                    oms,
                    journal,
                    ioc.coi,
                    None,
                    now_ms,
                    status,
                    (filled_qty, avg_price),
                )?;
                // Persist the terminal outcome once, but never release stale OMS
                // inventory to the next strategy tick before its fill is accounted.
                if let (Some(q), Some(tracked)) = (filled_qty, &fills.ioc)
                    && (!q.is_finite() || (q - tracked.filled_qty).abs() > dust)
                {
                    if !q.is_finite() || q < tracked.filled_qty {
                        fills.maker_delta = None;
                    }
                    return Ok(Some(fills));
                }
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
    Ok(None)
}

// A terminal receipt vetoes another IOC even before the private fill is visible.
// Only independently applied fills and a covering position can prove a new residual.
pub(super) struct ShutdownFills {
    makers: [Option<i64>; 2],
    ioc: Option<InflightIoc>,
    receipt_target: Option<f64>,
    maker_delta: Option<f64>,
}

impl ShutdownFills {
    pub(super) fn new(oms: &LighterQueueOms) -> Self {
        Self {
            makers: [oms.bid_slot().coi(), oms.ask_slot().coi()],
            ioc: oms.inflight_ioc().cloned(),
            receipt_target: None,
            maker_delta: Some(0.0),
        }
    }

    pub(super) fn apply(
        &mut self,
        snap: &PrivateDrainSnapshot,
        cfg: &LighterQueueMmConfig,
        oms: &mut LighterQueueOms,
        journal: &mut SessionJournal<'_>,
        now_ms: u64,
    ) -> Result<()> {
        if self.ioc.is_some() && (!snap.ws_ready || snap.stream_lost_events != 0) {
            self.maker_delta = None;
        }
        apply_fills(snap, cfg, oms, journal, now_ms, |fill| {
            let Some(ioc) = &mut self.ioc else { return };
            let (maker, delta) = match fill.side {
                QuoteSide::Bid => (self.makers[0], fill.size),
                QuoteSide::Ask => (self.makers[1], -fill.size),
            };
            if fill.trade_id <= 0 || fill.coi.is_none() {
                self.maker_delta = None;
            } else if fill.coi == Some(ioc.coi) && fill.side == ioc.side {
                ioc.filled_qty += fill.size;
                // A later private trade can contradict a partial terminal receipt.
                // A REST replica echoing its old remainder must not authorize another IOC.
                if self.receipt_target.is_some_and(|remaining| {
                    ioc.filled_qty + remaining.abs() > ioc.qty + cfg.arm.dust_tolerance()
                }) {
                    self.maker_delta = None;
                }
            } else if fill.coi == maker {
                if let Some(q) = &mut self.maker_delta {
                    *q += delta;
                }
            } else {
                self.maker_delta = None;
            }
        })
    }

    pub(super) fn track_submission(&mut self, oms: &LighterQueueOms) {
        // Start before the first drain. A maker can arrive before the IOC lookup.
        // A rejected submission must not erase a previously proven residual.
        if let Some(ioc) = oms.inflight_ioc() {
            self.ioc = Some(ioc.clone());
            self.receipt_target = None;
            self.maker_delta = Some(0.0);
        }
    }

    fn observe_receipt(&mut self, oms: &LighterQueueOms, coi: i64, filled: Option<f64>, dust: f64) {
        let (Some(ioc), Some(q)) = (&self.ioc, filled) else {
            return;
        };
        if ioc.coi != coi || q <= ioc.filled_qty + dust {
            return;
        }
        // The venue reports a cumulative quantity. Never subtract it again from
        // a position that can already include some or all of the fills.
        let sign = if ioc.side == QuoteSide::Ask {
            1.0
        } else {
            -1.0
        };
        let pending = sign * (ioc.qty - ioc.filled_qty);
        if !q.is_finite()
            || q > ioc.qty + dust
            || (!self.has_new_exposure(dust) && (oms.position_qty() - pending).abs() > dust)
        {
            self.maker_delta = None;
        }
        self.receipt_target = Some(if ioc.qty - q <= dust {
            0.0
        } else {
            sign * (ioc.qty - q)
        });
    }

    pub(super) fn pending_residual(&self) -> bool {
        self.receipt_target.is_some_and(|q| q != 0.0)
    }

    pub(super) fn after_ioc(&self) -> bool {
        self.ioc.is_some()
    }

    pub(super) fn has_new_exposure(&self, dust: f64) -> bool {
        self.maker_delta.is_none_or(|q| q.abs() > dust)
    }

    pub(super) fn full(&self, dust: f64) -> bool {
        self.receipt_target == Some(0.0)
            || self
                .ioc
                .as_ref()
                .is_some_and(|ioc| ioc.filled_qty + dust >= ioc.qty)
    }

    pub(super) fn expected(
        &self,
        snap: &PrivateDrainSnapshot,
        position: f64,
        dust: f64,
    ) -> Result<Option<f64>> {
        if !self.has_new_exposure(dust) {
            let flat = self.full(dust)
                || position.abs() <= dust
                || snap.position.is_some_and(|p| p.abs() <= dust);
            return Ok(self.receipt_target.or(flat.then_some(0.0)));
        }
        // Only the current ready WS proof counts. The adapter rejects snapshots
        // older than either fill. REST must independently agree before resizing.
        if let (Some(ioc), Some(q), Some(pos)) = (&self.ioc, self.maker_delta, snap.position)
            && !snap.entry_blocked
            && snap.active_orders.is_empty()
            && snap
                .position_tx_time
                .and_then(transaction_time_ms)
                .is_some()
            && (ioc.filled_qty - ioc.qty).abs() <= dust
            && q.abs() > dust
            && (pos - q).abs() <= dust
            && (position - q).abs() <= dust
        {
            return Ok(Some(pos));
        }
        bail!("shutdown residual lacks independent fill and position evidence")
    }
}

// One-shot flatten has no OMS. A cumulative receipt sets the only signed
// residual that can authorize a retry. WS fills corroborate it, never add to it.
pub(super) struct FlattenReceipt {
    coi: i64,
    side: QuoteSide,
    unseen: f64,
    pub(super) target: f64,
}

impl FlattenReceipt {
    pub(super) fn new(
        coi: i64,
        side: QuoteSide,
        pos: f64,
        qty: f64,
        filled: f64,
        dust: f64,
    ) -> Result<Self> {
        ensure!(
            filled.is_finite() && filled >= 0.0 && filled <= qty + dust,
            "invalid flatten IOC fill quantity"
        );
        let remaining = pos - filled.copysign(pos);
        Ok(Self {
            coi,
            side,
            unseen: filled,
            target: if remaining.abs() <= dust {
                0.0
            } else {
                remaining
            },
        })
    }

    pub(super) fn observe(&mut self, snap: &PrivateDrainSnapshot, dust: f64) -> Result<()> {
        if self.target == 0.0 {
            return Ok(());
        }
        ensure!(
            snap.stream_lost_events == 0
                && snap.active_orders.is_empty()
                && snap
                    .position
                    .is_none_or(|p| (p - self.target).abs() <= dust),
            "cannot confirm flatten IOC residual from private stream"
        );
        for fill in &snap.new_fills {
            ensure!(
                fill.coi == Some(self.coi)
                    && fill.side == self.side
                    && fill.size.is_finite()
                    && fill.size > 0.0
                    && fill.size <= self.unseen + dust,
                "private fill conflicts with flatten IOC receipt"
            );
            self.unseen -= fill.size;
        }
        Ok(())
    }
}

// A maker or IOC fill can reach the private stream before the REST replica.
// Only the typed lag or a post-IOC mismatch may wait for convergence.
pub(super) async fn shutdown_position(
    api: &dyn QueueVenueApi,
    clock: &impl Clock,
    after_ioc: bool,
    expected: Option<f64>,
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
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result: Result<f64> = read().await;
            let behind = match &result {
                Err(err) => err.is::<PositionBehindWatermark>(),
                Ok(pos) => after_ioc && expected.is_some_and(|qty| (pos - qty).abs() > dust),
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
}

pub(super) async fn resolve_tracked_cois_at_shutdown<C: Clock>(
    cfg: &LighterQueueMmConfig,
    api: &dyn QueueVenueApi,
    oms: &mut LighterQueueOms,
    journal: &mut SessionJournal<'_>,
    fills: &mut ShutdownFills,
    verify_missing: bool,
    clock: &C,
) -> Result<ShutdownLookups> {
    let mut checks = ShutdownLookups {
        quiet: true,
        missing: Vec::new(),
        wait_until_ms: 0,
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
                fills.observe_receipt(oms, coi, filled_qty, cfg.arm.dust_tolerance());
                fills.apply(&post_drain, cfg, oms, journal, t)?;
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
