//! Event-driven private WebSocket client for Hyperliquid Native Core, TradeXYZ (`xyz:*`),
//! and Entropy (`io:*`) perpetual accounts (`orderUpdates`, `userFills`).
//!
//! - Subscribes with official `{"method":"subscribe","subscription":{"type":...,"user":"0x..."}}`
//!   (with `"aggregateByTime":false` on `userFills`).
//! - Filters coins with [`HyperliquidCoinFilter`]: all, Core only, or one `dex:` namespace.
//! - Sends `{"method":"ping"}` after 45s without an inbound frame and treats a further
//!   silence (default: twice the ping interval) as a half-open socket.
//! - Signals readiness only after every subscription is acknowledged with
//!   `subscriptionResponse`: [`HyperliquidPrivateWsEvent::Ready`] on the first connection,
//!   [`HyperliquidPrivateWsEvent::Reconnected`] on every later one. A missing ack loses the
//!   connection after `subscribe_ack_timeout`, so readiness is never assumed.
//! - Drops `userFills` the reconnect snapshot repeats (in memory only; see
//!   [`HyperliquidPrivateWsEvent::UserFills`] for restarts).
//! - Distinguishes `isSnapshot: true` vs live updates and emits `StreamLost` on disconnects or
//!   stream errors so callers fall back immediately to [`super::client::HyperliquidInfo`] HTTP `/info`.

use super::client::{LocatedOrder, UserFill};
use super::model::{Network, validate_hex};
use super::ws_codec::hyperliquid_ws_url;
use crate::transport::ReconnectBackoff;
use anyhow::{Context, Result, anyhow, ensure};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpStream, sync::mpsc, task::JoinHandle, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config, tungstenite::Message,
};

/// Official Hyperliquid WS idle keepalive cadence (`45s`, safely under `60s` idle timeout).
pub const DEFAULT_HL_IDLE_PING_INTERVAL: Duration = Duration::from_secs(45);

/// Default wait for every `subscriptionResponse` before the connection counts as lost.
pub const DEFAULT_HL_SUBSCRIBE_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Default number of recent fill identities remembered to drop snapshot repeats.
pub const DEFAULT_HL_FILL_DEDUP_CAPACITY: usize = 4_096;

/// Hyperliquid private WS subscription channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HyperliquidPrivateChannel {
    OrderUpdates,
    UserFills,
}

impl HyperliquidPrivateChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrderUpdates => "orderUpdates",
            Self::UserFills => "userFills",
        }
    }
}

/// Which coins the private stream forwards. One account's `orderUpdates` and `userFills`
/// cover Core and every HIP-3 dex, so a per-venue consumer must filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum HyperliquidCoinFilter {
    /// Forward every coin.
    #[default]
    All,
    /// Native Core only: coins without a `dex:` namespace (`BTC`, not `xyz:NVDA`).
    CoreOnly,
    /// One HIP-3 dex by namespace prefix ending in `:` (`"xyz:"`, `"io:"`), so `"xyz"`
    /// cannot also match a dex such as `xyzz:`.
    DexPrefix(String),
}

impl HyperliquidCoinFilter {
    fn dex_prefix(prefix: impl Into<String>) -> Result<Self> {
        let prefix = prefix.into();
        let name = prefix
            .strip_suffix(':')
            .ok_or_else(|| anyhow!("coin_prefix must end with ':' (e.g. \"xyz:\")"))?;
        ensure!(
            !name.is_empty() && !name.contains(':'),
            "coin_prefix must be one dex namespace followed by ':'"
        );
        Ok(Self::DexPrefix(prefix))
    }

    fn validate(&self) -> Result<()> {
        if let Self::DexPrefix(prefix) = self {
            Self::dex_prefix(prefix.as_str())?;
        }
        Ok(())
    }

    fn matches(&self, coin: &str) -> bool {
        match self {
            Self::All => true,
            Self::CoreOnly => !coin.contains(':'),
            Self::DexPrefix(prefix) => coin.starts_with(prefix.as_str()),
        }
    }
}

/// Events emitted by [`HyperliquidPrivateWs`] over a bounded `mpsc` channel.
#[derive(Debug, Clone)]
pub enum HyperliquidPrivateWsEvent {
    OrderUpdate {
        connection_epoch: u64,
        is_snapshot: bool,
        orders: Vec<LocatedOrder>,
    },
    /// Fills not forwarded before on this client. A reconnect snapshot that only repeats
    /// known fills still arrives, with `is_snapshot: true` and empty `fills`.
    ///
    /// `is_snapshot: true` marks fills from the subscription snapshot (history), not new
    /// executions. Dedup is in memory and bounded, so after a process restart the snapshot
    /// repeats fills the consumer may already hold: dedup by `(tid, oid)` against the
    /// durable journal before booking them.
    UserFills {
        connection_epoch: u64,
        is_snapshot: bool,
        fills: Vec<UserFill>,
    },
    /// Every subscription on the first connection (`connection_epoch == 1`) is
    /// acknowledged. Data frames of the same epoch may precede it. `orderUpdates` has no
    /// snapshot, so a consumer that placed orders before this event reconciles once with
    /// `openOrders` (and fills) before trusting the stream, exactly as after
    /// [`Self::Reconnected`].
    Ready { connection_epoch: u64 },
    /// Every subscription on a replacement connection is acknowledged. Data frames of the
    /// same epoch may precede it.
    ///
    /// This event does not by itself end the HTTP fallback. `orderUpdates` has no snapshot
    /// (gitbook `websocket/subscriptions`: only time-series data such as user fills get an
    /// `isSnapshot` ack), so cancels, expiries and fills of resting orders during the gap
    /// are never redelivered. After this event the consumer must run one `openOrders`
    /// reconcile and one fills reconcile (`userFillsByTime` from its durable fill
    /// watermark) and may stop the fallback only once both complete.
    Reconnected { connection_epoch: u64 },
    /// Signals upper layers to fall back to [`super::client::HyperliquidInfo`] HTTP `/info` endpoints.
    StreamLost {
        connection_epoch: u64,
        reason: String,
    },
}

