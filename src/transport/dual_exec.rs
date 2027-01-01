//! Venue-agnostic dual execution router (`HttpOnly`, `WsPreferred`, `WsOnly`).
//!
//! Wraps [`WsExecutionTransport`] (optional in `HttpOnly` mode) and a trait-object
//! [`HttpFallbackExecutor`], preserving 100% existing HTTP REST behavior while upgrading
//! primary dispatch to persistent WebSockets with safe pre-dispatch / idempotent Lane-0
//! HTTP fallback, a strict non-replay barrier on `Uncertain` in-flight outcomes, shared
//! IP 429 cooldown latching across both channels, and per-channel Stage 0..Stage 6
//! microsecond latency telemetry.

use crate::transport::{
    DEFAULT_MAX_IN_FLIGHT, LatencyTrace, PriorityLane,
    http_rest::{RateLimitReason, RestOutcome},
    ws_exec::{
        EvictOutcome, PostOutcome, WsExecEvent, WsExecMetrics, WsExecSubmitter,
        WsExecutionTransport,
    },
};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinHandle,
};

/// Execution routing policy for [`DualExecutionTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransportMode {
    /// Always execute over HTTP REST; zero WebSocket transport required.
    HttpOnly,
    /// Prefer persistent WebSocket when healthy; safely fall back to HTTP before wire
    /// dispatch or for idempotent Lane-0 controls.
    #[default]
    WsPreferred,
    /// Require WebSocket execution; never fall back to HTTP.
    WsOnly,
}

/// Physical execution channel selected for a single operation or event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportChannel {
    Ws,
    Http,
}

/// Operation metadata contract used to enforce Lane-0 preemption and safe HTTP fallback.
///
/// Routing relies on these conventions:
/// - `Lane0High` ops are risk-reducing (cancel, cancel-all, DMS `scheduleCancel`,
///   reduce-only exit). They are deferred, not refused, during an IP 429 cooldown.
/// - An `idempotent_fallback_safe` Lane-0 op with a `client_id` is a cancel of that client id.
///   Before it goes over HTTP, any queued unsent WS place for that client id is evicted.
pub trait DualOpMeta: Send + Sync + 'static {
    fn lane(&self) -> PriorityLane;
    fn is_idempotent_fallback_safe(&self) -> bool;
    fn client_id(&self) -> Option<&str> {
        None
    }
}

/// Extracted metadata for an outbound operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpMeta {
    pub lane: PriorityLane,
    pub idempotent_fallback_safe: bool,
    pub client_id: Option<String>,
}

#[derive(Clone)]
struct DispatchMeta {
    op: OpMeta,
    request_tag: Option<String>,
}

impl DispatchMeta {
    fn event_id(&self) -> Option<String> {
        self.request_tag
            .clone()
            .or_else(|| self.op.client_id.clone())
    }
}

/// Pluggable inspector allowing external op types to participate without modifying their crates.
pub trait DualOpInspector<Op>: Send + Sync + 'static {
    fn inspect(&self, op: &Op) -> OpMeta;
}

impl<Op, F> DualOpInspector<Op> for F
where
    F: Fn(&Op) -> OpMeta + Send + Sync + 'static,
{
    fn inspect(&self, op: &Op) -> OpMeta {
        (self)(op)
    }
}

/// Default [`DualOpInspector`] delegating to [`DualOpMeta`].
#[derive(Debug, Default, Clone, Copy)]
pub struct TraitOpInspector;

impl<Op: DualOpMeta> DualOpInspector<Op> for TraitOpInspector {
    fn inspect(&self, op: &Op) -> OpMeta {
        OpMeta {
            lane: op.lane(),
            idempotent_fallback_safe: op.is_idempotent_fallback_safe(),
            client_id: op.client_id().map(str::to_owned),
        }
    }
}

/// Async HTTP REST execution backend wrapped by [`DualExecutionTransport`].
#[async_trait]
pub trait HttpFallbackExecutor<Op: Send + Sync + 'static>: Send + Sync + 'static {
    async fn execute_http(&self, op: &Op, trace: [u64; 7]) -> RestOutcome;
}

/// Configuration for [`DualExecutionTransport`].
#[derive(Debug, Clone)]
pub struct DualExecConfig {
    pub mode: TransportMode,
    pub event_channel_capacity: usize,
    pub latency_sample_capacity: usize,
    /// Route idempotent Lane-0 ops directly to HTTP when WS in-flight queue is saturated.
    pub lane0_http_fallback_when_ws_congested: bool,
    /// In-flight threshold used for WS congestion bypass on idempotent Lane-0 ops.
    pub ws_max_in_flight_hint: usize,
    /// Risk-reducing (Lane-0) ops held during an IP 429 cooldown and sent once it ends.
    /// When full, further Lane-0 ops are refused with `BlockedByIpCooldown`.
    pub cooldown_deferred_capacity: usize,
    /// Maximum concurrent HTTP executions (bounds spawned fallback tasks).
    pub max_concurrent_http: usize,
    /// How long to wait for the WS worker to confirm a queued place was evicted before a
    /// cancel for the same client id is sent over HTTP.
    pub ws_evict_timeout: Duration,
    /// Events the WS bridge buffers while the dual event channel is full. Beyond this the
    /// newest event is dropped and [`DualExecMetrics::event_overflow`] latches.
    pub bridge_outbox_capacity: usize,
}

impl DualExecConfig {
    pub fn new(mode: TransportMode) -> Self {
        Self {
            mode,
            event_channel_capacity: 1024,
            latency_sample_capacity: 10_000,
            lane0_http_fallback_when_ws_congested: true,
            ws_max_in_flight_hint: DEFAULT_MAX_IN_FLIGHT,
            cooldown_deferred_capacity: 256,
            max_concurrent_http: 32,
            ws_evict_timeout: Duration::from_millis(50),
            bridge_outbox_capacity: crate::transport::ws_exec::DEFAULT_EVENT_OUTBOX_CAPACITY,
        }
    }
}

impl Default for DualExecConfig {
    fn default() -> Self {
        Self::new(TransportMode::WsPreferred)
    }
}

/// Microsecond round-trip latency quantiles computed from `LatencyTrace` Stage 0..Stage 6.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelLatencyStats {
    pub count: usize,
    pub min_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

#[derive(Debug)]
struct LatencyBuffer {
    samples_us: Mutex<VecDeque<u64>>,
    capacity: usize,
}

impl LatencyBuffer {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            samples_us: Mutex::new(VecDeque::with_capacity(cap.min(4096))),
            capacity: cap,
        }
    }

    fn record_us(&self, sample_us: u64) {
        let mut guard = self.samples_us.lock();
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(sample_us);
    }

    fn record_trace(&self, trace: [u64; 7]) {
        if let Some(us) = trace_round_trip_us(trace) {
            self.record_us(us);
        }
    }

    fn stats(&self) -> ChannelLatencyStats {
        let mut sorted: Vec<u64> = {
            let guard = self.samples_us.lock();
            guard.iter().copied().collect()
        };
        if sorted.is_empty() {
            return ChannelLatencyStats::default();
        }
        sorted.sort_unstable();
        let count = sorted.len();
        ChannelLatencyStats {
            count,
            min_us: sorted[0],
            p50_us: percentile_sorted(&sorted, 50),
            p95_us: percentile_sorted(&sorted, 95),
            p99_us: percentile_sorted(&sorted, 99),
            max_us: sorted[count - 1],
        }
    }
}

#[inline]
fn percentile_sorted(sorted: &[u64], pct: usize) -> u64 {
    let idx = (sorted.len() * pct)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

/// Extract Stage 0..Stage 6 elapsed microseconds from a [`LatencyTrace`] array.
///
/// Falls back to `STAGE_ENQUEUE` if `STAGE_SIGNAL` is zero or carries a non-clock sentinel.
pub fn trace_round_trip_us(trace: [u64; 7]) -> Option<u64> {
    let ack = trace[LatencyTrace::STAGE_ACK];
    if ack == 0 {
        return None;
    }
    let sig = trace[LatencyTrace::STAGE_SIGNAL];
    let enq = trace[LatencyTrace::STAGE_ENQUEUE];
    let start =
        if sig > 0 && ack >= sig && (enq == 0 || enq.saturating_sub(sig) <= 86_400_000_000_000) {
            sig
        } else if enq > 0 && ack >= enq {
            enq
        } else {
            let write = trace[LatencyTrace::STAGE_WRITE];
            if write > 0 && ack >= write {
                write
            } else {
                return None;
            }
        };
    Some((ack - start) / 1_000)
}

/// Synchronous result returned by [`DualExecutionTransport::submit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DualDispatchOutcome {
    /// Queued on WebSocket transport; asynchronous outcome will arrive on `DualExecEvent`.
    DispatchedWs,
    /// Executed over HTTP REST (primary in `HttpOnly` or safe fallback in `WsPreferred`).
    ExecutedHttp(RestOutcome),
    /// Blocked before network I/O because shared IP 429 cooldown is active.
    BlockedByIpCooldown {
        retry_after_ms: u64,
        cooldown_until_ns: u64,
    },
    /// Risk-reducing op queued during the IP 429 cooldown; it is sent automatically when the
    /// cooldown ends and its outcome arrives as a normal event.
    DeferredByIpCooldown {
        retry_after_ms: u64,
        cooldown_until_ns: u64,
    },
    /// Cancel satisfied locally: the queued WS place for the same client id was evicted
    /// before any frame was written (a `CancelledLocally` event follows).
    CoalescedLocally,
    /// Cancel NOT sent on any channel: the WS worker did not confirm whether a place for the
    /// same client id is still queued, and the WS command queue was full. Sending it over
    /// HTTP could overtake that place, so it was refused. The caller still owns the risk.
    NotSentEvictionUnconfirmed,
}

/// Result of [`DualExecutionTransport::try_submit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrySubmitRoute {
    /// Accepted on this channel now.
    Dispatched(TransportChannel),
    /// Risk-reducing op deferred during the shared IP 429 cooldown; it is sent when the
    /// cooldown ends, or reported `DeferredNotSent`.
    Deferred {
        retry_after_ms: u64,
        cooldown_until_ns: u64,
    },
}

/// Unified events emitted by [`DualExecutionTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DualExecEvent {
    WsConnected {
        connection_epoch: u64,
    },
    WsGracefulRollover {
        connection_epoch: u64,
        reason: &'static str,
    },
    WsStreamLost {
        connection_epoch: u64,
        reason: String,
    },
    CancelledLocally {
        client_id: String,
        trace: [u64; 7],
    },
    WsPostSent {
        written_at: std::time::Instant,
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        lane: PriorityLane,
        trace: [u64; 7],
    },
    WsOutcome {
        reply_at: Option<std::time::Instant>,
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        outcome: PostOutcome,
        trace: [u64; 7],
    },
    HttpOutcome {
        client_id: Option<String>,
        outcome: RestOutcome,
        trace: [u64; 7],
    },
    /// In-flight order had an ambiguous wire/disconnect outcome and MUST be reconciled
    /// via private WS/REST query rather than blindly replayed over HTTP.
    UncertainNeedsReconcile {
        reply_at: Option<std::time::Instant>,
        channel: TransportChannel,
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        status: Option<u16>,
        message: String,
        trace: [u64; 7],
    },
    /// Shared IP 429 cooldown latched or enforced across WS and HTTP. For a WS 429 reply,
    /// `connection_epoch` and `id` identify the post; they are 0 for HTTP and local blocks.
    RateLimitedCooldown {
        reply_at: Option<std::time::Instant>,
        channel: TransportChannel,
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        retry_after_ms: u64,
        cooldown_until_ns: u64,
        message: String,
    },
    WsUnmatchedProtocolError {
        connection_epoch: u64,
        message: String,
    },
    /// WS connect attempt failed; the epoch did not advance (see `WsExecEvent::ConnectFailed`).
    WsConnectFailed {
        last_connection_epoch: u64,
        reason: String,
    },
    /// Venue reply for a WS post already reported `UncertainNeedsReconcile` after an ACK
    /// timeout. Reconciliation evidence, not a second terminal outcome.
    WsLateOutcome {
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        outcome: PostOutcome,
        trace: [u64; 7],
    },
    /// Risk-reducing op deferred until the shared IP cooldown ends.
    CooldownDeferred {
        client_id: Option<String>,
        cooldown_until_ns: u64,
    },
    /// A deferred op was never sent (transport shut down or WS refused it). The caller
    /// still owns the risk it was meant to reduce.
    DeferredNotSent {
        client_id: Option<String>,
        reason: String,
    },
}

