//! Test-only verbatim copy of the pre-`UnifiedOms` `ArcusMakerOms` (strategy file lines
//! 3182-3621 at tree `a9833150`), renamed `LegacyArcusMakerOms`. It is the reference model for
//! the differential test in `maker_oms_differential_tests`. Do not edit it to make a test pass.

use super::{
    CancelRpcOutcome, DirectLookup, HistoryLookup, MakerOrderState, OrderSide,
    ReconcileOrderAction, TrackedMakerOrder, is_known_intermediate_order_status,
};
use std::collections::BTreeMap;

/// OMS tracker ensuring no maker slot or journal intent is released before authoritative
/// terminal confirmation (`200` confirmed cancel or `/v1/order/{id}` / `/v1/openOrders` + `/v1/fills`).
#[derive(Debug, Clone)]
pub struct LegacyPlaceSubmit {
    pub order_seq: u64,
    pub side: OrderSide,
    pub client_id: String,
    pub intent_id: String,
    pub price: f64,
    pub qty: f64,
    pub now_ms: u64,
}

#[derive(Debug, Default)]
pub struct LegacyArcusMakerOms {
    orders: BTreeMap<u64, TrackedMakerOrder>,
}

impl LegacyArcusMakerOms {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.orders.is_empty()
    }

    pub fn len(&self) -> usize {
        self.orders.len()
    }

    pub fn get(&self, order_seq: u64) -> Option<&TrackedMakerOrder> {
        self.orders.get(&order_seq)
    }

    pub fn pending_cancel_seqs(&self) -> Vec<u64> {
        self.orders
            .values()
            .filter(|o| o.state == MakerOrderState::PendingCancel)
            .map(|o| o.order_seq)
            .collect()
    }

    pub fn has_pending_cancels(&self) -> bool {
        self.orders
            .values()
            .any(|o| o.state == MakerOrderState::PendingCancel)
    }

    pub fn all_orders(&self) -> impl Iterator<Item = &TrackedMakerOrder> {
        self.orders.values()
    }

    pub fn on_place_submit(&mut self, sub: LegacyPlaceSubmit) {
        self.orders.insert(
            sub.order_seq,
            TrackedMakerOrder {
                order_seq: sub.order_seq,
                side: sub.side,
                client_id: sub.client_id,
                intent_id: sub.intent_id,
                order_id: None,
                state: MakerOrderState::PendingCreate,
                price: sub.price,
                original_qty: sub.qty,
                remaining_qty: sub.qty,
                was_ever_open: false,
                created_at_ms: sub.now_ms,
                cancel_requested_at_ms: None,
                terminal_status: None,
                reconcile_attempts: 0,
                next_reconcile_at_ms: 0,
                venue_filled_at_ms: None,
                venue_filled_qty: 0.0,
                unapplied_fill_attempts: 0,
                unresolved_evidence_rounds: 0,
                budget_deferred_since_ms: None,
            },
        );
    }

    pub fn on_place_receipt(
        &mut self,
        order_seq: u64,
        http_status: u16,
        order_id: Option<String>,
        status: &str,
    ) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            if let Some(oid) = order_id {
                ord.order_id = Some(oid);
            }
            let is_open_200 = http_status == 200
                && matches!(
                    status.to_ascii_uppercase().as_str(),
                    "OPEN" | "PARTIALLY_FILLED" | "NEW"
                );
            if is_open_200 {
                ord.was_ever_open = true;
                if ord.state != MakerOrderState::PendingCancel {
                    ord.state = MakerOrderState::Open;
                }
            } else if ord.state == MakerOrderState::PendingCreate {
                ord.state = MakerOrderState::GatewayAccepted202;
            }
        }
    }

    pub fn on_place_rejected(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        self.orders.remove(&order_seq)
    }

    pub fn request_cancel(&mut self, order_seq: u64, now_ms: u64) -> Option<&TrackedMakerOrder> {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.state = MakerOrderState::PendingCancel;
            if ord.cancel_requested_at_ms.is_none() {
                ord.cancel_requested_at_ms = Some(now_ms);
            }
            Some(ord)
        } else {
            None
        }
    }

    /// Process the synchronous response to `cancel_by_client_id` / `cancel_by_order_id`.
    ///
    /// Never releases the order: the order stays `PendingCancel` with its worst-case reservation
    /// until a WS terminal update or `/v1/order/{id}` proves it terminal with every fill applied.
    /// A `200` body reporting `FILLED` is recorded as fill evidence, which can only extend the
    /// reservation.
    pub fn on_cancel_response(&mut self, order_seq: u64, outcome: &CancelRpcOutcome, now_ms: u64) {
        if let CancelRpcOutcome::GatewayTerminal { status } = outcome
            && status.eq_ignore_ascii_case("filled")
            && let Some(ord) = self.orders.get_mut(&order_seq)
        {
            ord.record_venue_terminal(status, None, now_ms);
        }
    }

    /// Apply an observed fill (by `client_id` or `order_id`).
    ///
    /// Returns the released order once it is fully filled, or once the venue has reported it
    /// terminal and this fill accounts for the last venue-reported filled quantity.
    pub fn on_fill_observed(
        &mut self,
        client_id: Option<&str>,
        order_id: Option<&str>,
        fill_qty: f64,
    ) -> Option<TrackedMakerOrder> {
        let seq = self.find_seq(client_id, order_id)?;
        let ord = self.orders.get_mut(&seq)?;
        ord.was_ever_open = true;
        ord.remaining_qty = (ord.remaining_qty - fill_qty).max(0.0);
        let fully_filled = ord.remaining_qty <= 1e-12;
        let terminal_and_accounted =
            ord.terminal_status.is_some() && !ord.has_unapplied_venue_fill();
        if fully_filled || terminal_and_accounted {
            return self.orders.remove(&seq);
        }
        None
    }

    /// Apply venue terminal evidence (`orders` WS channel, `recentClosedOrders`, or
    /// `/v1/order/{id}` after a complete fills backfill).
    ///
    /// `venue_filled_qty` is the cumulative filled quantity the venue reports
    /// (`originalSize − remainingSize`); `None` means unknown, which counts as fully filled for
    /// `FILLED` and as nothing for other statuses. Returns the released order when every
    /// reported fill is already applied. Otherwise the order keeps its reservation and is
    /// scheduled for REST reconciliation; the fill path releases it once the fill arrives.
    ///
    /// `now_ms == 0` asks for immediate reconciliation.
    pub fn on_venue_terminal(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) -> Option<TrackedMakerOrder> {
        let ord = self.orders.get_mut(&order_seq)?;
        ord.record_venue_terminal(status, venue_filled_qty, now_ms);
        if ord.has_unapplied_venue_fill() {
            return None;
        }
        self.orders.remove(&order_seq)
    }

    /// Reconcile an unresolved order against `/v1/order/{id}` and `/v1/openOrders`.
    ///
    /// Absence from `/v1/openOrders` counts as terminal evidence only when `/v1/order/{id}` was
    /// actually asked and had no record (`DirectLookup::NotFound`); a skipped lookup proves
    /// nothing. Any `Terminal` result still needs a complete fills backfill before release.
    pub fn evaluate_reconciliation(
        &mut self,
        order_seq: u64,
        direct: DirectLookup<'_>,
        in_open_orders: bool,
    ) -> ReconcileOrderAction {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return ReconcileOrderAction::NoChange;
        };
        if let DirectLookup::Found(v) = direct {
            if ord.order_id.is_none() {
                ord.order_id = Some(v.order_id.clone());
            }
            if v.is_open() || is_known_intermediate_order_status(&v.status) {
                // The venue has a documented record of the order: the evidence gap is closed.
                ord.unresolved_evidence_rounds = 0;
            }
            if v.is_open() {
                ord.was_ever_open = true;
                if matches!(
                    ord.state,
                    MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
                ) {
                    ord.state = MakerOrderState::Open;
                }
                if ord.state == MakerOrderState::PendingCancel {
                    return ReconcileOrderAction::NeedsCancelRetry;
                }
                return ReconcileOrderAction::NoChange;
            }
            if v.is_terminal() {
                return ReconcileOrderAction::Terminal {
                    status: v.status.to_ascii_lowercase(),
                    venue_filled_qty: v.filled_qty,
                };
            }
            if is_known_intermediate_order_status(&v.status) {
                // The venue has the order in a documented intermediate state (`ACK`,
                // `CANCEL_PENDING`, ...): it exists, so it is neither open for a cancel retry
                // nor proven gone.
                return ReconcileOrderAction::NoChange;
            }
            return ReconcileOrderAction::Unresolved {
                reason: format!("undocumented order status {:?}", v.status),
            };
        }
        if in_open_orders {
            ord.unresolved_evidence_rounds = 0;
            ord.was_ever_open = true;
            if matches!(
                ord.state,
                MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
            ) {
                ord.state = MakerOrderState::Open;
            }
            if ord.state == MakerOrderState::PendingCancel {
                return ReconcileOrderAction::NeedsCancelRetry;
            }
            return ReconcileOrderAction::NoChange;
        }
        if let Some(status) = ord.terminal_status.clone() {
            // The venue already reported this order terminal (WS or a `200` cancel body), so a
            // `/v1/order/{id}` 404 adds nothing. Keep the earlier status and the fill quantity it
            // reported, and let the caller wait for those fills.
            return ReconcileOrderAction::Terminal {
                status,
                venue_filled_qty: None,
            };
        }
        // Absent from `/v1/openOrders`, and either `/v1/order/{id}` had no record or there is no
        // `order_id` to ask (an uncertain placement). Neither proves the order terminal: a 404
        // only says the venue has no record for this account, and it may still be queued in the
        // gateway. Only the order's own history row, or a WS terminal update, can release it.
        ReconcileOrderAction::NeedsHistoryLookup
    }

    /// Classify an order from its `/v1/orders` row after `NeedsHistoryLookup`.
    ///
    /// A terminal row is release evidence with the row's cumulative fill quantity (release
    /// still needs a complete fills backfill). No row is `Unresolved`. A non-terminal row is
    /// handled like `/v1/order/{id}`.
    pub fn evaluate_history(
        &mut self,
        order_seq: u64,
        history: HistoryLookup<'_>,
    ) -> ReconcileOrderAction {
        match history {
            HistoryLookup::NotFound => {
                if self.orders.contains_key(&order_seq) {
                    ReconcileOrderAction::Unresolved {
                        reason: "absent from /v1/openOrders, /v1/order and /v1/orders".to_owned(),
                    }
                } else {
                    ReconcileOrderAction::NoChange
                }
            }
            HistoryLookup::Found(v) => {
                let in_open = v.is_open();
                self.evaluate_reconciliation(order_seq, DirectLookup::Found(v), in_open)
            }
        }
    }

    /// Record terminal evidence from a reconcile lookup without releasing, so the fills window
    /// of the same round can cover every fill the venue reported. Idempotent: reported fill
    /// quantities only ratchet upward.
    pub fn record_terminal_evidence(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.record_venue_terminal(status, venue_filled_qty, now_ms);
        }
    }

    /// Count a reconcile round without authoritative evidence and schedule the next one with the
    /// usual backoff. Returns the number of such rounds so the caller can fail closed at
    /// `MAX_UNRESOLVED_EVIDENCE_ROUNDS`.
    pub fn record_unresolved_round(&mut self, order_seq: u64, now_ms: u64) -> u32 {
        self.record_reconcile_no_change(order_seq, now_ms);
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.unresolved_evidence_rounds = ord.unresolved_evidence_rounds.saturating_add(1);
        ord.unresolved_evidence_rounds
    }

    pub fn remove(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
        self.orders.remove(&order_seq)
    }

    pub fn find_seq(&self, client_id: Option<&str>, order_id: Option<&str>) -> Option<u64> {
        self.orders.iter().find_map(|(&seq, ord)| {
            let cid_match = client_id.is_some_and(|cid| cid == ord.client_id);
            let oid_match = order_id.is_some_and(|oid| ord.order_id.as_deref() == Some(oid));
            (cid_match || oid_match).then_some(seq)
        })
    }

    /// Backfill missing `order_id` when `/v1/openOrders` confirms a `PendingCreate`/`GatewayAccepted202`
    /// order so follow-up `/v1/order/{id}` direct lookups can verify it.
    pub fn set_order_id(&mut self, order_seq: u64, order_id: &str) {
        if let Some(ord) = self.orders.get_mut(&order_seq)
            && ord.order_id.is_none()
        {
            ord.order_id = Some(order_id.to_owned());
        }
    }

    /// Promote a tracked order to confirmed `Open` when observed resting via private WS.
    /// Returns `(order_seq, needs_cancel_retry)` if matched.
    pub fn mark_open(
        &mut self,
        client_id: Option<&str>,
        order_id: Option<&str>,
    ) -> Option<(u64, bool)> {
        let seq = self.find_seq(client_id, order_id)?;
        let ord = self.orders.get_mut(&seq)?;
        if let Some(oid) = order_id
            && ord.order_id.is_none()
        {
            ord.order_id = Some(oid.to_owned());
        }
        ord.was_ever_open = true;
        if matches!(
            ord.state,
            MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202
        ) {
            ord.state = MakerOrderState::Open;
        }
        Some((seq, ord.state == MakerOrderState::PendingCancel))
    }

    /// Return order sequences currently due for REST reconciliation at `now_ms`.
    pub fn due_reconcile_seqs(&self, now_ms: u64, private_ws_healthy: bool) -> Vec<u64> {
        self.orders
            .values()
            .filter(|ord| {
                if now_ms < ord.next_reconcile_at_ms {
                    return false;
                }
                let pending_cancel_due = ord.state == MakerOrderState::PendingCancel
                    && (!private_ws_healthy
                        || ord
                            .cancel_requested_at_ms
                            .is_some_and(|t| now_ms.saturating_sub(t) >= 1_000));
                let venue_filled_due = ord
                    .venue_filled_at_ms
                    .is_some_and(|t| t == 0 || now_ms.saturating_sub(t) >= 250);
                pending_cancel_due || venue_filled_due
            })
            .map(|ord| ord.order_seq)
            .collect()
    }

    /// Record an inconclusive REST reconciliation (`NoChange`), scheduling exponential backoff:
    /// `2s -> 4s -> 8s -> 16s -> 32s -> 60s`.
    pub fn record_reconcile_no_change(&mut self, order_seq: u64, now_ms: u64) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.reconcile_attempts = ord.reconcile_attempts.saturating_add(1);
            let shift = ord.reconcile_attempts.saturating_sub(1).min(5);
            let backoff_ms = (2_000_u64 << shift).min(60_000);
            ord.next_reconcile_at_ms = now_ms.saturating_add(backoff_ms);
        }
    }

    /// Record a reconcile round where a complete fills backfill still left venue-reported fills
    /// unapplied (fills index lag). The order keeps its slot and worst-case reservation and is
    /// retried in 1 s. Returns the number of such rounds so the caller can fail closed.
    pub fn record_unapplied_terminal_fill(&mut self, order_seq: u64, now_ms: u64) -> u32 {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.venue_filled_at_ms.get_or_insert(now_ms);
        ord.unapplied_fill_attempts = ord.unapplied_fill_attempts.saturating_add(1);
        ord.next_reconcile_at_ms = now_ms.saturating_add(1_000);
        ord.unapplied_fill_attempts
    }

    /// Defer a reconcile round because the IP budget cannot fund it yet. Retries in 1 s and is
    /// not counted as fills lag or as an inconclusive round. Returns how long this order's
    /// reconciliation has been deferred, so the caller can fail closed when the budget does not
    /// recover.
    pub fn defer_for_budget(&mut self, order_seq: u64, now_ms: u64) -> u64 {
        let Some(ord) = self.orders.get_mut(&order_seq) else {
            return 0;
        };
        ord.next_reconcile_at_ms = now_ms.saturating_add(1_000);
        let since = *ord.budget_deferred_since_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since)
    }

    /// Clear the budget-deferral clock after a funded reconcile round for `order_seq`.
    pub fn clear_budget_deferral(&mut self, order_seq: u64) {
        if let Some(ord) = self.orders.get_mut(&order_seq) {
            ord.budget_deferred_since_ms = None;
        }
    }

    pub fn drain_all(&mut self) -> Vec<TrackedMakerOrder> {
        let keys: Vec<u64> = self.orders.keys().copied().collect();
        keys.into_iter()
            .filter_map(|k| self.orders.remove(&k))
            .collect()
    }
}
