//! Read-only public WebSocket trade stream (`trade/{market_id}`) for Lighter Core and
//! Lighter Robinhood.
//!
//! Zero credentials, zero auth tokens, zero signing, and zero modifications to `feeder/shm/`.
//!
//! Safety invariants:
//! - Self-hosted OS worker thread owning an internal current-thread Tokio runtime so synchronous
//!   consumers (`shm_track03`, `lighter_queue --shadow`) and async runners (`lighter_queue --canary`)
//!   both drain via the exact same strictly non-blocking API.
//! - Normalizes both `"trade:<id>"` and `"trade/<id>"` inbound channels and rejects foreign or
//!   unsubscribed channels fail-closed.
//! - `subscribed/trade` initial history snapshots ONLY seed bounded `trade_id` deduplication and
//!   mark the channel ready — they NEVER emit live [`LighterPublicTrade`] prints.
//! - Skips zero/non-positive price or size rows, missing/non-boolean `is_maker_ask`, mismatched
//!   `market_id` rows, and duplicate `trade_id`s without tearing down healthy sibling prints.
//! - Maps `is_maker_ask == true` -> `is_buy_aggressor = true` (taker bought resting ask) and
//!   `is_maker_ask == false` -> `is_buy_aggressor = false` (taker sold resting bid), matching
//!   AlephTX lakehouse and Bronze replay conventions bit-for-bit.
//! - Rejects an unidentifiable snapshot or conflicting live trade before committing the frame.
//!   Replayed prints are checked before rolling the FIFO. A new print needs a usable block
//!   timestamp. An optional execution timestamp cannot precede the block.
//! - Emits an explicit [`LighterPublicTradeEvent::StreamBarrier`] on disconnect, stale half-open
//!   timeout, subscription ack timeout, protocol error, or bounded-queue lag overflow (forcing a
//!   clean reconnect on lag so consumers never deadlock waiting for `Ready`).

#[path = "public_trades_ws_codec.rs"]
mod codec;

use super::trading::LighterDomain;
use super::valid_market_id;
use super::ws_codec::{LighterWsEndpoint, resolve_lighter_ws_url};
use crate::transport::ReconnectBackoff;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, ensure};
pub use codec::{FrameProtocolError, LighterPublicTradeParser, ParsedTradeFrameMeta};
#[cfg(test)]
pub(crate) use codec::{ParsedTradeFrame, TradeDedup, parse_public_trade_frame};
use futures::{SinkExt, StreamExt};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

const DEFAULT_QUEUE_CAPACITY: usize = 4_096;
const MIN_QUEUE_CAPACITY: usize = 16;
const MAX_SEEN_TRADE_IDS: usize = 16_384;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_STALE_PING_MULTIPLIER: u32 = 3;
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Configuration for a read-only [`LighterPublicTradeStream`].
#[derive(Debug, Clone)]
pub struct LighterPublicTradeStreamConfig {
    pub endpoint_url: String,
    pub market_ids: Vec<i64>,
    pub queue_capacity: usize,
    pub connect_timeout: Duration,
    pub subscription_timeout: Duration,
    pub ping_interval: Duration,
    pub stale_timeout: Option<Duration>,
    pub reconnect_backoff: ReconnectBackoff,
}

impl LighterPublicTradeStreamConfig {
    /// Build a stream config for an official [`LighterDomain`] or optional explicit WS override.
    pub fn for_domain(
        domain: LighterDomain,
        explicit_ws_url: Option<&str>,
        market_ids: Vec<i64>,
    ) -> Result<Self> {
        let endpoint_url = resolve_lighter_ws_url(domain, explicit_ws_url)?;
        Ok(Self {
            endpoint_url,
            market_ids,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            subscription_timeout: DEFAULT_SUBSCRIPTION_TIMEOUT,
            ping_interval: DEFAULT_PING_INTERVAL,
            stale_timeout: None,
            reconnect_backoff: ReconnectBackoff::new(),
        })
    }

    pub fn effective_stale_timeout(&self) -> Duration {
        self.stale_timeout.unwrap_or_else(|| {
            self.ping_interval
                .saturating_mul(DEFAULT_STALE_PING_MULTIPLIER)
        })
    }