/// Lock-free counters for dual-channel routing, fallbacks, uncertainty barriers, and 429s.
#[derive(Debug, Default)]
pub struct DualExecMetrics {
    pub ws_dispatched: AtomicU64,
    pub http_primary_dispatched: AtomicU64,
    pub http_fallback_dispatched: AtomicU64,
    pub uncertain_reconcile_count: AtomicU64,
    pub cooldown_blocked_count: AtomicU64,
    pub ip_rate_limit_triggers: AtomicU64,
    pub cooldown_deferred_count: AtomicU64,
    pub deferred_not_sent_count: AtomicU64,
    pub coalesced_before_http: AtomicU64,
    /// `try_submit` HTTP routes refused because `max_concurrent_http` was reached.
    pub http_concurrency_refused: AtomicU64,
    /// Cancels refused because WS eviction was unconfirmed and the WS queue was full.
    pub eviction_unconfirmed_not_sent: AtomicU64,
    /// Deferred ops that hit another IP 429 and were deferred again.
    pub redeferred_count: AtomicU64,
    /// Dual events dropped because the consumer fell behind by more than the outbox.
    pub events_dropped: AtomicU64,
    /// Sticky flag: at least one dual event was dropped. Clear with
    /// [`Self::take_event_overflow`] only after reconciling every open order.
    pub event_overflow: AtomicBool,
    /// WS transport metrics, when a WS transport is attached (see [`Self::ws_event_overflow`]).
    ws: Option<Arc<WsExecMetrics>>,
}

impl DualExecMetrics {
    /// Return and clear the dual-bridge event-overflow latch.
    pub fn take_event_overflow(&self) -> bool {
        self.event_overflow.swap(false, Ordering::AcqRel)
    }

    /// WS transport event-overflow latch (`WsExecMetrics::event_overflow`); `false` without WS.
    pub fn ws_event_overflow(&self) -> bool {
        self.ws
            .as_ref()
            .is_some_and(|m| m.event_overflow.load(Ordering::Acquire))
    }

    /// Return and clear the WS transport event-overflow latch.
    pub fn take_ws_event_overflow(&self) -> bool {
        self.ws.as_ref().is_some_and(|m| m.take_event_overflow())
    }

    /// Either latch is set: some event on the WS or dual path was lost; reconcile.
    pub fn any_event_overflow(&self) -> bool {
        self.event_overflow.load(Ordering::Acquire) || self.ws_event_overflow()
    }

    /// WS transport metrics, when a WS transport is attached.
    pub fn ws_metrics(&self) -> Option<&WsExecMetrics> {
        self.ws.as_deref()
    }
}

struct DeferredOp<Op> {
    op: Op,
    meta: DispatchMeta,
    trace: [u64; 7],
}

trait DualExecClock: Send + Sync {
    fn now_unix_ns(&self) -> u64;
}

impl<C: Clock + 'static> DualExecClock for C {
    #[inline]
    fn now_unix_ns(&self) -> u64 {
        Clock::now_unix_ns(self)
    }
}

struct SharedState<Op: Send + Sync + 'static> {
    mode: TransportMode,
    clock: Arc<dyn DualExecClock>,
    http_executor: Arc<dyn HttpFallbackExecutor<Op>>,
    ws_submitter: Option<WsExecSubmitter<Op>>,
    ws_evict_timeout: Duration,
    ws_connected: AtomicBool,
    cooldown_until_ns: AtomicU64,
    ws_latency: LatencyBuffer,
    http_latency: LatencyBuffer,
    metrics: DualExecMetrics,
    event_tx: mpsc::Sender<DualExecEvent>,
    http_permits: Arc<Semaphore>,
    deferred: Mutex<VecDeque<DeferredOp<Op>>>,
    deferred_capacity: usize,
    deferred_notify: Notify,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    closing: AtomicBool,
}

impl<Op: Send + Sync + 'static> SharedState<Op> {
    /// Queue a risk-reducing op until the IP cooldown ends; hands it back when full.
    fn defer(&self, item: DeferredOp<Op>) -> std::result::Result<(), DeferredOp<Op>> {
        {
            let mut q = self.deferred.lock();
            if q.len() >= self.deferred_capacity {
                return Err(item);
            }
            q.push_back(item);
        }
        self.metrics
            .cooldown_deferred_count
            .fetch_add(1, Ordering::Relaxed);
        self.deferred_notify.notify_one();
        Ok(())
    }

    fn is_ws_healthy(&self) -> bool {
        self.ws_connected.load(Ordering::Acquire)
            && self
                .ws_submitter
                .as_ref()
                .is_some_and(|ws| !ws.metrics().worker_aborted.load(Ordering::Acquire))
    }

    /// Guarantee a queued unsent WS place cannot be written after this cancel goes over HTTP.
    ///
    /// Returns `Ok(outcome)` when the routing is already decided: the place was evicted
    /// (`CoalescedLocally`); or the worker did not answer, so the cancel is handed to WS where
    /// it is ordered behind any queued place and in-transport coalescing applies
    /// (`DispatchedWs`); or WS could not take it either (`NotSentEvictionUnconfirmed`).
    /// After `NoReply` the cancel never goes over HTTP: an HTTP cancel could overtake the
    /// still-queued place. Returns `Err(op)` only when HTTP is safe: nothing unsent is queued
    /// for that client id.
    async fn evict_before_http(
        &self,
        op: Op,
        meta: &DispatchMeta,
        trace: [u64; 7],
        publish_event: bool,
    ) -> std::result::Result<DualDispatchOutcome, Op> {
        let (Some(ws), Some(cid)) = (&self.ws_submitter, meta.op.client_id.as_deref()) else {
            return Err(op);
        };
        if meta.op.lane != PriorityLane::Lane0High || !meta.op.idempotent_fallback_safe {
            return Err(op);
        }
        match ws.evict_unsent(cid, self.ws_evict_timeout).await {
            EvictOutcome::Evicted => {
                self.metrics
                    .coalesced_before_http
                    .fetch_add(1, Ordering::Relaxed);
                if publish_event && meta.request_tag.is_some() {
                    self.send_deferred_event(DualExecEvent::CancelledLocally {
                        client_id: meta.event_id().unwrap_or_default(),
                        trace,
                    })
                    .await;
                }
                Ok(DualDispatchOutcome::CoalescedLocally)
            }
            EvictOutcome::NotQueued => Err(op),
            EvictOutcome::NoReply => {
                match ws.try_submit_tagged(op, trace, meta.request_tag.clone()) {
                    Ok(()) => {
                        self.metrics.ws_dispatched.fetch_add(1, Ordering::Relaxed);
                        Ok(DualDispatchOutcome::DispatchedWs)
                    }
                    Err(_op) => {
                        // Full (or closed) WS queue. Waiting on it would block the caller behind
                        // the congestion we are bypassing, and HTTP could beat the queued place.
                        self.metrics
                            .eviction_unconfirmed_not_sent
                            .fetch_add(1, Ordering::Relaxed);
                        if publish_event {
                            self.emit_not_sent(
                                meta.event_id(),
                                "WS eviction unconfirmed and WS queue full",
                            )
                            .await;
                        }
                        Ok(DualDispatchOutcome::NotSentEvictionUnconfirmed)
                    }
                }
            }
        }
    }

    /// HTTP fallback for `op` after the eviction guard. Caller holds an HTTP permit.
    async fn http_fallback(
        &self,
        op: Op,
        meta: DispatchMeta,
        trace: [u64; 7],
        is_fallback: bool,
    ) -> DualDispatchOutcome {
        let publish_event = meta.request_tag.is_none();
        let op = match self
            .evict_before_http(op, &meta, trace, publish_event)
            .await
        {
            Ok(decided) => return decided,
            Err(op) => op,
        };
        let outcome = self
            .execute_http_and_record(&op, meta.event_id(), trace, is_fallback, publish_event)
            .await;
        DualDispatchOutcome::ExecutedHttp(outcome)
    }

    /// Non-blocking event hand-off for callers that cannot wait (sync submit paths). A full
    /// channel drops the event and latches `event_overflow` (consumer must reconcile).
    fn emit_event(&self, ev: DualExecEvent) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.event_tx.try_send(ev) {
            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
            self.metrics.event_overflow.store(true, Ordering::Release);
        }
    }

    /// Deliver an event from deferred/closing paths without deadlocking shutdown if `event_rx`
    /// is full and unpolled.
    async fn send_deferred_event(&self, ev: DualExecEvent) {
        let mut closed_rx = self.shutdown_tx.subscribe();
        if *closed_rx.borrow_and_update() || self.closing.load(Ordering::Acquire) {
            self.emit_event(ev);
            return;
        }
        tokio::select! {
            biased;
            _ = closed_rx.wait_for(|&c| c) => self.emit_event(ev),
            permit = self.event_tx.reserve() => if let Ok(p) = permit { p.send(ev); }
        }
    }

    async fn emit_not_sent(&self, client_id: Option<String>, reason: &str) {
        self.metrics
            .deferred_not_sent_count
            .fetch_add(1, Ordering::Relaxed);
        self.send_deferred_event(DualExecEvent::DeferredNotSent {
            client_id,
            reason: reason.to_owned(),
        })
        .await;
    }

    /// Defer `item` again after another IP 429, at the head of the queue so deferred ops keep
    /// their FIFO order. The flusher popped it a moment ago, so this may exceed
    /// `cooldown_deferred_capacity` by at most one entry; a risk-reducing op is never dropped.
    async fn redefer(&self, item: DeferredOp<Op>) {
        let client_id = item.meta.event_id();
        self.deferred.lock().push_front(item);
        self.metrics
            .redeferred_count
            .fetch_add(1, Ordering::Relaxed);
        self.deferred_notify.notify_one();
        self.send_deferred_event(DualExecEvent::CooldownDeferred {
            client_id,
            cooldown_until_ns: self.cooldown_until_ns.load(Ordering::Acquire),
        })
        .await;
    }

    /// Send one deferred op after the cooldown, following the normal mode routing. An HTTP
    /// IP 429 defers it again (the 429 proves it was refused before matching). A WS IP 429
    /// arrives asynchronously as a `RateLimitedCooldown` event carrying id and epoch; the
    /// transport cannot resend it because the op was consumed by the WS worker.
    async fn dispatch_deferred(&self, item: DeferredOp<Op>) {
        let DeferredOp { op, meta, trace } = item;
        match self.mode {
            TransportMode::HttpOnly => {
                let Ok(_permit) = Arc::clone(&self.http_permits).acquire_owned().await else {
                    return self
                        .emit_not_sent(meta.event_id(), "HTTP permits closed")
                        .await;
                };
                let outcome = self
                    .execute_http_and_record(&op, meta.event_id(), trace, false, true)
                    .await;
                if is_ip_429(&outcome) {
                    self.redefer(DeferredOp { op, meta, trace }).await;
                }
            }
            TransportMode::WsOnly => {
                let Some(ws) = &self.ws_submitter else {
                    return self.emit_not_sent(meta.event_id(), "no WS transport").await;
                };
                if ws
                    .submit_tagged(op, trace, meta.request_tag.clone())
                    .await
                    .is_err()
                {
                    self.emit_not_sent(meta.event_id(), "WS transport closed")
                        .await;
                } else {
                    self.metrics.ws_dispatched.fetch_add(1, Ordering::Relaxed);
                }
            }
            TransportMode::WsPreferred => {
                let op = match &self.ws_submitter {
                    Some(ws) if self.is_ws_healthy() => {
                        match ws.try_submit_tagged(op, trace, meta.request_tag.clone()) {
                            Ok(()) => {
                                self.metrics.ws_dispatched.fetch_add(1, Ordering::Relaxed);
                                return;
                            }
                            Err(op) => op,
                        }
                    }
                    _ => op,
                };
                let Ok(_permit) = Arc::clone(&self.http_permits).acquire_owned().await else {
                    return self
                        .emit_not_sent(meta.event_id(), "HTTP permits closed")
                        .await;
                };
                let op = match self.evict_before_http(op, &meta, trace, true).await {
                    Ok(_decided) => return,
                    Err(op) => op,
                };
                let outcome = self
                    .execute_http_and_record(&op, meta.event_id(), trace, true, true)
                    .await;
                if is_ip_429(&outcome) {
                    self.redefer(DeferredOp { op, meta, trace }).await;
                }
            }
        }
    }

    fn latch_ip_cooldown(&self, retry_after_ms: u64) -> u64 {
        let now = self.clock.now_unix_ns();
        let until = now.saturating_add(retry_after_ms.saturating_mul(1_000_000));
        self.cooldown_until_ns.fetch_max(until, Ordering::AcqRel);
        self.metrics
            .ip_rate_limit_triggers
            .fetch_add(1, Ordering::Relaxed);
        self.cooldown_until_ns.load(Ordering::Acquire)
    }

    fn active_cooldown(&self) -> Option<(u64, u64)> {
        let until = self.cooldown_until_ns.load(Ordering::Acquire);
        let now = self.clock.now_unix_ns();
        if until > now {
            Some(((until - now).div_ceil(1_000_000), until))
        } else {
            None
        }
    }

    async fn execute_http_and_record(
        &self,
        op: &Op,
        client_id: Option<String>,
        mut trace: [u64; 7],
        is_fallback: bool,
        publish_event: bool,
    ) -> RestOutcome {
        let now = self.clock.now_unix_ns();
        if trace[LatencyTrace::STAGE_SIGNAL] == 0 {
            trace[LatencyTrace::STAGE_SIGNAL] = now;
        }
        if trace[LatencyTrace::STAGE_ENQUEUE] == 0 {
            trace[LatencyTrace::STAGE_ENQUEUE] = now;
        }
        if trace[LatencyTrace::STAGE_DEQUEUE] == 0 {
            trace[LatencyTrace::STAGE_DEQUEUE] = now;
        }
        // This executor does not expose request encoding or socket write completion.
        trace[LatencyTrace::STAGE_ENCODE] = 0;
        trace[LatencyTrace::STAGE_WRITE] = 0;

        if is_fallback {
            self.metrics
                .http_fallback_dispatched
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.metrics
                .http_primary_dispatched
                .fetch_add(1, Ordering::Relaxed);
        }

        let outcome = self.http_executor.execute_http(op, trace).await;
        trace[LatencyTrace::STAGE_ACK] = if outcome.has_venue_ack() {
            self.clock.now_unix_ns()
        } else {
            0
        };

        if outcome.has_venue_ack() {
            self.http_latency.record_trace(trace);
        }
        let event = match &outcome {
            RestOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms,
                message,
            } => {
                let until = self.latch_ip_cooldown(*retry_after_ms);
                DualExecEvent::RateLimitedCooldown {
                    reply_at: None,
                    channel: TransportChannel::Http,
                    connection_epoch: 0,
                    id: 0,
                    client_id,
                    retry_after_ms: *retry_after_ms,
                    cooldown_until_ns: until,
                    message: message.clone(),
                }
            }
            RestOutcome::Uncertain { status, message } => {
                self.metrics
                    .uncertain_reconcile_count
                    .fetch_add(1, Ordering::Relaxed);
                DualExecEvent::UncertainNeedsReconcile {
                    reply_at: None,
                    channel: TransportChannel::Http,
                    connection_epoch: 0,
                    id: 0,
                    client_id,
                    status: *status,
                    message: message.clone(),
                    trace,
                }
            }
            _ => DualExecEvent::HttpOutcome {
                client_id,
                outcome: outcome.clone(),
                trace,
            },
        };
        // Tagged synchronous callers own the returned receipt. Sending a duplicate while the
        // same caller is waiting here could deadlock a full channel. Deferred operations and
        // the public event-stream API deliver their receipts reliably via the channel.
        if publish_event {
            self.send_deferred_event(event).await;
        }

        outcome
    }
}