/// Configuration for [`HyperliquidPrivateWs`].
#[derive(Debug, Clone)]
pub struct HyperliquidPrivateWsConfig {
    pub endpoint_url: String,
    pub user: String,
    pub coin_filter: HyperliquidCoinFilter,
    pub channels: Vec<HyperliquidPrivateChannel>,
    pub ping_interval: Duration,
    /// Longest silence without any inbound frame before the socket counts as half-open and
    /// is reported `StreamLost`. `None` means twice `ping_interval`, so one unanswered ping
    /// is tolerated; detection cannot be disabled. Must exceed `ping_interval`.
    pub stale_timeout: Option<Duration>,
    /// Longest wait for every `subscriptionResponse` after subscribing.
    pub subscribe_ack_timeout: Duration,
    /// Shared reconnect policy. Hyperliquid allows 30 new WS connections per minute per IP,
    /// shared with every other client on the host.
    pub reconnect_backoff: ReconnectBackoff,
    /// Fill identities remembered across reconnects (see [`DEFAULT_HL_FILL_DEDUP_CAPACITY`]).
    /// Must exceed the number of fills one reconnect snapshot can repeat.
    pub fill_dedup_capacity: usize,
    pub event_channel_capacity: usize,
    pub command_channel_capacity: usize,
    pub auto_reconnect: bool,
}

impl HyperliquidPrivateWsConfig {
    pub fn new(endpoint_url: impl Into<String>, user: &str) -> Result<Self> {
        validate_hex(user, 20)?;
        Ok(Self {
            endpoint_url: endpoint_url.into(),
            user: user.to_ascii_lowercase(),
            coin_filter: HyperliquidCoinFilter::All,
            channels: vec![
                HyperliquidPrivateChannel::OrderUpdates,
                HyperliquidPrivateChannel::UserFills,
            ],
            ping_interval: DEFAULT_HL_IDLE_PING_INTERVAL,
            stale_timeout: None,
            subscribe_ack_timeout: DEFAULT_HL_SUBSCRIBE_ACK_TIMEOUT,
            reconnect_backoff: ReconnectBackoff::new(),
            fill_dedup_capacity: DEFAULT_HL_FILL_DEDUP_CAPACITY,
            event_channel_capacity: 1024,
            command_channel_capacity: 64,
            auto_reconnect: true,
        })
    }

    pub fn for_network(network: Network, user: &str) -> Result<Self> {
        Self::new(hyperliquid_ws_url(network), user)
    }

    /// Forward only one HIP-3 dex. `prefix` must be a namespace ending in `:` (`"xyz:"`).
    pub fn with_coin_prefix(mut self, prefix: impl Into<String>) -> Result<Self> {
        self.coin_filter = HyperliquidCoinFilter::dex_prefix(prefix)?;
        Ok(self)
    }

    /// Forward only native Core coins, excluding every `dex:`-prefixed coin.
    pub fn with_core_only(mut self) -> Self {
        self.coin_filter = HyperliquidCoinFilter::CoreOnly;
        self
    }

    fn effective_stale_timeout(&self) -> Duration {
        self.stale_timeout
            .unwrap_or_else(|| self.ping_interval.saturating_mul(2))
    }
}

/// Lock-free counters for Hyperliquid private WS health observability.
#[derive(Debug, Default)]
pub struct HyperliquidPrivateWsMetrics {
    pub connection_epoch: AtomicU64,
    pub reconnect_count: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub pings_sent: AtomicU64,
    /// Fills dropped because this client already forwarded them (reconnect snapshot repeats).
    pub duplicate_fills_dropped: AtomicU64,
}

#[derive(Debug)]
enum PrivateWsCmd {
    Shutdown,
}

/// Handle to a running [`HyperliquidPrivateWs`] event-driven subscriber task.
///
/// The worker stops on [`Self::shutdown`], when this handle is dropped, or when the event
/// receiver is dropped; it never reconnects for a consumer that is gone.
pub struct HyperliquidPrivateWs {
    cmd_tx: mpsc::Sender<PrivateWsCmd>,
    metrics: Arc<HyperliquidPrivateWsMetrics>,
    worker: Option<JoinHandle<()>>,
}

impl HyperliquidPrivateWs {
    pub fn spawn(
        cfg: HyperliquidPrivateWsConfig,
    ) -> Result<(Self, mpsc::Receiver<HyperliquidPrivateWsEvent>)> {
        ensure!(!cfg.channels.is_empty(), "at least one channel required");
        ensure!(
            cfg.channels.iter().collect::<HashSet<_>>().len() == cfg.channels.len(),
            "channels must not repeat"
        );
        ensure!(!cfg.ping_interval.is_zero(), "ping_interval must be > 0");
        ensure!(
            cfg.effective_stale_timeout() > cfg.ping_interval,
            "stale_timeout must exceed ping_interval so a ping can be answered"
        );
        ensure!(
            !cfg.subscribe_ack_timeout.is_zero(),
            "subscribe_ack_timeout must be > 0"
        );
        ensure!(
            cfg.fill_dedup_capacity > 0,
            "fill_dedup_capacity must be > 0"
        );
        cfg.coin_filter.validate()?;
        validate_hex(&cfg.user, 20)?;
        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.command_channel_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(1));
        let metrics = Arc::new(HyperliquidPrivateWsMetrics::default());
        let metrics_clone = Arc::clone(&metrics);
        let worker = tokio::spawn(run_private_ws_loop(cfg, cmd_rx, event_tx, metrics_clone));
        Ok((
            Self {
                cmd_tx,
                metrics,
                worker: Some(worker),
            },
            event_rx,
        ))
    }

    pub fn metrics(&self) -> &HyperliquidPrivateWsMetrics {
        &self.metrics
    }

    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(PrivateWsCmd::Shutdown).await;
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for HyperliquidPrivateWs {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.cmd_tx.try_send(PrivateWsCmd::Shutdown);
            drop(worker);
        }
    }
}

#[derive(Serialize)]
struct SubscribeEnvelope<'a> {
    method: &'static str,
    subscription: SubscriptionSpec<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionSpec<'a> {
    #[serde(rename = "type")]
    sub_type: &'static str,
    user: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    aggregate_by_time: Option<bool>,
}

pub fn build_subscribe_messages(cfg: &HyperliquidPrivateWsConfig) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(cfg.channels.len());
    for &ch in &cfg.channels {
        let spec = match ch {
            HyperliquidPrivateChannel::OrderUpdates => SubscriptionSpec {
                sub_type: ch.as_str(),
                user: &cfg.user,
                aggregate_by_time: None,
            },
            HyperliquidPrivateChannel::UserFills => SubscriptionSpec {
                sub_type: ch.as_str(),
                user: &cfg.user,
                aggregate_by_time: Some(false),
            },
        };
        out.push(serde_json::to_string(&SubscribeEnvelope {
            method: "subscribe",
            subscription: spec,
        })?);
    }
    Ok(out)
}