    pub fn validate(&self) -> Result<BTreeSet<i64>> {
        let _ = LighterWsEndpoint::explicit(&self.endpoint_url)?;
        ensure!(
            !self.market_ids.is_empty(),
            "LighterPublicTradeStream requires at least one market_id"
        );
        let mut unique = BTreeSet::new();
        for &id in &self.market_ids {
            ensure!(
                valid_market_id(id),
                "invalid Lighter market_id {id} for public trade stream"
            );
            unique.insert(id);
        }
        ensure!(
            self.queue_capacity >= MIN_QUEUE_CAPACITY,
            "queue_capacity ({}) must be >= {MIN_QUEUE_CAPACITY}",
            self.queue_capacity
        );
        ensure!(
            !self.connect_timeout.is_zero(),
            "connect_timeout must be > 0"
        );
        ensure!(
            !self.subscription_timeout.is_zero(),
            "subscription_timeout must be > 0"
        );
        ensure!(!self.ping_interval.is_zero(), "ping_interval must be > 0");
        ensure!(
            self.effective_stale_timeout() > self.ping_interval,
            "stale_timeout must exceed ping_interval"
        );
        Ok(unique)
    }
}

/// Validated live public trade print from Lighter (`update/trade`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LighterPublicTrade {
    pub trade_id: i64,
    pub market_id: i64,
    pub price: f64,
    pub size: f64,
    /// `true` when `is_maker_ask == true` (taker bought resting ask); `false` when taker sold bid.
    pub is_buy_aggressor: bool,
    /// Normalized block-open time. Never use this as sequencer execution time.
    pub exchange_ts_ms: Option<u64>,
    pub received_at_ms: u64,
}

/// Explicit fail-closed barrier reason emitted whenever live public trade continuity breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeStreamBarrierReason {
    Disconnected,
    StaleTimeout,
    SubscriptionTimeout,
    ProtocolError,
    ChannelLagged,
}

/// Events drained synchronously from [`LighterPublicTradeStream`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LighterPublicTradeEvent {
    /// All subscribed markets have acknowledged `subscribed/trade` and seeded dedup state.
    Ready { observed_at_ms: u64 },
    /// Live `update/trade` print (never emitted from `subscribed/trade` history snapshots).
    TradePrint(LighterPublicTrade),
    /// Continuity lost; consumers must retire resting quotes / reset TFI until next `Ready`.
    StreamBarrier {
        market_id: Option<i64>,
        reason: TradeStreamBarrierReason,
        observed_at_ms: u64,
    },
}

/// Diagnostic counters for [`LighterPublicTradeStream`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LighterPublicTradeStreamMetrics {
    pub dropped_events: u64,
    pub skipped_invalid_prints: u64,
    pub duplicate_prints: u64,
    pub ready_transitions: u64,
    pub barriers_emitted: u64,
}

struct QueueState {
    events: VecDeque<LighterPublicTradeEvent>,
    pending_lag_barrier_ms: Option<u64>,
    metrics: LighterPublicTradeStreamMetrics,
}

struct TradeEventQueue {
    cap: usize,
    inner: StdMutex<QueueState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    Queued,
    Lagged,
}