/// Venue-agnostic dual execution transport combining primary WS with safe HTTP REST fallback.
pub struct DualExecutionTransport<Op: Send + Sync + 'static> {
    cfg: DualExecConfig,
    ws: Option<WsExecutionTransport<Op>>,
    inspector: Arc<dyn DualOpInspector<Op>>,
    shared: Arc<SharedState<Op>>,
    bridge_task: Option<JoinHandle<()>>,
    flusher_task: Option<JoinHandle<()>>,
}

impl<Op: DualOpMeta + Send + Sync + 'static> DualExecutionTransport<Op> {
    /// Construct a [`DualExecutionTransport`] using `Op`'s [`DualOpMeta`] implementation.
    pub fn new(
        cfg: DualExecConfig,
        ws: Option<(WsExecutionTransport<Op>, mpsc::Receiver<WsExecEvent>)>,
        http_executor: Arc<dyn HttpFallbackExecutor<Op>>,
    ) -> Result<(Self, mpsc::Receiver<DualExecEvent>)> {
        Self::with_inspector(cfg, ws, http_executor, Arc::new(TraitOpInspector))
    }
}

impl<Op: Send + Sync + 'static> DualExecutionTransport<Op> {
    /// Construct a [`DualExecutionTransport`] with a custom [`DualOpInspector`].
    pub fn with_inspector(
        cfg: DualExecConfig,
        ws: Option<(WsExecutionTransport<Op>, mpsc::Receiver<WsExecEvent>)>,
        http_executor: Arc<dyn HttpFallbackExecutor<Op>>,
        inspector: Arc<dyn DualOpInspector<Op>>,
    ) -> Result<(Self, mpsc::Receiver<DualExecEvent>)> {
        Self::with_clock(cfg, ws, http_executor, inspector, SystemClock)
    }

    /// Construct a [`DualExecutionTransport`] with a custom [`DualOpInspector`] and [`Clock`].
    pub fn with_clock<C: Clock + 'static>(
        cfg: DualExecConfig,
        ws: Option<(WsExecutionTransport<Op>, mpsc::Receiver<WsExecEvent>)>,
        http_executor: Arc<dyn HttpFallbackExecutor<Op>>,
        inspector: Arc<dyn DualOpInspector<Op>>,
        clock: C,
    ) -> Result<(Self, mpsc::Receiver<DualExecEvent>)> {
        if cfg.mode == TransportMode::WsOnly && ws.is_none() {
            bail!("WsOnly mode requires an active WsExecutionTransport");
        }
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(1));

        let (ws_handle, ws_rx, initially_connected) = match ws {
            Some((handle, rx)) => {
                // If caller already observed Connected before handing over, infer connected only when
                // an epoch exists without any recorded stream loss.
                let m = handle.metrics();
                let connected = m.connection_epoch.load(Ordering::Relaxed) > 0
                    && m.stream_lost_count.load(Ordering::Relaxed) == 0;
                (Some(handle), Some(rx), connected)
            }
            None => (None, None, false),
        };

        let shared = Arc::new(SharedState {
            mode: cfg.mode,
            clock: Arc::new(clock),
            http_executor,
            ws_submitter: ws_handle.as_ref().map(WsExecutionTransport::submitter),
            ws_evict_timeout: cfg.ws_evict_timeout,
            ws_connected: AtomicBool::new(initially_connected),
            cooldown_until_ns: AtomicU64::new(0),
            ws_latency: LatencyBuffer::new(cfg.latency_sample_capacity),
            http_latency: LatencyBuffer::new(cfg.latency_sample_capacity),
            metrics: DualExecMetrics {
                ws: ws_handle.as_ref().map(|h| h.submitter().metrics_arc()),
                ..DualExecMetrics::default()
            },
            event_tx,
            http_permits: Arc::new(Semaphore::new(cfg.max_concurrent_http.max(1))),
            deferred: Mutex::new(VecDeque::new()),
            deferred_capacity: cfg.cooldown_deferred_capacity,
            deferred_notify: Notify::new(),
            shutdown_tx: tokio::sync::watch::channel(false).0,
            closing: AtomicBool::new(false),
        });

        let bridge_outbox_capacity = cfg.bridge_outbox_capacity.max(1);
        let bridge_task = ws_rx.map(|rx| {
            let shared_clone = Arc::clone(&shared);
            tokio::spawn(run_ws_event_bridge(
                rx,
                shared_clone,
                bridge_outbox_capacity,
            ))
        });
        let flusher_task = Some(tokio::spawn(run_deferred_flusher(Arc::clone(&shared))));

        Ok((
            Self {
                cfg,
                ws: ws_handle,
                inspector,
                shared,
                bridge_task,
                flusher_task,
            },
            event_rx,
        ))
    }

    #[inline]
    pub fn mode(&self) -> TransportMode {
        self.cfg.mode
    }

    #[inline]
    pub fn is_ws_healthy(&self) -> bool {
        self.shared.is_ws_healthy()
    }

    #[inline]
    pub fn cooldown_until_ns(&self) -> u64 {
        self.shared.cooldown_until_ns.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_in_ip_cooldown(&self) -> bool {
        self.shared.active_cooldown().is_some()
    }

    #[inline]
    pub fn metrics(&self) -> &DualExecMetrics {
        &self.shared.metrics
    }

    #[inline]
    pub fn ws_transport(&self) -> Option<&WsExecutionTransport<Op>> {
        self.ws.as_ref()
    }

    pub fn ws_latency_stats(&self) -> ChannelLatencyStats {
        self.shared.ws_latency.stats()
    }

    pub fn http_latency_stats(&self) -> ChannelLatencyStats {
        self.shared.http_latency.stats()
    }

    fn preferred_cooldown_channel(&self) -> TransportChannel {
        match self.cfg.mode {
            TransportMode::HttpOnly => TransportChannel::Http,
            TransportMode::WsOnly => TransportChannel::Ws,
            TransportMode::WsPreferred => {
                if self.is_ws_healthy() {
                    TransportChannel::Ws
                } else {
                    TransportChannel::Http
                }
            }
        }
    }

    fn should_bypass_ws_for_lane0(&self, meta: &DispatchMeta) -> bool {
        if meta.op.lane != PriorityLane::Lane0High || !meta.op.idempotent_fallback_safe {
            return false;
        }
        if !self.is_ws_healthy() {
            return true;
        }
        if self.cfg.lane0_http_fallback_when_ws_congested
            && let Some(ws) = &self.ws
            && ws.metrics().in_flight.load(Ordering::Relaxed) >= self.cfg.ws_max_in_flight_hint
        {
            return true;
        }
        false
    }

    /// Apply the shared IP cooldown. Risk-reducing (Lane-0) ops are deferred and sent when
    /// the cooldown ends; risk-increasing ops, and Lane-0 ops beyond the deferral capacity,
    /// are refused. Returns the op back when no cooldown is active.
    fn apply_cooldown(
        &self,
        op: Op,
        meta: &DispatchMeta,
        trace: [u64; 7],
    ) -> std::result::Result<DualDispatchOutcome, Op> {
        let Some((retry_after_ms, until)) = self.shared.active_cooldown() else {
            return Err(op);
        };
        if meta.op.lane == PriorityLane::Lane0High {
            let item = DeferredOp {
                op,
                meta: meta.clone(),
                trace,
            };
            if self.shared.defer(item).is_ok() {
                if meta.request_tag.is_none() {
                    self.shared.emit_event(DualExecEvent::CooldownDeferred {
                        client_id: meta.event_id(),
                        cooldown_until_ns: until,
                    });
                }
                return Ok(DualDispatchOutcome::DeferredByIpCooldown {
                    retry_after_ms,
                    cooldown_until_ns: until,
                });
            }
        }
        self.shared
            .metrics
            .cooldown_blocked_count
            .fetch_add(1, Ordering::Relaxed);
        if meta.request_tag.is_none() {
            self.shared.emit_event(DualExecEvent::RateLimitedCooldown {
                reply_at: None,
                channel: self.preferred_cooldown_channel(),
                connection_epoch: 0,
                id: 0,
                client_id: meta.event_id(),
                retry_after_ms,
                cooldown_until_ns: until,
                message: "blocked by active shared IP 429 cooldown".to_owned(),
            });
        }
        Ok(DualDispatchOutcome::BlockedByIpCooldown {
            retry_after_ms,
            cooldown_until_ns: until,
        })
    }

    /// Submit an operation according to [`TransportMode`], awaiting HTTP execution when routed over HTTP.
    pub async fn submit(&self, op: Op, trace: [u64; 7]) -> Result<DualDispatchOutcome>
    where
        Op: Clone,
    {
        self.submit_tagged(op, trace, None).await
    }

    pub(crate) async fn submit_tagged(
        &self,
        op: Op,
        mut trace: [u64; 7],
        request_tag: Option<String>,
    ) -> Result<DualDispatchOutcome>
    where
        Op: Clone,
    {
        if trace[LatencyTrace::STAGE_SIGNAL] == 0 {
            trace[LatencyTrace::STAGE_SIGNAL] = self.shared.clock.now_unix_ns();
        }
        let meta = DispatchMeta {
            op: self.inspector.inspect(&op),
            request_tag,
        };
        let op = match self.apply_cooldown(op, &meta, trace) {
            Ok(decided) => return Ok(decided),
            Err(op) => op,
        };

        match self.cfg.mode {
            TransportMode::HttpOnly => {
                let _permit = Arc::clone(&self.shared.http_permits)
                    .acquire_owned()
                    .await
                    .map_err(|_| anyhow!("HTTP permits closed"))?;
                let outcome = self
                    .shared
                    .execute_http_and_record(
                        &op,
                        meta.event_id(),
                        trace,
                        false,
                        meta.request_tag.is_none(),
                    )
                    .await;
                Ok(DualDispatchOutcome::ExecutedHttp(outcome))
            }
            TransportMode::WsOnly => {
                let ws = self
                    .ws
                    .as_ref()
                    .ok_or_else(|| anyhow!("WsOnly mode missing WsExecutionTransport"))?;
                ws.submitter()
                    .submit_tagged(op, trace, meta.request_tag)
                    .await?;
                self.shared
                    .metrics
                    .ws_dispatched
                    .fetch_add(1, Ordering::Relaxed);
                Ok(DualDispatchOutcome::DispatchedWs)
            }
            TransportMode::WsPreferred => {
                if self.is_ws_healthy()
                    && !self.should_bypass_ws_for_lane0(&meta)
                    && let Some(ws) = &self.ws
                    && ws
                        .submitter()
                        .try_submit_tagged(op.clone(), trace, meta.request_tag.clone())
                        .is_ok()
                {
                    self.shared
                        .metrics
                        .ws_dispatched
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(DualDispatchOutcome::DispatchedWs);
                }
                // Pre-dispatch failure (disconnected, queue full, or shut down) or Lane-0 bypass
                // -> safe HTTP fallback, after evicting any queued WS place this cancel targets.
                let _permit = Arc::clone(&self.shared.http_permits)
                    .acquire_owned()
                    .await
                    .map_err(|_| anyhow!("HTTP permits closed"))?;
                Ok(self.shared.http_fallback(op, meta, trace, true).await)
            }
        }
    }

    /// Non-blocking submission that spawns HTTP fallback tasks onto Tokio when routed via HTTP.
    ///
    /// During an IP cooldown a risk-reducing op is deferred and [`TrySubmitRoute::Deferred`]
    /// is returned (the `CooldownDeferred` event is only a best-effort notification). HTTP
    /// routes fail fast when `max_concurrent_http` tasks are already running.
    pub fn try_submit(&self, op: Op, mut trace: [u64; 7]) -> Result<TrySubmitRoute>
    where
        Op: Clone,
    {
        if trace[LatencyTrace::STAGE_SIGNAL] == 0 {
            trace[LatencyTrace::STAGE_SIGNAL] = self.shared.clock.now_unix_ns();
        }
        let meta = DispatchMeta {
            op: self.inspector.inspect(&op),
            request_tag: None,
        };
        let op = match self.apply_cooldown(op, &meta, trace) {
            Ok(DualDispatchOutcome::DeferredByIpCooldown {
                retry_after_ms,
                cooldown_until_ns,
            }) => {
                return Ok(TrySubmitRoute::Deferred {
                    retry_after_ms,
                    cooldown_until_ns,
                });
            }
            Ok(DualDispatchOutcome::BlockedByIpCooldown { retry_after_ms, .. }) => {
                bail!("blocked by active shared IP 429 cooldown ({retry_after_ms}ms remaining)");
            }
            Ok(other) => bail!("unexpected cooldown routing {other:?}"),
            Err(op) => op,
        };

        match self.cfg.mode {
            TransportMode::HttpOnly => {
                self.spawn_http_task(op, meta, trace, false)?;
                Ok(TrySubmitRoute::Dispatched(TransportChannel::Http))
            }
            TransportMode::WsOnly => {
                let ws = self
                    .ws
                    .as_ref()
                    .ok_or_else(|| anyhow!("WsOnly mode missing WsExecutionTransport"))?;
                ws.try_submit(op, trace)?;
                self.shared
                    .metrics
                    .ws_dispatched
                    .fetch_add(1, Ordering::Relaxed);
                Ok(TrySubmitRoute::Dispatched(TransportChannel::Ws))
            }
            TransportMode::WsPreferred => {
                if self.is_ws_healthy()
                    && !self.should_bypass_ws_for_lane0(&meta)
                    && let Some(ws) = &self.ws
                    && ws.try_submit(op.clone(), trace).is_ok()
                {
                    self.shared
                        .metrics
                        .ws_dispatched
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(TrySubmitRoute::Dispatched(TransportChannel::Ws));
                }
                self.spawn_http_task(op, meta, trace, true)?;
                Ok(TrySubmitRoute::Dispatched(TransportChannel::Http))
            }
        }
    }

    /// Spawn one HTTP execution, bounded by `max_concurrent_http` (the permit is taken before
    /// spawning, so the number of live tasks never exceeds the limit).
    fn spawn_http_task(
        &self,
        op: Op,
        meta: DispatchMeta,
        trace: [u64; 7],
        is_fallback: bool,
    ) -> Result<()> {
        let permit: OwnedSemaphorePermit =
            match Arc::clone(&self.shared.http_permits).try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    self.shared
                        .metrics
                        .http_concurrency_refused
                        .fetch_add(1, Ordering::Relaxed);
                    bail!("HTTP execution concurrency limit reached");
                }
            };
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            let _permit = permit;
            if is_fallback {
                let _ = shared.http_fallback(op, meta, trace, true).await;
            } else {
                let _ = shared
                    .execute_http_and_record(&op, meta.event_id(), trace, false, true)
                    .await;
            }
        });
        Ok(())
    }

    /// Gracefully shut down the underlying WS transport (if any) and wait for the event bridge.
    ///
    /// Deferred ops still waiting for the cooldown are reported as `DeferredNotSent`; they
    /// are never sent after shutdown.
    pub async fn shutdown(mut self) {
        self.shared.closing.store(true, Ordering::Release);
        let _ = self.shared.shutdown_tx.send(true);
        self.shared.deferred_notify.notify_waiters();
        if let Some(task) = self.flusher_task.take() {
            let _ = task.await;
        }
        let leftovers: Vec<DeferredOp<Op>> = self.shared.deferred.lock().drain(..).collect();
        for item in leftovers {
            self.shared
                .emit_not_sent(
                    item.meta.event_id(),
                    "transport shut down during IP cooldown",
                )
                .await;
        }
        if let Some(ws) = self.ws.take() {
            ws.shutdown().await;
        }
        if let Some(task) = self.bridge_task.take() {
            let _ = task.await;
        }
    }
}

