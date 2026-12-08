//! Venue-agnostic WebSocket execution transport with priority lanes, local coalescing,
//! in-flight backpressure, proactive 23h rollover, and disconnect uncertainty barrier.
//!
//! Outcome contract: every accepted `Submit` ends in exactly one of
//! - a venue reply (`PostOutcome` from the codec),
//! - `CancelledLocally` (coalesced away, 0 frames written),
//! - `TransmissionFailed` (never written: local encode error, lane-queue overflow, or failed
//!   before a connection existed), or
//! - `Uncertain` (written, no reply before ACK deadline, disconnect, drain timeout or shutdown).
//!
//! A post that timed out (`Uncertain`) stays a *zombie* until its venue reply arrives or the
//! connection ends: the venue still counts it, so it keeps occupying an in-flight slot. A late
//! reply is forwarded as [`WsExecEvent::LatePostOutcome`], which is reconciliation evidence,
//! not a second terminal outcome. If zombies occupy every slot the connection is recycled.
//!
//! The disconnect barrier runs on every connection loss, liveness timeout, connect failure
//! and shutdown. After a failure barrier, submissions are failed as unsent until the next
//! `Connected`, so stale quotes are never written to a new session. A connect failure keeps
//! the epoch of the last `Connected` and reports [`WsExecEvent::ConnectFailed`] instead of
//! `StreamLost`, so every `StreamLost` epoch has a matching `Connected`.
//!
//! Per-connection request ids restart at 1, so ACK deadlines and zombies are cleared at every
//! connection end; a deadline from an old connection can never expire a new post.

use crate::transport::{
    DEFAULT_MAX_CONNECTION_AGE, DEFAULT_MAX_IN_FLIGHT, LatencyTrace, PriorityLane,
    ReconnectBackoff, RejectEffect, http_rest::RateLimitReason, now_unix_ns,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config, tungstenite::Message,
};

/// Abstract WebSocket frame passed across [`WsFramingDriver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<String>),
}

/// Abstract bidirectional WS frame stream.
#[async_trait]
pub trait WsFrameStream: Send {
    async fn send_text(&mut self, text: String) -> Result<()>;
    async fn send_ping(&mut self, payload: Vec<u8>) -> Result<()>;
    async fn next_frame(&mut self) -> Result<Option<WsFrame>>;
    async fn close_gracefully(&mut self) -> Result<()>;
}

/// Pluggable framing driver trait (`TungsteniteDriver` default; `fastwebsockets` slot reserved).
#[async_trait]
pub trait WsFramingDriver: Send + Sync {
    async fn connect(&self, url: &str) -> Result<Box<dyn WsFrameStream>>;
}

/// Default event-driven `tokio-tungstenite` driver (`rustls-tls-webpki-roots` + `TCP_NODELAY`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TungsteniteDriver;

struct TungsteniteStream {
    inner: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

#[async_trait]
impl WsFrameStream for TungsteniteStream {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.inner.send(Message::Text(text.into())).await?;
        Ok(())
    }

    async fn send_ping(&mut self, payload: Vec<u8>) -> Result<()> {
        self.inner.send(Message::Ping(payload.into())).await?;
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<Option<WsFrame>> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(msg)) => match msg {
                Message::Text(text) => Ok(Some(WsFrame::Text(text.as_str().to_owned()))),
                Message::Binary(bin) => Ok(Some(WsFrame::Binary(bin.to_vec()))),
                Message::Ping(p) => Ok(Some(WsFrame::Ping(p.to_vec()))),
                Message::Pong(p) => Ok(Some(WsFrame::Pong(p.to_vec()))),
                Message::Close(frame) => {
                    Ok(Some(WsFrame::Close(frame.map(|f| f.reason.to_string()))))
                }
                Message::Frame(_) => Ok(Some(WsFrame::Pong(Vec::new()))),
            },
            Some(Err(err)) => Err(err.into()),
        }
    }

    async fn close_gracefully(&mut self) -> Result<()> {
        self.inner.close(None).await?;
        Ok(())
    }
}

#[async_trait]
impl WsFramingDriver for TungsteniteDriver {
    async fn connect(&self, url: &str) -> Result<Box<dyn WsFrameStream>> {
        // `disable_nagle = true` sets `TCP_NODELAY` on the underlying `TcpStream`.
        let (stream, _) = connect_async_with_config(url, None, true)
            .await
            .with_context(|| format!("WS connect failed for {url}"))?;
        Ok(Box::new(TungsteniteStream { inner: stream }))
    }
}

/// Venue-agnostic RPC reply classification returned by [`WsPostCodec::classify_response`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsRpcReply {
    NonRpcFrame,
    Outcome {
        id: Option<u64>,
        outcome: PostOutcome,
    },
}

/// Normalized execution outcome for a WS `post` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostOutcome {
    /// Gateway acknowledgement only; never terminal. A cancel by client id may echo only
    /// `clientId` (Arcus), so `order_id` is optional.
    Accepted202 {
        order_id: Option<String>,
        client_id: Option<String>,
    },
    Confirmed200 {
        order_id: Option<String>,
        client_id: Option<String>,
        status: String,
    },
    /// Guaranteed unsent before matching engine (`errorType == "Transmission"` or unsent queue drain).
    TransmissionFailed { message: String },
    RateLimited429 {
        reason: RateLimitReason,
        retry_after_ms: u64,
        message: String,
    },
    OrderNotFound {
        client_id: Option<String>,
        order_id: Option<String>,
        message: String,
    },
    /// Definitive refusal. `effect` says whether the original order survives; anything but
    /// [`RejectEffect::OriginalRemoved`] must keep its reservation.
    Rejected {
        status: Option<u16>,
        code: Option<String>,
        message: String,
        effect: RejectEffect,
    },
    /// Written to wire without authoritative terminal/gateway reply before disconnect/timeout.
    Uncertain {
        status: Option<u16>,
        message: String,
    },
}

/// Venue-specific serializer and classifier plugged into [`WsExecutionTransport`].
pub trait WsPostCodec<Op: Send + 'static>: Send + Sync + 'static {
    fn encode_post(&self, id: u64, op: &Op) -> Result<String>;
    fn classify_response(&self, frame_text: &str) -> WsRpcReply;
    fn is_place_for(&self, op: &Op, client_id: &str) -> bool;
    fn is_cancel_for<'a>(&self, op: &'a Op) -> Option<&'a str>;
    fn lane_of(&self, op: &Op) -> PriorityLane;
    fn client_id_of<'a>(&self, op: &'a Op) -> Option<&'a str>;
    /// Optional venue application-level heartbeat text frame sent on keepalive ticks
    /// (e.g. Hyperliquid's `{"method":"ping"}` required to reset its server `Inactive` timer).
    fn heartbeat_text(&self) -> Option<&'static str> {
        None
    }
}

/// Default Lane-0 in-flight headroom. Lane 1 may occupy at most `max_in_flight - this`
/// slots, so cancels, cancel-all, DMS `scheduleCancel` and reduce-only exits always find a
/// free slot even when quoting saturates the connection.
pub const DEFAULT_LANE0_RESERVED_IN_FLIGHT: usize = 5;

/// Default per-request acknowledgement deadline before a written post is marked `Uncertain`.
pub const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default receive-liveness timeout. Any inbound frame (including pong) re-arms it; expiry is
/// treated as a disconnect and runs the disconnect barrier.
pub const DEFAULT_LIVENESS_TIMEOUT: Duration = Duration::from_secs(40);

/// Default WS connect (TCP + TLS + upgrade) timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default number of events buffered inside the transport while the consumer is behind.
pub const DEFAULT_EVENT_OUTBOX_CAPACITY: usize = 8_192;

/// Default cap on unsent Lane-0 operations queued inside the transport. Lane 0 has its own
/// queue, so a full Lane 1 never refuses a cancel.
pub const DEFAULT_LANE0_QUEUE_CAPACITY: usize = 256;

/// Default cap on unsent Lane-1 operations queued inside the transport.
pub const DEFAULT_LANE1_QUEUE_CAPACITY: usize = 1_024;

/// Bound on a graceful close so an unresponsive peer cannot stall shutdown or reconnect.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Far-future placeholder deadline for disarmed timers.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365);

