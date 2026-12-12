//! Shared Lighter WebSocket session, WAF/405 REST circuit breaker, monotonic
//! per-lane nonce reconciliation state, and static precision validation for
//! both **Lighter Core** and **Lighter Robinhood** runners.

use super::private_ws::{
    FillConflict, LighterAuthProvider, LighterPrivateWs, LighterPrivateWsConfig,
    LighterPrivateWsEvent, LighterRestFallbackHint, LighterWatermarkTracker, LighterWsFill,
    LighterWsOrder, LighterWsPosition,
};
use super::trading::{OrderDetail, PositionEvidence, recovery::HistoricalOrder};
use super::ws_codec::{LighterWsCodec, LighterWsOp, resolve_lighter_ws_url};
use super::ws_session_helpers::{
    is_terminal_ws_status, ws_order_to_detail, ws_order_to_historical,
};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::transport::ws_exec::{WsExecEvent, WsExecutionConfig, WsExecutionTransport};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[path = "ws_session_submit.rs"]
mod submit;

const MAX_CACHED_COI_ORDERS: usize = 8_192;
const MAX_LATE_OUTCOMES: usize = 256;
const DEFAULT_WS_SUBMIT_TIMEOUT: Duration = Duration::from_secs(12);

pub use super::rest_guard::{LighterMarketPrecision, RestWafCircuitBreaker, WafBreakerTrip};
pub use super::ws_session_helpers::{
    LaneNonceState, LighterWsDrainSummary, LighterWsLateOutcome, LighterWsTxOutcome,
};

/// Unified authenticated private WS + WS order execution session for Lighter Core and RH.
pub struct LighterWsSession {
    domain: LighterDomain,
    account_index: i64,
    market_id: i64,
    _private_ws: Option<LighterPrivateWs>,
    private_rx: mpsc::Receiver<LighterPrivateWsEvent>,
    exec_ws: Option<WsExecutionTransport<LighterWsOp>>,
    exec_rx: mpsc::Receiver<WsExecEvent>,
    waf_breaker: Arc<RestWafCircuitBreaker>,
    watermarks: LighterWatermarkTracker,
    lane_states: BTreeMap<i64, LaneNonceState>,
    connection_epoch: u64,
    connected: bool,
    exec_stream_healthy: bool,
    orders_snapshot_received: bool,
    positions_snapshot_received: bool,
    entry_blocked: bool,
    active_orders: BTreeMap<i64, LighterWsOrder>,
    orders_by_coi: BTreeMap<i64, (LighterWsOrder, Option<u64>)>,
    orders_by_coi_order: VecDeque<i64>,
    last_signed_order: Option<(String, i64)>,
    position: Option<PositionEvidence>,
    last_fallback_hint: Option<LighterRestFallbackHint>,
    pending_fills: Vec<LighterWsFill>,
    pending_stream_lost: usize,
    pending_late_outcomes: VecDeque<LighterWsLateOutcome>,
    recent_late_outcomes: VecDeque<LighterWsLateOutcome>,
    ws_submit_timeout: Duration,
    next_request_seq: u64,
}