impl<Op: Send + Sync + 'static> Drop for DualExecutionTransport<Op> {
    fn drop(&mut self) {
        if let Some(task) = self.bridge_task.take() {
            task.abort();
        }
        if let Some(task) = self.flusher_task.take() {
            task.abort();
        }
    }
}

/// Sends deferred risk-reducing ops in FIFO order once the shared IP cooldown has ended.
async fn run_deferred_flusher<Op: Send + Sync + 'static>(shared: Arc<SharedState<Op>>) {
    let mut closed_rx = shared.shutdown_tx.subscribe();
    loop {
        let wake = shared.deferred_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if *closed_rx.borrow_and_update() || shared.closing.load(Ordering::Acquire) {
            return;
        }
        if shared.deferred.lock().is_empty() {
            tokio::select! { biased; _ = closed_rx.wait_for(|&c| c) => return, _ = &mut wake => continue }
        }
        if let Some((retry_after_ms, _)) = shared.active_cooldown() {
            tokio::select! {
                biased;
                _ = closed_rx.wait_for(|&c| c) => return,
                _ = tokio::time::sleep(Duration::from_millis(retry_after_ms.max(1))) => {}
                _ = &mut wake => {}
            }
            continue;
        }
        let Some(item) = shared.deferred.lock().pop_front() else {
            continue;
        };
        shared.dispatch_deferred(item).await;
    }
}