impl TradeEventQueue {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            inner: StdMutex::new(QueueState {
                events: VecDeque::with_capacity(cap.min(256)),
                pending_lag_barrier_ms: None,
                metrics: LighterPublicTradeStreamMetrics::default(),
            }),
        }
    }

    fn push_event(&self, ev: LighterPublicTradeEvent) -> PushOutcome {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match ev {
            LighterPublicTradeEvent::StreamBarrier { .. } => {
                g.metrics.barriers_emitted += 1;
                if g.events.len() >= self.cap {
                    let cleared = g.events.len() as u64;
                    g.events.clear();
                    g.metrics.dropped_events = g.metrics.dropped_events.saturating_add(cleared);
                }
                g.events.push_back(ev);
                PushOutcome::Queued
            }
            other => {
                if g.events.len() >= self.cap {
                    let cleared = g.events.len() as u64;
                    g.events.clear();
                    g.metrics.dropped_events = g
                        .metrics
                        .dropped_events
                        .saturating_add(cleared.saturating_add(1));
                    let obs_ms = match other {
                        LighterPublicTradeEvent::Ready { observed_at_ms } => observed_at_ms,
                        LighterPublicTradeEvent::TradePrint(p) => p.received_at_ms,
                        LighterPublicTradeEvent::StreamBarrier { observed_at_ms, .. } => {
                            observed_at_ms
                        }
                    };
                    if g.pending_lag_barrier_ms.is_none() {
                        g.metrics.barriers_emitted += 1;
                    }
                    g.pending_lag_barrier_ms = Some(obs_ms);
                    return PushOutcome::Lagged;
                }
                if matches!(other, LighterPublicTradeEvent::Ready { .. }) {
                    g.metrics.ready_transitions += 1;
                }
                g.events.push_back(other);
                PushOutcome::Queued
            }
        }
    }

    fn record_skipped(&self, invalid: u64, duplicate: u64) {
        if invalid == 0 && duplicate == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.metrics.skipped_invalid_prints = g.metrics.skipped_invalid_prints.saturating_add(invalid);
        g.metrics.duplicate_prints = g.metrics.duplicate_prints.saturating_add(duplicate);
    }

    fn drain_into(&self, out: &mut Vec<LighterPublicTradeEvent>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ts) = g.pending_lag_barrier_ms.take() {
            out.push(LighterPublicTradeEvent::StreamBarrier {
                market_id: None,
                reason: TradeStreamBarrierReason::ChannelLagged,
                observed_at_ms: ts,
            });
        }
        out.extend(g.events.drain(..));
    }

    fn metrics(&self) -> LighterPublicTradeStreamMetrics {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).metrics
    }
}

/// Self-hosted read-only Lighter public trade stream with non-blocking synchronous drain.
pub struct LighterPublicTradeStream {
    queue: Arc<TradeEventQueue>,
    stop_tx: Option<oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl LighterPublicTradeStream {
    /// Validate config and spawn the self-hosted OS worker thread.
    pub fn spawn(cfg: LighterPublicTradeStreamConfig) -> Result<Self> {
        let subscribed = cfg.validate()?;
        let queue = Arc::new(TradeEventQueue::new(cfg.queue_capacity));
        let worker_queue = Arc::clone(&queue);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let worker = std::thread::Builder::new()
            .name("lighter-public-trades".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let _ = init_tx.send(Ok(()));
                        rt
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(anyhow::anyhow!(
                            "failed to build LighterPublicTradeStream runtime: {err}"
                        )));
                        return;
                    }
                };
                rt.block_on(run_worker(cfg, subscribed, worker_queue, stop_rx));
            })
            .context("spawn lighter-public-trades thread")?;
        init_rx
            .recv()
            .context("lighter-public-trades thread exited before init")??;
        Ok(Self {
            queue,
            stop_tx: Some(stop_tx),
            worker: Some(worker),
        })
    }

    /// Drain all queued events without blocking on network I/O.
    pub fn drain_into(&self, out: &mut Vec<LighterPublicTradeEvent>) {
        self.queue.drain_into(out);
    }

    /// Snapshot stream counters (drops, invalid rows skipped, duplicates, barriers).
    pub fn metrics(&self) -> LighterPublicTradeStreamMetrics {
        self.queue.metrics()
    }
}

