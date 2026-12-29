//! Stateful Hyperliquid WebSocket `post` execution session backed by [`WsExecutionTransport`].
//!
//! Routes single orders and `cancelByCloid` actions over a persistent `wss://api.hyperliquid.xyz/ws`
//! connection while strictly upholding the no-double-send safety boundary: only pre-wire
//! `NotSent` failures (disconnected socket, local cancellation, or guaranteed `TransmissionFailed`)
//! fall back to HTTP `/exchange`. In-flight ambiguity (`Uncertain`, timeouts, disconnects after
//! `PostSent`, or HTTP 429 rate limits) never retries or falls back to HTTP.

use super::client::{HyperliquidTrading, PreparedWsOp};
use super::model::{CancelByCloidAction, ExecutionStatus, Network, OrderAction, SubmissionError};
use super::ws_codec::{
    HyperliquidWsCodec, HyperliquidWsOp, hyperliquid_ws_url, is_rate_limit_message,
};
use crate::transport::{
    PriorityLane,
    ws_exec::{
        PostOutcome, WsExecEvent, WsExecutionConfig, WsExecutionTransport, WsPostCodec, WsRpcReply,
    },
};
use aleph_domain::{Clock, LatencyStage, LatencyTrace, SystemClock};
use anyhow::Result;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

const MAX_CACHED_PAYLOADS: usize = 256;
const DEFAULT_HL_WS_SUBMIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Codec wrapper capturing raw `response.payload` JSON strings from `channel="post"` action frames
/// so callers can run exact `ExecutionStatus` parsing (`avgPx`, `totalSz`, `oid`, `expiresAfter`).
struct RecordingHlWsCodec {
    inner: HyperliquidWsCodec,
    payloads: Arc<Mutex<BTreeMap<u64, String>>>,
}

impl RecordingHlWsCodec {
    fn new(payloads: Arc<Mutex<BTreeMap<u64, String>>>) -> Self {
        Self {
            inner: HyperliquidWsCodec::new(),
            payloads,
        }
    }

    fn record_action_payload(&self, frame_text: &str) {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(frame_text) else {
            return;
        };
        if val.get("channel").and_then(|v| v.as_str()) != Some("post") {
            return;
        }
        let Some(data) = val.get("data") else {
            return;
        };
        let Some(id) = data.get("id").and_then(|v| v.as_u64()) else {
            return;
        };
        let Some(response) = data.get("response") else {
            return;
        };
        if response.get("type").and_then(|v| v.as_str()) != Some("action") {
            return;
        }
        let Some(payload) = response.get("payload") else {
            return;
        };
        let mut map = self.payloads.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(id, payload.to_string());
        while map.len() > MAX_CACHED_PAYLOADS {
            map.pop_first();
        }
    }
}

impl WsPostCodec<HyperliquidWsOp> for RecordingHlWsCodec {
    fn encode_post(&self, id: u64, op: &HyperliquidWsOp) -> Result<String> {
        if id == 1 {
            self.payloads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
        self.inner.encode_post(id, op)
    }

    fn classify_response(&self, frame_text: &str) -> WsRpcReply {
        self.record_action_payload(frame_text);
        self.inner.classify_response(frame_text)
    }

    fn is_place_for(&self, op: &HyperliquidWsOp, client_id: &str) -> bool {
        self.inner.is_place_for(op, client_id)
    }

    fn is_cancel_for<'a>(&self, op: &'a HyperliquidWsOp) -> Option<&'a str> {
        self.inner.is_cancel_for(op)
    }

    fn lane_of(&self, op: &HyperliquidWsOp) -> PriorityLane {
        self.inner.lane_of(op)
    }

    fn client_id_of<'a>(&self, op: &'a HyperliquidWsOp) -> Option<&'a str> {
        self.inner.client_id_of(op)
    }

    fn heartbeat_text(&self) -> Option<&'static str> {
        Some(r#"{"method":"ping"}"#)
    }
}

