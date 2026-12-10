//! Shared Lighter WebSocket session, WAF/405 REST circuit breaker, monotonic
//! per-lane nonce reconciliation state, and static precision validation for
//! both **Lighter Core** and **Lighter Robinhood** runners.

use super::private_ws::{
    LighterAuthProvider, LighterPrivateWs, LighterPrivateWsConfig, LighterPrivateWsEvent,
    LighterRestFallbackHint, LighterWatermarkTracker, LighterWsOrder, LighterWsPosition,
};
use super::trading::{OrderDetail, PositionEvidence, recovery::HistoricalOrder};
use super::ws_codec::{LighterWsCodec, LighterWsOp, resolve_lighter_ws_url};
use super::ws_session_helpers::{
    SeenFill, classify_post_outcome, is_terminal_ws_status, ws_order_to_detail,
    ws_order_to_historical,
};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::transport::ws_exec::{WsExecEvent, WsExecutionConfig, WsExecutionTransport};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_SEEN_TRADE_IDS: usize = 8_192;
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
    seen_trade_ids: HashSet<i64>,
    seen_trade_order: VecDeque<SeenFill>,
    last_signed_order: Option<(String, i64)>,
    position: Option<PositionEvidence>,
    last_fallback_hint: Option<LighterRestFallbackHint>,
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
            seen_trade_ids: HashSet::new(),
            seen_trade_order: VecDeque::with_capacity(MAX_SEEN_TRADE_IDS),
            last_signed_order: None,
            position: None,
            last_fallback_hint: None,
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

    pub(crate) fn remember_signed_order(&mut self, hash: String, coi: i64) {
        self.last_signed_order = Some((hash, coi));
    }

    /// This sequential runner resolves only its current signed order. Missing ownership
    /// or a missing per-trade timestamp leaves the local completion clock as fallback.
    pub(crate) fn last_fill_time_for_signed_order(&self, tx_hash: &str) -> Option<u64> {
        let (hash, coi) = self.last_signed_order.as_ref()?;
        if hash != tx_hash {
            return None;
        }
        self.seen_trade_order
            .iter()
            .filter_map(|fill| {
                let (order, time) = fill.order_timestamp?;
                (order == *coi).then_some(time)
            })
            .max()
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
        let mut summary = LighterWsDrainSummary::default();
        summary
            .late_post_outcomes
            .extend(self.pending_late_outcomes.drain(..));

        while let Ok(ev) = self.private_rx.try_recv() {
            summary.events_processed += 1;
            self.apply_private_event(ev, &mut summary);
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
            let _ = self.drain_events(0);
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
                            let _ = self.drain_events(0);
                        }
                        None => return Ok(false),
                    }
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Submit one signed `jsonapi/sendtx` frame over `WsExecutionTransport`.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_single_tx(
        &mut self,
        api_key_index: i64,
        nonce: i64,
        tx_type: u8,
        tx_info_json: String,
        is_cancel: bool,
        client_order_index: Option<i64>,
        now_ms: u64,
    ) -> Result<LighterWsTxOutcome> {
        if !is_cancel
            && matches!(
                self.lane_state(api_key_index),
                LaneNonceState::Reconciling { .. }
            )
        {
            return Ok(LighterWsTxOutcome::Ambiguous {
                reason: format!("lane {api_key_index} is Reconciling"),
            });
        }
        if self.exec_ws.is_none() {
            return Ok(LighterWsTxOutcome::Ambiguous {
                reason: "WS execution transport not initialized".to_owned(),
            });
        }
        let tx_val: Value =
            serde_json::from_str(&tx_info_json).context("invalid signed Lighter tx_info JSON")?;
        let tag = format!("sendtx/{}", self.next_request_seq);
        self.next_request_seq = self
            .next_request_seq
            .checked_add(1)
            .context("WS request tag overflow")?;
        let op = LighterWsOp::send_tx_with_tag(
            tx_type,
            tx_val,
            client_order_index,
            is_cancel,
            Some(tag.clone()),
        )?;

        let _ = self.drain_events(now_ms);
        let exec_ws = self
            .exec_ws
            .as_ref()
            .context("WS execution transport not initialized")?;
        if let Err(err) = exec_ws.submit(op, [0_u64; 7]).await {
            return Ok(LighterWsTxOutcome::Ambiguous {
                reason: format!("WS submit queue failed: {err:#}"),
            });
        }

        let deadline = tokio::time::Instant::now() + self.ws_submit_timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                let reason = "WS sendtx reply timeout".to_owned();
                self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                return Ok(LighterWsTxOutcome::Ambiguous { reason });
            }
            tokio::select! {
                ev_opt = self.exec_rx.recv() => {
                    let Some(ev) = ev_opt else {
                        let reason = "WS exec event channel closed".to_owned();
                        self.exec_stream_healthy = false;
                        self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                        return Ok(LighterWsTxOutcome::Ambiguous { reason });
                    };
                    match ev {
                        WsExecEvent::PostSent { .. } => {}
                        WsExecEvent::PostOutcome { connection_epoch, id, client_id, outcome, .. } => {
                            if client_id.as_deref() == Some(tag.as_str()) {
                                return Ok(self.classify_ws_outcome(
                                    api_key_index,
                                    nonce,
                                    now_ms,
                                    outcome,
                                ));
                            }
                            self.record_late_post_outcome(
                                LighterWsLateOutcome {
                                    connection_epoch,
                                    id,
                                    client_id,
                                    outcome,
                                },
                                None,
                            );
                        }
                        WsExecEvent::StreamLost { reason, .. } => {
                            self.exec_stream_healthy = false;
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS stream lost during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::ConnectFailed { reason, .. } => {
                            self.exec_stream_healthy = false;
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS connect failed during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::UnmatchedProtocolError { message, .. } => {
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous { reason: message });
                        }
                        WsExecEvent::Connected { .. } => {
                            self.exec_stream_healthy = true;
                            self.recompute_entry_blocked();
                        }
                        WsExecEvent::LatePostOutcome {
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
                                None,
                            );
                        }
                        WsExecEvent::GracefulRollover { .. }
                        | WsExecEvent::CancelledLocally { .. } => {}
                    }
                }
                _ = tokio::time::sleep(deadline - now) => {
                    let reason = "WS sendtx reply timeout".to_owned();
                    self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                    return Ok(LighterWsTxOutcome::Ambiguous { reason });
                }
            }
        }
    }

    fn classify_ws_outcome(
        &mut self,
        api_key_index: i64,
        nonce: i64,
        now_ms: u64,
        outcome: crate::transport::ws_exec::PostOutcome,
    ) -> LighterWsTxOutcome {
        let (classified, ambiguous) = classify_post_outcome(outcome, &self.waf_breaker, now_ms);
        if ambiguous {
            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
        }
        classified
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
                let dedup =
                    match self
                        .watermarks
                        .observe_fills(self.account_index, fills, transaction_time)
                    {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::warn!(error = %err, "Lighter WS fill watermark warning");
                            Vec::new()
                        }
                    };
                for f in dedup {
                    if f.market_id != self.market_id {
                        continue;
                    }
                    if self.seen_trade_ids.insert(f.trade_id) {
                        if self.seen_trade_order.len() == MAX_SEEN_TRADE_IDS
                            && let Some(old) = self.seen_trade_order.pop_front()
                        {
                            self.seen_trade_ids.remove(&old.trade_id);
                        }
                        self.seen_trade_order
                            .push_back(SeenFill::for_account(&f, self.account_index));
                        summary.new_fills.push(f);
                    }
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
            _ => {}
        }
    }

    fn recompute_entry_blocked(&mut self) {
        self.entry_blocked = !self.is_ws_ready();
    }
}