/// Configuration for [`WsExecutionTransport`].
#[derive(Debug, Clone)]
pub struct WsExecutionConfig {
    pub url: String,
    /// Venue cap on concurrent unacknowledged posts; Lane 0 may use all of it.
    pub max_in_flight: usize,
    pub max_connection_age: Duration,
    /// Proactive-rollover drain window for Lane-1 posts. Lane 0 keeps dispatching while
    /// draining; posts still unacknowledged at the end are reported `Uncertain`.
    pub graceful_drain_timeout: Duration,
    pub command_channel_capacity: usize,
    pub event_channel_capacity: usize,
    pub ping_interval: Duration,
    /// Base delay of the capped exponential [`ReconnectBackoff`] after a failure.
    pub reconnect_backoff: Duration,
    /// Cap of the reconnect backoff.
    pub reconnect_backoff_max: Duration,
    /// Connection uptime after which the reconnect backoff resets.
    pub reconnect_stable_after: Duration,
    pub auto_reconnect: bool,
    /// Slots withheld from Lane 1 (see [`DEFAULT_LANE0_RESERVED_IN_FLIGHT`]). Clamped to
    /// `max_in_flight - 1` so Lane 1 always keeps one slot.
    pub lane0_reserved_in_flight: usize,
    /// Per-request ACK deadline; expiry reports `Uncertain`. The slot stays occupied (zombie)
    /// until the late reply arrives or the connection ends.
    pub ack_timeout: Duration,
    /// Receive-liveness timeout; must exceed `ping_interval`.
    pub liveness_timeout: Duration,
    pub connect_timeout: Duration,
    /// Events buffered inside the transport when the event channel is full. Beyond this the
    /// newest event is dropped and [`WsExecMetrics::event_overflow`] latches.
    pub event_outbox_capacity: usize,
    /// How long every occupied slot may be held by ACK-timeout zombies while queued work
    /// waits. On expiry the connection is recycled, which makes the venue forget them.
    pub zombie_stall_timeout: Duration,
    /// Cap on queued unsent Lane-0 operations; overflow fails as `TransmissionFailed`.
    pub lane0_queue_capacity: usize,
    /// Cap on queued unsent Lane-1 operations; overflow fails as `TransmissionFailed`.
    pub lane1_queue_capacity: usize,
}

impl WsExecutionConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            max_connection_age: DEFAULT_MAX_CONNECTION_AGE,
            graceful_drain_timeout: Duration::from_secs(5),
            command_channel_capacity: 1024,
            event_channel_capacity: 1024,
            ping_interval: Duration::from_secs(15),
            reconnect_backoff: Duration::from_secs(1),
            reconnect_backoff_max: Duration::from_secs(30),
            reconnect_stable_after: Duration::from_secs(60),
            auto_reconnect: true,
            lane0_reserved_in_flight: DEFAULT_LANE0_RESERVED_IN_FLIGHT,
            ack_timeout: DEFAULT_ACK_TIMEOUT,
            liveness_timeout: DEFAULT_LIVENESS_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            event_outbox_capacity: DEFAULT_EVENT_OUTBOX_CAPACITY,
            zombie_stall_timeout: DEFAULT_ACK_TIMEOUT,
            lane0_queue_capacity: DEFAULT_LANE0_QUEUE_CAPACITY,
            lane1_queue_capacity: DEFAULT_LANE1_QUEUE_CAPACITY,
        }
    }
}

/// Events emitted by [`WsExecutionTransport`] over a bounded `mpsc` channel.
///
/// Carries inline `[u64; 7]` latency trace timestamps without heap-allocating a trace buffer.
///
/// Delivery contract: the socket loop never blocks on this channel. When it is full, events
/// queue in a bounded internal outbox (`event_outbox_capacity`). If that also fills, newer
/// events are dropped and [`WsExecMetrics::event_overflow`] latches; the consumer MUST then
/// treat every non-terminal order on this connection as uncertain and reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsExecEvent {
    Connected {
        connection_epoch: u64,
    },
    GracefulRollover {
        connection_epoch: u64,
        reason: &'static str,
    },
    StreamLost {
        connection_epoch: u64,
        reason: String,
    },
    /// A connect attempt failed. No connection existed, so the epoch is not advanced:
    /// `last_connection_epoch` is the epoch of the last `Connected` (0 if none). Pending
    /// operations were failed by the barrier exactly as for `StreamLost`.
    ConnectFailed {
        last_connection_epoch: u64,
        reason: String,
    },
    /// Local Coalescing: unsent `Place(cid)` evicted in `Lane 1` before socket write (0 frames sent).
    CancelledLocally {
        client_id: String,
        trace: [u64; 7],
    },
    PostSent {
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        lane: PriorityLane,
        trace: [u64; 7],
    },
    PostOutcome {
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        outcome: PostOutcome,
        trace: [u64; 7],
    },
    /// Venue reply for a post already reported `Uncertain` after its ACK timeout. Use it as
    /// reconciliation evidence; it is not a second terminal outcome for `id`.
    LatePostOutcome {
        connection_epoch: u64,
        id: u64,
        client_id: Option<String>,
        outcome: PostOutcome,
        trace: [u64; 7],
    },
    UnmatchedProtocolError {
        connection_epoch: u64,
        message: String,
    },
}

/// Lock-free observability counters for backpressure, coalescing, and leak verification.
#[derive(Debug, Default)]
pub struct WsExecMetrics {
    /// Occupied in-flight slots: unacknowledged posts plus ACK-timeout zombies.
    pub in_flight: AtomicUsize,
    /// Posts reported `Uncertain` after an ACK timeout that still occupy a slot.
    pub ack_zombies: AtomicUsize,
    pub lane0_queued: AtomicUsize,
    pub lane1_queued: AtomicUsize,
    pub frames_sent: AtomicU64,
    pub coalesced_locally: AtomicU64,
    pub connection_epoch: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub rollover_count: AtomicU64,
    /// Posts marked `Uncertain` because no reply arrived within `ack_timeout`.
    pub ack_timeouts: AtomicU64,
    /// Venue replies received for zombies (forwarded as `LatePostOutcome`).
    pub late_replies: AtomicU64,
    /// Operations failed as unsent because their lane queue was full.
    pub lane_queue_overflow: AtomicU64,
    /// Connect attempts that failed (no epoch advance).
    pub connect_failures: AtomicU64,
    /// Connections torn down because no inbound frame arrived within `liveness_timeout`.
    pub liveness_timeouts: AtomicU64,
    /// Events dropped because the consumer fell behind by more than the outbox capacity.
    pub events_dropped: AtomicU64,
    /// Sticky flag: at least one event was dropped. Clear with [`Self::take_event_overflow`]
    /// only after reconciling every open order.
    pub event_overflow: AtomicBool,
}

impl WsExecMetrics {
    /// Return and clear the event-overflow latch.
    pub fn take_event_overflow(&self) -> bool {
        self.event_overflow.swap(false, Ordering::AcqRel)
    }
}

/// Result of [`WsExecSubmitter::evict_unsent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictOutcome {
    /// An unsent place for the client id was removed; 0 frames were sent for it and a
    /// `CancelledLocally` event was emitted.
    Evicted,
    /// Nothing unsent was queued for the client id: it was already written, already
    /// failed, or never submitted. After this reply the transport cannot send it later.
    NotQueued,
    /// The transport did not answer in time (connecting or closed). No guarantee.
    NoReply,
}

enum TransportCmd<Op> {
    Submit {
        op: Op,
        trace: [u64; 7],
    },
    /// Remove any queued, never-written place for `client_id` (see [`EvictOutcome`]).
    Evict {
        client_id: String,
        reply: oneshot::Sender<bool>,
    },
    Shutdown,
}

struct QueuedOp<Op> {
    op: Op,
    trace: [u64; 7],
}

struct InFlightEntry {
    client_id: Option<String>,
    trace: [u64; 7],
}

/// Lane-queue caps and the in-flight cap, fixed per transport.
#[derive(Debug, Clone, Copy)]
struct QueueLimits {
    lane0: usize,
    lane1: usize,
}

/// Cloneable submission handle for a [`WsExecutionTransport`].
///
/// Holding a clone keeps the command channel open; the worker still stops on
/// [`WsExecutionTransport::shutdown`] or when the owning handle is dropped.
pub struct WsExecSubmitter<Op> {
    cmd_tx: mpsc::Sender<TransportCmd<Op>>,
    metrics: Arc<WsExecMetrics>,
}

impl<Op> Clone for WsExecSubmitter<Op> {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
            metrics: Arc::clone(&self.metrics),
        }
    }
}

impl<Op: Send + 'static> WsExecSubmitter<Op> {
    /// Enqueue an operation, waiting for command-channel capacity.
    pub async fn submit(&self, op: Op, mut trace: [u64; 7]) -> Result<()> {
        trace[LatencyTrace::STAGE_ENQUEUE] = now_unix_ns();
        self.cmd_tx
            .send(TransportCmd::Submit { op, trace })
            .await
            .map_err(|_| anyhow!("WS execution transport closed"))
    }

    pub fn try_submit(&self, op: Op, trace: [u64; 7]) -> Result<()> {
        self.try_submit_or_return(op, trace)
            .map_err(|_| anyhow!("WS execution transport command queue full/closed"))
    }

    /// Like [`Self::try_submit`] but hands the operation back when it was not accepted, so
    /// callers can route it elsewhere without cloning.
    pub fn try_submit_or_return(&self, op: Op, mut trace: [u64; 7]) -> std::result::Result<(), Op> {
        trace[LatencyTrace::STAGE_ENQUEUE] = now_unix_ns();
        self.cmd_tx
            .try_send(TransportCmd::Submit { op, trace })
            .map_err(|err| match err.into_inner() {
                TransportCmd::Submit { op, .. } => op,
                _ => unreachable!("try_send returns the command it was given"),
            })
    }

    /// Ask the worker to drop any queued, never-written place for `client_id`.
    ///
    /// Commands are processed in order, so a place submitted before this call is either
    /// still queued (evicted) or already written (`NotQueued`). Use before cancelling the
    /// same client id over another channel.
    pub async fn evict_unsent(&self, client_id: &str, timeout: Duration) -> EvictOutcome {
        let (reply, rx) = oneshot::channel();
        let cmd = TransportCmd::Evict {
            client_id: client_id.to_owned(),
            reply,
        };
        let res = tokio::time::timeout(timeout, async {
            if self.cmd_tx.send(cmd).await.is_err() {
                // Worker gone: nothing queued can ever be written.
                return Some(false);
            }
            rx.await.ok()
        })
        .await;
        match res {
            Ok(Some(true)) => EvictOutcome::Evicted,
            Ok(Some(false)) => EvictOutcome::NotQueued,
            Ok(None) | Err(_) => EvictOutcome::NoReply,
        }
    }

    pub fn metrics(&self) -> &WsExecMetrics {
        &self.metrics
    }

    /// Shared handle to the metrics, for owners that outlive a borrow (dual router).
    pub fn metrics_arc(&self) -> Arc<WsExecMetrics> {
        Arc::clone(&self.metrics)
    }
}