/// Outcome of a single Hyperliquid WS `post` submission.
#[derive(Debug)]
pub enum HlWsSubmitError {
    /// Guaranteed never written to the peer wire (`connected=false`, local eviction, or
    /// `TransmissionFailed`). Caller may safely fall back to HTTP `/exchange`.
    NotSent(anyhow::Error),
    /// Peer definitively rejected the signed action before resting or filling.
    DefiniteReject(anyhow::Error),
    /// Action was written to wire without an authoritative outcome or hit HTTP 429.
    /// Caller MUST NOT fall back or resend over HTTP.
    Uncertain(anyhow::Error),
}

/// Dispatch failure classifier for callers separating pre-submit aborts from uncertain wire outcomes.
#[derive(Debug)]
pub enum HlOrderDispatchError {
    PreSubmit(anyhow::Error),
    Uncertain {
        err: anyhow::Error,
        expires_after_ms: Option<u64>,
    },
}

/// Persistent Hyperliquid WebSocket execution session for `order` and `cancel` `post` RPCs.
pub struct HyperliquidWsExecSession {
    transport: WsExecutionTransport<HyperliquidWsOp>,
    rx: mpsc::Receiver<WsExecEvent>,
    payloads: Arc<Mutex<BTreeMap<u64, String>>>,
    connected: bool,
    submit_timeout: Duration,
    ws_url: String,
    next_req_token: u64,
}

impl HyperliquidWsExecSession {
    /// Spawn a persistent execution WS session against official Hyperliquid `network`.
    pub fn spawn(network: Network) -> Result<Self> {
        Self::spawn_with_url(hyperliquid_ws_url(network).to_owned())
    }

    /// Spawn against a custom WS URL (e.g., loopback `MockWsServer` in unit tests).
    pub fn spawn_with_url(ws_url: String) -> Result<Self> {
        Self::spawn_with_url_and_keepalive(ws_url, Duration::from_secs(15), Duration::from_secs(40))
    }

