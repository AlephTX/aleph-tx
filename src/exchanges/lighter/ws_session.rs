//! Shared Lighter WebSocket session, WAF/405 REST circuit breaker, monotonic
//! per-lane nonce reconciliation state, and static precision validation for
//! both **Lighter Core** and **Lighter Robinhood** runners.

use super::private_ws::{
    LighterAuthProvider, LighterPrivateWs, LighterPrivateWsConfig, LighterPrivateWsEvent,
    LighterRestFallbackHint, LighterWatermarkTracker, LighterWsFill, LighterWsOrder,
    LighterWsPosition,
};
use super::trading::{OrderDetail, PositionEvidence, recovery::HistoricalOrder};
use super::ws_codec::{LighterWsCodec, LighterWsOp, resolve_lighter_ws_url};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::transport::{
    RejectEffect,
    ws_exec::{PostOutcome, WsExecEvent, WsExecutionConfig, WsExecutionTransport},
};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_SEEN_TRADE_IDS: usize = 8_192;
const MAX_CACHED_COI_ORDERS: usize = 8_192;
const DEFAULT_WS_SUBMIT_TIMEOUT: Duration = Duration::from_secs(12);

pub use super::rest_guard::{LighterMarketPrecision, RestWafCircuitBreaker, WafBreakerTrip};

/// Per-API-key-lane monotonic nonce state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneNonceState {
    Ready,
    Reconciling { ambiguous_nonce: i64, since_ms: u64 },
}

/// Result of submitting a single transaction via [`LighterWsSession::submit_single_tx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterWsTxOutcome {
    Confirmed {
        tx_hash_or_id: Option<String>,
    },
    DefinitiveRejectedUnconsumed {
        message: String,
    },
    RateLimited {
        retry_after_ms: u64,
        message: String,
    },
    Ambiguous {
        reason: String,
    },
}

/// Summary returned by [`LighterWsSession::drain_events`].
#[derive(Debug, Clone, Default)]
pub struct LighterWsDrainSummary {
    pub events_processed: usize,
    pub new_fills: Vec<LighterWsFill>,
    pub stream_lost_events: usize,
    pub connected_events: usize,
    pub unmatched_protocol_errors: usize,
    pub entry_blocked: bool,
}

fn is_terminal_ws_status(status: &str) -> bool {
    matches!(status, "filled" | "canceled" | "rejected" | "expired")
        || status.starts_with("canceled-")
}

fn ws_order_to_detail(o: &LighterWsOrder, fallback_acct: i64) -> OrderDetail {
    let filled_base = o
        .filled_base_amount
        .unwrap_or_else(|| (o.initial_base_amount - o.remaining_base_amount).max(Decimal::ZERO));
    let filled_quote = o.filled_quote_amount.unwrap_or(Decimal::ZERO);
    let side = o
        .side
        .clone()
        .unwrap_or_else(|| if o.is_ask { "sell" } else { "buy" }.to_owned());
    OrderDetail {
        order_index: o.order_index,
        client_order_index: o.client_order_index,
        order_id: if o.order_id.is_empty() {
            o.order_index.to_string()
        } else {
            o.order_id.clone()
        },
        market_index: o.market_index,
        owner_account_index: o.owner_account_index.unwrap_or(fallback_acct),
        initial_base_amount: o.initial_base_amount.normalize().to_string(),
        price: o.price.normalize().to_string(),
        nonce: o.nonce.unwrap_or(0),
        remaining_base_amount: o.remaining_base_amount.normalize().to_string(),
        is_ask: o.is_ask,
        base_size: 0,
        base_price: 0,
        filled_base_amount: filled_base.normalize().to_string(),
        filled_quote_amount: filled_quote.normalize().to_string(),
        side,
        order_type: o.order_type.clone().unwrap_or_else(|| "limit".to_owned()),
        time_in_force: o
            .time_in_force
            .clone()
            .unwrap_or_else(|| "good-till-time".to_owned()),
        reduce_only: o.reduce_only.unwrap_or(false),
        trigger_price: "0".to_owned(),
        order_expiry: 0,
        status: o.status.clone(),
        trigger_status: "na".to_owned(),
        block_height: 0,
        timestamp: i64::try_from(o.timestamp.unwrap_or(0)).unwrap_or(0),
        created_at: i64::try_from(o.created_at.unwrap_or(0)).unwrap_or(0),
        updated_at: i64::try_from(o.updated_at.unwrap_or(0)).unwrap_or(0),
    }
}