/// Handle to submit prioritized WS execution operations and inspect transport metrics.
pub struct WsExecutionTransport<Op> {
    submitter: WsExecSubmitter<Op>,
    worker: Option<JoinHandle<()>>,
}

impl<Op: Send + 'static> WsExecutionTransport<Op> {
    /// Spawn an event-driven WS execution transport task with the default [`TungsteniteDriver`].
    pub fn spawn<C: WsPostCodec<Op>>(
        cfg: WsExecutionConfig,
        codec: C,
    ) -> Result<(Self, mpsc::Receiver<WsExecEvent>)> {
        Self::spawn_with_driver(cfg, codec, TungsteniteDriver)
    }

    /// Spawn an event-driven WS execution transport task with a custom [`WsFramingDriver`].
    pub fn spawn_with_driver<C: WsPostCodec<Op>, D: WsFramingDriver + 'static>(
        cfg: WsExecutionConfig,
        codec: C,
        driver: D,
    ) -> Result<(Self, mpsc::Receiver<WsExecEvent>)> {
        anyhow::ensure!(cfg.max_in_flight > 0, "max_in_flight must be > 0");
        anyhow::ensure!(
            !cfg.max_connection_age.is_zero(),
            "max_connection_age must be > 0"
        );
        anyhow::ensure!(!cfg.ack_timeout.is_zero(), "ack_timeout must be > 0");
        anyhow::ensure!(
            !cfg.zombie_stall_timeout.is_zero(),
            "zombie_stall_timeout must be > 0"
        );
        anyhow::ensure!(
            cfg.lane0_queue_capacity > 0 && cfg.lane1_queue_capacity > 0,
            "lane queue capacities must be > 0"
        );
        anyhow::ensure!(
            !cfg.connect_timeout.is_zero(),
            "connect_timeout must be > 0"
        );
        anyhow::ensure!(
            cfg.liveness_timeout > cfg.ping_interval,
            "liveness_timeout must exceed ping_interval"
        );
        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.command_channel_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(1));
        let metrics = Arc::new(WsExecMetrics::default());
        let metrics_clone = Arc::clone(&metrics);
        let worker = tokio::spawn(run_transport_loop(
            cfg,
            codec,
            driver,
            cmd_rx,
            event_tx,
            metrics_clone,
        ));
        Ok((
            Self {
                submitter: WsExecSubmitter { cmd_tx, metrics },
                worker: Some(worker),
            },
            event_rx,
        ))
    }

    /// Enqueue an operation onto the transport command channel (non-blocking if space available).
    pub async fn submit(&self, op: Op, trace: [u64; 7]) -> Result<()> {
        self.submitter.submit(op, trace).await
    }

    pub fn try_submit(&self, op: Op, trace: [u64; 7]) -> Result<()> {
        self.submitter.try_submit(op, trace)
    }

    /// Cloneable submission handle sharing this transport's command channel and metrics.
    pub fn submitter(&self) -> WsExecSubmitter<Op> {
        self.submitter.clone()
    }

    pub fn metrics(&self) -> &WsExecMetrics {
        self.submitter.metrics()
    }

    /// Stop the worker and wait for it. Runs the disconnect barrier, so every accepted
    /// operation still pending gets an `Uncertain` (written) or `TransmissionFailed` (unsent)
    /// outcome before the event channel closes.
    pub async fn shutdown(mut self) {
        let _ = self.submitter.cmd_tx.send(TransportCmd::Shutdown).await;
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl<Op> Drop for WsExecutionTransport<Op> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // Dropped without `shutdown()`: ask the worker to stop and detach it (no abort).
            // If the command queue is full the request is lost, but the worker still stops
            // once every command sender is gone. Either way it runs the disconnect barrier.
            let _ = self.submitter.cmd_tx.try_send(TransportCmd::Shutdown);
            drop(worker);
        }
    }
}

struct TransportState<Op> {
    lane0: VecDeque<QueuedOp<Op>>,
    lane1: VecDeque<QueuedOp<Op>>,
    in_flight: HashMap<u64, InFlightEntry>,
    /// Posts already reported `Uncertain` after an ACK timeout. The venue still counts them,
    /// so they occupy an in-flight slot until their reply arrives or the connection ends.
    zombies: HashMap<u64, InFlightEntry>,
    /// `(deadline, id)` in send order. `ack_timeout` is constant, so the front is always the
    /// earliest deadline. Entries whose id already left `in_flight` are skipped lazily.
    /// Cleared at every connection end because ids restart at 1 per connection.
    ack_deadlines: VecDeque<(Instant, u64)>,
    queue_limits: QueueLimits,
    next_id: u64,
    epoch: u64,
    shutdown: bool,
    /// Set by a failure barrier, cleared on `Connected`: new submissions fail as unsent so
    /// nothing queued against a lost session is written to the next one.
    reject_until_connected: bool,
    /// Events the consumer has not accepted yet (see [`WsExecEvent`] delivery contract).
    outbox: VecDeque<WsExecEvent>,
    outbox_capacity: usize,
    event_tx: mpsc::Sender<WsExecEvent>,
    metrics: Arc<WsExecMetrics>,
}