impl LighterWsSession {
    /// Spawn a live Lighter WS session covering both `LighterPrivateWs` and `jsonapi/sendtx`.
    pub fn spawn(
        domain: LighterDomain,
        explicit_ws_url: Option<&str>,
        account_index: i64,
        market_id: i64,
        auth: Arc<dyn LighterAuthProvider>,
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> Result<Self> {
        let ws_url = resolve_lighter_ws_url(domain, explicit_ws_url)?;
        let mut priv_cfg =
            LighterPrivateWsConfig::for_market(domain, account_index, market_id, auth)?;
        priv_cfg.endpoint_url = ws_url.clone();
        let (private_ws, private_rx) = LighterPrivateWs::spawn(priv_cfg)?;

        let exec_cfg = WsExecutionConfig::new(ws_url);
        let (exec_ws, exec_rx) = WsExecutionTransport::spawn(exec_cfg, LighterWsCodec::new())?;

        Ok(Self::from_parts(
            domain,
            account_index,
            market_id,
            Some(private_ws),
            private_rx,
            Some(exec_ws),
            exec_rx,
            waf_breaker,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        domain: LighterDomain,
        account_index: i64,
        market_id: i64,
        private_ws: Option<LighterPrivateWs>,
        private_rx: mpsc::Receiver<LighterPrivateWsEvent>,
        exec_ws: Option<WsExecutionTransport<LighterWsOp>>,
        exec_rx: mpsc::Receiver<WsExecEvent>,
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> Self {
        Self {
            domain,
            account_index,
            market_id,
            _private_ws: private_ws,
            private_rx,
            exec_ws,
            exec_rx,
            waf_breaker,
            watermarks: LighterWatermarkTracker::default(),
            lane_states: BTreeMap::new(),
            connection_epoch: 0,
            connected: false,
            exec_stream_healthy: false,
            orders_snapshot_received: false,
            positions_snapshot_received: false,
            entry_blocked: true,
            active_orders: BTreeMap::new(),
            orders_by_coi: BTreeMap::new(),
            orders_by_coi_order: VecDeque::with_capacity(MAX_CACHED_COI_ORDERS),
            last_signed_order: None,
            position: None,
            last_fallback_hint: None,
            pending_fills: Vec::new(),
            pending_stream_lost: 0,
            pending_late_outcomes: VecDeque::new(),
            recent_late_outcomes: VecDeque::new(),
            ws_submit_timeout: DEFAULT_WS_SUBMIT_TIMEOUT,
            next_request_seq: 1,
        }
    }

    pub fn domain(&self) -> LighterDomain {
        self.domain
    }

    pub fn waf_breaker(&self) -> &Arc<RestWafCircuitBreaker> {
        &self.waf_breaker
    }

    pub fn set_ws_submit_timeout(&mut self, timeout: Duration) {
        self.ws_submit_timeout = timeout;
    }

    pub fn entry_blocked(&self) -> bool {
        self.entry_blocked
    }

    pub fn has_exec_transport(&self) -> bool {
        self.exec_ws.is_some()
    }

    pub fn exec_stream_healthy(&self) -> bool {
        self.exec_stream_healthy
    }

    pub fn can_submit_via_ws(&self) -> bool {
        self.exec_ws.is_some() && self.exec_stream_healthy
    }

    pub fn recent_late_outcomes(&self) -> &VecDeque<LighterWsLateOutcome> {
        &self.recent_late_outcomes
    }

    pub fn is_ws_ready(&self) -> bool {
        self.connected
            && (self.exec_ws.is_none() || self.exec_stream_healthy)
            && self.orders_snapshot_received
            && self.positions_snapshot_received
            && !self.any_lane_reconciling()
    }

    pub fn any_lane_reconciling(&self) -> bool {
        self.lane_states
            .values()
            .any(|st| matches!(st, LaneNonceState::Reconciling { .. }))
    }

    pub fn lane_state(&self, api_key_index: i64) -> LaneNonceState {
        self.lane_states
            .get(&api_key_index)
            .copied()
            .unwrap_or(LaneNonceState::Ready)
    }

    pub fn mark_lane_ambiguous(&mut self, api_key_index: i64, nonce: i64, now_ms: u64) {
        let updated = match self.lane_states.get(&api_key_index).copied() {
            Some(LaneNonceState::Reconciling {
                ambiguous_nonce,
                since_ms,
            }) => LaneNonceState::Reconciling {
                ambiguous_nonce: ambiguous_nonce.max(nonce),
                since_ms,
            },
            _ => LaneNonceState::Reconciling {
                ambiguous_nonce: nonce,
                since_ms: now_ms,
            },
        };
        self.lane_states.insert(api_key_index, updated);
        self.recompute_entry_blocked();
        tracing::warn!(
            api_key_index,
            ambiguous_nonce = nonce,
            "Lighter API-key lane entered Reconciling after ambiguous send; blocking new entries"
        );
    }

    /// Clear `Reconciling` ONLY when `confirmed_next_nonce > ambiguous_nonce`.
    pub fn try_clear_reconciling(
        &mut self,
        api_key_index: i64,
        confirmed_next_nonce: i64,
    ) -> Result<bool> {
        let Some(LaneNonceState::Reconciling {
            ambiguous_nonce, ..
        }) = self.lane_states.get(&api_key_index).copied()
        else {
            return Ok(true);
        };
        ensure!(
            confirmed_next_nonce > ambiguous_nonce,
            "cannot clear Reconciling lane {api_key_index}: confirmed_next_nonce={confirmed_next_nonce} <= ambiguous_nonce={ambiguous_nonce}"
        );
        self.lane_states
            .insert(api_key_index, LaneNonceState::Ready);
        self.recompute_entry_blocked();
        Ok(true)
    }

    pub fn position_evidence(&self) -> Option<PositionEvidence> {
        self.position
    }

    /// The last frame can regress within one drain. Keep the highest market
    /// position time available to consumers that must reject a stale frame.
    pub(crate) fn position_transaction_time(&self) -> Option<u64> {
        self.watermarks
            .position_transaction_time(self.account_index, self.market_id)
    }

    pub(crate) fn has_pending_position_gap(&self) -> bool {
        self.pending_stream_lost > 0
            || self
                .pending_fills
                .iter()
                .any(|fill| fill.transaction_time.is_none())
    }

    pub(crate) fn remember_signed_order(&mut self, hash: String, coi: i64) {
        self.last_signed_order = Some((hash, coi));
    }

    /// A terminal average price is timed by its last verified constituent fill.
    pub(crate) fn last_fill_time_for_signed_order(
        &self,
        tx_hash: &str,
        is_buy: bool,
        filled_qty: Decimal,
    ) -> Option<u64> {
        let (hash, coi) = self.last_signed_order.as_ref()?;
        if hash != tx_hash || *coi <= 0 || filled_qty <= Decimal::ZERO {
            return None;
        }
        let mut total = Decimal::ZERO;
        let mut latest_ms = 0;
        let mut order_index = None;
        for fill in self
            .watermarks
            .verified_fills(self.account_index, self.market_id)
            .filter(|fill| fill.client_id_for_account(self.account_index) == Some(*coi))
        {
            let is_ask = fill.order_is_ask_for_account(self.account_index)?;
            let id = if is_ask { fill.ask_id } else { fill.bid_id };
            if is_ask == is_buy
                || fill.trade_id <= 0
                || fill.size <= Decimal::ZERO
                || fill.price <= Decimal::ZERO
                || id <= 0
                || *order_index.get_or_insert(id) != id
            {
                return None;
            }
            // Normalize each timestamp before comparing mixed-precision trades.
            let ms = match fill.transaction_time? {
                ms @ 1_000_000_000_000..10_000_000_000_000 => ms,
                us @ 1_000_000_000_000_000..10_000_000_000_000_000 => us / 1000,
                _ => return None,
            };
            latest_ms = latest_ms.max(ms);
            total = total.checked_add(fill.size)?;
        }
        (total == filled_qty).then_some(latest_ms)
    }

    pub fn fill_transaction_time(&self) -> Option<u64> {
        self.watermarks
            .fill_transaction_time(self.account_index, self.market_id)
    }

    pub fn high_water_nonce(&self, api_key_index: i64) -> Option<i64> {
        self.watermarks.high_water_nonce(api_key_index)
    }

    pub fn last_fallback_hint(&self) -> Option<&LighterRestFallbackHint> {
        self.last_fallback_hint.as_ref()
    }

    pub fn active_orders_detail(&self) -> Vec<OrderDetail> {
        self.active_orders
            .values()
            .filter(|o| !is_terminal_ws_status(&o.status))
            .map(|o| ws_order_to_detail(o, self.account_index))
            .collect()
    }

    pub(crate) fn terminal_historical_order(&self, coi: i64) -> Option<HistoricalOrder> {
        self.orders_by_coi.get(&coi).and_then(|(o, tx_time)| {
            is_terminal_ws_status(&o.status)
                .then(|| ws_order_to_historical(o, self.account_index, *tx_time))
        })
    }

    pub(crate) fn fills_for_coi(&self, coi: i64) -> Vec<LighterWsFill> {
        if coi <= 0 {
            return Vec::new();
        }
        self.watermarks
            .verified_fills(self.account_index, self.market_id)
            .filter(|fill| fill.client_id_for_account(self.account_index) == Some(coi))
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn cached_coi_orders_len(&self) -> usize {
        self.orders_by_coi.len()
    }

    fn insert_coi_order(&mut self, coi: i64, order: LighterWsOrder, tx_time: Option<u64>) {
        if self.orders_by_coi.insert(coi, (order, tx_time)).is_none() {
            self.orders_by_coi_order.push_back(coi);
            while self.orders_by_coi.len() > MAX_CACHED_COI_ORDERS {
                let Some(oldest) = self.orders_by_coi_order.pop_front() else {
                    break;
                };
                self.orders_by_coi.remove(&oldest);
            }
        }
    }

    /// Drain all currently queued private WS & exec WS events without blocking.
    pub fn drain_events(&mut self, _now_ms: u64) -> LighterWsDrainSummary {
        let mut summary = LighterWsDrainSummary {
            new_fills: std::mem::take(&mut self.pending_fills),
            stream_lost_events: std::mem::take(&mut self.pending_stream_lost),
            late_post_outcomes: self.pending_late_outcomes.drain(..).collect(),
            ..Default::default()
        };

        loop {
            match self.private_rx.try_recv() {
                Ok(ev) => {
                    summary.events_processed += 1;
                    self.apply_private_event(ev, &mut summary);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if self.connected
                        || self.orders_snapshot_received
                        || self.positions_snapshot_received
                    {
                        let hint = self
                            .watermarks
                            .fallback_hint(self.domain, self.account_index);
                        self.apply_private_event(
                            LighterPrivateWsEvent::StreamLost {
                                domain: self.domain,
                                connection_epoch: self.connection_epoch,
                                reason: "private WS event channel disconnected".into(),
                                fallback_hint: hint,
                            },
                            &mut summary,
                        );
                    }
                    break;
                }
            }
        }
        loop {
            match self.exec_rx.try_recv() {
                Ok(ev) => {
                    summary.events_processed += 1;
                    self.apply_exec_event(ev, &mut summary);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if self.exec_ws.is_some() && self.exec_stream_healthy {
                        self.exec_stream_healthy = false;
                        summary.stream_lost_events += 1;
                        tracing::warn!("Lighter WS execution event channel disconnected");
                    }
                    break;
                }
            }
        }

        self.recompute_entry_blocked();
        summary.entry_blocked = self.entry_blocked;
        summary
    }

    /// Wait up to `timeout` for initial WS snapshots (`Connected` + `Orders` + `Positions`).
    pub async fn wait_until_ready(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.drain_events_buffered(0);
            if self.is_ws_ready() {
                return Ok(true);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            tokio::select! {
                ev_opt = self.private_rx.recv() => {
                    match ev_opt {
                        Some(ev) => {
                            let mut s = LighterWsDrainSummary::default();
                            self.apply_private_event(ev, &mut s);
                            self.buffer_drain_summary(s);
                            self.drain_events_buffered(0);
                        }
                        None => return Ok(false),
                    }
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    fn apply_private_event(
        &mut self,
        ev: LighterPrivateWsEvent,
        summary: &mut LighterWsDrainSummary,
    ) {
        match ev {
            LighterPrivateWsEvent::Connected {
                connection_epoch, ..
            } => {
                // Keep snapshot flags and watermarks intact: private_ws delivers
                // initial Orders/Positions snapshots before emitting Connected.
                self.connection_epoch = connection_epoch;
                self.connected = true;
                summary.connected_events += 1;
                tracing::info!(
                    domain = ?self.domain,
                    market_id = self.market_id,
                    connection_epoch,
                    orders_snap = self.orders_snapshot_received,
                    pos_snap = self.positions_snapshot_received,
                    "Lighter private WS connected"
                );
            }
            LighterPrivateWsEvent::Orders {
                channel,
                is_snapshot,
                orders,
                transaction_time,
                ..
            } => {
                if let Err(err) = self.watermarks.observe_orders(&orders, is_snapshot) {
                    tracing::warn!(error = %err, "Lighter WS order watermark warning");
                }
                if let Err(err) = self.watermarks.observe_transaction_time(
                    &channel,
                    transaction_time,
                    is_snapshot,
                ) {
                    tracing::warn!(error = %err, "Lighter WS tx_time watermark warning");
                }
                if is_snapshot {
                    // Snapshot replaces active working orders; retain orders_by_coi
                    // so terminal historical lookups remain available.
                    self.active_orders.clear();
                    self.orders_snapshot_received = true;
                }
                for o in orders {
                    if o.market_index != self.market_id {
                        continue;
                    }
                    if is_terminal_ws_status(&o.status) {
                        self.active_orders.remove(&o.order_index);
                    } else {
                        self.active_orders.insert(o.order_index, o.clone());
                    }
                    if o.client_order_index > 0 {
                        self.insert_coi_order(o.client_order_index, o, transaction_time);
                    }
                }
            }
            LighterPrivateWsEvent::Fills {
                channel,
                is_snapshot,
                fills,
                transaction_time,
                ..
            } => {
                if let Err(err) = self.watermarks.observe_transaction_time(
                    &channel,
                    transaction_time,
                    is_snapshot,
                ) {
                    tracing::warn!(error = %err, "Lighter WS tx_time watermark warning");
                }
                // On account_all_trades this clock may be the maximum on another
                // market. The decoder separately delivers explicit per-market cursors.
                let envelope = channel
                    .starts_with("account_market/")
                    .then_some(transaction_time)
                    .flatten();
                self.apply_fills(fills, envelope, true, summary);
            }
            LighterPrivateWsEvent::FillEvidenceUpdated {
                domain,
                account_index,
                fills,
                market_watermarks,
            } => {
                if domain == self.domain
                    && account_index == self.account_index
                    && self.apply_fills(fills, None, false, summary)
                    && let Some(&time) = market_watermarks.get(&self.market_id)
                {
                    self.watermarks
                        .advance_fill_cursor(self.account_index, self.market_id, time);
                }
            }
            LighterPrivateWsEvent::FillEvidenceDisputed {
                domain,
                account_index,
                backfill_cursors,
            } => {
                if domain == self.domain && account_index == self.account_index {
                    self.dispute_fills(&backfill_cursors, summary);
                }
            }
            LighterPrivateWsEvent::Positions {
                channel,
                is_snapshot,
                positions,
                transaction_time,
                ..
            } => {
                self.apply_positions(channel, is_snapshot, positions, transaction_time);
            }
            LighterPrivateWsEvent::StreamLost {
                reason,
                fallback_hint,
                ..
            } => {
                tracing::warn!(
                    domain = ?self.domain,
                    market_id = self.market_id,
                    %reason,
                    "Lighter private WS stream lost; blocking new entries"
                );
                self.connected = false;
                self.orders_snapshot_received = false;
                self.positions_snapshot_received = false;
                self.entry_blocked = true;
                self.watermarks.reset_for_connection();
                self.last_fallback_hint = Some(fallback_hint);
                summary.stream_lost_events += 1;
            }
        }
    }

    fn apply_fills(
        &mut self,
        mut fills: Vec<LighterWsFill>,
        envelope: Option<u64>,
        executions: bool,
        summary: &mut LighterWsDrainSummary,
    ) -> bool {
        fills.retain(|fill| fill.market_id == self.market_id);
        match self
            .watermarks
            .plan_fills(self.account_index, fills, envelope)
        {
            Ok(batch) => {
                self.watermarks.accept_fills(self.account_index, &batch);
                if executions {
                    summary.new_fills.extend(batch.new);
                }
                for update in batch.enriched {
                    if let Some(pending) = summary
                        .new_fills
                        .iter_mut()
                        .find(|fill| fill.trade_id == update.trade_id)
                    {
                        *pending = update;
                    }
                }
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "Lighter WS fill evidence refused");
                self.connected = false;
                self.orders_snapshot_received = false;
                self.positions_snapshot_received = false;
                self.entry_blocked = true;
                if let Some(FillConflict(cursors)) = err.downcast_ref::<FillConflict>() {
                    self.dispute_fills(cursors, summary);
                }
                self.watermarks.reset_for_connection();
                summary.stream_lost_events += 1;
                false
            }
        }
    }

    fn dispute_fills(
        &mut self,
        cursors: &BTreeMap<(i64, i64), u64>,
        summary: &mut LighterWsDrainSummary,
    ) {
        let target: BTreeMap<_, _> = cursors
            .range((self.market_id, i64::MIN)..=(self.market_id, i64::MAX))
            .map(|(&key, &cursor)| (key, cursor))
            .collect();
        if target.is_empty() {
            return;
        }
        self.watermarks
            .quarantine_fills(self.account_index, &target);
        summary
            .new_fills
            .retain(|fill| !cursors.contains_key(&(fill.market_id, fill.trade_id)));
        self.connected = false;
        self.orders_snapshot_received = false;
        self.positions_snapshot_received = false;
        self.last_fallback_hint = Some(
            self.watermarks
                .fallback_hint(self.domain, self.account_index),
        );
    }

    fn apply_positions(
        &mut self,
        channel: String,
        is_snapshot: bool,
        positions: Vec<LighterWsPosition>,
        transaction_time: Option<u64>,
    ) {
        let mut found: Option<LighterWsPosition> = None;
        for p in positions {
            if let Some(tx) = p.transaction_time.or(transaction_time) {
                self.watermarks
                    .observe_market_position(self.account_index, p.market_id, tx);
            }
            if p.market_id == self.market_id {
                found = Some(p);
            }
        }
        let now_inst = Instant::now();
        let make_ev = |next_pos: Decimal, raw_tx: Option<u64>| {
            let prev_same_tx = self
                .position
                .as_ref()
                .filter(|prev| prev.position == next_pos)
                .and_then(|prev| prev.transaction_time);
            PositionEvidence {
                account_index: self.account_index,
                market_id: self.market_id,
                position: next_pos,
                transaction_time: raw_tx.filter(|&t| t > 0).or(prev_same_tx),
                requested_at: now_inst,
                received_at: now_inst,
            }
        };
        if channel.starts_with("account_all_positions") && is_snapshot {
            if let Some(tx) = transaction_time {
                self.watermarks
                    .observe_all_positions_snapshot(self.account_index, tx);
            }
            let next_pos = found.as_ref().map_or(Decimal::ZERO, |p| p.signed_position);
            let raw_tx = found
                .as_ref()
                .and_then(|p| p.transaction_time)
                .or(transaction_time);
            self.position = Some(make_ev(next_pos, raw_tx));
            self.positions_snapshot_received = true;
        } else if let Some(p) = found {
            self.position = Some(make_ev(
                p.signed_position,
                p.transaction_time.or(transaction_time),
            ));
            if is_snapshot {
                self.positions_snapshot_received = true;
            }
        } else if is_snapshot {
            self.positions_snapshot_received = true;
        }
    }

    fn record_late_post_outcome(
        &mut self,
        ev: LighterWsLateOutcome,
        summary: Option<&mut LighterWsDrainSummary>,
    ) {
        tracing::info!(
            connection_epoch = ev.connection_epoch,
            request_id = ev.id,
            client_id = ev.client_id.as_deref().unwrap_or(""),
            outcome = ?ev.outcome,
            "Retained late Lighter WS post outcome for reconciliation"
        );
        self.recent_late_outcomes.push_back(ev.clone());
        while self.recent_late_outcomes.len() > MAX_LATE_OUTCOMES {
            let _ = self.recent_late_outcomes.pop_front();
        }
        if let Some(s) = summary {
            s.late_post_outcomes.push(ev);
        } else {
            self.pending_late_outcomes.push_back(ev);
            while self.pending_late_outcomes.len() > MAX_LATE_OUTCOMES {
                let _ = self.pending_late_outcomes.pop_front();
            }
        }
    }

    fn apply_exec_event(&mut self, ev: WsExecEvent, summary: &mut LighterWsDrainSummary) {
        match ev {
            WsExecEvent::Connected { .. } => {
                self.exec_stream_healthy = true;
            }
            WsExecEvent::LatePostOutcome {
                connection_epoch,
                id,
                client_id,
                outcome,
                ..
            }
            | WsExecEvent::PostOutcome {
                connection_epoch,
                id,
                client_id,
                outcome,
                ..
            } => {
                self.record_late_post_outcome(
                    LighterWsLateOutcome {
                        connection_epoch,
                        id,
                        client_id,
                        outcome,
                    },
                    Some(summary),
                );
            }
            WsExecEvent::UnmatchedProtocolError { message, .. } => {
                tracing::warn!(%message, "Lighter WS unmatched protocol error");
                summary.unmatched_protocol_errors += 1;
            }
            WsExecEvent::StreamLost { reason, .. } | WsExecEvent::ConnectFailed { reason, .. }
                if self.exec_ws.is_some() =>
            {
                tracing::warn!(
                    %reason,
                    "Lighter WS execution stream lost; gating readiness and WS send"
                );
                self.exec_stream_healthy = false;
                summary.stream_lost_events += 1;
            }
            WsExecEvent::GracefulRollover { .. } if self.exec_ws.is_some() => {
                tracing::warn!(
                    "Lighter WS execution stream rolling over; gating new entries until re-ready"
                );
                self.exec_stream_healthy = false;
            }
            _ => {}
        }
    }

    fn recompute_entry_blocked(&mut self) {
        self.entry_blocked = !self.is_ws_ready();
    }
}