    /// Spawn against a custom WS URL with explicit keepalive intervals (used by tests).
    pub(crate) fn spawn_with_url_and_keepalive(
        ws_url: String,
        ping_interval: Duration,
        liveness_timeout: Duration,
    ) -> Result<Self> {
        let mut cfg = WsExecutionConfig::new(ws_url.clone());
        cfg.auto_reconnect = true;
        cfg.ping_interval = ping_interval;
        cfg.liveness_timeout = liveness_timeout;
        let payloads = Arc::new(Mutex::new(BTreeMap::new()));
        let (transport, rx) =
            WsExecutionTransport::spawn(cfg, RecordingHlWsCodec::new(Arc::clone(&payloads)))?;
        Ok(Self {
            transport,
            rx,
            payloads,
            connected: false,
            submit_timeout: DEFAULT_HL_WS_SUBMIT_TIMEOUT,
            ws_url,
            next_req_token: 1,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_submit_timeout_for_test(&mut self, timeout: Duration) {
        self.submit_timeout = timeout;
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Non-blocking drain of pending transport lifecycle events to keep `connected` fresh.
    pub fn drain_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                WsExecEvent::Connected { .. } => self.connected = true,
                WsExecEvent::StreamLost { .. } | WsExecEvent::ConnectFailed { .. } => {
                    self.connected = false;
                }
                WsExecEvent::GracefulRollover { .. }
                | WsExecEvent::CancelledLocally { .. }
                | WsExecEvent::PostSent { .. }
                | WsExecEvent::PostOutcome { .. }
                | WsExecEvent::LatePostOutcome { .. }
                | WsExecEvent::UnmatchedProtocolError { .. } => {}
            }
        }
    }

    /// Block up to `timeout` waiting for the WS transport to enter `Connected`.
    pub async fn wait_connected(&mut self, timeout: Duration) -> bool {
        self.drain_events();
        if self.connected {
            return true;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return self.connected;
            }
            match tokio::time::timeout(deadline - now, self.rx.recv()).await {
                Ok(Some(WsExecEvent::Connected { .. })) => {
                    self.connected = true;
                    return true;
                }
                Ok(Some(WsExecEvent::StreamLost { .. } | WsExecEvent::ConnectFailed { .. })) => {
                    self.connected = false;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return self.connected,
            }
        }
    }

    /// Submit one signed [`PreparedWsOp`] over the active WS connection and wait for its matching
    /// `PostOutcome`, keeping the nonce lane held until submission finishes. Once queued in the
    /// transport, timeouts or closed channels always fail as `Uncertain` (never `NotSent`).
    pub async fn submit_action<C: Clock>(
        &mut self,
        prepared: PreparedWsOp<'_>,
        response_type: &'static str,
        expected: usize,
        trading: &HyperliquidTrading,
        mut trace: Option<&mut LatencyTrace>,
        clock: Option<&C>,
    ) -> std::result::Result<Vec<ExecutionStatus>, HlWsSubmitError> {
        self.drain_events();
        if !self.connected {
            return Err(HlWsSubmitError::NotSent(anyhow::anyhow!(
                "Hyperliquid execution WS not connected"
            )));
        }
        let token = self.next_req_token;
        self.next_req_token = self.next_req_token.wrapping_add(1).max(1);
        let (op, _lane) = prepared.into_parts();
        if let Err(err) = self.transport.submit(op, [token, 0, 0, 0, 0, 0, 0]).await {
            return Err(HlWsSubmitError::NotSent(anyhow::anyhow!(
                "Hyperliquid WS submit queue failed: {err:#}"
            )));
        }
        let weight_items = expected.max(1);
        struct WeightDropGuard<'a> {
            trading: &'a HyperliquidTrading,
            items: usize,
            response_type: &'static str,
            disarmed: bool,
        }
        impl Drop for WeightDropGuard<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    self.trading
                        .record_live_action_weight(self.items, self.response_type);
                }
            }
        }
        let mut weight_guard = WeightDropGuard {
            trading,
            items: weight_items,
            response_type,
            disarmed: false,
        };

        let deadline = tokio::time::Instant::now() + self.submit_timeout;
        let mut assigned: Option<(u64, u64)> = None;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(
                    "Hyperliquid WS post reply timeout"
                )));
            }
            match tokio::time::timeout(deadline - now, self.rx.recv()).await {
                Err(_) => {
                    return Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(
                        "Hyperliquid WS post reply timeout"
                    )));
                }
                Ok(None) => {
                    self.connected = false;
                    return Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(
                        "Hyperliquid WS event channel closed"
                    )));
                }
                Ok(Some(ev)) => match ev {
                    WsExecEvent::Connected { .. } => self.connected = true,
                    WsExecEvent::StreamLost { .. } | WsExecEvent::ConnectFailed { .. } => {
                        self.connected = false;
                    }
                    WsExecEvent::PostSent {
                        written_at,
                        connection_epoch,
                        id,
                        trace: ev_trace,
                        ..
                    } => {
                        if ev_trace[0] == token && assigned.is_none() {
                            assigned = Some((connection_epoch, id));
                            if !weight_guard.disarmed {
                                trading.record_live_action_weight(weight_items, response_type);
                                weight_guard.disarmed = true;
                            }
                            if let (Some(t), Some(c)) = (trace.as_deref_mut(), clock)
                                && let Some(ns) = c.monotonic_at(written_at)
                            {
                                t.set_wire_sent(ns);
                            }
                        }
                    }
                    WsExecEvent::CancelledLocally {
                        client_id,
                        trace: ev_trace,
                    } => {
                        if ev_trace[0] == token && assigned.is_none() {
                            weight_guard.disarmed = true;
                            return Err(HlWsSubmitError::NotSent(anyhow::anyhow!(
                                "Hyperliquid order {client_id} evicted locally before write"
                            )));
                        }
                    }
                    WsExecEvent::PostOutcome {
                        reply_at,
                        connection_epoch,
                        id,
                        outcome,
                        trace: ev_trace,
                        ..
                    } => {
                        if ev_trace[0] != token {
                            continue;
                        }
                        if let Some((ep, rid)) = assigned
                            && id > 0
                            && (ep != connection_epoch || rid != id)
                        {
                            continue;
                        }
                        let has_ack = outcome.has_venue_ack();
                        let payload_json = if id > 0 {
                            self.payloads
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&id)
                        } else {
                            None
                        };
                        let classified = classify_ws_post_outcome(
                            outcome,
                            payload_json.as_deref(),
                            response_type,
                            expected,
                            trading,
                        );
                        // Pre-wire NotSent falls back to REST which charges its own weight.
                        if assigned.is_none()
                            && matches!(classified, Err(HlWsSubmitError::NotSent(_)))
                        {
                            weight_guard.disarmed = true;
                        } else if !weight_guard.disarmed {
                            trading.record_live_action_weight(weight_items, response_type);
                            weight_guard.disarmed = true;
                        }
                        if has_ack
                            && !matches!(
                                classified,
                                Err(HlWsSubmitError::Uncertain(_))
                                    | Err(HlWsSubmitError::NotSent(_))
                            )
                            && let (Some(t), Some(c), Some(at)) =
                                (trace.as_deref_mut(), clock, reply_at)
                            && let Some(ns) = c.monotonic_at(at)
                        {
                            t.set_venue_ack(ns);
                        }
                        return classified;
                    }
                    WsExecEvent::GracefulRollover { .. }
                    | WsExecEvent::LatePostOutcome { .. }
                    | WsExecEvent::UnmatchedProtocolError { .. } => {}
                },
            }
        }
    }

    pub async fn shutdown(self) {
        self.transport.shutdown().await;
    }
}