impl<Op: Send + 'static> TransportState<Op> {
    fn new(
        max_in_flight: usize,
        outbox_capacity: usize,
        queue_limits: QueueLimits,
        event_tx: mpsc::Sender<WsExecEvent>,
        metrics: Arc<WsExecMetrics>,
    ) -> Self {
        Self {
            lane0: VecDeque::with_capacity(queue_limits.lane0.min(1_024)),
            lane1: VecDeque::with_capacity(queue_limits.lane1.min(4_096)),
            in_flight: HashMap::with_capacity(max_in_flight),
            zombies: HashMap::new(),
            ack_deadlines: VecDeque::with_capacity(max_in_flight),
            queue_limits,
            next_id: 1,
            epoch: 0,
            shutdown: false,
            reject_until_connected: false,
            outbox: VecDeque::new(),
            outbox_capacity: outbox_capacity.max(1),
            event_tx,
            metrics,
        }
    }

    fn sync_queue_metrics(&self) {
        let m = &self.metrics;
        m.lane0_queued.store(self.lane0.len(), Ordering::Relaxed);
        m.lane1_queued.store(self.lane1.len(), Ordering::Relaxed);
        m.in_flight.store(self.occupied(), Ordering::Relaxed);
        m.ack_zombies.store(self.zombies.len(), Ordering::Relaxed);
    }

    /// In-flight slots the venue counts: live unacknowledged posts plus zombies.
    #[inline]
    fn occupied(&self) -> usize {
        self.in_flight.len() + self.zombies.len()
    }

    /// Every occupied slot is a zombie and queued work cannot be written. Only a late reply
    /// or a connection end can free a slot.
    fn zombie_stalled(&self, limits: DispatchLimits) -> bool {
        if self.zombies.is_empty() || !self.in_flight.is_empty() {
            return false;
        }
        let occupied = self.occupied();
        let lane0_blocked = !self.lane0.is_empty() && occupied >= limits.max_in_flight;
        let lane1_blocked = !limits.lane0_only
            && self.lane0.is_empty()
            && !self.lane1.is_empty()
            && occupied >= limits.lane1_cap;
        lane0_blocked || lane1_blocked
    }

    /// Forget per-connection request tracking. Ids restart at 1 on the next connection, so a
    /// leftover deadline or zombie would otherwise match a new post with the same id.
    /// Live `in_flight` entries are left for the barrier to report.
    fn end_connection_tracking(&mut self) {
        self.ack_deadlines.clear();
        self.zombies.clear();
        self.sync_queue_metrics();
    }

    /// Hand an event to the consumer without blocking the socket loop.
    ///
    /// Order is preserved: once anything is buffered, new events queue behind it. A full
    /// outbox drops the event and latches `event_overflow` (consumer must reconcile).
    fn emit(&mut self, ev: WsExecEvent) {
        if self.outbox.is_empty() {
            match self.event_tx.try_send(ev) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    self.outbox.push_back(ev);
                    return;
                }
            }
        }
        if self.outbox.len() < self.outbox_capacity {
            self.outbox.push_back(ev);
        } else {
            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
            self.metrics.event_overflow.store(true, Ordering::Release);
        }
    }

    fn flush_outbox(&mut self) {
        while let Some(ev) = self.outbox.pop_front() {
            match self.event_tx.try_send(ev) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    self.outbox.push_front(ev);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.outbox.clear();
                    return;
                }
            }
        }
    }

    /// Final bounded flush at worker exit; whatever cannot be delivered counts as dropped.
    async fn flush_outbox_before_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(ev) = self.outbox.pop_front() {
            match tokio::time::timeout_at(deadline, self.event_tx.send(ev)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    self.outbox.clear();
                    return;
                }
                Err(_) => {
                    let lost = u64::try_from(self.outbox.len()).unwrap_or(u64::MAX);
                    self.metrics
                        .events_dropped
                        .fetch_add(lost.saturating_add(1), Ordering::Relaxed);
                    self.metrics.event_overflow.store(true, Ordering::Release);
                    self.outbox.clear();
                    return;
                }
            }
        }
    }

    fn fail_unsent(&mut self, client_id: Option<String>, mut trace: [u64; 7], message: String) {
        trace[LatencyTrace::STAGE_ACK] = now_unix_ns();
        self.emit(WsExecEvent::PostOutcome {
            connection_epoch: self.epoch,
            id: 0,
            client_id,
            outcome: PostOutcome::TransmissionFailed { message },
            trace,
        });
    }

    fn handle_cmd<C: WsPostCodec<Op>>(&mut self, codec: &C, cmd: TransportCmd<Op>) {
        match cmd {
            TransportCmd::Submit { op, trace } => {
                if self.reject_until_connected {
                    let cid = codec.client_id_of(&op).map(str::to_owned);
                    self.fail_unsent(cid, trace, "unsent: WS execution disconnected".to_owned());
                } else {
                    self.enqueue_with_coalescing(codec, op, trace);
                }
            }
            TransportCmd::Evict { client_id, reply } => {
                let evicted = self.evict_unsent_place(codec, &client_id);
                let _ = reply.send(evicted);
            }
            TransportCmd::Shutdown => self.shutdown = true,
        }
    }

    fn enqueue_with_coalescing<C: WsPostCodec<Op>>(&mut self, codec: &C, op: Op, trace: [u64; 7]) {
        if let Some(cancel_cid) = codec.is_cancel_for(&op) {
            let pos = self
                .lane1
                .iter()
                .position(|q| codec.is_place_for(&q.op, cancel_cid));
            if let Some(pos) = pos {
                let _evicted = self.lane1.remove(pos);
                // Also drop any unsent modify for the same never-sent client_id if queued behind it.
                self.lane1
                    .retain(|q| codec.client_id_of(&q.op) != Some(cancel_cid));
                self.metrics
                    .coalesced_locally
                    .fetch_add(1, Ordering::Relaxed);
                self.sync_queue_metrics();
                let client_id = cancel_cid.to_owned();
                self.emit(WsExecEvent::CancelledLocally { client_id, trace });
                return;
            }
        }
        // Each lane has its own cap, so a full Lane 1 never refuses a Lane-0 cancel. Overflow
        // is failed as unsent (never silently dropped) so the caller keeps the risk.
        let lane = codec.lane_of(&op);
        let (queue, cap) = match lane {
            PriorityLane::Lane0High => (&mut self.lane0, self.queue_limits.lane0),
            PriorityLane::Lane1Normal => (&mut self.lane1, self.queue_limits.lane1),
        };
        if queue.len() >= cap {
            self.metrics
                .lane_queue_overflow
                .fetch_add(1, Ordering::Relaxed);
            let cid = codec.client_id_of(&op).map(str::to_owned);
            let message = match lane {
                PriorityLane::Lane0High => "unsent: Lane-0 queue full",
                PriorityLane::Lane1Normal => "unsent: Lane-1 queue full",
            };
            self.fail_unsent(cid, trace, message.to_owned());
            return;
        }
        queue.push_back(QueuedOp { op, trace });
        self.sync_queue_metrics();
    }

    /// Remove a queued, never-written place for `client_id` (either lane) plus any queued
    /// Lane-1 op for the same client id. Emits `CancelledLocally` with the place's trace.
    fn evict_unsent_place<C: WsPostCodec<Op>>(&mut self, codec: &C, client_id: &str) -> bool {
        let item = if let Some(pos) = self
            .lane1
            .iter()
            .position(|q| codec.is_place_for(&q.op, client_id))
        {
            self.lane1.remove(pos)
        } else if let Some(pos) = self
            .lane0
            .iter()
            .position(|q| codec.is_place_for(&q.op, client_id))
        {
            self.lane0.remove(pos)
        } else {
            None
        };
        let Some(item) = item else {
            return false;
        };
        self.lane1
            .retain(|q| codec.client_id_of(&q.op) != Some(client_id));
        self.metrics
            .coalesced_locally
            .fetch_add(1, Ordering::Relaxed);
        self.sync_queue_metrics();
        self.emit(WsExecEvent::CancelledLocally {
            client_id: client_id.to_owned(),
            trace: item.trace,
        });
        true
    }

    /// Process every command already in the channel. Stops at `Shutdown`; anything behind it
    /// is failed by the barrier.
    fn drain_cmd_channel<C: WsPostCodec<Op>>(
        &mut self,
        codec: &C,
        cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
    ) {
        while !self.shutdown {
            match cmd_rx.try_recv() {
                Ok(cmd) => self.handle_cmd(codec, cmd),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.shutdown = true;
                    break;
                }
            }
        }
    }

    fn pop_next(&mut self) -> Option<(PriorityLane, QueuedOp<Op>)> {
        if let Some(item) = self.lane0.pop_front() {
            return Some((PriorityLane::Lane0High, item));
        }
        if let Some(item) = self.lane1.pop_front() {
            return Some((PriorityLane::Lane1Normal, item));
        }
        None
    }

    /// Write queued posts while slots allow. Lane 0 may use all `max_in_flight` slots; Lane 1
    /// only `lane1_cap` (headroom for Lane 0), and none while `lane0_only` (rollover drain).
    /// The command channel is drained before every write, so a cancel that arrives while a
    /// batch is being written goes out next. Returns the disconnect reason on a write error.
    async fn dispatch<C: WsPostCodec<Op>>(
        &mut self,
        stream: &mut dyn WsFrameStream,
        codec: &C,
        cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
        limits: DispatchLimits,
    ) -> std::result::Result<(), String> {
        loop {
            self.drain_cmd_channel(codec, cmd_rx);
            if self.shutdown {
                return Ok(());
            }
            let occupied = self.occupied();
            let lane = if !self.lane0.is_empty() && occupied < limits.max_in_flight {
                PriorityLane::Lane0High
            } else if !limits.lane0_only && !self.lane1.is_empty() && occupied < limits.lane1_cap {
                PriorityLane::Lane1Normal
            } else {
                return Ok(());
            };
            let mut item = match lane {
                PriorityLane::Lane0High => self.lane0.pop_front(),
                PriorityLane::Lane1Normal => self.lane1.pop_front(),
            }
            .expect("lane checked non-empty");
            item.trace[LatencyTrace::STAGE_DEQUEUE] = now_unix_ns();
            let client_id = codec.client_id_of(&item.op).map(str::to_owned);
            let id = self.next_id;
            let encoded = match codec.encode_post(id, &item.op) {
                Ok(json) => json,
                Err(err) => {
                    item.trace[LatencyTrace::STAGE_ACK] = now_unix_ns();
                    self.sync_queue_metrics();
                    // Local failure, never written: report it as unsent so it can never be
                    // read as a venue reject. The id is not consumed.
                    self.emit(WsExecEvent::PostOutcome {
                        connection_epoch: self.epoch,
                        id: 0,
                        client_id,
                        outcome: PostOutcome::TransmissionFailed {
                            message: format!("unsent: local encode error: {err}"),
                        },
                        trace: item.trace,
                    });
                    continue;
                }
            };
            self.next_id = self.next_id.saturating_add(1);
            item.trace[LatencyTrace::STAGE_ENCODE] = now_unix_ns();

            // Registered before the write: a failed or partial write must surface as Uncertain.
            self.in_flight.insert(
                id,
                InFlightEntry {
                    client_id: client_id.clone(),
                    trace: item.trace,
                },
            );
            self.ack_deadlines
                .push_back((Instant::now() + limits.ack_timeout, id));
            self.sync_queue_metrics();

            if let Err(err) = stream.send_text(encoded).await {
                return Err(format!("socket write error: {err}"));
            }
            let write_ns = now_unix_ns();
            if let Some(entry) = self.in_flight.get_mut(&id) {
                entry.trace[LatencyTrace::STAGE_WRITE] = write_ns;
            }
            let mut sent_trace = item.trace;
            sent_trace[LatencyTrace::STAGE_WRITE] = write_ns;
            self.metrics.frames_sent.fetch_add(1, Ordering::Relaxed);
            self.emit(WsExecEvent::PostSent {
                connection_epoch: self.epoch,
                id,
                client_id,
                lane,
                trace: sent_trace,
            });
        }
    }

    /// Earliest live ACK deadline, discarding entries already answered.
    fn next_ack_deadline(&mut self) -> Option<Instant> {
        while let Some(&(deadline, id)) = self.ack_deadlines.front() {
            if self.in_flight.contains_key(&id) {
                return Some(deadline);
            }
            self.ack_deadlines.pop_front();
        }
        None
    }

    /// Mark posts past their ACK deadline `Uncertain` and keep them as zombies: the venue
    /// still counts them, so their slot stays occupied. A late reply for such an id is
    /// forwarded as `LatePostOutcome`.
    fn expire_acks(&mut self, now: Instant) {
        while let Some(&(deadline, id)) = self.ack_deadlines.front() {
            if deadline > now {
                break;
            }
            self.ack_deadlines.pop_front();
            if let Some(entry) = self.in_flight.remove(&id) {
                self.metrics.ack_timeouts.fetch_add(1, Ordering::Relaxed);
                let zombie = InFlightEntry {
                    client_id: entry.client_id.clone(),
                    trace: entry.trace,
                };
                self.zombies.insert(id, zombie);
                self.emit_uncertain(id, entry, "no venue reply within ack_timeout".to_owned());
            }
        }
        self.sync_queue_metrics();
    }

    fn emit_uncertain(&mut self, id: u64, entry: InFlightEntry, message: String) {
        let mut trace = entry.trace;
        trace[LatencyTrace::STAGE_ACK] = now_unix_ns();
        self.emit(WsExecEvent::PostOutcome {
            connection_epoch: self.epoch,
            id,
            client_id: entry.client_id,
            outcome: PostOutcome::Uncertain {
                status: None,
                message,
            },
            trace,
        });
    }

    /// Mark every written-but-unacknowledged post `Uncertain` (ascending id order). Zombies
    /// were already reported and are dropped silently.
    fn fail_in_flight(&mut self, message: &str) {
        let mut pending: Vec<(u64, InFlightEntry)> = self.in_flight.drain().collect();
        pending.sort_unstable_by_key(|(id, _)| *id);
        self.ack_deadlines.clear();
        self.zombies.clear();
        for (id, entry) in pending {
            self.emit_uncertain(id, entry, message.to_owned());
        }
        self.sync_queue_metrics();
    }

    /// Fail every pending operation: written posts `Uncertain`, queued and not-yet-read
    /// commands `TransmissionFailed`. Pending evictions answer "not queued" (true: nothing
    /// for that client id can be written any more).
    fn fail_all_pending<C: WsPostCodec<Op>>(
        &mut self,
        codec: &C,
        cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
        reason: &str,
    ) {
        self.fail_in_flight(&format!("socket disconnected before ACK: {reason}"));
        let unsent = format!("unsent before disconnect: {reason}");
        while let Some((_, item)) = self.pop_next() {
            let client_id = codec.client_id_of(&item.op).map(str::to_owned);
            self.fail_unsent(client_id, item.trace, unsent.clone());
        }
        loop {
            match cmd_rx.try_recv() {
                Ok(TransportCmd::Submit { op, trace }) => {
                    let client_id = codec.client_id_of(&op).map(str::to_owned);
                    self.fail_unsent(client_id, trace, unsent.clone());
                }
                Ok(TransportCmd::Evict { reply, .. }) => {
                    let _ = reply.send(false);
                }
                Ok(TransportCmd::Shutdown) => self.shutdown = true,
                Err(_) => break,
            }
        }
        self.sync_queue_metrics();
    }

    /// Connect-failure barrier: like [`Self::fail_disconnect_barrier`] but no connection
    /// existed, so the epoch is unchanged and `ConnectFailed` is reported instead.
    fn fail_connect_barrier<C: WsPostCodec<Op>>(
        &mut self,
        codec: &C,
        cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
        reason: String,
    ) {
        self.fail_all_pending(codec, cmd_rx, &reason);
        self.reject_until_connected = true;
        self.metrics
            .connect_failures
            .fetch_add(1, Ordering::Relaxed);
        self.emit(WsExecEvent::ConnectFailed {
            last_connection_epoch: self.epoch,
            reason,
        });
    }

    /// Disconnect uncertainty barrier: fail everything pending, then report `StreamLost`.
    /// Submissions keep failing as unsent until the next `Connected`.
    fn fail_disconnect_barrier<C: WsPostCodec<Op>>(
        &mut self,
        codec: &C,
        cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
        reason: String,
    ) {
        self.fail_all_pending(codec, cmd_rx, &reason);
        self.reject_until_connected = true;
        self.metrics
            .stream_lost_count
            .fetch_add(1, Ordering::Relaxed);
        self.emit(WsExecEvent::StreamLost {
            connection_epoch: self.epoch,
            reason,
        });
    }
}