impl Drop for LighterPublicTradeStream {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn emit_barrier(queue: &TradeEventQueue, reason: TradeStreamBarrierReason) {
    let _ = queue.push_event(LighterPublicTradeEvent::StreamBarrier {
        market_id: None,
        reason,
        observed_at_ms: SystemClock.now_unix_ms(),
    });
}

enum SendOutcome {
    Sent,
    Failed,
    Stopped,
}

async fn send_ws_bounded<S, E>(
    sink: &mut S,
    msg: Message,
    stop_rx: &mut oneshot::Receiver<()>,
) -> SendOutcome
where
    S: futures::Sink<Message, Error = E> + Unpin,
{
    tokio::select! {
        biased;
        _ = &mut *stop_rx => SendOutcome::Stopped,
        res = tokio::time::timeout(DEFAULT_WRITE_TIMEOUT, sink.send(msg)) => match res {
            Ok(Ok(())) => SendOutcome::Sent,
            _ => SendOutcome::Failed,
        }
    }
}

/// Attempt a bounded WebSocket close raced with shutdown. Returns [`ConnectionExit::Stopped`]
/// whenever `stop_rx` completes so callers never re-poll a completed `oneshot::Receiver`.
async fn close_and_exit<S, E>(
    sink: &mut S,
    stop_rx: &mut oneshot::Receiver<()>,
    healthy_for: Duration,
) -> ConnectionExit
where
    S: futures::Sink<Message, Error = E> + Unpin,
{
    tokio::select! {
        biased;
        _ = &mut *stop_rx => ConnectionExit::Stopped,
        _ = tokio::time::timeout(DEFAULT_CLOSE_TIMEOUT, sink.close()) => {
            ConnectionExit::Restart { healthy_for }
        }
    }
}

async fn run_worker(
    cfg: LighterPublicTradeStreamConfig,
    subscribed: BTreeSet<i64>,
    queue: Arc<TradeEventQueue>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let mut backoff = cfg.reconnect_backoff.clone();
    let mut parser = LighterPublicTradeParser::from_subscribed(subscribed, MAX_SEEN_TRADE_IDS);
    let mut prints_buf = Vec::with_capacity(64);
    loop {
        if !matches!(stop_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            return;
        }
        parser.reset_connection();
        match run_single_connection(&cfg, &queue, &mut parser, &mut prints_buf, &mut stop_rx).await
        {
            ConnectionExit::Stopped => return,
            ConnectionExit::Restart { healthy_for } => {
                if healthy_for >= backoff.stable_after() {
                    backoff.reset();
                }
                let delay = backoff.next_delay();
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => return,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

enum ConnectionExit {
    Stopped,
    Restart { healthy_for: Duration },
}

async fn run_single_connection(
    cfg: &LighterPublicTradeStreamConfig,
    queue: &Arc<TradeEventQueue>,
    parser: &mut LighterPublicTradeParser,
    prints_buf: &mut Vec<LighterPublicTrade>,
    stop_rx: &mut oneshot::Receiver<()>,
) -> ConnectionExit {
    let connect_fut = tokio::time::timeout(
        cfg.connect_timeout,
        connect_async_with_config(&cfg.endpoint_url, None, true),
    );
    let ws = tokio::select! {
        biased;
        _ = &mut *stop_rx => return ConnectionExit::Stopped,
        res = connect_fut => match res {
            Ok(Ok((ws, _))) => ws,
            _ => {
                emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                return ConnectionExit::Restart {
                    healthy_for: Duration::ZERO,
                };
            }
        }
    };
    let (mut sink, mut stream) = ws.split();
    for &market_id in parser.subscribed() {
        let sub = format!(r#"{{"type":"subscribe","channel":"trade/{market_id}"}}"#);
        match send_ws_bounded(&mut sink, Message::Text(sub.into()), stop_rx).await {
            SendOutcome::Sent => {}
            SendOutcome::Stopped => return ConnectionExit::Stopped,
            SendOutcome::Failed => {
                emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                return ConnectionExit::Restart {
                    healthy_for: Duration::ZERO,
                };
            }
        }
    }

    let mut ready_since: Option<Instant> = None;
    let mut last_rx = Instant::now();
    let stale_timeout = cfg.effective_stale_timeout();
    let sub_deadline = Instant::now() + cfg.subscription_timeout;
    let mut ping_ticker = tokio::time::interval_at(
        Instant::now() + cfg.ping_interval,
        cfg.ping_interval.max(Duration::from_millis(5)),
    );
    ping_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let stale_deadline = last_rx + stale_timeout;
        let healthy_for = ready_since.map_or(Duration::ZERO, |t| t.elapsed());
        tokio::select! {
            biased;
            _ = &mut *stop_rx => {
                // Drop socket immediately on stop so Drop::join() never blocks on half-open TCP.
                return ConnectionExit::Stopped;
            }
            _ = tokio::time::sleep_until(sub_deadline), if !parser.is_ready() => {
                emit_barrier(queue, TradeStreamBarrierReason::SubscriptionTimeout);
                return close_and_exit(&mut sink, stop_rx, healthy_for).await;
            }
            _ = tokio::time::sleep_until(stale_deadline) => {
                // Emit barrier immediately and drop the half-open socket without waiting for close.
                emit_barrier(queue, TradeStreamBarrierReason::StaleTimeout);
                return ConnectionExit::Restart { healthy_for };
            }
            _ = ping_ticker.tick() => {
                match send_ws_bounded(&mut sink, Message::Ping(Vec::new().into()), stop_rx).await {
                    SendOutcome::Sent => {}
                    SendOutcome::Stopped => return ConnectionExit::Stopped,
                    SendOutcome::Failed => {
                        emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                        return ConnectionExit::Restart { healthy_for };
                    }
                }
            }
            maybe_msg = stream.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        let res = handle_payload(
                            text.as_str(),
                            parser,
                            prints_buf,
                            &mut ready_since,
                            &mut last_rx,
                            queue,
                            &mut sink,
                            stop_rx,
                            healthy_for,
                        )
                        .await;
                        if let Some(exit) = res {
                            return exit;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        let Ok(text) = std::str::from_utf8(&bytes) else {
                            emit_barrier(queue, TradeStreamBarrierReason::ProtocolError);
                            return close_and_exit(&mut sink, stop_rx, healthy_for).await;
                        };
                        let res = handle_payload(
                            text,
                            parser,
                            prints_buf,
                            &mut ready_since,
                            &mut last_rx,
                            queue,
                            &mut sink,
                            stop_rx,
                            healthy_for,
                        )
                        .await;
                        if let Some(exit) = res {
                            return exit;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = Instant::now();
                        match send_ws_bounded(&mut sink, Message::Pong(payload), stop_rx).await {
                            SendOutcome::Sent => {}
                            SendOutcome::Stopped => return ConnectionExit::Stopped,
                            SendOutcome::Failed => {
                                emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                                return ConnectionExit::Restart { healthy_for };
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                        return ConnectionExit::Restart { healthy_for };
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_payload<S, E>(
    payload: &str,
    parser: &mut LighterPublicTradeParser,
    prints_buf: &mut Vec<LighterPublicTrade>,
    ready_since: &mut Option<Instant>,
    last_rx: &mut Instant,
    queue: &TradeEventQueue,
    sink: &mut S,
    stop_rx: &mut oneshot::Receiver<()>,
    healthy_for: Duration,
) -> Option<ConnectionExit>
where
    S: futures::Sink<Message, Error = E> + Unpin,
{
    let rx_ms = SystemClock.now_unix_ms();
    match parser.parse_frame_into(payload, rx_ms, prints_buf) {
        Ok(ParsedTradeFrameMeta::Ping) => {
            *last_rx = Instant::now();
            match send_ws_bounded(sink, Message::Text(r#"{"type":"pong"}"#.into()), stop_rx).await {
                SendOutcome::Sent => None,
                SendOutcome::Stopped => Some(ConnectionExit::Stopped),
                SendOutcome::Failed => {
                    emit_barrier(queue, TradeStreamBarrierReason::Disconnected);
                    Some(ConnectionExit::Restart { healthy_for })
                }
            }
        }
        Ok(ParsedTradeFrameMeta::Keepalive) => {
            *last_rx = Instant::now();
            None
        }
        Ok(ParsedTradeFrameMeta::Processed {
            became_ready,
            skipped_invalid,
            duplicates,
        }) => {
            *last_rx = Instant::now();
            queue.record_skipped(skipped_invalid, duplicates);
            if became_ready {
                *ready_since = Some(Instant::now());
                if queue.push_event(LighterPublicTradeEvent::Ready {
                    observed_at_ms: rx_ms,
                }) == PushOutcome::Lagged
                {
                    return Some(close_and_exit(sink, stop_rx, Duration::ZERO).await);
                }
            }
            if parser.is_ready() {
                for p in prints_buf.drain(..) {
                    if queue.push_event(LighterPublicTradeEvent::TradePrint(p))
                        == PushOutcome::Lagged
                    {
                        return Some(close_and_exit(sink, stop_rx, Duration::ZERO).await);
                    }
                }
            }
            None
        }
        Err(_) => {
            emit_barrier(queue, TradeStreamBarrierReason::ProtocolError);
            Some(close_and_exit(sink, stop_rx, healthy_for).await)
        }
    }
}

#[cfg(test)]
#[path = "public_trades_ws_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "public_trades_ws_integrity_tests.rs"]
mod integrity_tests;