fn is_rate_limit_error(err: &anyhow::Error) -> bool {
    match err.downcast_ref::<SubmissionError>() {
        Some(SubmissionError::Rejected(reason)) => is_rate_limit_message(reason),
        Some(SubmissionError::Uncertain(reason)) => {
            let raw = reason.strip_prefix("HTTP ").unwrap_or(reason);
            is_rate_limit_message(raw)
        }
        None => is_rate_limit_message(&format!("{err:#}")),
    }
}

fn classify_ws_post_outcome(
    outcome: PostOutcome,
    payload_json: Option<&str>,
    response_type: &'static str,
    expected: usize,
    trading: &HyperliquidTrading,
) -> std::result::Result<Vec<ExecutionStatus>, HlWsSubmitError> {
    match outcome {
        PostOutcome::TransmissionFailed { message } => {
            Err(HlWsSubmitError::NotSent(anyhow::anyhow!(message)))
        }
        PostOutcome::RateLimited429 { message, .. } => Err(HlWsSubmitError::Uncertain(
            anyhow::anyhow!("429 Too Many Requests: {message}"),
        )),
        PostOutcome::Confirmed200 { .. } | PostOutcome::Rejected { .. } => {
            if let Some(body) = payload_json {
                match trading.parse_execution_response_with_expiry(body, response_type, expected) {
                    Ok(statuses) => Ok(statuses),
                    Err(err) => match err.downcast_ref::<SubmissionError>() {
                        Some(SubmissionError::Rejected(reason))
                            if !is_rate_limit_message(reason) =>
                        {
                            Err(HlWsSubmitError::DefiniteReject(err))
                        }
                        Some(SubmissionError::Rejected(_)) => {
                            Err(HlWsSubmitError::Uncertain(err.context("rate limit")))
                        }
                        _ => Err(HlWsSubmitError::Uncertain(err)),
                    },
                }
            } else {
                match outcome {
                    PostOutcome::Rejected { message, .. } if !is_rate_limit_message(&message) => {
                        Err(HlWsSubmitError::DefiniteReject(anyhow::anyhow!(message)))
                    }
                    PostOutcome::Rejected { message, .. } => Err(HlWsSubmitError::Uncertain(
                        anyhow::anyhow!("rate limit: {message}"),
                    )),
                    _ => Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(
                        "Hyperliquid WS action confirmed without response payload"
                    ))),
                }
            }
        }
        PostOutcome::Accepted202 { .. } => Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(
            "unexpected 202 acknowledgement from Hyperliquid WS"
        ))),
        PostOutcome::Uncertain { message, .. } | PostOutcome::OrderNotFound { message, .. } => {
            Err(HlWsSubmitError::Uncertain(anyhow::anyhow!(message)))
        }
    }
}