#[derive(Debug, Clone, Copy)]
struct DispatchLimits {
    max_in_flight: usize,
    lane1_cap: usize,
    lane0_only: bool,
    ack_timeout: Duration,
}

/// Serve commands and flush events while offline until `delay` elapses or shutdown.
async fn wait_offline<Op, C>(
    state: &mut TransportState<Op>,
    codec: &C,
    cmd_rx: &mut mpsc::Receiver<TransportCmd<Op>>,
    delay: Duration,
) where
    Op: Send + 'static,
    C: WsPostCodec<Op>,
{
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    let event_out = state.event_tx.clone();
    while !state.shutdown {
        state.flush_outbox();
        let outbox_pending = !state.outbox.is_empty();
        tokio::select! {
            _ = &mut sleep => return,
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd) => state.handle_cmd(codec, cmd),
                None => state.shutdown = true,
            },
            permit = event_out.reserve(), if outbox_pending => match permit {
                Ok(permit) => {
                    if let Some(ev) = state.outbox.pop_front() {
                        permit.send(ev);
                    }
                }
                Err(_) => state.outbox.clear(),
            },
        }
    }
}

async fn close_bounded(stream: &mut dyn WsFrameStream) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, stream.close_gracefully()).await;
}

enum ConnectionEnd {
    Shutdown,
    Rolled,
    Lost(String),
}