#[inline]
fn is_ip_429(outcome: &RestOutcome) -> bool {
    matches!(
        outcome,
        RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            ..
        }
    )
}

mod ws_events;
use ws_events::map_ws_event;

/// Bounded FIFO between the WS bridge and the dual event channel, mirroring the
/// `WsExecutionTransport` outbox: never blocks, drops the newest event when full and
/// latches [`DualExecMetrics::event_overflow`].
struct BridgeOutbox {
    queue: VecDeque<DualExecEvent>,
    capacity: usize,
    closed: bool,
}

impl BridgeOutbox {
    fn push<Op: Send + Sync + 'static>(&mut self, ev: DualExecEvent, shared: &SharedState<Op>) {
        if self.closed {
            return;
        }
        if self.queue.is_empty() {
            match shared.event_tx.try_send(ev) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.closed = true;
                    return;
                }
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    self.queue.push_back(ev);
                    return;
                }
            }
        }
        if self.queue.len() < self.capacity {
            self.queue.push_back(ev);
        } else {
            shared
                .metrics
                .events_dropped
                .fetch_add(1, Ordering::Relaxed);
            shared.metrics.event_overflow.store(true, Ordering::Release);
        }
    }

    fn flush<Op: Send + Sync + 'static>(&mut self, shared: &SharedState<Op>) {
        while let Some(ev) = self.queue.pop_front() {
            match shared.event_tx.try_send(ev) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    self.queue.push_front(ev);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.queue.clear();
                    self.closed = true;
                    return;
                }
            }
        }
    }
}