fn default_hl_expires_after_ms() -> Result<u64> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()
        .map_err(|_| anyhow::anyhow!("Hyperliquid system clock overflow"))?;
    u64::checked_add(now_ms, 5_000).ok_or_else(|| anyhow::anyhow!("Expiry overflow"))
}

/// Submit an `OrderAction` over persistent Hyperliquid WS `post` when connected, falling back
/// to HTTP `/exchange` strictly on pre-wire `NotSent` failures (never double-sending `Uncertain`).
pub async fn submit_hl_orders_ws_or_rest<C: Clock>(
    ws_exec: Option<&Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    hl_trading: &HyperliquidTrading,
    action: &OrderAction,
    mut trace: Option<&mut LatencyTrace>,
    clock: Option<&C>,
) -> std::result::Result<(Vec<ExecutionStatus>, &'static str), HlOrderDispatchError> {
    if let Some(ws_arc) = ws_exec {
        let mut ws = ws_arc.lock().await;
        ws.drain_events();
        if ws.is_connected() {
            let ws_expires_after_ms =
                default_hl_expires_after_ms().map_err(HlOrderDispatchError::PreSubmit)?;
            let op = hl_trading
                .sign_order_ws_op(action, Some(ws_expires_after_ms))
                .await
                .map_err(HlOrderDispatchError::PreSubmit)?;
            if let (Some(t), Some(c)) = (trace.as_deref_mut(), clock) {
                t.set_signed(c.now_monotonic_ns());
            }
            match ws
                .submit_action(
                    op,
                    "order",
                    action.orders.len(),
                    hl_trading,
                    trace.as_deref_mut(),
                    clock,
                )
                .await
            {
                Ok(statuses) => {
                    tracing::info!(orders = action.orders.len(), "hl_ws_post_ok");
                    return Ok((statuses, "ws"));
                }
                Err(HlWsSubmitError::NotSent(reason)) => {
                    tracing::warn!(
                        error = %reason,
                        "HL WS execution did not send order; falling back to REST /exchange"
                    );
                }
                Err(HlWsSubmitError::DefiniteReject(err)) => {
                    if is_rate_limit_error(&err) {
                        return Err(HlOrderDispatchError::Uncertain {
                            err,
                            expires_after_ms: Some(ws_expires_after_ms),
                        });
                    }
                    return Err(HlOrderDispatchError::PreSubmit(err));
                }
                Err(HlWsSubmitError::Uncertain(err)) => {
                    return Err(HlOrderDispatchError::Uncertain {
                        err,
                        expires_after_ms: Some(ws_expires_after_ms),
                    });
                }
            }
        } else {
            tracing::warn!("HL execution WS disconnected; falling back to REST /exchange");
        }
    }

    let rest_expires_after_ms =
        default_hl_expires_after_ms().map_err(HlOrderDispatchError::PreSubmit)?;
    let prepared = hl_trading
        .prepare_orders(action, Some(rest_expires_after_ms))
        .await
        .map_err(HlOrderDispatchError::PreSubmit)?;
    if let (Some(t), Some(c)) = (trace.as_deref_mut(), clock) {
        t.set_signed(c.now_monotonic_ns());
        // A fallback starts a different attempt. reqwest exposes no socket-write timestamp.
        t.record(LatencyStage::WireSent, 0);
        t.record(LatencyStage::VenueAck, 0);
    }
    let statuses = prepared.send().await.map_err(|err| {
        let err = if is_rate_limit_error(&err) {
            err.context("rate limit")
        } else {
            err
        };
        HlOrderDispatchError::Uncertain {
            err,
            expires_after_ms: Some(rest_expires_after_ms),
        }
    })?;
    if let (Some(t), Some(c)) = (trace, clock) {
        t.set_venue_ack(c.now_monotonic_ns());
    }
    let transport = if ws_exec.is_some() {
        "rest_fallback"
    } else {
        "rest"
    };
    Ok((statuses, transport))
}

