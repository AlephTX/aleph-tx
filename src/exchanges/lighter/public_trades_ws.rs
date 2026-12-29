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
//! - Emits an explicit [`LighterPublicTradeEvent::StreamBarrier`] on disconnect, stale half-open
//!   timeout, subscription ack timeout, protocol error, or bounded-queue lag overflow (forcing a
//!   clean reconnect on lag so consumers never deadlock waiting for `Ready`).

use super::trading::LighterDomain;
use super::valid_market_id;
use super::ws_codec::{LighterWsEndpoint, resolve_lighter_ws_url};
use crate::transport::ReconnectBackoff;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, ensure};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::{BTreeSet, HashSet, VecDeque};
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
const EPOCH_SECS_MIN: i64 = 1_000_000_000;
const EPOCH_SECS_MAX: i64 = 10_000_000_000;
const EPOCH_MS_MIN: i64 = 1_000_000_000_000;
const EPOCH_MS_MAX: i64 = 10_000_000_000_000;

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

pub(crate) struct TradeDedup {
    seen: HashSet<i64>,
    order: VecDeque<i64>,
    cap: usize,
}

impl TradeDedup {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            seen: HashSet::with_capacity(cap.min(1_024)),
            order: VecDeque::with_capacity(cap.min(1_024)),
            cap: cap.max(1),
        }
    }

    pub(crate) fn insert_if_new(&mut self, trade_id: i64) -> bool {
        if trade_id <= 0 || !self.seen.insert(trade_id) {
            return false;
        }
        self.order.push_back(trade_id);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }
}

pub(crate) fn normalize_trade_channel(raw: &str) -> String {
    raw.trim().replace(':', "/")
}

fn parse_trade_channel_market(raw_channel: &str) -> Option<i64> {
    let norm = normalize_trade_channel(raw_channel);
    let id = norm.strip_prefix("trade/")?.parse::<i64>().ok()?;
    valid_market_id(id).then_some(id)
}