async fn run_transport_loop<Op, C, D>(
    cfg: WsExecutionConfig,
    codec: C,
    driver: D,
    mut cmd_rx: mpsc::Receiver<TransportCmd<Op>>,
    event_tx: mpsc::Sender<WsExecEvent>,
    metrics: Arc<WsExecMetrics>,
) where
    Op: Send + 'static,
    C: WsPostCodec<Op>,
    D: WsFramingDriver,
{
    let mut state = TransportState::<Op>::new(
        cfg.max_in_flight,
        cfg.event_outbox_capacity,
        QueueLimits {
            lane0: cfg.lane0_queue_capacity,
            lane1: cfg.lane1_queue_capacity,
        },
        event_tx,
        Arc::clone(&metrics),
    );
    let lane0_reserve = cfg
        .lane0_reserved_in_flight
        .min(cfg.max_in_flight.saturating_sub(1));
    let lane1_cap = cfg.max_in_flight - lane0_reserve;
    // Separate sender clone so a pending `reserve()` does not borrow `state`.
    let event_out = state.event_tx.clone();
    let mut backoff = ReconnectBackoff::with_limits(
        cfg.reconnect_backoff,
        cfg.reconnect_backoff_max,
        cfg.reconnect_stable_after,
    );

    'outer: loop {
        state.drain_cmd_channel(&codec, &mut cmd_rx);
        if state.shutdown {
            state.fail_disconnect_barrier(&codec, &mut cmd_rx, "transport shutdown".to_owned());
            break;
        }

        // Connect while still serving commands and flushing events.
        let connect_res = {
            let connect_fut = tokio::time::timeout(cfg.connect_timeout, driver.connect(&cfg.url));
            tokio::pin!(connect_fut);
            loop {
                state.flush_outbox();
                let outbox_pending = !state.outbox.is_empty();
                tokio::select! {
                    biased;
                    res = &mut connect_fut => break Some(res),
                    cmd = cmd_rx.recv() => match cmd {
                        Some(cmd) => state.handle_cmd(&codec, cmd),
                        None => state.shutdown = true,
                    },
                    permit = event_out.reserve(), if outbox_pending => match permit {
                        Ok(permit) => {
                            if let Some(ev) = state.outbox.pop_front() {
                                permit.send(ev);
                            }
                        }
                        Err(_) => state.outbox.clear(),
                    },
                }
                if state.shutdown {
                    break None;
                }
            }
        };
        let mut stream = match connect_res {
            None => {
                state.fail_disconnect_barrier(&codec, &mut cmd_rx, "transport shutdown".to_owned());
                break;
            }
            Some(Ok(Ok(stream))) => stream,
            Some(failed) => {
                let reason = match failed {
                    Ok(Err(err)) => format!("connect error: {err}"),
                    Err(_) => format!("connect timeout after {:?}", cfg.connect_timeout),
                    Ok(Ok(_)) => unreachable!("successful connect handled above"),
                };
                // No connection existed: keep the epoch of the last `Connected` so every
                // `StreamLost` epoch has a matching `Connected`, and report `ConnectFailed`.
                state.fail_connect_barrier(&codec, &mut cmd_rx, reason);
                if !cfg.auto_reconnect {
                    break;
                }
                let delay = backoff.next_delay();
                wait_offline(&mut state, &codec, &mut cmd_rx, delay).await;
                continue;
            }
        };

        state.epoch = state.epoch.saturating_add(1);
        state.next_id = 1; // Strictly reset per-connection numeric `id` to 1.
        state.reject_until_connected = false;
        metrics
            .connection_epoch
            .store(state.epoch, Ordering::Relaxed);
        state.emit(WsExecEvent::Connected {
            connection_epoch: state.epoch,
        });
        let connected_at = Instant::now();

        let roll_sleep = tokio::time::sleep(cfg.max_connection_age);
        tokio::pin!(roll_sleep);
        let drain_sleep = tokio::time::sleep(FAR_FUTURE);
        tokio::pin!(drain_sleep);
        let ack_sleep = tokio::time::sleep(FAR_FUTURE);
        tokio::pin!(ack_sleep);
        let liveness_sleep = tokio::time::sleep(cfg.liveness_timeout);
        tokio::pin!(liveness_sleep);
        let stall_sleep = tokio::time::sleep(FAR_FUTURE);
        tokio::pin!(stall_sleep);
        let mut stalled_since: Option<Instant> = None;

        let mut ping_interval = tokio::time::interval_at(
            Instant::now() + cfg.ping_interval,
            cfg.ping_interval.max(Duration::from_millis(5)),
        );
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut draining_for_roll = false;

        let end = loop {
            // Drain channel eagerly before dispatching so Lane 0 cancels & coalescing always apply first.
            state.drain_cmd_channel(&codec, &mut cmd_rx);
            if state.shutdown {
                close_bounded(&mut *stream).await;
                break ConnectionEnd::Shutdown;
            }
            state.expire_acks(Instant::now());

            // While draining for rollover only Lane 0 is written, so cancels and DMS never
            // wait for `graceful_drain_timeout`; Lane 1 stays queued for the next connection.
            let limits = DispatchLimits {
                max_in_flight: cfg.max_in_flight,
                lane1_cap,
                lane0_only: draining_for_roll,
                ack_timeout: cfg.ack_timeout,
            };
            if let Err(reason) = state
                .dispatch(&mut *stream, &codec, &mut cmd_rx, limits)
                .await
            {
                break ConnectionEnd::Lost(reason);
            }
            if state.shutdown {
                close_bounded(&mut *stream).await;
                break ConnectionEnd::Shutdown;
            }
            state.flush_outbox();

            // Zombies do not hold the rollover open: closing the connection makes the venue
            // forget them, and their `Uncertain` outcome was already reported.
            if draining_for_roll && state.in_flight.is_empty() && state.lane0.is_empty() {
                close_bounded(&mut *stream).await;
                break ConnectionEnd::Rolled;
            }
            if state.zombie_stalled(limits) {
                let since = *stalled_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= cfg.zombie_stall_timeout {
                    close_bounded(&mut *stream).await;
                    break ConnectionEnd::Lost(format!(
                        "in-flight slots held by {} ack-timeout zombie(s) for {:?}",
                        state.zombies.len(),
                        cfg.zombie_stall_timeout
                    ));
                }
                stall_sleep.as_mut().reset(since + cfg.zombie_stall_timeout);
            } else if stalled_since.take().is_some() {
                stall_sleep.as_mut().reset(Instant::now() + FAR_FUTURE);
            }
            let ack_deadline = state
                .next_ack_deadline()
                .unwrap_or_else(|| Instant::now() + FAR_FUTURE);
            ack_sleep.as_mut().reset(ack_deadline);
            let outbox_pending = !state.outbox.is_empty();

            tokio::select! {
                biased;

                frame_res = stream.next_frame() => {
                    liveness_sleep.as_mut().reset(Instant::now() + cfg.liveness_timeout);
                    match frame_res {
                        Ok(Some(WsFrame::Text(text))) => {
                            dispatch_reply_frame(&codec, &text, &mut state);
                        }
                        Ok(Some(WsFrame::Binary(bytes))) => {
                            if let Ok(text) = String::from_utf8(bytes) {
                                dispatch_reply_frame(&codec, &text, &mut state);
                            }
                        }
                        Ok(Some(WsFrame::Ping(_))) | Ok(Some(WsFrame::Pong(_))) => {}
                        Ok(Some(WsFrame::Close(reason))) => {
                            break ConnectionEnd::Lost(format!(
                                "remote close: {}",
                                reason.unwrap_or_else(|| "no reason".to_owned())
                            ));
                        }
                        Ok(None) => break ConnectionEnd::Lost("stream EOF".to_owned()),
                        Err(err) => break ConnectionEnd::Lost(format!("stream read error: {err}")),
                    }
                }

                maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                    Some(cmd) => state.handle_cmd(&codec, cmd),
                    None => state.shutdown = true,
                },

                permit = event_out.reserve(), if outbox_pending => match permit {
                    Ok(permit) => {
                        if let Some(ev) = state.outbox.pop_front() {
                            permit.send(ev);
                        }
                    }
                    Err(_) => state.outbox.clear(),
                },

                // Expiry is applied at the top of the loop.
                _ = &mut ack_sleep => {}

                // Stall recycling is decided at the top of the loop.
                _ = &mut stall_sleep, if stalled_since.is_some() => {}

                _ = &mut liveness_sleep => {
                    metrics.liveness_timeouts.fetch_add(1, Ordering::Relaxed);
                    close_bounded(&mut *stream).await;
                    break ConnectionEnd::Lost(format!(
                        "liveness timeout: no inbound frame for {:?}",
                        cfg.liveness_timeout
                    ));
                }

                _ = &mut roll_sleep, if !draining_for_roll => {
                    draining_for_roll = true;
                    drain_sleep.as_mut().reset(Instant::now() + cfg.graceful_drain_timeout);
                }

                _ = &mut drain_sleep, if draining_for_roll => {
                    // Lingering in-flight posts become Uncertain before proactive rollover.
                    state.fail_in_flight("graceful rollover drain timeout");
                    close_bounded(&mut *stream).await;
                    break ConnectionEnd::Rolled;
                }

                _ = ping_interval.tick() => {
                    let res = match codec.heartbeat_text() {
                        Some(hb) => stream.send_text(hb.to_owned()).await,
                        None => stream.send_ping(Vec::new()).await,
                    };
                    if let Err(err) = res {
                        break ConnectionEnd::Lost(format!("ping error: {err}"));
                    }
                }
            }
        };
        drop(stream);
        // Ids restart at 1 on the next connection: no deadline or zombie may survive.
        state.end_connection_tracking();

        match end {
            ConnectionEnd::Shutdown => {
                state.fail_disconnect_barrier(&codec, &mut cmd_rx, "transport shutdown".to_owned());
                break 'outer;
            }
            ConnectionEnd::Rolled => {
                metrics.rollover_count.fetch_add(1, Ordering::Relaxed);
                state.emit(WsExecEvent::GracefulRollover {
                    connection_epoch: state.epoch,
                    reason: "max_connection_age",
                });
                if !cfg.auto_reconnect {
                    break 'outer;
                }
                // Make-before-break is not available; reconnect at once with queues intact.
                continue 'outer;
            }
            ConnectionEnd::Lost(reason) => {
                state.fail_disconnect_barrier(&codec, &mut cmd_rx, reason);
                if !cfg.auto_reconnect {
                    break 'outer;
                }
                if connected_at.elapsed() >= backoff.stable_after() {
                    backoff.reset();
                }
                let delay = backoff.next_delay();
                wait_offline(&mut state, &codec, &mut cmd_rx, delay).await;
            }
        }
    }

    // Nothing accepted may vanish silently: fail whatever is left and refuse new commands.
    cmd_rx.close();
    state.fail_all_pending(&codec, &mut cmd_rx, "transport stopped");
    state.flush_outbox_before_exit().await;
}

fn dispatch_reply_frame<Op, Codec>(codec: &Codec, text: &str, state: &mut TransportState<Op>)
where
    Op: Send + 'static,
    Codec: WsPostCodec<Op>,
{
    match codec.classify_response(text) {
        WsRpcReply::NonRpcFrame => {}
        WsRpcReply::Outcome {
            id: Some(id),
            outcome,
        } => {
            if let Some(entry) = state.in_flight.remove(&id) {
                state.sync_queue_metrics();
                let mut trace = entry.trace;
                trace[LatencyTrace::STAGE_ACK] = now_unix_ns();
                state.emit(WsExecEvent::PostOutcome {
                    connection_epoch: state.epoch,
                    id,
                    client_id: entry.client_id,
                    outcome,
                    trace,
                });
            } else if let Some(entry) = state.zombies.remove(&id) {
                // Late reply for a post already reported `Uncertain`: the slot is free again
                // and the structured outcome is kept as reconciliation evidence.
                state.metrics.late_replies.fetch_add(1, Ordering::Relaxed);
                state.sync_queue_metrics();
                let mut trace = entry.trace;
                trace[LatencyTrace::STAGE_ACK] = now_unix_ns();
                state.emit(WsExecEvent::LatePostOutcome {
                    connection_epoch: state.epoch,
                    id,
                    client_id: entry.client_id,
                    outcome,
                    trace,
                });
            } else {
                state.emit(WsExecEvent::UnmatchedProtocolError {
                    connection_epoch: state.epoch,
                    message: format!("unmatched RPC reply id={id}: {outcome:?}"),
                });
            }
        }
        WsRpcReply::Outcome { id: None, outcome } => {
            state.emit(WsExecEvent::UnmatchedProtocolError {
                connection_epoch: state.epoch,
                message: format!("protocol reply without id: {outcome:?}"),
            });
        }
    }
}