fn ws_order_to_historical(
    o: &LighterWsOrder,
    fallback_acct: i64,
    frame_tx_time: Option<u64>,
) -> HistoricalOrder {
    let filled = o
        .filled_base_amount
        .unwrap_or_else(|| (o.initial_base_amount - o.remaining_base_amount).max(Decimal::ZERO));
    HistoricalOrder {
        client_order_index: o.client_order_index,
        market_index: o.market_index,
        owner_account_index: o.owner_account_index.unwrap_or(fallback_acct),
        status: o.status.clone(),
        filled_base_amount: filled,
        filled_quote_amount: o.filled_quote_amount,
        transaction_time: o.transaction_time.or(frame_tx_time).unwrap_or(0),
    }
}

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
    orders_snapshot_received: bool,
    positions_snapshot_received: bool,
    entry_blocked: bool,
    active_orders: BTreeMap<i64, LighterWsOrder>,
    orders_by_coi: BTreeMap<i64, (LighterWsOrder, Option<u64>)>,
    orders_by_coi_order: VecDeque<i64>,
    seen_trade_ids: HashSet<i64>,
    seen_trade_order: VecDeque<i64>,
    position: Option<PositionEvidence>,
    last_fallback_hint: Option<LighterRestFallbackHint>,
    ws_submit_timeout: Duration,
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
            orders_snapshot_received: false,
            positions_snapshot_received: false,
            entry_blocked: true,
            active_orders: BTreeMap::new(),
            orders_by_coi: BTreeMap::new(),
            orders_by_coi_order: VecDeque::with_capacity(MAX_CACHED_COI_ORDERS),
            seen_trade_ids: HashSet::new(),
            seen_trade_order: VecDeque::with_capacity(MAX_SEEN_TRADE_IDS),
            position: None,
            last_fallback_hint: None,
            ws_submit_timeout: DEFAULT_WS_SUBMIT_TIMEOUT,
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

    pub fn is_ws_ready(&self) -> bool {
        self.connected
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

        while let Ok(ev) = self.private_rx.try_recv() {
            summary.events_processed += 1;
            self.apply_private_event(ev, &mut summary);
        }
        while let Ok(ev) = self.exec_rx.try_recv() {
            summary.events_processed += 1;
            self.apply_exec_event(ev, &mut summary);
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
        let op = LighterWsOp::send_tx(tx_type, tx_val, client_order_index, is_cancel)?;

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
        let mut assigned: Option<(u64, u64)> = None;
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
                        self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                        return Ok(LighterWsTxOutcome::Ambiguous { reason });
                    };
                    match ev {
                        WsExecEvent::PostSent { connection_epoch, id, .. } => {
                            if assigned.is_none() {
                                assigned = Some((connection_epoch, id));
                            }
                        }
                        WsExecEvent::PostOutcome { connection_epoch, id, outcome, .. } => {
                            let matches_req = match assigned {
                                Some((ep, rid)) => ep == connection_epoch && rid == id,
                                None => true,
                            };
                            if matches_req {
                                return Ok(self.classify_ws_outcome(
                                    api_key_index,
                                    nonce,
                                    now_ms,
                                    outcome,
                                ));
                            }
                        }
                        WsExecEvent::StreamLost { reason, .. } => {
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS stream lost during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::ConnectFailed { reason, .. } => {
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS connect failed during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::UnmatchedProtocolError { message, .. } => {
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous { reason: message });
                        }
                        WsExecEvent::Connected { .. }
                        | WsExecEvent::GracefulRollover { .. }
                        | WsExecEvent::CancelledLocally { .. }
                        | WsExecEvent::LatePostOutcome { .. } => {}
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
        outcome: PostOutcome,
    ) -> LighterWsTxOutcome {
        match outcome {
            PostOutcome::Confirmed200 { order_id, .. }
            | PostOutcome::Accepted202 { order_id, .. } => LighterWsTxOutcome::Confirmed {
                tx_hash_or_id: order_id,
            },
            PostOutcome::TransmissionFailed { message } => {
                LighterWsTxOutcome::DefinitiveRejectedUnconsumed { message }
            }
            PostOutcome::RateLimited429 {
                retry_after_ms,
                message,
                ..
            } => LighterWsTxOutcome::RateLimited {
                retry_after_ms,
                message,
            },
            PostOutcome::Rejected {
                code,
                message,
                effect,
                status,
            } => {
                if status == Some(405) {
                    self.waf_breaker
                        .trip(format!("Lighter WS returned status 405: {message}"), now_ms);
                }
                let code_num = code.as_deref().and_then(|s| s.parse::<i32>().ok());
                let pre_seq = matches!(effect, RejectEffect::OriginalSurvives)
                    || code_num.is_some_and(|c| {
                        matches!(
                            c,
                            21104
                                | 21108
                                | 21109
                                | 21110
                                | 21120
                                | 21711
                                | 21301
                                | 21706
                                | 21739
                                | 23000
                        )
                    });
                if pre_seq {
                    LighterWsTxOutcome::DefinitiveRejectedUnconsumed { message }
                } else {
                    self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                    LighterWsTxOutcome::Ambiguous { reason: message }
                }
            }
            PostOutcome::OrderNotFound { message, .. } => {
                LighterWsTxOutcome::DefinitiveRejectedUnconsumed { message }
            }
            PostOutcome::Uncertain { message, .. } => {
                self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                LighterWsTxOutcome::Ambiguous { reason: message }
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
                            self.seen_trade_ids.remove(&old);
                        }
                        self.seen_trade_order.push_back(f.trade_id);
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
        if channel.starts_with("account_all_positions") {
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
            if is_snapshot {
                self.positions_snapshot_received = true;
            }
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

    fn apply_exec_event(&mut self, ev: WsExecEvent, summary: &mut LighterWsDrainSummary) {
        match ev {
            WsExecEvent::UnmatchedProtocolError { message, .. } => {
                tracing::warn!(%message, "Lighter WS unmatched protocol error");
                summary.unmatched_protocol_errors += 1;
            }
            WsExecEvent::StreamLost { reason, .. } => {
                tracing::warn!(%reason, "Lighter WS execution stream lost");
            }
            _ => {}
        }
    }

    fn recompute_entry_blocked(&mut self) {
        self.entry_blocked = !(self.connected
            && self.orders_snapshot_received
            && self.positions_snapshot_received
            && !self.any_lane_reconciling());
    }
}