fn parse_positive_f64_value(val: &serde_json::Value) -> Option<f64> {
    let parsed = match val {
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        serde_json::Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

fn parse_trade_id_value(val: &serde_json::Value) -> Option<i64> {
    let id = match val {
        serde_json::Value::Number(n) => n.as_i64()?,
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    (id > 0).then_some(id)
}

fn normalize_exchange_ts_ms(raw: Option<i64>) -> Option<u64> {
    match raw? {
        v if (EPOCH_MS_MIN..EPOCH_MS_MAX).contains(&v) => Some(v as u64),
        v if (EPOCH_SECS_MIN..EPOCH_SECS_MAX).contains(&v) => Some((v as u64) * 1_000),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct RawTradeFrame {
    #[serde(rename = "type", default)]
    msg_type: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    trades: Vec<RawTradeRow>,
}

#[derive(Debug, Deserialize)]
struct RawTradeRow {
    #[serde(default)]
    trade_id: serde_json::Value,
    #[serde(default)]
    market_id: Option<i64>,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    price: serde_json::Value,
    #[serde(default)]
    size: serde_json::Value,
    #[serde(default)]
    is_maker_ask: Option<bool>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ParsedTradeFrame {
    Ping,
    Keepalive,
    Processed {
        became_ready: bool,
        prints: Vec<LighterPublicTrade>,
        skipped_invalid: u64,
        duplicates: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameProtocolError {
    InvalidJson,
    VenueError,
    UnexpectedChannel,
    UpdateBeforeSnapshot,
}

/// Parse one Lighter public WS text frame with strict channel normalization, snapshot dedup
/// seeding, and fail-closed validation.
pub(crate) fn parse_public_trade_frame(
    raw: &str,
    subscribed: &BTreeSet<i64>,
    acked: &mut BTreeSet<i64>,
    ready_emitted: &mut bool,
    dedup: &mut TradeDedup,
    received_at_ms: u64,
) -> std::result::Result<ParsedTradeFrame, FrameProtocolError> {
    let frame: RawTradeFrame =
        serde_json::from_str(raw).map_err(|_| FrameProtocolError::InvalidJson)?;
    match frame.msg_type.as_str() {
        "ping" => return Ok(ParsedTradeFrame::Ping),
        "pong" | "connected" => return Ok(ParsedTradeFrame::Keepalive),
        "error" => return Err(FrameProtocolError::VenueError),
        _ => {}
    }
    let is_snapshot = match frame.msg_type.as_str() {
        "subscribed/trade" => true,
        "update/trade" => false,
        _ => return Ok(ParsedTradeFrame::Keepalive),
    };
    let Some(ch_raw) = frame.channel.as_deref() else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    let Some(ch_market) = parse_trade_channel_market(ch_raw) else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    if !subscribed.contains(&ch_market) {
        return Err(FrameProtocolError::UnexpectedChannel);
    }

    if is_snapshot {
        for row in &frame.trades {
            if row.market_id == Some(ch_market)
                && let Some(tid) = parse_trade_id_value(&row.trade_id)
            {
                let _ = dedup.insert_if_new(tid);
            }
        }
        acked.insert(ch_market);
        let became_ready = !*ready_emitted && acked.len() == subscribed.len();
        if became_ready {
            *ready_emitted = true;
        }
        return Ok(ParsedTradeFrame::Processed {
            became_ready,
            prints: Vec::new(),
            skipped_invalid: 0,
            duplicates: 0,
        });
    }

    if !acked.contains(&ch_market) {
        return Err(FrameProtocolError::UpdateBeforeSnapshot);
    }

    let mut prints = Vec::with_capacity(frame.trades.len());
    let mut skipped_invalid = 0_u64;
    let mut duplicates = 0_u64;
    for row in &frame.trades {
        if row.market_id != Some(ch_market) {
            skipped_invalid += 1;
            continue;
        }
        let Some(trade_id) = parse_trade_id_value(&row.trade_id) else {
            skipped_invalid += 1;
            continue;
        };
        let Some(is_maker_ask) = row.is_maker_ask else {
            skipped_invalid += 1;
            continue;
        };
        let (Some(price), Some(size)) = (
            parse_positive_f64_value(&row.price),
            parse_positive_f64_value(&row.size),
        ) else {
            skipped_invalid += 1;
            continue;
        };
        if !dedup.insert_if_new(trade_id) {
            duplicates += 1;
            continue;
        }
        prints.push(LighterPublicTrade {
            trade_id,
            market_id: ch_market,
            price,
            size,
            is_buy_aggressor: is_maker_ask,
            exchange_ts_ms: normalize_exchange_ts_ms(row.timestamp),
            received_at_ms,
        });
    }
    Ok(ParsedTradeFrame::Processed {
        became_ready: false,
        prints,
        skipped_invalid,
        duplicates,
    })
}

async fn run_worker(
    cfg: LighterPublicTradeStreamConfig,
    subscribed: BTreeSet<i64>,
    queue: Arc<TradeEventQueue>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let mut backoff = cfg.reconnect_backoff.clone();
    let mut dedup = TradeDedup::new(MAX_SEEN_TRADE_IDS);
    loop {
        if stop_rx.try_recv().is_ok() {
            return;
        }
        let outcome =
            run_single_connection(&cfg, &subscribed, &queue, &mut dedup, &mut stop_rx).await;
        match outcome {
            ConnectionExit::Stopped => return,
            ConnectionExit::Restart {
                healthy_for,
                barrier,
            } => {
                if let Some(reason) = barrier {
                    let _ = queue.push_event(LighterPublicTradeEvent::StreamBarrier {
                        market_id: None,
                        reason,
                        observed_at_ms: SystemClock.now_unix_ms(),
                    });
                }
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
    Restart {
        healthy_for: Duration,
        barrier: Option<TradeStreamBarrierReason>,
    },
}

async fn run_single_connection(
    cfg: &LighterPublicTradeStreamConfig,
    subscribed: &BTreeSet<i64>,
    queue: &Arc<TradeEventQueue>,
    dedup: &mut TradeDedup,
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
                return ConnectionExit::Restart {
                    healthy_for: Duration::ZERO,
                    barrier: Some(TradeStreamBarrierReason::Disconnected),
                };
            }
        }
    };
    let (mut sink, mut stream) = ws.split();
    for &market_id in subscribed {
        let sub = serde_json::json!({
            "type": "subscribe",
            "channel": format!("trade/{market_id}"),
        })
        .to_string();
        if sink.send(Message::Text(sub.into())).await.is_err() {
            return ConnectionExit::Restart {
                healthy_for: Duration::ZERO,
                barrier: Some(TradeStreamBarrierReason::Disconnected),
            };
        }
    }

    let mut acked = BTreeSet::new();
    let mut ready_emitted = false;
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
                let _ = sink.close().await;
                return ConnectionExit::Stopped;
            }
            _ = tokio::time::sleep_until(sub_deadline), if !ready_emitted => {
                let _ = sink.close().await;
                return ConnectionExit::Restart {
                    healthy_for,
                    barrier: Some(TradeStreamBarrierReason::SubscriptionTimeout),
                };
            }
            _ = tokio::time::sleep_until(stale_deadline) => {
                let _ = sink.close().await;
                return ConnectionExit::Restart {
                    healthy_for,
                    barrier: Some(TradeStreamBarrierReason::StaleTimeout),
                };
            }
            _ = ping_ticker.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return ConnectionExit::Restart {
                        healthy_for,
                        barrier: Some(TradeStreamBarrierReason::Disconnected),
                    };
                }
            }
            maybe_msg = stream.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = Instant::now();
                        let rx_ms = SystemClock.now_unix_ms();
                        match parse_public_trade_frame(
                            text.as_str(),
                            subscribed,
                            &mut acked,
                            &mut ready_emitted,
                            dedup,
                            rx_ms,
                        ) {
                            Ok(ParsedTradeFrame::Ping) => {
                                let pong = serde_json::json!({"type": "pong"}).to_string();
                                if sink.send(Message::Text(pong.into())).await.is_err() {
                                    return ConnectionExit::Restart {
                                        healthy_for,
                                        barrier: Some(TradeStreamBarrierReason::Disconnected),
                                    };
                                }
                            }
                            Ok(ParsedTradeFrame::Keepalive) => {}
                            Ok(ParsedTradeFrame::Processed {
                                became_ready,
                                prints,
                                skipped_invalid,
                                duplicates,
                            }) => {
                                queue.record_skipped(skipped_invalid, duplicates);
                                if became_ready {
                                    ready_since = Some(Instant::now());
                                    if queue.push_event(LighterPublicTradeEvent::Ready {
                                        observed_at_ms: rx_ms,
                                    }) == PushOutcome::Lagged
                                    {
                                        let _ = sink.close().await;
                                        return ConnectionExit::Restart {
                                            healthy_for: Duration::ZERO,
                                            barrier: None,
                                        };
                                    }
                                }
                                if ready_emitted {
                                    for p in prints {
                                        if queue.push_event(LighterPublicTradeEvent::TradePrint(p))
                                            == PushOutcome::Lagged
                                        {
                                            let _ = sink.close().await;
                                            return ConnectionExit::Restart {
                                                healthy_for: Duration::ZERO,
                                                barrier: None,
                                            };
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = sink.close().await;
                                return ConnectionExit::Restart {
                                    healthy_for,
                                    barrier: Some(TradeStreamBarrierReason::ProtocolError),
                                };
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = Instant::now();
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            return ConnectionExit::Restart {
                                healthy_for,
                                barrier: Some(TradeStreamBarrierReason::Disconnected),
                            };
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Binary(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        return ConnectionExit::Restart {
                            healthy_for,
                            barrier: Some(TradeStreamBarrierReason::Disconnected),
                        };
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "public_trades_ws_tests.rs"]
mod tests;