/// Submit a `CancelByCloidAction` over Hyperliquid WS `post` when connected, returning statuses,
/// transport label (`"ws"`, `"rest_fallback"`, or `"rest"`), and wire-to-ack latency in nanoseconds.
pub async fn cancel_hl_by_cloid_ws_or_rest_traced<C: Clock>(
    ws_exec: Option<&Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    hl_trading: &HyperliquidTrading,
    action: &CancelByCloidAction,
    clock: Option<&C>,
) -> Result<(Vec<ExecutionStatus>, &'static str, Option<u64>)> {
    if let Some(ws_arc) = ws_exec {
        let mut ws = ws_arc.lock().await;
        ws.drain_events();
        if ws.is_connected() {
            let op = hl_trading.sign_cancel_by_cloid_ws_op(action).await?;
            let mut trace = LatencyTrace::new();
            let res = ws
                .submit_action(
                    op,
                    "cancelByCloid",
                    action.cancels.len(),
                    hl_trading,
                    clock.map(|_| &mut trace),
                    clock,
                )
                .await;
            let submit_to_ack_ns =
                trace.stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck);
            match res {
                Ok(statuses) => {
                    tracing::info!(
                        transport = "ws",
                        fast = action.f,
                        cancels = action.cancels.len(),
                        submit_to_ack_ns,
                        ok = true,
                        "hl_cancel_by_cloid_latency"
                    );
                    return Ok((statuses, "ws", submit_to_ack_ns));
                }
                Err(HlWsSubmitError::NotSent(reason)) => {
                    tracing::warn!(
                        error = %reason,
                        fast = action.f,
                        cancels = action.cancels.len(),
                        "HL WS cancelByCloid unsent; falling back to REST /exchange"
                    );
                }
                Err(HlWsSubmitError::DefiniteReject(err) | HlWsSubmitError::Uncertain(err)) => {
                    tracing::info!(
                        transport = "ws",
                        fast = action.f,
                        cancels = action.cancels.len(),
                        submit_to_ack_ns,
                        ok = false,
                        "hl_cancel_by_cloid_latency"
                    );
                    return Err(err);
                }
            }
        }
    }
    let transport = if ws_exec.is_some() {
        "rest_fallback"
    } else {
        "rest"
    };
    let res = hl_trading.cancel_by_cloid(action).await;
    let submit_to_ack_ns: Option<u64> = None;
    tracing::info!(
        transport,
        fast = action.f,
        cancels = action.cancels.len(),
        submit_to_ack_ns,
        ok = res.is_ok(),
        "hl_cancel_by_cloid_latency"
    );
    Ok((res?, transport, submit_to_ack_ns))
}

/// Submit a `CancelByCloidAction` over Hyperliquid WS `post` when connected, falling back to
/// HTTP `/exchange` strictly on pre-wire `NotSent` failures.
pub async fn cancel_hl_by_cloid_ws_or_rest(
    ws_exec: Option<&Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    hl_trading: &HyperliquidTrading,
    action: &CancelByCloidAction,
) -> Result<Vec<ExecutionStatus>> {
    cancel_hl_by_cloid_ws_or_rest_traced(ws_exec, hl_trading, action, Some(&SystemClock))
        .await
        .map(|(statuses, _, _)| statuses)
}