/// Forwards WS events to the dual event channel without ever blocking on it, so health and
/// cooldown state stay current even while the consumer is behind.
async fn run_ws_event_bridge<Op: Send + Sync + 'static>(
    mut ws_rx: mpsc::Receiver<WsExecEvent>,
    shared: Arc<SharedState<Op>>,
    outbox_capacity: usize,
) {
    let mut outbox = BridgeOutbox {
        queue: VecDeque::new(),
        capacity: outbox_capacity.max(1),
        closed: false,
    };
    let event_out = shared.event_tx.clone();
    loop {
        outbox.flush(&shared);
        let pending = !outbox.queue.is_empty();
        tokio::select! {
            biased;
            ev = ws_rx.recv() => match ev {
                Some(ev) => {
                    let dual_ev = map_ws_event(ev, &shared);
                    outbox.push(dual_ev, &shared);
                }
                None => break,
            },
            permit = event_out.reserve(), if pending => match permit {
                Ok(permit) => {
                    if let Some(ev) = outbox.queue.pop_front() {
                        permit.send(ev);
                    }
                }
                Err(_) => {
                    outbox.queue.clear();
                    outbox.closed = true;
                }
            },
        }
    }
    shared.ws_connected.store(false, Ordering::Release);
    // Bounded final flush; whatever cannot be delivered counts as dropped.
    let flush_fut = async {
        while let Some(ev) = outbox.queue.pop_front() {
            if event_out.send(ev).await.is_err() {
                return;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(2), flush_fut)
        .await
        .is_err()
    {
        let lost = u64::try_from(outbox.queue.len()).unwrap_or(u64::MAX);
        shared
            .metrics
            .events_dropped
            .fetch_add(lost.saturating_add(1), Ordering::Relaxed);
        shared.metrics.event_overflow.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{
        http_rest::{HttpRestConfig, HttpRestTransport, read_and_classify_response},
        mock_ws_server::MockWsServer,
        ws_exec::{WsExecutionConfig, WsPostCodec, WsRpcReply},
    };
    use aleph_domain::VirtualClock;
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::{sync::atomic::AtomicUsize, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Semaphore,
    };
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Debug, Clone)]
    enum TestOp {
        Place { cid: String },
        Cancel { cid: String },
        ScheduleCancel,
    }

    fn place(cid: &str) -> TestOp {
        TestOp::Place {
            cid: cid.to_owned(),
        }
    }

    fn cancel(cid: &str) -> TestOp {
        TestOp::Cancel {
            cid: cid.to_owned(),
        }
    }

    async fn spawn_ws_preferred(
        ws_url: String,
        http_exec: Arc<dyn HttpFallbackExecutor<TestOp>>,
    ) -> (
        DualExecutionTransport<TestOp>,
        mpsc::Receiver<DualExecEvent>,
    ) {
        let mut ws_cfg = WsExecutionConfig::new(ws_url);
        ws_cfg.auto_reconnect = false;
        let (ws, ws_rx) = WsExecutionTransport::spawn(ws_cfg, TestWsCodec).unwrap();
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::WsPreferred),
            Some((ws, ws_rx)),
            http_exec,
        )
        .unwrap();
        while let Some(ev) = erx.recv().await {
            if matches!(ev, DualExecEvent::WsConnected { .. }) {
                break;
            }
        }
        (dual, erx)
    }

    impl DualOpMeta for TestOp {
        fn lane(&self) -> PriorityLane {
            match self {
                Self::Place { .. } => PriorityLane::Lane1Normal,
                Self::Cancel { .. } | Self::ScheduleCancel => PriorityLane::Lane0High,
            }
        }

        fn is_idempotent_fallback_safe(&self) -> bool {
            matches!(self, Self::Cancel { .. } | Self::ScheduleCancel)
        }

        fn client_id(&self) -> Option<&str> {
            match self {
                Self::Place { cid } | Self::Cancel { cid } => Some(cid.as_str()),
                Self::ScheduleCancel => None,
            }
        }
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct TestWsCodec;

    impl WsPostCodec<TestOp> for TestWsCodec {
        fn encode_post(&self, id: u64, op: &TestOp) -> Result<String> {
            let payload = match op {
                TestOp::Place { cid } => json!({ "id": id, "op": "place", "cid": cid }),
                TestOp::Cancel { cid } => json!({ "id": id, "op": "cancel", "cid": cid }),
                TestOp::ScheduleCancel => json!({ "id": id, "op": "scheduleCancel" }),
            };
            Ok(payload.to_string())
        }

        fn classify_response(&self, frame_text: &str) -> WsRpcReply {
            let Ok(v) = serde_json::from_str::<Value>(frame_text) else {
                return WsRpcReply::NonRpcFrame;
            };
            let id = v.get("id").and_then(|x| x.as_u64());
            let status = v.get("status").and_then(|x| x.as_u64()).unwrap_or(200);
            if status == 429 {
                let reason = RateLimitReason::parse(v.get("reason").and_then(|x| x.as_str()));
                let retry_after_ms = v
                    .get("retryAfterMs")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(1000);
                return WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::RateLimited429 {
                        reason,
                        retry_after_ms,
                        message: "rate limited".to_owned(),
                    },
                };
            }
            if status == 202 {
                return WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::Accepted202 {
                        order_id: Some(format!("ord-{}", id.unwrap_or(0))),
                        client_id: v.get("cid").and_then(|x| x.as_str()).map(str::to_owned),
                    },
                };
            }
            WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Confirmed200 {
                    order_id: None,
                    client_id: v.get("cid").and_then(|x| x.as_str()).map(str::to_owned),
                    status: "OK".to_owned(),
                },
            }
        }

        fn is_place_for(&self, op: &TestOp, client_id: &str) -> bool {
            matches!(op, TestOp::Place { cid } if cid == client_id)
        }

        fn is_cancel_for<'a>(&self, op: &'a TestOp) -> Option<&'a str> {
            match op {
                TestOp::Cancel { cid } => Some(cid.as_str()),
                _ => None,
            }
        }

        fn lane_of(&self, op: &TestOp) -> PriorityLane {
            op.lane()
        }

        fn client_id_of<'a>(&self, op: &'a TestOp) -> Option<&'a str> {
            op.client_id()
        }
    }

    struct MockHttpExecutor {
        calls: AtomicUsize,
        canned: Mutex<VecDeque<RestOutcome>>,
    }

    impl MockHttpExecutor {
        fn with_default_200() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                canned: Mutex::new(VecDeque::new()),
            }
        }

        fn push_outcome(&self, outcome: RestOutcome) {
            self.canned.lock().push_back(outcome);
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl HttpFallbackExecutor<TestOp> for MockHttpExecutor {
        async fn execute_http(&self, _op: &TestOp, _trace: [u64; 7]) -> RestOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(next) = self.canned.lock().pop_front() {
                return next;
            }
            RestOutcome::Confirmed200 {
                body: r#"{"status":"ok"}"#.to_owned(),
            }
        }
    }

    struct LoopbackHttpServer {
        base_url: String,
        task: JoinHandle<()>,
    }

    impl LoopbackHttpServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let _ = socket.set_nodelay(true);
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 8192];
                        let mut filled = 0usize;
                        loop {
                            let header_end =
                                buf[..filled].windows(4).position(|w| w == b"\r\n\r\n");
                            let header_end = match header_end {
                                Some(pos) => pos + 4,
                                None => {
                                    if filled == buf.len() {
                                        buf.resize(buf.len() * 2, 0);
                                    }
                                    match socket.read(&mut buf[filled..]).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            filled += n;
                                            continue;
                                        }
                                    }
                                }
                            };

                            let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                            let content_len = headers_str
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);

                            let total_len = header_end + content_len;
                            while filled < total_len {
                                if total_len > buf.len() {
                                    buf.resize(total_len, 0);
                                }
                                match socket.read(&mut buf[filled..]).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => filled += n,
                                }
                            }

                            let body = br#"{"status":"ok"}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                body.len()
                            );
                            if socket.write_all(resp.as_bytes()).await.is_err()
                                || socket.write_all(body).await.is_err()
                            {
                                break;
                            }

                            buf.copy_within(total_len..filled, 0);
                            filled -= total_len;
                        }
                    });
                }
            });
            Self {
                base_url: format!("http://{addr}/order"),
                task,
            }
        }
    }

    impl Drop for LoopbackHttpServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct RealLoopbackHttpExecutor {
        rest: HttpRestTransport,
        url: String,
    }

    #[async_trait]
    impl HttpFallbackExecutor<TestOp> for RealLoopbackHttpExecutor {
        async fn execute_http(&self, op: &TestOp, _trace: [u64; 7]) -> RestOutcome {
            let cid = op.client_id().unwrap_or("dms");
            let payload = json!({ "cid": cid });
            match self
                .rest
                .client()
                .post(&self.url)
                .json(&payload)
                .send()
                .await
            {
                Ok(resp) => read_and_classify_response(resp).await,
                Err(err) => RestOutcome::Uncertain {
                    status: None,
                    message: format!("http send error: {err}"),
                },
            }
        }
    }

    #[tokio::test]
    async fn http_only_mode_preserves_http_execution_without_ws() {
        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_exec.clone(),
        )
        .unwrap();

        assert!(!dual.is_ws_healthy());
        let res = dual
            .submit(
                TestOp::Place {
                    cid: "http-1".to_owned(),
                },
                [0; 7],
            )
            .await
            .unwrap();
        assert!(matches!(
            res,
            DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
        ));
        assert_eq!(http_exec.call_count(), 1);
        assert_eq!(
            dual.metrics()
                .http_primary_dispatched
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(dual.metrics().ws_dispatched.load(Ordering::Relaxed), 0);

        let ev = tokio::time::timeout(Duration::from_secs(1), erx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            DualExecEvent::HttpOutcome {
                client_id: Some(ref cid),
                outcome: RestOutcome::Confirmed200 { .. },
                ..
            } if cid == "http-1"
        ));
        assert_eq!(dual.http_latency_stats().count, 1);
        assert_eq!(dual.ws_latency_stats().count, 0);
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn ws_preferred_uses_ws_when_healthy_and_falls_back_pre_dispatch_or_lane0() {
        let server = MockWsServer::start(move |conn_idx, mut ws| async move {
            if conn_idx > 0 {
                return;
            }
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = v["id"].as_u64().unwrap();
                let cid = v.get("cid").and_then(|x| x.as_str());
                let reply = if v["op"] == "place" {
                    json!({ "id": id, "status": 202, "cid": cid })
                } else {
                    json!({ "id": id, "status": 200, "cid": cid })
                };
                let _ = ws.send(Message::Text(reply.to_string().into())).await;
            }
        })
        .await;

        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        let (dual, mut erx) = spawn_ws_preferred(server.ws_url(), http_exec.clone()).await;
        assert!(dual.is_ws_healthy());

        // 1. Healthy WS handles Place (Lane 1) and Cancel (Lane 0) over WS with 0 HTTP calls.
        assert_eq!(
            dual.submit(place("ws-place-1"), [0; 7]).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );
        assert_eq!(
            dual.submit(cancel("ws-cancel-1"), [0; 7]).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );

        let mut ws_outcomes = 0;
        while ws_outcomes < 2 {
            if let Some(DualExecEvent::WsOutcome { .. }) = erx.recv().await {
                ws_outcomes += 1;
            }
        }
        assert_eq!(http_exec.call_count(), 0);
        assert_eq!(dual.ws_latency_stats().count, 2);

        // 2. Simulate WS congestion (in_flight >= hint) -> idempotent Lane-0 routes safely to HTTP.
        dual.ws_transport()
            .unwrap()
            .metrics()
            .in_flight
            .store(DEFAULT_MAX_IN_FLIGHT, Ordering::Relaxed);
        let r3 = dual.submit(TestOp::ScheduleCancel, [0; 7]).await.unwrap();
        assert!(matches!(
            r3,
            DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
        ));
        assert_eq!(http_exec.call_count(), 1);
        dual.ws_transport()
            .unwrap()
            .metrics()
            .in_flight
            .store(0, Ordering::Relaxed);

        // 3. Simulate pre-dispatch disconnect (no WS connection) -> WsPreferred falls back to HTTP
        // via both `submit` and non-blocking `try_submit`.
        dual.shared.ws_connected.store(false, Ordering::Release);
        let r4 = dual
            .submit(place("pre-dispatch-http"), [0; 7])
            .await
            .unwrap();
        assert!(matches!(
            r4,
            DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
        ));

        let ch5 = dual
            .try_submit(place("pre-dispatch-try-http"), [0; 7])
            .unwrap();
        assert_eq!(ch5, TrySubmitRoute::Dispatched(TransportChannel::Http));
        let mut saw_try_http = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), erx.recv()).await {
            if matches!(
                ev,
                DualExecEvent::HttpOutcome {
                    client_id: Some(ref cid),
                    outcome: RestOutcome::Confirmed200 { .. },
                    ..
                } if cid == "pre-dispatch-try-http"
            ) {
                saw_try_http = true;
                break;
            }
        }
        assert!(saw_try_http);

        assert_eq!(http_exec.call_count(), 3);
        assert_eq!(
            dual.metrics()
                .http_fallback_dispatched
                .load(Ordering::Relaxed),
            3
        );
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn disconnect_uncertain_never_replays_in_flight_order_to_http() {
        let server = MockWsServer::start(move |conn_idx, mut ws| async move {
            if conn_idx > 0 {
                return;
            }
            // Receive the Place frame on wire, then drop socket WITHOUT replying -> DisconnectUncertain!
            let _ = ws.next().await;
            drop(ws);
        })
        .await;

        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        let (dual, mut erx) = spawn_ws_preferred(server.ws_url(), http_exec.clone()).await;

        let res = dual.submit(place("in-flight-drop"), [0; 7]).await.unwrap();
        assert_eq!(res, DualDispatchOutcome::DispatchedWs);

        let mut saw_uncertain = false;
        let mut saw_stream_lost = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            match ev {
                DualExecEvent::UncertainNeedsReconcile {
                    channel: TransportChannel::Ws,
                    client_id,
                    ..
                } => {
                    assert_eq!(client_id.as_deref(), Some("in-flight-drop"));
                    saw_uncertain = true;
                }
                DualExecEvent::WsStreamLost { .. } => {
                    saw_stream_lost = true;
                    break;
                }
                _ => {}
            }
        }

        assert!(saw_uncertain, "must emit UncertainNeedsReconcile");
        assert!(saw_stream_lost, "must emit WsStreamLost");
        // Critical invariant: already-dispatched order MUST NEVER be auto-replayed to HTTP!
        assert_eq!(http_exec.call_count(), 0);
        assert_eq!(
            dual.metrics()
                .uncertain_reconcile_count
                .load(Ordering::Relaxed),
            1
        );
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn shared_ip_rate_limit_cooldown_blocks_http_fallback_storm() {
        let server = MockWsServer::start(move |conn_idx, mut ws| async move {
            if conn_idx > 0 {
                return;
            }
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = v["id"].as_u64().unwrap();
                let reply = json!({
                    "id": id,
                    "status": 429,
                    "reason": "ip",
                    "retryAfterMs": 500
                });
                let _ = ws.send(Message::Text(reply.to_string().into())).await;
            }
        })
        .await;

        let mut ws_cfg = WsExecutionConfig::new(server.ws_url());
        ws_cfg.auto_reconnect = false;
        let (ws, ws_rx) = WsExecutionTransport::spawn(ws_cfg, TestWsCodec).unwrap();

        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::WsPreferred),
            Some((ws, ws_rx)),
            http_exec.clone(),
        )
        .unwrap();

        while let Some(ev) = erx.recv().await {
            if matches!(ev, DualExecEvent::WsConnected { .. }) {
                break;
            }
        }

        // 1. Trigger IP 429 on WS.
        dual.submit(
            TestOp::Place {
                cid: "ip-429-trigger".to_owned(),
            },
            [0; 7],
        )
        .await
        .unwrap();

        let mut saw_cooldown_event = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
            if matches!(
                ev,
                DualExecEvent::RateLimitedCooldown {
                    channel: TransportChannel::Ws,
                    connection_epoch: 1,
                    id: 1,
                    client_id: Some(ref cid),
                    retry_after_ms: 500,
                    ..
                } if cid == "ip-429-trigger"
            ) {
                saw_cooldown_event = true;
                break;
            }
        }
        assert!(saw_cooldown_event);
        assert!(dual.is_in_ip_cooldown());

        // 2. During the shared IP cooldown no request may hit the network: risk-increasing
        // ops are refused, risk-reducing Lane-0 ops are deferred (not dropped).
        dual.shared.ws_connected.store(false, Ordering::Release);
        let blocked = dual
            .submit(
                TestOp::Place {
                    cid: "blocked-by-cooldown".to_owned(),
                },
                [0; 7],
            )
            .await
            .unwrap();
        assert!(matches!(
            blocked,
            DualDispatchOutcome::BlockedByIpCooldown { .. }
        ));
        assert!(
            dual.try_submit(
                TestOp::Place {
                    cid: "blocked-try".to_owned()
                },
                [0; 7]
            )
            .is_err()
        );
        let deferred = dual
            .submit(
                TestOp::Cancel {
                    cid: "deferred-cancel".to_owned(),
                },
                [0; 7],
            )
            .await
            .unwrap();
        assert!(matches!(
            deferred,
            DualDispatchOutcome::DeferredByIpCooldown { .. }
        ));
        assert_eq!(http_exec.call_count(), 0);
        assert_eq!(
            dual.metrics()
                .cooldown_blocked_count
                .load(Ordering::Relaxed),
            2
        );

        // 3. Also verify HTTP-originated IP 429 latches shared cooldown in HttpOnly mode.
        let http_only_exec = Arc::new(MockHttpExecutor::with_default_200());
        http_only_exec.push_outcome(RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            retry_after_ms: 400,
            message: "ip rate limit".to_owned(),
        });
        let (http_dual, _http_erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_only_exec.clone(),
        )
        .unwrap();

        let first = http_dual
            .submit(TestOp::ScheduleCancel, [0; 7])
            .await
            .unwrap();
        assert!(matches!(
            first,
            DualDispatchOutcome::ExecutedHttp(RestOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                ..
            })
        ));
        let second = http_dual
            .submit(
                TestOp::Place {
                    cid: "http-blocked".to_owned(),
                },
                [0; 7],
            )
            .await
            .unwrap();
        assert!(matches!(
            second,
            DualDispatchOutcome::BlockedByIpCooldown { .. }
        ));
        assert_eq!(http_only_exec.call_count(), 1);

        dual.shutdown().await;
        http_dual.shutdown().await;
    }

    #[tokio::test]
    async fn loopback_ws_vs_http_latency_and_throughput_benchmark_completes_on_both_channels() {
        const WARMUP: usize = 5;
        const N: usize = 50;

        // Start local TCP loopback HTTP/1.1 keep-alive server.
        let http_server = LoopbackHttpServer::start().await;
        let rest = HttpRestTransport::new(&HttpRestConfig::default()).unwrap();
        let http_executor = Arc::new(RealLoopbackHttpExecutor {
            rest,
            url: http_server.base_url.clone(),
        });

        // Start local TCP loopback WS server.
        let ws_server = MockWsServer::start(move |conn_idx, mut ws| async move {
            if conn_idx > 0 {
                return;
            }
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                let id = v["id"].as_u64().unwrap();
                let cid = v.get("cid").and_then(|x| x.as_str());
                let reply = json!({ "id": id, "status": 200, "cid": cid });
                let _ = ws.send(Message::Text(reply.to_string().into())).await;
            }
        })
        .await;

        // 1. Measure HttpOnly across WARMUP + N requests.
        let (http_dual, mut http_erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_executor.clone(),
        )
        .unwrap();

        for i in 0..WARMUP {
            let res = http_dual
                .submit(
                    TestOp::Place {
                        cid: format!("http-warm-{i}"),
                    },
                    [0; 7],
                )
                .await
                .unwrap();
            assert!(matches!(
                res,
                DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
            ));
            let _ = http_erx.recv().await;
        }
        // Reset HTTP measurement transport for clean N-sample steady-state window.
        http_dual.shutdown().await;

        let (http_dual, mut http_erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_executor.clone(),
        )
        .unwrap();
        let bench_clock = SystemClock;
        let http_start = bench_clock.now_monotonic_ns();
        for i in 0..N {
            let mut trace = [0u64; 7];
            trace[LatencyTrace::STAGE_SIGNAL] = Clock::now_unix_ns(&bench_clock);
            let res = http_dual
                .submit(
                    TestOp::Place {
                        cid: format!("http-{i}"),
                    },
                    trace,
                )
                .await
                .unwrap();
            assert!(matches!(
                res,
                DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
            ));
            let _ = http_erx.recv().await;
        }
        let http_elapsed = Duration::from_nanos(
            bench_clock
                .now_monotonic_ns()
                .0
                .saturating_sub(http_start.0),
        );
        let http_stats = http_dual.http_latency_stats();
        assert_eq!(http_stats.count, N);
        http_dual.shutdown().await;

        // 2. Measure WsOnly / WsPreferred steady-state persistent WS across WARMUP + N requests.
        let (ws_dual, mut ws_erx) = spawn_ws_preferred(ws_server.ws_url(), http_executor).await;

        for i in 0..WARMUP {
            ws_dual
                .submit(place(&format!("ws-warm-{i}")), [0; 7])
                .await
                .unwrap();
            loop {
                if let Some(DualExecEvent::WsOutcome { outcome, .. }) = ws_erx.recv().await {
                    assert!(matches!(outcome, PostOutcome::Confirmed200 { .. }));
                    break;
                }
            }
        }
        // Clear warmup samples so ws_stats reflects exact N steady-state requests.
        ws_dual.shared.ws_latency.samples_us.lock().clear();

        // Sequential RTT measurement for direct apples-to-apples p50 comparison.
        let ws_seq_start = bench_clock.now_monotonic_ns();
        for i in 0..N {
            let mut trace = [0u64; 7];
            trace[LatencyTrace::STAGE_SIGNAL] = Clock::now_unix_ns(&bench_clock);
            let res = ws_dual
                .submit(
                    TestOp::Place {
                        cid: format!("ws-seq-{i}"),
                    },
                    trace,
                )
                .await
                .unwrap();
            assert_eq!(res, DualDispatchOutcome::DispatchedWs);
            loop {
                if let Some(DualExecEvent::WsOutcome { outcome, .. }) = ws_erx.recv().await {
                    assert!(matches!(outcome, PostOutcome::Confirmed200 { .. }));
                    break;
                }
            }
        }
        let ws_seq_elapsed = Duration::from_nanos(
            bench_clock
                .now_monotonic_ns()
                .0
                .saturating_sub(ws_seq_start.0),
        );
        let ws_stats = ws_dual.ws_latency_stats();
        assert_eq!(ws_stats.count, N);

        // Pipelined WS throughput measurement across N requests on the single persistent connection.
        let ws_pipe_start = bench_clock.now_monotonic_ns();
        for i in 0..N {
            let mut trace = [0u64; 7];
            trace[LatencyTrace::STAGE_SIGNAL] = Clock::now_unix_ns(&bench_clock);
            let res = ws_dual
                .submit(
                    TestOp::Place {
                        cid: format!("ws-pipe-{i}"),
                    },
                    trace,
                )
                .await
                .unwrap();
            assert_eq!(res, DualDispatchOutcome::DispatchedWs);
        }
        let mut pipe_done = 0usize;
        while pipe_done < N {
            if let Some(DualExecEvent::WsOutcome { outcome, .. }) = ws_erx.recv().await {
                assert!(matches!(outcome, PostOutcome::Confirmed200 { .. }));
                pipe_done += 1;
            }
        }
        let ws_pipe_elapsed = Duration::from_nanos(
            bench_clock
                .now_monotonic_ns()
                .0
                .saturating_sub(ws_pipe_start.0),
        );

        let http_rps = (N as f64) / http_elapsed.as_secs_f64();
        let ws_seq_rps = (N as f64) / ws_seq_elapsed.as_secs_f64();
        let ws_pipe_rps = (N as f64) / ws_pipe_elapsed.as_secs_f64();

        println!(
            "loopback benchmark (N={N}): http_p50_us={} (p95={} max={}, {:.1} req/s) | ws_p50_us={} (p95={} max={}, seq {:.1} req/s, pipelined {:.1} req/s)",
            http_stats.p50_us,
            http_stats.p95_us,
            http_stats.max_us,
            http_rps,
            ws_stats.p50_us,
            ws_stats.p95_us,
            ws_stats.max_us,
            ws_seq_rps,
            ws_pipe_rps,
        );

        assert_eq!(
            ws_dual
                .metrics()
                .http_fallback_dispatched
                .load(Ordering::Relaxed),
            0
        );
        // Loopback timings depend on host load, so they are printed, not asserted (run
        // `make benchmark` for comparisons). Assert the deterministic properties instead:
        // every request completed on its intended channel, nothing fell back to HTTP, and
        // each latency sample is internally consistent.
        assert_eq!(
            ws_dual.metrics().ws_dispatched.load(Ordering::Relaxed),
            (WARMUP + 2 * N) as u64
        );
        assert!(ws_stats.min_us <= ws_stats.p50_us && ws_stats.p50_us <= ws_stats.max_us);
        assert!(http_stats.min_us <= http_stats.p50_us && http_stats.p50_us <= http_stats.max_us);
        assert!(http_rps.is_finite() && ws_seq_rps.is_finite() && ws_pipe_rps.is_finite());

        ws_dual.shutdown().await;
    }

    /// HTTP executor that records op kinds and can hold calls open.
    struct RecordingHttpExecutor {
        calls: Mutex<Vec<String>>,
        live: AtomicUsize,
        max_live: AtomicUsize,
        hold: Duration,
    }

    impl RecordingHttpExecutor {
        fn new(hold: Duration) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                live: AtomicUsize::new(0),
                max_live: AtomicUsize::new(0),
                hold,
            }
        }
    }

    #[async_trait]
    impl HttpFallbackExecutor<TestOp> for RecordingHttpExecutor {
        async fn execute_http(&self, op: &TestOp, _trace: [u64; 7]) -> RestOutcome {
            let cur = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_live.fetch_max(cur, Ordering::SeqCst);
            self.calls.lock().push(format!("{op:?}"));
            if !self.hold.is_zero() {
                tokio::time::sleep(self.hold).await;
            }
            self.live.fetch_sub(1, Ordering::SeqCst);
            RestOutcome::Confirmed200 {
                body: "{}".to_owned(),
            }
        }
    }

    #[tokio::test]
    async fn cooldown_deferred_cancel_is_eventually_sent() {
        let http_exec = Arc::new(RecordingHttpExecutor::new(Duration::ZERO));
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_exec.clone(),
        )
        .unwrap();
        dual.shared.latch_ip_cooldown(150);

        // Old behaviour: BlockedByIpCooldown and the cancel was dropped for good.
        let res = dual.submit(cancel("cd-cancel"), [0; 7]).await.unwrap();
        assert!(matches!(
            res,
            DualDispatchOutcome::DeferredByIpCooldown { .. }
        ));
        assert!(matches!(
            dual.try_submit(TestOp::ScheduleCancel, [0; 7]).unwrap(),
            TrySubmitRoute::Deferred { .. }
        ));
        // Risk-increasing op is still refused.
        assert!(matches!(
            dual.submit(place("cd-place"), [0; 7]).await.unwrap(),
            DualDispatchOutcome::BlockedByIpCooldown { .. }
        ));
        assert!(
            http_exec.calls.lock().is_empty(),
            "nothing sent during cooldown"
        );

        let mut sent = Vec::new();
        while sent.len() < 2 {
            match tokio::time::timeout(Duration::from_secs(2), erx.recv()).await {
                Ok(Some(DualExecEvent::HttpOutcome { client_id, .. })) => sent.push(client_id),
                Ok(Some(_)) => {}
                other => panic!("deferred ops not sent: {other:?}"),
            }
        }
        assert!(!dual.is_in_ip_cooldown());
        assert_eq!(sent, vec![Some("cd-cancel".to_owned()), None]);
        assert_eq!(
            *http_exec.calls.lock(),
            vec![
                "Cancel { cid: \"cd-cancel\" }".to_owned(),
                "ScheduleCancel".to_owned()
            ]
        );
        assert_eq!(
            dual.metrics()
                .cooldown_deferred_count
                .load(Ordering::Relaxed),
            2
        );
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_reports_deferred_ops_that_were_never_sent() {
        let http_exec = Arc::new(RecordingHttpExecutor::new(Duration::ZERO));
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_exec.clone(),
        )
        .unwrap();
        dual.shared.latch_ip_cooldown(60_000);
        dual.submit(
            TestOp::Cancel {
                cid: "never".to_owned(),
            },
            [0; 7],
        )
        .await
        .unwrap();
        dual.shutdown().await;
        let mut not_sent = false;
        while let Ok(ev) = erx.try_recv() {
            if let DualExecEvent::DeferredNotSent { client_id, .. } = ev {
                assert_eq!(client_id.as_deref(), Some("never"));
                not_sent = true;
            }
        }
        assert!(not_sent);
        assert!(http_exec.calls.lock().is_empty());
    }

    #[tokio::test]
    async fn congested_lane0_cancel_evicts_queued_ws_place_before_http() {
        let wire = Arc::new(Mutex::new(Vec::<String>::new()));
        let wire_srv = Arc::clone(&wire);
        // Server records frames and never replies, so the single WS slot stays busy.
        let server = MockWsServer::start(move |_, mut ws| {
            let wire = Arc::clone(&wire_srv);
            async move {
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(txt) = msg {
                        let v: Value = serde_json::from_str(txt.as_str()).unwrap();
                        wire.lock().push(format!(
                            "{}:{}",
                            v["op"].as_str().unwrap_or(""),
                            v["cid"].as_str().unwrap_or("")
                        ));
                    }
                }
            }
        })
        .await;
        let mut ws_cfg = WsExecutionConfig::new(server.ws_url());
        ws_cfg.max_in_flight = 1;
        ws_cfg.lane0_reserved_in_flight = 0;
        ws_cfg.auto_reconnect = false;
        let (ws, ws_rx) = WsExecutionTransport::spawn(ws_cfg, TestWsCodec).unwrap();
        let http_exec = Arc::new(RecordingHttpExecutor::new(Duration::ZERO));
        let mut cfg = DualExecConfig::new(TransportMode::WsPreferred);
        cfg.ws_max_in_flight_hint = 1;
        let (dual, mut erx) =
            DualExecutionTransport::new(cfg, Some((ws, ws_rx)), http_exec.clone()).unwrap();
        while let Some(ev) = erx.recv().await {
            if matches!(ev, DualExecEvent::WsConnected { .. }) {
                break;
            }
        }

        for cid in ["busy", "queued"] {
            let r = dual.submit(place(cid), [0; 7]).await.unwrap();
            assert_eq!(r, DualDispatchOutcome::DispatchedWs);
        }
        for _ in 0..100 {
            if dual
                .ws_transport()
                .unwrap()
                .metrics()
                .in_flight
                .load(Ordering::Relaxed)
                == 1
                && wire.lock().len() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Congested: the cancel bypasses WS. Old behaviour: HTTP cancel raced (and lost to)
        // the still-queued WS place, which was written later and left a live order.
        let r = dual.submit(cancel("queued"), [0; 7]).await.unwrap();
        assert_eq!(r, DualDispatchOutcome::CoalescedLocally);
        assert!(http_exec.calls.lock().is_empty());

        // A cancel for a place already on the wire still goes to HTTP.
        let r = dual.submit(cancel("busy"), [0; 7]).await.unwrap();
        assert!(matches!(r, DualDispatchOutcome::ExecutedHttp(_)));
        assert_eq!(http_exec.calls.lock().len(), 1);

        let mut coalesced = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(200), erx.recv()).await
        {
            if let DualExecEvent::CancelledLocally { client_id, .. } = ev {
                assert_eq!(client_id, "queued");
                coalesced = true;
            }
        }
        assert!(coalesced);
        assert_eq!(*wire.lock(), vec!["place:busy".to_owned()]);
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn http_try_submit_concurrency_is_bounded() {
        let http_exec = Arc::new(RecordingHttpExecutor::new(Duration::from_millis(100)));
        let mut cfg = DualExecConfig::new(TransportMode::HttpOnly);
        cfg.max_concurrent_http = 2;
        let (dual, mut erx) = DualExecutionTransport::new(cfg, None, http_exec.clone()).unwrap();
        let mut accepted = 0;
        let mut refused = 0;
        for i in 0..5 {
            match dual.try_submit(place(&format!("c-{i}")), [0; 7]) {
                Ok(_) => accepted += 1,
                Err(_) => refused += 1,
            }
        }
        assert_eq!((accepted, refused), (2, 3));
        for _ in 0..2 {
            let _ = tokio::time::timeout(Duration::from_secs(2), erx.recv()).await;
        }
        assert_eq!(http_exec.max_live.load(Ordering::SeqCst), 2);
        assert_eq!(
            dual.metrics()
                .http_concurrency_refused
                .load(Ordering::Relaxed),
            3
        );
        dual.shutdown().await;
    }

    async fn wait_ws_healthy(dual: &DualExecutionTransport<TestOp>) {
        for _ in 0..1_000 {
            if dual.is_ws_healthy() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("WS never became healthy");
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_eviction_with_full_ws_queue_never_routes_cancel_to_http() {
        use crate::transport::ws_exec::test_support::fake_driver;
        let (mut driver, mut conns) = fake_driver();
        let gate = Arc::new(Semaphore::new(0));
        driver.write_gate = Some(Arc::clone(&gate));
        let mut ws_cfg = WsExecutionConfig::new("ws://fake");
        ws_cfg.command_channel_capacity = 1;
        ws_cfg.max_in_flight = 4;
        ws_cfg.lane0_reserved_in_flight = 0;
        ws_cfg.auto_reconnect = false;
        let (ws, ws_rx) =
            WsExecutionTransport::spawn_with_driver(ws_cfg, TestWsCodec, driver).unwrap();
        let http_exec = Arc::new(RecordingHttpExecutor::new(Duration::ZERO));
        let mut cfg = DualExecConfig::new(TransportMode::WsPreferred);
        cfg.ws_max_in_flight_hint = 1;
        let (dual, _erx) =
            DualExecutionTransport::new(cfg, Some((ws, ws_rx)), http_exec.clone()).unwrap();
        let mut conn = conns.recv().await.unwrap();
        wait_ws_healthy(&dual).await;

        // `busy` blocks the worker inside its socket write; `queued` then fills the
        // 1-slot command channel, so the eviction request cannot be delivered.
        let busy = TestOp::Place {
            cid: "busy".to_owned(),
        };
        assert_eq!(
            dual.submit(busy, [0; 7]).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );
        let first = conn.recv().await;
        assert!(first.contains("\"busy\""), "{first}");
        let queued = TestOp::Place {
            cid: "queued".to_owned(),
        };
        assert_eq!(
            dual.submit(queued, [0; 7]).await.unwrap(),
            DualDispatchOutcome::DispatchedWs
        );

        // Congested (in_flight >= hint), so the cancel takes the HTTP-fallback path. Old
        // behaviour: eviction got NoReply, the WS try_submit failed on the full channel and
        // the cancel went over HTTP while the place was still queued, so it could lose.
        let cancel = TestOp::Cancel {
            cid: "queued".to_owned(),
        };
        let r = dual.submit(cancel, [0; 7]).await.unwrap();
        assert_eq!(r, DualDispatchOutcome::NotSentEvictionUnconfirmed);
        assert!(http_exec.calls.lock().is_empty());
        assert_eq!(
            dual.metrics()
                .eviction_unconfirmed_not_sent
                .load(Ordering::Relaxed),
            1
        );
        gate.add_permits(16);
        let second = conn.recv().await;
        assert!(second.contains("\"queued\""), "{second}");
        assert!(http_exec.calls.lock().is_empty());
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn deferred_cancel_hit_by_ip_429_again_is_redeferred_and_sent() {
        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        http_exec.push_outcome(RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            retry_after_ms: 50,
            message: "ip rate limit".to_owned(),
        });
        let (dual, mut erx) = DualExecutionTransport::new(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            http_exec.clone(),
        )
        .unwrap();
        dual.shared.latch_ip_cooldown(50);
        let route = dual
            .try_submit(
                TestOp::Cancel {
                    cid: "again".to_owned(),
                },
                [0; 7],
            )
            .unwrap();
        // Explicit result, not a channel guess plus a droppable event.
        assert!(matches!(route, TrySubmitRoute::Deferred { .. }));

        // Old behaviour: the second 429 latched a new cooldown and the cancel was gone.
        let mut saw_429 = false;
        loop {
            match tokio::time::timeout(Duration::from_secs(5), erx.recv()).await {
                Ok(Some(DualExecEvent::RateLimitedCooldown {
                    channel: TransportChannel::Http,
                    ..
                })) => saw_429 = true,
                Ok(Some(DualExecEvent::HttpOutcome {
                    client_id,
                    outcome: RestOutcome::Confirmed200 { .. },
                    ..
                })) => {
                    assert_eq!(client_id.as_deref(), Some("again"));
                    break;
                }
                Ok(Some(DualExecEvent::DeferredNotSent { reason, .. })) => {
                    panic!("deferred cancel dropped: {reason}")
                }
                Ok(Some(_)) => {}
                other => panic!("re-deferred cancel never sent: {other:?}"),
            }
        }
        assert!(saw_429);
        assert_eq!(http_exec.call_count(), 2);
        assert_eq!(dual.metrics().redeferred_count.load(Ordering::Relaxed), 1);
        dual.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_dual_consumer_does_not_block_bridge_and_latches_overflow() {
        use crate::transport::ws_exec::test_support::fake_driver;
        let (driver, mut conns) = fake_driver();
        let mut ws_cfg = WsExecutionConfig::new("ws://fake");
        ws_cfg.auto_reconnect = false;
        let (ws, ws_rx) =
            WsExecutionTransport::spawn_with_driver(ws_cfg, TestWsCodec, driver).unwrap();
        let mut cfg = DualExecConfig::new(TransportMode::WsPreferred);
        cfg.event_channel_capacity = 1;
        cfg.bridge_outbox_capacity = 2;
        let http_exec = Arc::new(MockHttpExecutor::with_default_200());
        // The consumer never reads `_erx`.
        let (dual, _erx) =
            DualExecutionTransport::new(cfg, Some((ws, ws_rx)), http_exec.clone()).unwrap();
        let mut conn = conns.recv().await.unwrap();
        wait_ws_healthy(&dual).await;

        for i in 0..6 {
            let r = dual
                .submit(
                    TestOp::Place {
                        cid: format!("o-{i}"),
                    },
                    [0; 7],
                )
                .await
                .unwrap();
            assert_eq!(r, DualDispatchOutcome::DispatchedWs);
            let frame: Value = serde_json::from_str(&conn.recv().await).unwrap();
            let id = frame["id"].as_u64().unwrap();
            let reply = if i == 5 {
                json!({"id": id, "status": 429, "reason": "ip", "retryAfterMs": 60_000})
            } else {
                json!({"id": id, "status": 202, "cid": frame["cid"]})
            };
            conn.reply(reply.to_string());
        }
        // Old behaviour: the bridge blocked on the full dual channel after one event, so
        // the WS IP 429 was never seen and the shared cooldown never latched.
        for _ in 0..1_000 {
            if dual.is_in_ip_cooldown() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(dual.is_in_ip_cooldown());
        assert!(dual.metrics().event_overflow.load(Ordering::Acquire));
        assert!(dual.metrics().events_dropped.load(Ordering::Relaxed) > 0);
        assert!(dual.metrics().any_event_overflow());
        assert!(dual.metrics().take_event_overflow());
        assert!(!dual.metrics().any_event_overflow());

        // The WS transport latch is exposed through the dual metrics too.
        dual.ws_transport()
            .unwrap()
            .metrics()
            .event_overflow
            .store(true, Ordering::Release);
        assert!(dual.metrics().ws_event_overflow());
        assert!(dual.metrics().any_event_overflow());
        assert!(dual.metrics().take_ws_event_overflow());
        assert!(!dual.metrics().ws_event_overflow());
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn virtual_clock_controls_ip_cooldown_window_in_dual_exec() {
        let clock = VirtualClock::new(1_800_000_000_000);
        let exec = Arc::new(MockHttpExecutor::with_default_200());
        exec.push_outcome(RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            retry_after_ms: 500,
            message: "ip-429".into(),
        });
        exec.push_outcome(RestOutcome::Confirmed200 { body: "ok".into() });
        let (dual, _rx) = DualExecutionTransport::with_clock(
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            exec,
            Arc::new(TraitOpInspector),
            clock.clone(),
        )
        .unwrap();

        let _ = dual
            .submit(TestOp::Place { cid: "c1".into() }, [0; 7])
            .await
            .unwrap();
        assert!(dual.is_in_ip_cooldown());

        clock.advance_ms(501);
        assert!(!dual.is_in_ip_cooldown());
        dual.shutdown().await;
    }

    #[tokio::test]
    async fn deferred_tagged_cancel_coalesced_before_http_emits_cancel_tag() {
        let (driver, mut conns) = crate::transport::ws_exec::test_support::fake_driver();
        let mut ws_cfg = WsExecutionConfig::new("ws://fake");
        ws_cfg.max_in_flight = 1;
        let (ws_exec, ws_rx) =
            WsExecutionTransport::spawn_with_driver(ws_cfg, TestWsCodec, driver).unwrap();
        let mut cfg = DualExecConfig::new(TransportMode::WsPreferred);
        cfg.event_channel_capacity = 8;
        let (dual, mut rx) = DualExecutionTransport::new(
            cfg,
            Some((ws_exec, ws_rx)),
            Arc::new(MockHttpExecutor::with_default_200()),
        )
        .unwrap();
        let mut conn = conns.recv().await.unwrap();
        while !dual.is_ws_healthy() {
            tokio::task::yield_now().await;
        }
        // Hold in_flight=1 so place "cid-a" stays queued inside WS Lane1.
        dual.submit(TestOp::Place { cid: "hold".into() }, [0; 7])
            .await
            .unwrap();
        let _ = conn.recv().await;
        dual.submit_tagged(
            TestOp::Place {
                cid: "cid-a".into(),
            },
            [0; 7],
            Some("15/1/cid-a".into()),
        )
        .await
        .unwrap();
        // Force dispatch_deferred HTTP-fallback path while WS queue still holds place "cid-a".
        dual.shared.ws_connected.store(false, Ordering::Release);
        dual.shared
            .dispatch_deferred(DeferredOp {
                op: TestOp::Cancel {
                    cid: "cid-a".into(),
                },
                meta: DispatchMeta {
                    op: OpMeta {
                        lane: PriorityLane::Lane0High,
                        idempotent_fallback_safe: true,
                        client_id: Some("cid-a".into()),
                    },
                    request_tag: Some("15/2/cid-a".into()),
                },
                trace: [0; 7],
            })
            .await;

        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !seen.iter().any(|s| s == "15/2/cid-a") {
                if let Some(DualExecEvent::CancelledLocally { client_id, .. }) = rx.recv().await {
                    seen.push(client_id);
                }
            }
        })
        .await
        .expect("deferred cancel must emit CancelledLocally with cancel request_tag");
        assert!(seen.iter().any(|s| s == "15/1/cid-a"));
        dual.shutdown().await;
    }
}