/// Bounded memory of forwarded fills, kept across reconnects.
///
/// On (re)subscribe, Hyperliquid's "subscription ack provides a snapshot of previous data
/// for time series data (e.g. user fills)", tagged `isSnapshot: true`, which "can be ignored
/// if previous data was already processed". A reconnect therefore repeats fills this client
/// already forwarded. The key is `(tid, oid)`: `tid` identifies the trade and `oid` keeps
/// both legs of a self-match distinct. Eviction is FIFO, so a repeat older than `capacity`
/// forwarded fills is forwarded again; consumers must still tolerate rare duplicates. The
/// memory does not survive a process restart, so consumers dedup against their journal.
#[derive(Debug)]
struct FillDedup {
    capacity: usize,
    seen: HashSet<(u64, u64)>,
    order: VecDeque<(u64, u64)>,
}

impl FillDedup {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            seen: HashSet::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
        }
    }

    /// Record `fill`; `false` if it was already forwarded.
    fn insert(&mut self, fill: &UserFill) -> bool {
        let key = (fill.tid, fill.oid);
        if !self.seen.insert(key) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        true
    }
}

/// Why one connection ended.
enum ConnectionEnd {
    Shutdown,
    /// The event receiver is gone; reconnecting would only spend the per-IP connection budget.
    ReceiverDropped,
    Lost {
        reason: String,
        /// Time since every subscription was acknowledged (`0` if never ready).
        uptime: Duration,
    },
}

type HlWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn run_private_ws_loop(
    cfg: HyperliquidPrivateWsConfig,
    mut cmd_rx: mpsc::Receiver<PrivateWsCmd>,
    event_tx: mpsc::Sender<HyperliquidPrivateWsEvent>,
    metrics: Arc<HyperliquidPrivateWsMetrics>,
) {
    let mut backoff = cfg.reconnect_backoff.clone();
    let mut fills_seen = FillDedup::new(cfg.fill_dedup_capacity);
    let mut epoch: u64 = 0;

    loop {
        epoch += 1;
        metrics.connection_epoch.store(epoch, Ordering::Relaxed);

        let end = run_connection(
            &cfg,
            epoch,
            &mut cmd_rx,
            &event_tx,
            &metrics,
            &mut fills_seen,
        )
        .await;
        let (reason, uptime) = match end {
            ConnectionEnd::Shutdown | ConnectionEnd::ReceiverDropped => break,
            ConnectionEnd::Lost { reason, uptime } => (reason, uptime),
        };

        metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
        if event_tx
            .send(HyperliquidPrivateWsEvent::StreamLost {
                connection_epoch: epoch,
                reason,
            })
            .await
            .is_err()
        {
            break;
        }
        if !cfg.auto_reconnect {
            break;
        }

        // Only a connection that stayed ready for `stable_after` forgives past failures, so
        // a server that accepts and then drops every connection still backs off.
        if uptime >= backoff.stable_after() {
            backoff.reset();
        }
        let delay = backoff.next_delay();
        tokio::select! {
            biased;
            _ = cmd_rx.recv() => break,
            _ = event_tx.closed() => break,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// Close without waiting on a peer that may never answer.
async fn close_quietly(ws: &mut HlWsStream) {
    let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
}

/// How one connection's inner loop exited, before uptime is attached.
enum Exit {
    Shutdown,
    ReceiverDropped,
    Lost(String),
}

async fn run_connection(
    cfg: &HyperliquidPrivateWsConfig,
    epoch: u64,
    cmd_rx: &mut mpsc::Receiver<PrivateWsCmd>,
    event_tx: &mpsc::Sender<HyperliquidPrivateWsEvent>,
    metrics: &HyperliquidPrivateWsMetrics,
    fills_seen: &mut FillDedup,
) -> ConnectionEnd {
    let lost = |reason: String| ConnectionEnd::Lost {
        reason,
        uptime: Duration::ZERO,
    };

    // The TCP/TLS/WS handshake is bounded by the same budget as the subscription acks.
    let connect = tokio::time::timeout(
        cfg.subscribe_ack_timeout,
        connect_async_with_config(&cfg.endpoint_url, None, true),
    );
    let mut ws = tokio::select! {
        biased;
        _ = cmd_rx.recv() => return ConnectionEnd::Shutdown,
        _ = event_tx.closed() => return ConnectionEnd::ReceiverDropped,
        res = connect => match res {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(err)) => return lost(format!("WS connect failed: {err}")),
            Err(_) => return lost(format!(
                "WS connect timed out after {:?}",
                cfg.subscribe_ack_timeout
            )),
        },
    };

    let subs = match build_subscribe_messages(cfg) {
        Ok(s) => s,
        Err(err) => return lost(format!("subscribe serialization error: {err}")),
    };
    for sub in subs {
        if let Err(err) = ws.send(Message::Text(sub.into())).await {
            return lost(format!("subscribe send failed: {err}"));
        }
    }

    // The stream is ready only once every subscription is acknowledged; until then a
    // consumer on the HTTP fallback must not trust this connection.
    let mut pending_acks = cfg.channels.clone();
    let mut ready_at: Option<Instant> = None;
    let ack_deadline = tokio::time::sleep(cfg.subscribe_ack_timeout);
    tokio::pin!(ack_deadline);

    let stale_timeout = cfg.effective_stale_timeout();
    let idle_ping_sleep = tokio::time::sleep(cfg.ping_interval);
    tokio::pin!(idle_ping_sleep);
    let stale_sleep = tokio::time::sleep(stale_timeout);
    tokio::pin!(stale_sleep);

    let exit = loop {
        tokio::select! {
            biased;

            _ = cmd_rx.recv() => {
                close_quietly(&mut ws).await;
                break Exit::Shutdown;
            }

            _ = event_tx.closed() => {
                close_quietly(&mut ws).await;
                break Exit::ReceiverDropped;
            }

            msg_opt = ws.next() => {
                // Any inbound frame proves the socket is alive.
                let now = Instant::now();
                idle_ping_sleep.as_mut().reset(now + cfg.ping_interval);
                stale_sleep.as_mut().reset(now + stale_timeout);
                match msg_opt {
                    Some(Ok(Message::Text(text))) => {
                        match handle_private_frame(text.as_str(), epoch, cfg, event_tx, fills_seen, metrics).await {
                            Ok(FrameEffect::Continue) => {}
                            Ok(FrameEffect::Acked(channel)) => {
                                pending_acks.retain(|c| *c != channel);
                                if pending_acks.is_empty() && ready_at.is_none() {
                                    ready_at = Some(Instant::now());
                                    let ready = if epoch > 1 {
                                        metrics.reconnect_count.fetch_add(1, Ordering::Relaxed);
                                        HyperliquidPrivateWsEvent::Reconnected {
                                            connection_epoch: epoch,
                                        }
                                    } else {
                                        HyperliquidPrivateWsEvent::Ready {
                                            connection_epoch: epoch,
                                        }
                                    };
                                    if event_tx.send(ready).await.is_err() {
                                        break Exit::ReceiverDropped;
                                    }
                                }
                            }
                            Ok(FrameEffect::Lost(reason)) => break Exit::Lost(reason),
                            Ok(FrameEffect::ReceiverDropped) => break Exit::ReceiverDropped,
                            Err(err) => break Exit::Lost(format!("private frame parse error: {err}")),
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws.send(Message::Pong(payload)).await {
                            break Exit::Lost(format!("pong write failed: {err}"));
                        }
                    }
                    Some(Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        break Exit::Lost(format!(
                            "remote close: {}",
                            frame.map(|f| f.reason.to_string()).unwrap_or_else(|| "no reason".to_owned())
                        ));
                    }
                    None => break Exit::Lost("unexpected private WS EOF".to_owned()),
                    Some(Err(err)) => break Exit::Lost(format!("private WS read error: {err}")),
                }
            }

            _ = &mut ack_deadline, if ready_at.is_none() => {
                close_quietly(&mut ws).await;
                let pending: Vec<&str> = pending_acks.iter().map(|c| c.as_str()).collect();
                break Exit::Lost(format!(
                    "subscriptionResponse not received within {:?} for {pending:?}",
                    cfg.subscribe_ack_timeout
                ));
            }

            // Half-open socket: writes still succeed but nothing arrives, not even the
            // `{"channel":"pong"}` answer to our ping. Drop it rather than close politely.
            _ = &mut stale_sleep => {
                break Exit::Lost(format!(
                    "no inbound frame for {stale_timeout:?} (pong missing); treating socket as half-open"
                ));
            }

            _ = &mut idle_ping_sleep => {
                if let Err(err) = ws.send(Message::Text(r#"{"method":"ping"}"#.into())).await {
                    break Exit::Lost(format!("idle ping send failed: {err}"));
                }
                metrics.pings_sent.fetch_add(1, Ordering::Relaxed);
                idle_ping_sleep.as_mut().reset(Instant::now() + cfg.ping_interval);
            }
        }
    };

    match exit {
        Exit::Shutdown => ConnectionEnd::Shutdown,
        Exit::ReceiverDropped => ConnectionEnd::ReceiverDropped,
        Exit::Lost(reason) => ConnectionEnd::Lost {
            reason,
            uptime: ready_at.map_or(Duration::ZERO, |t| t.elapsed()),
        },
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserFillsPayload {
    #[serde(default)]
    is_snapshot: Option<bool>,
    #[serde(default)]
    user: Option<String>,
    fills: Vec<UserFill>,
}

/// Result of handling one text frame.
#[derive(Debug, PartialEq, Eq)]
enum FrameEffect {
    Continue,
    /// `subscriptionResponse` for this user's subscription on `channel`.
    Acked(HyperliquidPrivateChannel),
    Lost(String),
    ReceiverDropped,
}

fn subscription_ack_channel(
    val: &serde_json::Value,
    cfg: &HyperliquidPrivateWsConfig,
) -> Option<HyperliquidPrivateChannel> {
    let data = val.get("data")?;
    if data
        .get("method")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m != "subscribe")
    {
        return None;
    }
    let sub = data.get("subscription")?;
    if sub
        .get("user")
        .and_then(|v| v.as_str())
        .is_some_and(|u| !u.eq_ignore_ascii_case(&cfg.user))
    {
        return None;
    }
    let channel = match sub.get("type").and_then(|v| v.as_str())? {
        "orderUpdates" => HyperliquidPrivateChannel::OrderUpdates,
        "userFills" => HyperliquidPrivateChannel::UserFills,
        _ => return None,
    };
    cfg.channels.contains(&channel).then_some(channel)
}

async fn handle_private_frame(
    raw: &str,
    epoch: u64,
    cfg: &HyperliquidPrivateWsConfig,
    event_tx: &mpsc::Sender<HyperliquidPrivateWsEvent>,
    fills_seen: &mut FillDedup,
    metrics: &HyperliquidPrivateWsMetrics,
) -> Result<FrameEffect> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("invalid JSON in Hyperliquid private WS frame")?;
    let channel = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");

    let event = match channel {
        "subscriptionResponse" => {
            return Ok(subscription_ack_channel(&val, cfg)
                .map_or(FrameEffect::Continue, FrameEffect::Acked));
        }
        "error" => {
            let reason = val
                .get("data")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
                })
                .unwrap_or_else(|| "Hyperliquid WS error frame".to_owned());
            return Ok(FrameEffect::Lost(reason));
        }
        "orderUpdates" => {
            let top_snapshot = val.get("isSnapshot").and_then(|v| v.as_bool());
            let data = val
                .get("data")
                .ok_or_else(|| anyhow!("missing orderUpdates data"))?;
            let (is_snapshot, mut orders) = if data.is_array() {
                let parsed: Vec<LocatedOrder> =
                    serde_json::from_value(data.clone()).context("invalid orderUpdates array")?;
                (top_snapshot.unwrap_or(false), parsed)
            } else if data.is_object() {
                let data_snapshot = data.get("isSnapshot").and_then(|v| v.as_bool());
                let raw_orders = data
                    .get("orders")
                    .ok_or_else(|| anyhow!("missing orders in orderUpdates object"))?;
                let parsed: Vec<LocatedOrder> = serde_json::from_value(raw_orders.clone())
                    .context("invalid orderUpdates orders list")?;
                (top_snapshot.or(data_snapshot).unwrap_or(false), parsed)
            } else {
                anyhow::bail!("unexpected orderUpdates data shape");
            };

            orders.retain(|o| cfg.coin_filter.matches(&o.order.coin));
            if !is_snapshot && orders.is_empty() {
                return Ok(FrameEffect::Continue);
            }
            HyperliquidPrivateWsEvent::OrderUpdate {
                connection_epoch: epoch,
                is_snapshot,
                orders,
            }
        }
        "userFills" => {
            let top_snapshot = val.get("isSnapshot").and_then(|v| v.as_bool());
            let data = val
                .get("data")
                .ok_or_else(|| anyhow!("missing userFills data"))?;
            let (is_snapshot, mut fills) = if data.is_array() {
                let parsed: Vec<UserFill> =
                    serde_json::from_value(data.clone()).context("invalid userFills array")?;
                (top_snapshot.unwrap_or(false), parsed)
            } else {
                let parsed: UserFillsPayload =
                    serde_json::from_value(data.clone()).context("invalid userFills payload")?;
                if let Some(user) = &parsed.user {
                    ensure!(
                        user.eq_ignore_ascii_case(&cfg.user),
                        "Hyperliquid userFills user mismatch"
                    );
                }
                (
                    top_snapshot.or(parsed.is_snapshot).unwrap_or(false),
                    parsed.fills,
                )
            };

            fills.retain(|f| cfg.coin_filter.matches(&f.coin));
            let before = fills.len();
            fills.retain(|f| fills_seen.insert(f));
            let dropped = before - fills.len();
            if dropped > 0 {
                metrics
                    .duplicate_fills_dropped
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
            if !is_snapshot && fills.is_empty() {
                return Ok(FrameEffect::Continue);
            }
            HyperliquidPrivateWsEvent::UserFills {
                connection_epoch: epoch,
                is_snapshot,
                fills,
            }
        }
        _ => return Ok(FrameEffect::Continue),
    };

    Ok(if event_tx.send(event).await.is_ok() {
        FrameEffect::Continue
    } else {
        FrameEffect::ReceiverDropped
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::client::HyperliquidInfo;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    const SYNTH_USER: &str = "0x11111111111111111111111111111111111111Ab";

    type ServerWs = WebSocketStream<TcpStream>;

    fn fast_backoff() -> ReconnectBackoff {
        ReconnectBackoff::with_limits(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_secs(60),
        )
    }

    /// Read `n` subscribe frames and answer each with the documented `subscriptionResponse`.
    async fn ack_subscriptions(ws: &mut ServerWs, n: usize) {
        for _ in 0..n {
            let Some(Ok(Message::Text(txt))) = ws.next().await else {
                panic!("expected subscribe");
            };
            let sub: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
            assert_eq!(sub["method"], "subscribe");
            let ack = json!({ "channel": "subscriptionResponse", "data": sub });
            ws.send(Message::Text(ack.to_string().into()))
                .await
                .unwrap();
        }
    }

    async fn next_event(
        rx: &mut mpsc::Receiver<HyperliquidPrivateWsEvent>,
    ) -> HyperliquidPrivateWsEvent {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("event timeout")
            .expect("event channel closed")
    }

    #[test]
    fn subscribe_frames_match_official_schema_and_45s_default_idle_ping() {
        let cfg = HyperliquidPrivateWsConfig::for_network(Network::Mainnet, SYNTH_USER).unwrap();
        assert_eq!(cfg.endpoint_url, "wss://api.hyperliquid.xyz/ws");
        assert_eq!(cfg.ping_interval, Duration::from_secs(45));
        assert_eq!(cfg.user, SYNTH_USER.to_ascii_lowercase());

        let subs = build_subscribe_messages(&cfg).unwrap();
        assert_eq!(subs.len(), 2);
        let sub0: serde_json::Value = serde_json::from_str(&subs[0]).unwrap();
        assert_eq!(
            sub0,
            json!({
                "method": "subscribe",
                "subscription": {
                    "type": "orderUpdates",
                    "user": SYNTH_USER.to_ascii_lowercase()
                }
            })
        );
        let sub1: serde_json::Value = serde_json::from_str(&subs[1]).unwrap();
        assert_eq!(
            sub1,
            json!({
                "method": "subscribe",
                "subscription": {
                    "type": "userFills",
                    "user": SYNTH_USER.to_ascii_lowercase(),
                    "aggregateByTime": false
                }
            })
        );
    }

    #[tokio::test]
    async fn filters_core_tradexyz_entropy_distinguishes_snapshots_and_pings_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ping_seen = Arc::new(AtomicUsize::new(0));
        let ping_srv = Arc::clone(&ping_seen);

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            // Read both subscribe frames.
            for _ in 0..2 {
                let Some(Ok(Message::Text(txt))) = ws.next().await else {
                    panic!("expected subscribe");
                };
                let sub: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                assert_eq!(sub["method"], "subscribe");
                let ack = json!({
                    "channel": "subscriptionResponse",
                    "data": sub
                });
                ws.send(Message::Text(ack.to_string().into()))
                    .await
                    .unwrap();
            }

            // Initial userFills snapshot with BTC (Core), xyz:NVDA (TradeXYZ), io:BTC (Entropy).
            let fills_snap = json!({
                "channel": "userFills",
                "data": {
                    "isSnapshot": true,
                    "user": SYNTH_USER.to_ascii_lowercase(),
                    "fills": [
                        {
                            "coin": "BTC", "px": "95000", "sz": "0.1", "side": "B",
                            "time": 1700000000000_u64, "oid": 1, "tid": 11, "fee": "0.5"
                        },
                        {
                            "coin": "xyz:NVDA", "px": "130.5", "sz": "2.0", "side": "A",
                            "time": 1700000000001_u64, "oid": 2, "tid": 12, "fee": "0.2"
                        },
                        {
                            "coin": "io:BTC", "px": "95005", "sz": "0.05", "side": "B",
                            "time": 1700000000002_u64, "oid": 3, "tid": 13, "fee": "0.1"
                        }
                    ]
                }
            });
            ws.send(Message::Text(fills_snap.to_string().into()))
                .await
                .unwrap();

            // Real-time orderUpdates across Core + TradeXYZ + Entropy.
            let order_upd = json!({
                "channel": "orderUpdates",
                "data": [
                    {
                        "order": {
                            "coin": "BTC", "side": "B", "limitPx": "94900", "sz": "0.1",
                            "oid": 10, "timestamp": 1700000001000_u64
                        },
                        "status": "open",
                        "statusTimestamp": 1700000001001_u64
                    },
                    {
                        "order": {
                            "coin": "xyz:NVDA", "side": "A", "limitPx": "131.0", "sz": "1.0",
                            "oid": 11, "timestamp": 1700000001002_u64
                        },
                        "status": "open",
                        "statusTimestamp": 1700000001003_u64
                    },
                    {
                        "order": {
                            "coin": "io:BTC", "side": "B", "limitPx": "94950", "sz": "0.2",
                            "oid": 12, "timestamp": 1700000001004_u64
                        },
                        "status": "filled",
                        "statusTimestamp": 1700000001005_u64
                    }
                ]
            });
            ws.send(Message::Text(order_upd.to_string().into()))
                .await
                .unwrap();

            // Wait for idle ping frame from client and reply pong.
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                if v["method"] == "ping" {
                    ping_srv.fetch_add(1, Ordering::Relaxed);
                    ws.send(Message::Text(r#"{"channel":"pong"}"#.into()))
                        .await
                        .unwrap();
                }
            }

            // Real-time fill update (isSnapshot: false) for xyz:NVDA.
            let live_fill = json!({
                "channel": "userFills",
                "data": {
                    "isSnapshot": false,
                    "user": SYNTH_USER.to_ascii_lowercase(),
                    "fills": [{
                        "coin": "xyz:NVDA", "px": "131.0", "sz": "1.0", "side": "A",
                        "time": 1700000002000_u64, "oid": 11, "tid": 14, "fee": "0.05"
                    }]
                }
            });
            ws.send(Message::Text(live_fill.to_string().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER)
            .unwrap()
            .with_coin_prefix("xyz:")
            .unwrap();
        cfg.ping_interval = Duration::from_millis(40);
        cfg.auto_reconnect = false;

        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

        // Both acks precede any data here, so first-connection readiness comes first.
        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::Ready {
                connection_epoch: 1
            }
        ));
        let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev1 {
            HyperliquidPrivateWsEvent::UserFills {
                is_snapshot, fills, ..
            } => {
                assert!(is_snapshot);
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].coin, "xyz:NVDA");
            }
            other => panic!("expected UserFills snapshot, got {other:?}"),
        }

        let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev2 {
            HyperliquidPrivateWsEvent::OrderUpdate {
                is_snapshot,
                orders,
                ..
            } => {
                assert!(!is_snapshot);
                assert_eq!(orders.len(), 1);
                assert_eq!(orders[0].order.coin, "xyz:NVDA");
            }
            other => panic!("expected OrderUpdate, got {other:?}"),
        }

        let ev3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev3 {
            HyperliquidPrivateWsEvent::UserFills {
                is_snapshot, fills, ..
            } => {
                assert!(!is_snapshot);
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].tid, 14);
            }
            other => panic!("expected live UserFills, got {other:?}"),
        }

        assert!(ping_seen.load(Ordering::Relaxed) >= 1);
        assert!(client.metrics().pings_sent.load(Ordering::Relaxed) >= 1);

        client.shutdown().await;
        srv.abort();
    }

    #[tokio::test]
    async fn entropy_prefix_filter_selects_io_coins_only() {
        let mut cfg = HyperliquidPrivateWsConfig::for_network(Network::Testnet, SYNTH_USER)
            .unwrap()
            .with_coin_prefix("io:")
            .unwrap();
        cfg.auto_reconnect = false;
        let (tx, mut rx) = mpsc::channel(8);

        let frame = json!({
            "channel": "orderUpdates",
            "data": [
                {
                    "order": { "coin": "BTC", "side": "B", "limitPx": "95000", "sz": "1", "oid": 1, "timestamp": 1 },
                    "status": "open", "statusTimestamp": 2
                },
                {
                    "order": { "coin": "xyz:NVDA", "side": "B", "limitPx": "130", "sz": "1", "oid": 2, "timestamp": 1 },
                    "status": "open", "statusTimestamp": 2
                },
                {
                    "order": { "coin": "io:BTC", "side": "A", "limitPx": "95100", "sz": "0.5", "oid": 3, "timestamp": 1 },
                    "status": "open", "statusTimestamp": 2
                }
            ]
        })
        .to_string();

        let mut seen = FillDedup::new(16);
        let metrics = HyperliquidPrivateWsMetrics::default();
        assert_eq!(
            handle_private_frame(&frame, 1, &cfg, &tx, &mut seen, &metrics)
                .await
                .unwrap(),
            FrameEffect::Continue
        );
        match rx.try_recv().unwrap() {
            HyperliquidPrivateWsEvent::OrderUpdate { orders, .. } => {
                assert_eq!(orders.len(), 1);
                assert_eq!(orders[0].order.coin, "io:BTC");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnect_emits_stream_lost_for_http_info_fallback_and_reconnects() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let ws_srv = tokio::spawn(async move {
            // Epoch 1: accept, read subs, immediately close to simulate stream drop.
            let (s1, _) = ws_listener.accept().await.unwrap();
            let mut ws1 = accept_async(s1).await.unwrap();
            let _ = ws1.next().await;
            let _ = ws1.next().await;
            let _ = ws1.close(None).await;
            drop(ws1);

            // Epoch 2: accept reconnect, ack subs, send snapshot.
            let (s2, _) = ws_listener.accept().await.unwrap();
            let mut ws2 = accept_async(s2).await.unwrap();
            ack_subscriptions(&mut ws2, 2).await;
            let snap = json!({
                "channel": "userFills",
                "data": {
                    "isSnapshot": true,
                    "user": SYNTH_USER.to_ascii_lowercase(),
                    "fills": []
                }
            });
            ws2.send(Message::Text(snap.to_string().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        // Mock HTTP /info server for fallback verification.
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv = tokio::spawn(async move {
            let (mut sock, _) = http_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut len = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                } else if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            assert_eq!(body["type"], "openOrders");
            assert_eq!(body["dex"], "io");

            let resp = json!([{
                "coin": "io:BTC",
                "side": "B",
                "limitPx": "95000",
                "sz": "0.1",
                "oid": 42,
                "timestamp": 1700000000000_u64
            }])
            .to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        });

        let mut cfg =
            HyperliquidPrivateWsConfig::new(format!("ws://{ws_addr}"), SYNTH_USER).unwrap();
        cfg.reconnect_backoff = fast_backoff();
        let info = HyperliquidInfo::new(Network::Testnet)
            .unwrap()
            .with_test_url(format!("http://{http_addr}"));

        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

        let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev1,
            HyperliquidPrivateWsEvent::StreamLost {
                connection_epoch: 1,
                ..
            }
        ));

        // Caller falls back to HyperliquidInfo HTTP /info upon receiving StreamLost.
        let fallback_orders = info.open_orders_for_dex(SYNTH_USER, "io").await.unwrap();
        assert_eq!(fallback_orders.len(), 1);
        assert_eq!(fallback_orders[0].coin, "io:BTC");

        let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev2,
            HyperliquidPrivateWsEvent::Reconnected {
                connection_epoch: 2
            }
        ));

        let ev3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev3,
            HyperliquidPrivateWsEvent::UserFills {
                connection_epoch: 2,
                is_snapshot: true,
                ..
            }
        ));

        client.shutdown().await;
        ws_srv.abort();
        http_srv.abort();
    }

    fn fill_json(coin: &str, oid: u64, tid: u64) -> serde_json::Value {
        json!({
            "coin": coin, "px": "95000", "sz": "0.1", "side": "B",
            "time": 1_700_000_000_000_u64 + tid, "oid": oid, "tid": tid, "fee": "0.5"
        })
    }

    fn fills_frame(is_snapshot: bool, fills: Vec<serde_json::Value>) -> String {
        json!({
            "channel": "userFills",
            "data": {
                "isSnapshot": is_snapshot,
                "user": SYNTH_USER.to_ascii_lowercase(),
                "fills": fills
            }
        })
        .to_string()
    }

    #[tokio::test]
    async fn missing_pong_is_half_open_stream_lost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pings = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings);
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            ack_subscriptions(&mut ws, 2).await;
            // Half-open peer: read client frames but never answer `{"method":"ping"}`.
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg
                    && txt.as_str().contains("\"ping\"")
                {
                    pings_srv.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.ping_interval = Duration::from_millis(30);
        cfg.auto_reconnect = false;
        assert_eq!(cfg.effective_stale_timeout(), Duration::from_millis(60));
        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::Ready {
                connection_epoch: 1
            }
        ));
        match next_event(&mut rx).await {
            HyperliquidPrivateWsEvent::StreamLost {
                connection_epoch: 1,
                reason,
            } => assert!(reason.contains("half-open"), "{reason}"),
            other => panic!("expected half-open StreamLost, got {other:?}"),
        }
        assert!(client.metrics().pings_sent.load(Ordering::Relaxed) >= 1);
        assert_eq!(
            client.metrics().stream_lost_count.load(Ordering::Relaxed),
            1
        );
        client.shutdown().await;
        srv.abort();
        assert!(pings.load(Ordering::Relaxed) >= 1);
    }

    #[tokio::test]
    async fn missing_subscription_ack_times_out_as_stream_lost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let _ = ws.next().await;
            // Ack only `orderUpdates`; `userFills` never confirms.
            let ack = json!({
                "channel": "subscriptionResponse",
                "data": { "method": "subscribe", "subscription": {
                    "type": "orderUpdates", "user": SYNTH_USER.to_ascii_lowercase()
                }}
            });
            ws.send(Message::Text(ack.to_string().into()))
                .await
                .unwrap();
            while ws.next().await.is_some() {}
        });

        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.subscribe_ack_timeout = Duration::from_millis(100);
        cfg.auto_reconnect = false;
        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();
        // Only one of two acks arrived: no `Ready` before the ack timeout.
        match next_event(&mut rx).await {
            HyperliquidPrivateWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("subscriptionResponse"), "{reason}");
                assert!(reason.contains("userFills"), "{reason}");
            }
            other => panic!("expected ack-timeout StreamLost, got {other:?}"),
        }
        client.shutdown().await;
        srv.abort();
    }

    #[tokio::test]
    async fn reconnect_waits_for_all_acks_and_drops_repeated_snapshot_tids() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let second_ack_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_srv = Arc::clone(&second_ack_sent);

        let srv = tokio::spawn(async move {
            // Epoch 1: snapshot (tid 11, 12), then live tid 13, then drop.
            let (s1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_async(s1).await.unwrap();
            ack_subscriptions(&mut ws1, 2).await;
            let snap = fills_frame(true, vec![fill_json("BTC", 1, 11), fill_json("BTC", 2, 12)]);
            ws1.send(Message::Text(snap.into())).await.unwrap();
            let live = fills_frame(false, vec![fill_json("BTC", 3, 13)]);
            ws1.send(Message::Text(live.into())).await.unwrap();
            let _ = ws1.close(None).await;
            drop(ws1);

            // Epoch 2: acks arrive one at a time with a gap; the snapshot repeats 11..=13.
            let (s2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_async(s2).await.unwrap();
            let mut subs = Vec::new();
            for _ in 0..2 {
                let Some(Ok(Message::Text(txt))) = ws2.next().await else {
                    panic!("expected subscribe");
                };
                subs.push(serde_json::from_str::<serde_json::Value>(txt.as_str()).unwrap());
            }
            let ack0 = json!({ "channel": "subscriptionResponse", "data": subs[0] });
            ws2.send(Message::Text(ack0.to_string().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            flag_srv.store(true, Ordering::SeqCst);
            let ack1 = json!({ "channel": "subscriptionResponse", "data": subs[1] });
            ws2.send(Message::Text(ack1.to_string().into()))
                .await
                .unwrap();
            let snap2 = fills_frame(
                true,
                vec![
                    fill_json("BTC", 1, 11),
                    fill_json("BTC", 2, 12),
                    fill_json("BTC", 3, 13),
                    fill_json("BTC", 4, 14),
                ],
            );
            ws2.send(Message::Text(snap2.into())).await.unwrap();
            // A pure repeat on a live push is dropped without an event.
            let repeat = fills_frame(false, vec![fill_json("BTC", 4, 14)]);
            ws2.send(Message::Text(repeat.into())).await.unwrap();
            let fresh = fills_frame(false, vec![fill_json("BTC", 5, 15)]);
            ws2.send(Message::Text(fresh.into())).await.unwrap();
            while ws2.next().await.is_some() {}
        });

        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.reconnect_backoff = fast_backoff();
        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

        let tids = |ev: HyperliquidPrivateWsEvent| match ev {
            HyperliquidPrivateWsEvent::UserFills {
                fills,
                is_snapshot,
                connection_epoch,
            } => (
                connection_epoch,
                is_snapshot,
                fills.iter().map(|f| f.tid).collect::<Vec<_>>(),
            ),
            other => panic!("expected UserFills, got {other:?}"),
        };
        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::Ready {
                connection_epoch: 1
            }
        ));
        assert_eq!(tids(next_event(&mut rx).await), (1, true, vec![11, 12]));
        assert_eq!(tids(next_event(&mut rx).await), (1, false, vec![13]));
        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::StreamLost {
                connection_epoch: 1,
                ..
            }
        ));
        match next_event(&mut rx).await {
            HyperliquidPrivateWsEvent::Reconnected {
                connection_epoch: 2,
            } => assert!(
                second_ack_sent.load(Ordering::SeqCst),
                "Reconnected emitted before every subscriptionResponse"
            ),
            other => panic!("expected Reconnected, got {other:?}"),
        }
        assert_eq!(tids(next_event(&mut rx).await), (2, true, vec![14]));
        assert_eq!(tids(next_event(&mut rx).await), (2, false, vec![15]));
        assert_eq!(
            client
                .metrics()
                .duplicate_fills_dropped
                .load(Ordering::Relaxed),
            4
        );
        assert_eq!(client.metrics().reconnect_count.load(Ordering::Relaxed), 1);
        client.shutdown().await;
        srv.abort();
    }

    /// First connection: data may arrive before the acks, but `Ready` waits for both.
    #[tokio::test]
    async fn first_connection_ready_waits_for_every_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let mut subs = Vec::new();
            for _ in 0..2 {
                let Some(Ok(Message::Text(txt))) = ws.next().await else {
                    panic!("expected subscribe");
                };
                subs.push(serde_json::from_str::<serde_json::Value>(txt.as_str()).unwrap());
            }
            let ack = |sub: &serde_json::Value| {
                Message::Text(
                    json!({ "channel": "subscriptionResponse", "data": sub })
                        .to_string()
                        .into(),
                )
            };
            ws.send(ack(&subs[0])).await.unwrap();
            let snap = fills_frame(true, vec![fill_json("BTC", 1, 21)]);
            ws.send(Message::Text(snap.into())).await.unwrap();
            ws.send(ack(&subs[1])).await.unwrap();
            while ws.next().await.is_some() {}
        });
        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.auto_reconnect = false;
        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();
        match next_event(&mut rx).await {
            HyperliquidPrivateWsEvent::UserFills {
                connection_epoch: 1,
                is_snapshot: true,
                fills,
            } => assert_eq!(fills[0].tid, 21),
            other => panic!("expected the snapshot before readiness, got {other:?}"),
        }
        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::Ready {
                connection_epoch: 1
            }
        ));
        assert_eq!(client.metrics().reconnect_count.load(Ordering::Relaxed), 0);
        client.shutdown().await;
        srv.abort();
    }

    #[test]
    fn fill_dedup_is_bounded_and_keys_on_tid_and_oid() {
        let fill = |oid: u64, tid: u64| -> UserFill {
            serde_json::from_value(fill_json("BTC", oid, tid)).unwrap()
        };
        let mut seen = FillDedup::new(2);
        assert!(seen.insert(&fill(1, 10)));
        assert!(!seen.insert(&fill(1, 10)));
        // Both legs of a self-match share `tid` but not `oid`.
        assert!(seen.insert(&fill(2, 10)));
        assert!(seen.insert(&fill(3, 11)));
        assert_eq!(seen.seen.len(), 2);
        assert_eq!(seen.order.len(), 2);
        // Evicted oldest entry is forwarded again.
        assert!(seen.insert(&fill(1, 10)));
    }

    #[tokio::test]
    async fn core_only_and_dex_prefix_filters_require_namespace_colon() {
        let base = HyperliquidPrivateWsConfig::for_network(Network::Testnet, SYNTH_USER).unwrap();
        assert!(base.clone().with_coin_prefix("xyz").is_err());
        assert!(base.clone().with_coin_prefix("").is_err());
        assert!(base.clone().with_coin_prefix(":").is_err());
        assert!(base.clone().with_coin_prefix("a:b:").is_err());
        let mut bad = base.clone();
        bad.coin_filter = HyperliquidCoinFilter::DexPrefix("io".to_owned());
        assert!(HyperliquidPrivateWs::spawn(bad).is_err());

        let xyz = base.clone().with_coin_prefix("xyz:").unwrap();
        assert!(xyz.coin_filter.matches("xyz:NVDA"));
        assert!(!xyz.coin_filter.matches("xyzz:NVDA"));
        assert!(!xyz.coin_filter.matches("BTC"));

        let core = base.with_core_only();
        let (tx, mut rx) = mpsc::channel(8);
        let mut seen = FillDedup::new(16);
        let metrics = HyperliquidPrivateWsMetrics::default();
        let frame = fills_frame(
            false,
            vec![
                fill_json("BTC", 1, 1),
                fill_json("xyz:NVDA", 2, 2),
                fill_json("io:BTC", 3, 3),
            ],
        );
        assert_eq!(
            handle_private_frame(&frame, 1, &core, &tx, &mut seen, &metrics)
                .await
                .unwrap(),
            FrameEffect::Continue
        );
        match rx.try_recv().unwrap() {
            HyperliquidPrivateWsEvent::UserFills { fills, .. } => {
                assert_eq!(fills.len(), 1);
                assert_eq!(fills[0].coin, "BTC");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        // Filtered-out fills are not remembered, so another filter is unaffected.
        assert!(seen.insert(&serde_json::from_value(fill_json("io:BTC", 3, 3)).unwrap()));

        // Subscription acks for another user or a channel not requested do not count.
        let other_user = json!({ "channel": "subscriptionResponse", "data": {
            "method": "subscribe",
            "subscription": { "type": "userFills", "user": "0x2222222222222222222222222222222222222222" }
        }});
        assert_eq!(subscription_ack_channel(&other_user, &core), None);
        let mut fills_only = core.clone();
        fills_only.channels = vec![HyperliquidPrivateChannel::UserFills];
        let order_ack = json!({ "channel": "subscriptionResponse", "data": {
            "method": "subscribe",
            "subscription": { "type": "orderUpdates", "user": SYNTH_USER.to_ascii_lowercase() }
        }});
        assert_eq!(subscription_ack_channel(&order_ack, &fills_only), None);
    }

    #[tokio::test]
    async fn dropped_event_receiver_stops_worker_without_reconnecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.reconnect_backoff = fast_backoff();
        let (client, rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();

        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        ack_subscriptions(&mut ws, 2).await;
        drop(rx);

        // The worker closes the socket instead of waiting for the next frame.
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match ws.next().await {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "worker kept the socket open");
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "worker reconnected for a dropped receiver"
        );
        assert_eq!(client.metrics().connection_epoch.load(Ordering::Relaxed), 1);
        tokio::time::timeout(Duration::from_secs(1), client.shutdown())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn reconnect_backoff_sleep_observes_shutdown() {
        // Bind and release a port so the connect is refused.
        let addr = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let mut cfg = HyperliquidPrivateWsConfig::new(format!("ws://{addr}"), SYNTH_USER).unwrap();
        cfg.reconnect_backoff = ReconnectBackoff::with_limits(
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        let (client, mut rx) = HyperliquidPrivateWs::spawn(cfg).unwrap();
        assert!(matches!(
            next_event(&mut rx).await,
            HyperliquidPrivateWsEvent::StreamLost {
                connection_epoch: 1,
                ..
            }
        ));
        // The worker is now in a >= 15 s backoff sleep; shutdown must not wait for it.
        tokio::time::timeout(Duration::from_secs(1), client.shutdown())
            .await
            .expect("shutdown blocked by reconnect backoff");
    }
}