/// In-memory [`WsFramingDriver`] for deterministic tests (works with paused Tokio time).
#[cfg(test)]
pub(crate) mod test_support {
    use super::{WsFrame, WsFrameStream, WsFramingDriver};
    use anyhow::{Result, anyhow};
    use async_trait::async_trait;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::{Semaphore, mpsc};

    /// Server half of one fake connection.
    pub(crate) struct ServerConn {
        pub(crate) rx: mpsc::UnboundedReceiver<String>,
        pub(crate) tx: mpsc::UnboundedSender<WsFrame>,
    }

    impl ServerConn {
        pub(crate) async fn recv(&mut self) -> String {
            self.rx.recv().await.expect("client closed")
        }

        pub(crate) fn reply(&self, text: impl Into<String>) {
            let _ = self.tx.send(WsFrame::Text(text.into()));
        }
    }

    pub(crate) struct FakeDriver {
        conns_tx: mpsc::UnboundedSender<ServerConn>,
        /// Number of upcoming connect attempts that fail.
        pub(crate) fail_connects: Arc<AtomicUsize>,
        /// When set, every write waits for one permit after the frame reached the server.
        pub(crate) write_gate: Option<Arc<Semaphore>>,
    }

    pub(crate) fn fake_driver() -> (FakeDriver, mpsc::UnboundedReceiver<ServerConn>) {
        let (conns_tx, conns_rx) = mpsc::unbounded_channel();
        (
            FakeDriver {
                conns_tx,
                fail_connects: Arc::new(AtomicUsize::new(0)),
                write_gate: None,
            },
            conns_rx,
        )
    }

    struct FakeStream {
        to_server: mpsc::UnboundedSender<String>,
        from_server: mpsc::UnboundedReceiver<WsFrame>,
        write_gate: Option<Arc<Semaphore>>,
    }

    #[async_trait]
    impl WsFrameStream for FakeStream {
        async fn send_text(&mut self, text: String) -> Result<()> {
            self.to_server
                .send(text)
                .map_err(|_| anyhow!("server gone"))?;
            if let Some(gate) = &self.write_gate {
                gate.acquire()
                    .await
                    .map_err(|_| anyhow!("gate closed"))?
                    .forget();
            }
            Ok(())
        }

        async fn send_ping(&mut self, _payload: Vec<u8>) -> Result<()> {
            Ok(())
        }

        async fn next_frame(&mut self) -> Result<Option<WsFrame>> {
            Ok(self.from_server.recv().await)
        }

        async fn close_gracefully(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl WsFramingDriver for FakeDriver {
        async fn connect(&self, _url: &str) -> Result<Box<dyn WsFrameStream>> {
            if self.fail_connects.load(Ordering::SeqCst) > 0 {
                self.fail_connects.fetch_sub(1, Ordering::SeqCst);
                return Err(anyhow!("synthetic connect failure"));
            }
            let (to_server, rx) = mpsc::unbounded_channel();
            let (tx, from_server) = mpsc::unbounded_channel();
            self.conns_tx
                .send(ServerConn { rx, tx })
                .map_err(|_| anyhow!("test dropped"))?;
            Ok(Box::new(FakeStream {
                to_server,
                from_server,
                write_gate: self.write_gate.clone(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeDriver, ServerConn, fake_driver};
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    /// Wire format `"{id}:{kind}:{cid}"`; replies are `"R:{id}"` (202 ACK).
    #[derive(Debug, Clone)]
    enum FakeOp {
        Place(&'static str),
        Cancel(&'static str),
        Unencodable(&'static str),
    }

    struct FakeCodec;

    impl WsPostCodec<FakeOp> for FakeCodec {
        fn encode_post(&self, id: u64, op: &FakeOp) -> Result<String> {
            match op {
                FakeOp::Place(cid) => Ok(format!("{id}:place:{cid}")),
                FakeOp::Cancel(cid) => Ok(format!("{id}:cancel:{cid}")),
                FakeOp::Unencodable(_) => Err(anyhow!("synthetic encode failure")),
            }
        }

        fn classify_response(&self, frame_text: &str) -> WsRpcReply {
            let Some(id) = frame_text.strip_prefix("R:") else {
                return WsRpcReply::NonRpcFrame;
            };
            WsRpcReply::Outcome {
                id: id.parse().ok(),
                outcome: PostOutcome::Accepted202 {
                    order_id: None,
                    client_id: None,
                },
            }
        }

        fn is_place_for(&self, op: &FakeOp, client_id: &str) -> bool {
            matches!(op, FakeOp::Place(cid) if *cid == client_id)
        }

        fn is_cancel_for<'a>(&self, op: &'a FakeOp) -> Option<&'a str> {
            match op {
                FakeOp::Cancel(cid) => Some(cid),
                _ => None,
            }
        }

        fn lane_of(&self, op: &FakeOp) -> PriorityLane {
            match op {
                FakeOp::Cancel(_) => PriorityLane::Lane0High,
                _ => PriorityLane::Lane1Normal,
            }
        }

        fn client_id_of<'a>(&self, op: &'a FakeOp) -> Option<&'a str> {
            match op {
                FakeOp::Place(cid) | FakeOp::Cancel(cid) | FakeOp::Unencodable(cid) => Some(cid),
            }
        }
    }

    fn base_cfg() -> WsExecutionConfig {
        let mut cfg = WsExecutionConfig::new("ws://fake");
        cfg.ping_interval = Duration::from_secs(600);
        cfg.liveness_timeout = Duration::from_secs(3_600);
        cfg.max_connection_age = Duration::from_secs(3_600);
        cfg.auto_reconnect = false;
        cfg
    }

    async fn next_event(erx: &mut mpsc::Receiver<WsExecEvent>) -> WsExecEvent {
        tokio::time::timeout(Duration::from_secs(60), erx.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed")
    }

    /// Next event that is not `PostSent`.
    async fn next_non_sent(erx: &mut mpsc::Receiver<WsExecEvent>) -> WsExecEvent {
        loop {
            match next_event(erx).await {
                WsExecEvent::PostSent { .. } => {}
                ev => return ev,
            }
        }
    }

    async fn next_conn(conns: &mut mpsc::UnboundedReceiver<ServerConn>) -> ServerConn {
        conns.recv().await.expect("driver dropped")
    }

    async fn start_connected(
        cfg: WsExecutionConfig,
        driver: FakeDriver,
        mut conns: mpsc::UnboundedReceiver<ServerConn>,
    ) -> (
        WsExecutionTransport<FakeOp>,
        mpsc::Receiver<WsExecEvent>,
        mpsc::UnboundedReceiver<ServerConn>,
        ServerConn,
    ) {
        let (exec, mut erx) =
            WsExecutionTransport::spawn_with_driver(cfg, FakeCodec, driver).unwrap();
        let c1 = next_conn(&mut conns).await;
        assert!(matches!(
            next_event(&mut erx).await,
            WsExecEvent::Connected { .. }
        ));
        (exec, erx, conns, c1)
    }

    #[tokio::test(start_paused = true)]
    async fn clean_rollover_clears_ack_deadlines_so_reused_ids_do_not_expire_early() {
        let (driver, mut conns) = fake_driver();
        let mut cfg = base_cfg();
        cfg.max_connection_age = Duration::from_millis(100);
        cfg.graceful_drain_timeout = Duration::from_secs(50);
        cfg.ack_timeout = Duration::from_secs(1);
        cfg.auto_reconnect = true;
        let (exec, mut erx) =
            WsExecutionTransport::spawn_with_driver(cfg, FakeCodec, driver).unwrap();
        let mut c1 = next_conn(&mut conns).await;
        assert!(matches!(
            next_event(&mut erx).await,
            WsExecEvent::Connected {
                connection_epoch: 1
            }
        ));

        // t=0: id 1 on connection 1, ACK deadline t=1s.
        exec.submit(FakeOp::Place("old"), [0; 7]).await.unwrap();
        assert_eq!(c1.recv().await, "1:place:old");
        // t=150ms: rollover drain is running (age 100 ms), so this Lane-1 place stays queued
        // and becomes id 1 on connection 2, written as soon as it connects.
        tokio::time::sleep(Duration::from_millis(150)).await;
        exec.submit(FakeOp::Place("new"), [0; 7]).await.unwrap();
        tokio::task::yield_now().await;
        c1.reply("R:1");
        loop {
            match next_non_sent(&mut erx).await {
                WsExecEvent::PostOutcome { id: 1, .. } => {}
                WsExecEvent::GracefulRollover {
                    connection_epoch: 1,
                    ..
                } => {}
                WsExecEvent::Connected {
                    connection_epoch: 2,
                } => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        let mut c2 = next_conn(&mut conns).await;
        assert_eq!(c2.recv().await, "1:place:new");
        assert!(
            c1.rx.try_recv().is_err(),
            "Lane 1 must wait for the new connection"
        );

        // id 1 on connection 2 has its own deadline at t=1.15s. Old behaviour: the stale
        // (t=1s, id 1) deadline from connection 1 expired it at t=1s as Uncertain, and the
        // real reply at t=1.05s became an UnmatchedProtocolError.
        tokio::time::sleep(Duration::from_millis(900)).await;
        c2.reply("R:1");
        match next_non_sent(&mut erx).await {
            WsExecEvent::PostOutcome {
                connection_epoch: 2,
                id: 1,
                client_id,
                outcome: PostOutcome::Accepted202 { .. },
                ..
            } => assert_eq!(client_id.as_deref(), Some("new")),
            other => panic!("expected the real reply, got {other:?}"),
        }
        assert_eq!(exec.metrics().ack_timeouts.load(Ordering::Relaxed), 0);
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn ack_timeout_zombie_keeps_slot_until_late_reply_which_stays_structured() {
        let (driver, conns) = fake_driver();
        let mut cfg = base_cfg();
        cfg.max_in_flight = 1;
        cfg.lane0_reserved_in_flight = 0;
        cfg.ack_timeout = Duration::from_millis(100);
        cfg.zombie_stall_timeout = Duration::from_secs(30);
        let (exec, mut erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;
        exec.submit(FakeOp::Place("a"), [0; 7]).await.unwrap();
        exec.submit(FakeOp::Place("b"), [0; 7]).await.unwrap();
        assert_eq!(c1.recv().await, "1:place:a");

        match next_non_sent(&mut erx).await {
            WsExecEvent::PostOutcome {
                id: 1,
                outcome: PostOutcome::Uncertain { message, .. },
                ..
            } => assert!(message.contains("ack_timeout"), "{message}"),
            other => panic!("expected Uncertain, got {other:?}"),
        }
        // Old behaviour: the slot was freed and `b` went out while the venue still counted `a`.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(c1.rx.try_recv().is_err(), "zombie must keep its slot");
        assert_eq!(exec.metrics().in_flight.load(Ordering::Relaxed), 1);
        assert_eq!(exec.metrics().ack_zombies.load(Ordering::Relaxed), 1);

        // Old behaviour: UnmatchedProtocolError with the outcome flattened into a string.
        c1.reply("R:1");
        match next_non_sent(&mut erx).await {
            WsExecEvent::LatePostOutcome {
                connection_epoch: 1,
                id: 1,
                client_id,
                outcome: PostOutcome::Accepted202 { .. },
                ..
            } => assert_eq!(client_id.as_deref(), Some("a")),
            other => panic!("expected LatePostOutcome, got {other:?}"),
        }
        assert_eq!(c1.recv().await, "2:place:b");
        assert_eq!(exec.metrics().late_replies.load(Ordering::Relaxed), 1);
        assert_eq!(exec.metrics().ack_zombies.load(Ordering::Relaxed), 0);
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn zombies_holding_every_slot_recycle_the_connection() {
        let (driver, conns) = fake_driver();
        let mut cfg = base_cfg();
        cfg.max_in_flight = 1;
        cfg.lane0_reserved_in_flight = 0;
        cfg.ack_timeout = Duration::from_millis(100);
        cfg.zombie_stall_timeout = Duration::from_millis(300);
        let (exec, mut erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;
        exec.submit(FakeOp::Place("a"), [0; 7]).await.unwrap();
        exec.submit(FakeOp::Place("b"), [0; 7]).await.unwrap();
        assert_eq!(c1.recv().await, "1:place:a");
        let mut uncertain = Vec::new();
        let mut unsent = Vec::new();
        loop {
            match next_non_sent(&mut erx).await {
                WsExecEvent::PostOutcome {
                    client_id,
                    outcome: PostOutcome::Uncertain { .. },
                    ..
                } => uncertain.push(client_id.unwrap()),
                WsExecEvent::PostOutcome {
                    client_id,
                    outcome: PostOutcome::TransmissionFailed { .. },
                    ..
                } => unsent.push(client_id.unwrap()),
                WsExecEvent::StreamLost { reason, .. } => {
                    assert!(reason.contains("zombie"), "{reason}");
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        // `a` reported exactly once (no second Uncertain at the barrier); `b` never written.
        assert_eq!(uncertain, vec!["a"]);
        assert_eq!(unsent, vec!["b"]);
        assert!(c1.rx.try_recv().is_err());
        assert_eq!(exec.metrics().in_flight.load(Ordering::Relaxed), 0);
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn lane_queues_are_bounded_and_overflow_fails_as_unsent() {
        let (driver, conns) = fake_driver();
        let mut cfg = base_cfg();
        cfg.max_in_flight = 1;
        cfg.lane0_reserved_in_flight = 0;
        cfg.lane0_queue_capacity = 1;
        cfg.lane1_queue_capacity = 2;
        let (exec, mut erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;
        exec.submit(FakeOp::Place("busy"), [0; 7]).await.unwrap();
        assert_eq!(c1.recv().await, "1:place:busy");

        for cid in ["q1", "q2", "over"] {
            exec.submit(FakeOp::Place(cid), [0; 7]).await.unwrap();
        }
        // Lane 1 is full, but Lane 0 has its own queue: the first cancel is accepted.
        exec.submit(FakeOp::Cancel("busy"), [0; 7]).await.unwrap();
        exec.submit(FakeOp::Cancel("x"), [0; 7]).await.unwrap();

        let mut failed = Vec::new();
        while failed.len() < 2 {
            match next_non_sent(&mut erx).await {
                WsExecEvent::PostOutcome {
                    id: 0,
                    client_id,
                    outcome: PostOutcome::TransmissionFailed { message },
                    ..
                } => failed.push((client_id.unwrap(), message)),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(failed[0].0, "over");
        assert!(failed[0].1.contains("Lane-1 queue full"), "{}", failed[0].1);
        assert_eq!(failed[1].0, "x");
        assert!(failed[1].1.contains("Lane-0 queue full"), "{}", failed[1].1);
        assert_eq!(
            exec.metrics().lane_queue_overflow.load(Ordering::Relaxed),
            2
        );

        // Freeing the slot sends the queued cancel before the queued places.
        c1.reply("R:1");
        assert_eq!(c1.recv().await, "2:cancel:busy");
        c1.reply("R:2");
        assert_eq!(c1.recv().await, "3:place:q1");
        c1.reply("R:3");
        assert_eq!(c1.recv().await, "4:place:q2");
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_arriving_mid_batch_is_written_next() {
        let (mut driver, conns) = fake_driver();
        let gate = Arc::new(Semaphore::new(0));
        driver.write_gate = Some(Arc::clone(&gate));
        let mut cfg = base_cfg();
        cfg.max_in_flight = 10;
        cfg.lane0_reserved_in_flight = 0;
        let (exec, _erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;
        for cid in ["p1", "p2", "p3"] {
            exec.submit(FakeOp::Place(cid), [0; 7]).await.unwrap();
        }
        // The worker is now blocked inside the first write of the batch.
        assert_eq!(c1.recv().await, "1:place:p1");
        exec.submit(FakeOp::Cancel("other"), [0; 7]).await.unwrap();
        let mut wire = vec!["1:place:p1".to_owned()];
        for _ in 0..3 {
            gate.add_permits(1);
            wire.push(c1.recv().await);
        }
        gate.add_permits(1);
        // Old behaviour: p2 and p3 went out before the cancel.
        assert_eq!(
            wire,
            vec!["1:place:p1", "2:cancel:other", "3:place:p2", "4:place:p3"]
        );
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn encode_error_is_reported_as_unsent_not_as_venue_reject() {
        let (driver, conns) = fake_driver();
        let (exec, mut erx, _conns, mut c1) = start_connected(base_cfg(), driver, conns).await;
        exec.submit(FakeOp::Unencodable("bad"), [0; 7])
            .await
            .unwrap();
        match next_event(&mut erx).await {
            WsExecEvent::PostOutcome {
                id: 0,
                client_id,
                outcome: PostOutcome::TransmissionFailed { message },
                ..
            } => {
                assert_eq!(client_id.as_deref(), Some("bad"));
                assert!(message.contains("encode"), "{message}");
            }
            other => panic!("expected TransmissionFailed, got {other:?}"),
        }
        // The id was not consumed and nothing reached the wire.
        exec.submit(FakeOp::Place("ok"), [0; 7]).await.unwrap();
        assert_eq!(c1.recv().await, "1:place:ok");
        exec.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn connect_failure_reports_connect_failed_without_advancing_epoch() {
        let (driver, mut conns) = fake_driver();
        driver.fail_connects.store(2, Ordering::SeqCst);
        let mut cfg = base_cfg();
        cfg.auto_reconnect = true;
        cfg.reconnect_backoff = Duration::from_millis(10);
        cfg.reconnect_backoff_max = Duration::from_millis(10);
        let (exec, mut erx) =
            WsExecutionTransport::spawn_with_driver(cfg, FakeCodec, driver).unwrap();
        for _ in 0..2 {
            match next_event(&mut erx).await {
                WsExecEvent::ConnectFailed {
                    last_connection_epoch: 0,
                    reason,
                } => assert!(reason.contains("connect error"), "{reason}"),
                other => panic!("expected ConnectFailed, got {other:?}"),
            }
        }
        // Old behaviour: each failure bumped the epoch and emitted StreamLost for it.
        assert!(matches!(
            next_event(&mut erx).await,
            WsExecEvent::Connected {
                connection_epoch: 1
            }
        ));
        let _c1 = next_conn(&mut conns).await;
        assert_eq!(exec.metrics().connect_failures.load(Ordering::Relaxed), 2);
        assert_eq!(exec.metrics().stream_lost_count.load(Ordering::Relaxed), 0);
        exec.shutdown().await;
    }
}
