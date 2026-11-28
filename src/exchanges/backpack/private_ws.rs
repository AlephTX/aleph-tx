//! Backpack Exchange public (`bookTicker.<symbol>`, `depth.<symbol>`) and
//! authenticated (`account.orderUpdate`, `account.orderUpdate.<symbol>`) WebSocket client.
//!
//! Emits [`BackpackWsEvent::StreamLost`] on disconnects, depth sequence gaps, malformed/crossed
//! ticks, or server errors so callers automatically fall back to [`super::rest::BackpackRestClient`].
//!
//! All `E` (event) and `T` (engine) timestamps are unix-epoch MICROSECONDS per the official
//! stream docs (<https://docs.backpack.exchange>, "Timestamps"); fields carry a `_us` suffix.
//! Depth deltas must be aligned with a REST snapshot before use; see [`BackpackDepthSync`].

use super::rest::{BackpackClientId, BackpackDepthSnapshot};
use super::signing::{BackpackSigner, DEFAULT_WINDOW_MS, validate_window_ms};
use crate::transport::ReconnectBackoff;
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

pub const BACKPACK_MAINNET_WS_URL: &str = "wss://ws.backpack.exchange";

fn deserialize_opt_decimal_flexible<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptNumOrStr {
        Null,
        Str(String),
        Float(f64),
        Int(i64),
        Uint(u64),
    }
    match Option::<OptNumOrStr>::deserialize(deserializer)? {
        None | Some(OptNumOrStr::Null) => Ok(None),
        Some(OptNumOrStr::Str(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed
                    .parse::<Decimal>()
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
        Some(OptNumOrStr::Float(f)) => Decimal::try_from(f)
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(OptNumOrStr::Int(i)) => Ok(Some(Decimal::from(i))),
        Some(OptNumOrStr::Uint(u)) => Ok(Some(Decimal::from(u))),
    }
}

fn deserialize_string_or_u64<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrOrNum {
        Str(String),
        Uint(u64),
        Int(i64),
    }
    match StrOrNum::deserialize(deserializer)? {
        StrOrNum::Str(s) => Ok(s),
        StrOrNum::Uint(u) => Ok(u.to_string()),
        StrOrNum::Int(i) => Ok(i.to_string()),
    }
}

fn deserialize_opt_string_or_u64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptStrOrNum {
        Null,
        Str(String),
        Uint(u64),
        Int(i64),
    }
    match Option::<OptStrOrNum>::deserialize(deserializer)? {
        None | Some(OptStrOrNum::Null) => Ok(None),
        Some(OptStrOrNum::Str(s)) => Ok(Some(s)),
        Some(OptStrOrNum::Uint(u)) => Ok(Some(u.to_string())),
        Some(OptStrOrNum::Int(i)) => Ok(Some(i.to_string())),
    }
}

/// Supported Backpack WebSocket stream subscriptions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BackpackWsStream {
    BookTicker(String),
    Depth(String),
    OrderUpdateAll,
    OrderUpdateSymbol(String),
}

impl BackpackWsStream {
    pub fn topic(&self) -> String {
        match self {
            Self::BookTicker(sym) => format!("bookTicker.{sym}"),
            Self::Depth(sym) => format!("depth.{sym}"),
            Self::OrderUpdateAll => "account.orderUpdate".to_owned(),
            Self::OrderUpdateSymbol(sym) => format!("account.orderUpdate.{sym}"),
        }
    }

    pub const fn requires_auth(&self) -> bool {
        matches!(self, Self::OrderUpdateAll | Self::OrderUpdateSymbol(_))
    }
}

/// Top-of-book ticker update from `bookTicker.<symbol>`.
///
/// A side is `None` when that side of the book is empty: the docs define `a`/`A`/`b`/`B` as
/// "required string or null". An empty side is a valid state, not a stream failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackpackBookTicker {
    pub symbol: String,
    pub bid_price: Option<Decimal>,
    pub bid_qty: Option<Decimal>,
    pub ask_price: Option<Decimal>,
    pub ask_qty: Option<Decimal>,
    pub update_id: u64,
    pub event_time_us: u64,
    pub engine_time_us: u64,
}

/// Incremental L2 depth delta from `depth.<symbol>` (absolute quantities; `0` removes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackpackDepthUpdate {
    pub symbol: String,
    pub first_update_id: u64,
    pub last_update_id: u64,
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
    pub event_time_us: u64,
    pub engine_time_us: u64,
}

/// Private order update / fill event from `account.orderUpdate` or `account.orderUpdate.<symbol>`.
///
/// Event types (`e`): `orderAccepted`, `orderCancelled`, `orderExpired`, `orderFill`,
/// `orderModified`, `triggerPlaced`, `triggerFailed`. Field letters follow the official
/// stream schema; note `P` is the trigger PRICE (string) and `y` is post-only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BackpackWsOrderUpdate {
    #[serde(alias = "e", alias = "eventType")]
    pub event_type: String,
    #[serde(alias = "E", alias = "eventTime")]
    pub event_time_us: u64,
    #[serde(default, alias = "T", alias = "engineTime")]
    pub engine_time_us: Option<u64>,
    #[serde(alias = "s", alias = "symbol")]
    pub symbol: String,
    #[serde(
        alias = "i",
        alias = "orderId",
        alias = "id",
        deserialize_with = "deserialize_string_or_u64"
    )]
    pub order_id: String,
    #[serde(default, alias = "c", alias = "clientId")]
    pub client_id: Option<BackpackClientId>,
    #[serde(alias = "S", alias = "side")]
    pub side: String,
    #[serde(default, alias = "o", alias = "orderType")]
    pub order_type: Option<String>,
    #[serde(default, alias = "f", alias = "timeInForce")]
    pub time_in_force: Option<String>,
    #[serde(
        default,
        alias = "q",
        alias = "quantity",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub quantity: Option<Decimal>,
    #[serde(
        default,
        alias = "p",
        alias = "price",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub price: Option<Decimal>,
    #[serde(alias = "X", alias = "status", alias = "state")]
    pub status: String,
    #[serde(
        default,
        alias = "l",
        alias = "lastFilledQuantity",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub last_filled_quantity: Option<Decimal>,
    #[serde(
        default,
        alias = "z",
        alias = "executedQuantity",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub executed_quantity: Option<Decimal>,
    #[serde(
        default,
        alias = "L",
        alias = "lastFilledPrice",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub last_filled_price: Option<Decimal>,
    #[serde(
        default,
        alias = "t",
        alias = "tradeId",
        deserialize_with = "deserialize_opt_string_or_u64"
    )]
    pub trade_id: Option<String>,
    #[serde(default, alias = "m", alias = "isMaker")]
    pub is_maker: Option<bool>,
    #[serde(
        default,
        alias = "n",
        alias = "fee",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub fee: Option<Decimal>,
    #[serde(default, alias = "N", alias = "feeSymbol")]
    pub fee_symbol: Option<String>,
    #[serde(default, alias = "r", alias = "reduceOnly")]
    pub reduce_only: Option<bool>,
    /// `y`: whether a limit order is post-only (absent for market orders).
    #[serde(default, alias = "y", alias = "postOnly")]
    pub post_only: Option<bool>,
    /// `P`: trigger price, present only for a trigger order.
    #[serde(
        default,
        alias = "P",
        alias = "triggerPrice",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub trigger_price: Option<Decimal>,
    /// `B`: price source for `P` (`IndexPrice`, `LastPrice`, `MarkPrice`).
    #[serde(default, alias = "B", alias = "triggerBy")]
    pub trigger_by: Option<String>,
    /// `Y`: trigger quantity, present only for a trigger order.
    #[serde(
        default,
        alias = "Y",
        alias = "triggerQuantity",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub trigger_quantity: Option<Decimal>,
    /// `O`: origin of the update, e.g. `USER`, `LIQUIDATION_AUTOCLOSE`, `ADL_AUTOCLOSE`.
    /// Non-`USER` origins change position without a local request.
    #[serde(default, alias = "O", alias = "origin")]
    pub origin: Option<String>,
    /// `R`: expiry reason, present only on `orderExpired` and `triggerFailed`.
    #[serde(default, alias = "R", alias = "expiryReason")]
    pub expiry_reason: Option<String>,
}

/// Events emitted by [`BackpackWsClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackpackWsEvent {
    /// The venue acknowledged this connection's `SUBSCRIBE` (an acknowledgement frame
    /// echoing the request `id` with `error: null`). Emitted once per connection, never on
    /// TCP/WS connect alone; a missing acknowledgement ends the connection with
    /// [`Self::StreamLost`].
    Connected {
        connection_epoch: u64,
    },
    BookTicker(BackpackBookTicker),
    DepthUpdate(BackpackDepthUpdate),
    OrderUpdate(Box<BackpackWsOrderUpdate>),
    StreamLost {
        connection_epoch: u64,
        reason: String,
    },
}

/// Configuration for [`BackpackWsClient`].
#[derive(Debug, Clone)]
pub struct BackpackWsConfig {
    pub endpoint_url: String,
    pub streams: Vec<BackpackWsStream>,
    pub signer: Option<BackpackSigner>,
    /// Subscribe signature window, `1..=`[`super::signing::MAX_WINDOW_MS`]; checked when the
    /// subscribe frame is built.
    pub window_ms: u64,
    pub ping_interval: Duration,
    pub stale_timeout: Option<Duration>,
    /// Reconnect when the `SUBSCRIBE` acknowledgement does not arrive within this time.
    pub subscribe_ack_timeout: Duration,
    /// Capped exponential backoff with jitter between reconnects, so a failing endpoint is
    /// not hammered at a fixed interval from a host shared with other clients.
    pub reconnect_backoff: ReconnectBackoff,
    pub event_channel_capacity: usize,
    pub auto_reconnect: bool,
}

impl BackpackWsConfig {
    pub fn new(streams: Vec<BackpackWsStream>, signer: Option<BackpackSigner>) -> Result<Self> {
        Self::with_url(BACKPACK_MAINNET_WS_URL, streams, signer)
    }

    pub fn with_url(
        endpoint_url: impl Into<String>,
        streams: Vec<BackpackWsStream>,
        signer: Option<BackpackSigner>,
    ) -> Result<Self> {
        let endpoint_url = endpoint_url.into();
        ensure!(
            endpoint_url.starts_with("wss://") || endpoint_url.starts_with("ws://"),
            "Invalid Backpack WS URL: {endpoint_url:?}"
        );
        ensure!(!streams.is_empty(), "Backpack WS requires >= 1 stream");
        let needs_auth = streams.iter().any(BackpackWsStream::requires_auth);
        ensure!(
            !needs_auth || signer.is_some(),
            "Authenticated Backpack WS streams require BackpackSigner"
        );
        Ok(Self {
            endpoint_url,
            streams,
            signer,
            window_ms: DEFAULT_WINDOW_MS,
            ping_interval: Duration::from_secs(20),
            stale_timeout: Some(Duration::from_secs(30)),
            subscribe_ack_timeout: Duration::from_secs(10),
            reconnect_backoff: ReconnectBackoff::new(),
            event_channel_capacity: 1_024,
            auto_reconnect: true,
        })
    }
}

#[derive(Debug, Default)]
pub struct BackpackWsMetrics {
    pub connection_epoch: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub ticker_updates: AtomicU64,
    pub depth_updates: AtomicU64,
    pub order_updates: AtomicU64,
}

/// Build the official Backpack `SUBSCRIBE` JSON message, attaching `signature` when
/// authenticated private streams are requested.
///
/// `request_id` is sent as the request `id`. Per the docs ("Requests and responses"): "When
/// the server accepts a request that has an id, it sends an acknowledgement with the same
/// id. When it rejects a request, it sends an error message."
pub fn build_subscribe_message(
    cfg: &BackpackWsConfig,
    timestamp_ms: u64,
    request_id: Option<&str>,
) -> Result<String> {
    #[derive(Serialize)]
    struct SubscribeMsg<'a> {
        method: &'static str,
        params: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<[String; 4]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
    }

    validate_window_ms(cfg.window_ms)?;
    let params: Vec<String> = cfg.streams.iter().map(BackpackWsStream::topic).collect();
    let needs_auth = cfg.streams.iter().any(BackpackWsStream::requires_auth);
    let signature = if needs_auth {
        let signer = cfg
            .signer
            .as_ref()
            .context("Backpack signer missing for authenticated WS subscribe")?;
        Some(
            signer
                .sign_ws_subscribe(timestamp_ms, cfg.window_ms)?
                .into_array(),
        )
    } else {
        None
    };

    Ok(serde_json::to_string(&SubscribeMsg {
        method: "SUBSCRIBE",
        params,
        signature,
        id: request_id,
    })?)
}

#[derive(Default)]
pub struct BackpackWsParseState {
    depth_last_update_id: HashMap<String, u64>,
    /// `(request id, connection epoch)` of a `SUBSCRIBE` not yet acknowledged.
    pending_subscribe: Option<(String, u64)>,
}

impl BackpackWsParseState {
    /// Expect the acknowledgement of the `SUBSCRIBE` sent with `request_id`.
    pub fn expect_subscribe_ack(&mut self, request_id: impl Into<String>, connection_epoch: u64) {
        self.pending_subscribe = Some((request_id.into(), connection_epoch));
    }

    /// Whether a sent `SUBSCRIBE` still awaits its acknowledgement.
    pub fn awaiting_subscribe_ack(&self) -> bool {
        self.pending_subscribe.is_some()
    }
}

#[derive(Deserialize)]
struct RawBookTicker {
    e: String,
    #[serde(rename = "E")]
    event_time_us: u64,
    #[serde(rename = "T")]
    engine_time_us: u64,
    s: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    a: Option<Decimal>,
    #[serde(
        rename = "A",
        default,
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    ask_qty: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    b: Option<Decimal>,
    #[serde(
        rename = "B",
        default,
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    bid_qty: Option<Decimal>,
    u: u64,
}

/// Validate one bookTicker side: price and quantity are both present or both null.
fn ticker_side(
    px: Option<Decimal>,
    qty: Option<Decimal>,
    side: &str,
) -> Result<(Option<Decimal>, Option<Decimal>)> {
    match (px, qty) {
        (Some(p), Some(q)) => {
            ensure!(
                p > Decimal::ZERO && q >= Decimal::ZERO,
                "invalid Backpack bookTicker {side} px={p} qty={q}"
            );
            Ok((Some(p), Some(q)))
        }
        (None, None) => Ok((None, None)),
        _ => bail!("Backpack bookTicker {side} price/quantity presence mismatch"),
    }
}

/// Short, non-sensitive summary of a WS error frame; the raw frame may echo request content.
fn summarize_error_frame(val: &serde_json::Value) -> String {
    let err = val.get("error");
    let code = err
        .and_then(|e| e.get("code").or(Some(e)))
        .and_then(|c| c.as_str())
        .filter(|c| {
            (1..=48).contains(&c.len())
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        });
    match code {
        Some(code) => format!("Backpack WS error frame (code={code})"),
        None => "Backpack WS error frame".to_owned(),
    }
}

#[derive(Deserialize)]
struct RawDepthDelta {
    e: String,
    #[serde(rename = "E")]
    event_time_us: u64,
    #[serde(rename = "T")]
    engine_time_us: u64,
    s: String,
    #[serde(rename = "U")]
    first_update_id: u64,
    #[serde(rename = "u")]
    last_update_id: u64,
    #[serde(default)]
    b: Vec<[Decimal; 2]>,
    #[serde(default)]
    a: Vec<[Decimal; 2]>,
}

/// Parse one raw Backpack WS JSON frame, enforcing symbol identity, depth sequence continuity,
/// and non-crossed book prices.
pub fn handle_backpack_frame(
    raw: &str,
    state: &mut BackpackWsParseState,
) -> Result<Option<BackpackWsEvent>> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("invalid Backpack WS JSON frame")?;

    if val.get("error").is_some_and(|e| !e.is_null()) {
        bail!("{}", summarize_error_frame(&val));
    }

    let Some(stream) = val.get("stream").and_then(|v| v.as_str()) else {
        // Acknowledgement (`{"error": null, "id": ...}`) or heartbeat response without a
        // stream envelope. Only the acknowledgement of the pending SUBSCRIBE signals
        // readiness; acknowledgements with other or no ids are ignored.
        let ack_id = val.get("id").and_then(|v| v.as_str());
        if let (Some(id), Some((expected, epoch))) = (ack_id, state.pending_subscribe.as_ref())
            && id == expected
        {
            let connection_epoch = *epoch;
            state.pending_subscribe = None;
            return Ok(Some(BackpackWsEvent::Connected { connection_epoch }));
        }
        return Ok(None);
    };
    let data = val
        .get("data")
        .context("missing Backpack WS data payload")?;

    if let Some(symbol) = stream.strip_prefix("bookTicker.") {
        let tick =
            RawBookTicker::deserialize(data).context("invalid Backpack bookTicker payload")?;
        ensure!(
            tick.e == "bookTicker" && tick.s == symbol,
            "Backpack bookTicker stream identity mismatch: stream={stream}, s={}",
            tick.s
        );
        ensure!(
            tick.event_time_us > 0 && tick.engine_time_us > 0,
            "Backpack bookTicker missing timestamps"
        );
        let (bid_price, bid_qty) = ticker_side(tick.b, tick.bid_qty, "bid")?;
        let (ask_price, ask_qty) = ticker_side(tick.a, tick.ask_qty, "ask")?;
        if let (Some(bid), Some(ask)) = (bid_price, ask_price) {
            ensure!(
                bid < ask,
                "crossed Backpack bookTicker: bid={bid} ask={ask}"
            );
        }
        return Ok(Some(BackpackWsEvent::BookTicker(BackpackBookTicker {
            symbol: tick.s,
            bid_price,
            bid_qty,
            ask_price,
            ask_qty,
            update_id: tick.u,
            event_time_us: tick.event_time_us,
            engine_time_us: tick.engine_time_us,
        })));
    }

    if let Some(symbol) = stream.strip_prefix("depth.") {
        let delta = RawDepthDelta::deserialize(data).context("invalid Backpack depth payload")?;
        ensure!(
            delta.e == "depth" && delta.s == symbol,
            "Backpack depth stream identity mismatch: stream={stream}, s={}",
            delta.s
        );
        ensure!(
            delta.event_time_us > 0 && delta.engine_time_us > 0,
            "Backpack depth missing timestamps"
        );
        ensure!(
            delta.first_update_id > 0 && delta.last_update_id >= delta.first_update_id,
            "invalid Backpack depth update IDs U={} u={}",
            delta.first_update_id,
            delta.last_update_id
        );
        if let Some(&prev) = state.depth_last_update_id.get(symbol) {
            let expected = prev
                .checked_add(1)
                .context("Backpack depth update ID overflow")?;
            ensure!(
                delta.first_update_id == expected,
                "Backpack depth sequence gap on {symbol}: expected {expected}, got {}",
                delta.first_update_id
            );
        }
        let mut bids = Vec::with_capacity(delta.b.len());
        for [px, sz] in delta.b {
            ensure!(
                px > Decimal::ZERO && sz >= Decimal::ZERO,
                "invalid Backpack depth bid px={px} sz={sz}"
            );
            bids.push((px, sz));
        }
        let mut asks = Vec::with_capacity(delta.a.len());
        for [px, sz] in delta.a {
            ensure!(
                px > Decimal::ZERO && sz >= Decimal::ZERO,
                "invalid Backpack depth ask px={px} sz={sz}"
            );
            asks.push((px, sz));
        }
        state
            .depth_last_update_id
            .insert(symbol.to_owned(), delta.last_update_id);

        return Ok(Some(BackpackWsEvent::DepthUpdate(BackpackDepthUpdate {
            symbol: delta.s,
            first_update_id: delta.first_update_id,
            last_update_id: delta.last_update_id,
            bids,
            asks,
            event_time_us: delta.event_time_us,
            engine_time_us: delta.engine_time_us,
        })));
    }

    if stream == "account.orderUpdate" || stream.starts_with("account.orderUpdate.") {
        let upd = BackpackWsOrderUpdate::deserialize(data)
            .context("invalid Backpack account.orderUpdate payload")?;
        if let Some(expected_sym) = stream.strip_prefix("account.orderUpdate.") {
            ensure!(
                upd.symbol == expected_sym,
                "Backpack orderUpdate symbol mismatch: expected {expected_sym}, got {}",
                upd.symbol
            );
        }
        return Ok(Some(BackpackWsEvent::OrderUpdate(Box::new(upd))));
    }

    Ok(None)
}

/// Default number of `depth` deltas buffered while waiting for a REST snapshot.
pub const DEFAULT_DEPTH_SYNC_BUFFER: usize = 4_096;

/// Local L2 book for one Backpack symbol aligned with a REST `GET /api/v1/depth` snapshot.
///
/// Contract (official depth stream docs): "Get the first snapshot from the REST API. ...
/// The U of each message is the u of the message before it plus 1. If it is not, the local
/// book is no longer correct: get a new snapshot from the REST API."
///
/// Usage per connection: subscribe `depth.<symbol>`, feed every [`BackpackDepthUpdate`] to
/// [`Self::push_delta`] (buffered while unsynced), fetch the REST snapshot, then call
/// [`Self::apply_snapshot`]. The first applied delta must straddle the snapshot,
/// `U <= lastUpdateId + 1 <= u`; older deltas are discarded. Any gap, misalignment,
/// buffer overflow, or crossed result returns an error and drops back to unsynced, so the
/// book is never exposed in an unverified state. Call [`Self::reset`] on `StreamLost`.
#[derive(Debug, Clone)]
pub struct BackpackDepthSync {
    symbol: String,
    max_buffer: usize,
    buffer: VecDeque<BackpackDepthUpdate>,
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    /// `Some(id)` once synced: the last applied update ID (snapshot or delta).
    last_update_id: Option<u64>,
    /// True until the first delta after the snapshot has been aligned.
    awaiting_first_delta: bool,
}

impl BackpackDepthSync {
    pub fn new(symbol: impl Into<String>) -> Self {
        Self::with_buffer(symbol, DEFAULT_DEPTH_SYNC_BUFFER)
    }

    pub fn with_buffer(symbol: impl Into<String>, max_buffer: usize) -> Self {
        Self {
            symbol: symbol.into(),
            max_buffer: max_buffer.max(1),
            buffer: VecDeque::new(),
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            last_update_id: None,
            awaiting_first_delta: false,
        }
    }

    pub fn is_synced(&self) -> bool {
        self.last_update_id.is_some()
    }

    pub fn last_update_id(&self) -> Option<u64> {
        self.last_update_id
    }

    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    pub fn best_bid(&self) -> Option<(Decimal, Decimal)> {
        self.last_update_id?;
        self.bids.iter().next_back().map(|(p, q)| (*p, *q))
    }

    pub fn best_ask(&self) -> Option<(Decimal, Decimal)> {
        self.last_update_id?;
        self.asks.iter().next().map(|(p, q)| (*p, *q))
    }

    /// Drop all state; required after a stream loss or a sync error.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.bids.clear();
        self.asks.clear();
        self.last_update_id = None;
        self.awaiting_first_delta = false;
    }

    /// Feed one delta. Returns `Ok(true)` when it was applied to a synced book, `Ok(false)`
    /// when it was buffered (unsynced) or already covered by the snapshot.
    pub fn push_delta(&mut self, delta: BackpackDepthUpdate) -> Result<bool> {
        ensure!(
            delta.symbol == self.symbol,
            "Backpack depth sync symbol mismatch: expected {}, got {}",
            self.symbol,
            delta.symbol
        );
        if self.last_update_id.is_none() {
            if self.buffer.len() >= self.max_buffer {
                self.reset();
                bail!(
                    "Backpack depth buffer overflow on {} before snapshot; refetch",
                    self.symbol
                );
            }
            self.buffer.push_back(delta);
            return Ok(false);
        }
        let result = self.apply_synced(&delta);
        if result.is_err() {
            self.reset();
        }
        result
    }

    /// Align the buffered deltas with a REST snapshot and mark the book synced.
    pub fn apply_snapshot(&mut self, snapshot: &BackpackDepthSnapshot) -> Result<()> {
        let buffered = std::mem::take(&mut self.buffer);
        self.bids = snapshot.bids.iter().copied().collect();
        self.asks = snapshot.asks.iter().copied().collect();
        self.last_update_id = Some(snapshot.last_update_id);
        self.awaiting_first_delta = true;
        for delta in &buffered {
            if let Err(err) = self.apply_synced(delta) {
                self.reset();
                return Err(err);
            }
        }
        Ok(())
    }

    fn apply_synced(&mut self, delta: &BackpackDepthUpdate) -> Result<bool> {
        let last = self
            .last_update_id
            .context("Backpack depth sync applied while unsynced")?;
        let next = last
            .checked_add(1)
            .context("Backpack depth update ID overflow")?;
        if self.awaiting_first_delta {
            if delta.last_update_id < next {
                // Fully covered by the snapshot.
                return Ok(false);
            }
            ensure!(
                delta.first_update_id <= next,
                "Backpack depth snapshot misaligned on {}: lastUpdateId={last}, first delta U={}",
                self.symbol,
                delta.first_update_id
            );
            self.awaiting_first_delta = false;
        } else {
            ensure!(
                delta.first_update_id == next,
                "Backpack depth sequence gap on {}: expected {next}, got {}",
                self.symbol,
                delta.first_update_id
            );
        }
        for &(px, qty) in &delta.bids {
            if qty.is_zero() {
                self.bids.remove(&px);
            } else {
                self.bids.insert(px, qty);
            }
        }
        for &(px, qty) in &delta.asks {
            if qty.is_zero() {
                self.asks.remove(&px);
            } else {
                self.asks.insert(px, qty);
            }
        }
        self.last_update_id = Some(delta.last_update_id);
        if let (Some((bid, _)), Some((ask, _))) =
            (self.bids.iter().next_back(), self.asks.iter().next())
        {
            ensure!(
                bid < ask,
                "crossed Backpack depth book on {}: bid={bid} ask={ask}",
                self.symbol
            );
        }
        Ok(true)
    }
}

enum BackpackWsCmd {
    Shutdown,
}

/// Event-driven Backpack WS client emitting `StreamLost` for automatic REST fallback.
pub struct BackpackWsClient {
    cmd_tx: mpsc::Sender<BackpackWsCmd>,
    event_rx: mpsc::Receiver<BackpackWsEvent>,
    metrics: Arc<BackpackWsMetrics>,
    join: Option<JoinHandle<()>>,
}

impl BackpackWsClient {
    pub fn spawn(cfg: BackpackWsConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(16));
        let metrics = Arc::new(BackpackWsMetrics::default());
        let m = Arc::clone(&metrics);
        let join = tokio::spawn(run_backpack_ws_loop(cfg, cmd_rx, event_tx, m));
        Self {
            cmd_tx,
            event_rx,
            metrics,
            join: Some(join),
        }
    }

    pub async fn recv(&mut self) -> Option<BackpackWsEvent> {
        self.event_rx.recv().await
    }

    pub fn metrics(&self) -> &BackpackWsMetrics {
        &self.metrics
    }

    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(BackpackWsCmd::Shutdown).await;
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for BackpackWsClient {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

/// Wait out one backoff step. Returns `false` when the client was shut down meanwhile.
async fn backoff_or_shutdown(
    backoff: &mut ReconnectBackoff,
    cmd_rx: &mut mpsc::Receiver<BackpackWsCmd>,
) -> bool {
    let delay = backoff.next_delay();
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        cmd = cmd_rx.recv() => !matches!(cmd, Some(BackpackWsCmd::Shutdown) | None),
    }
}

async fn run_backpack_ws_loop(
    mut cfg: BackpackWsConfig,
    mut cmd_rx: mpsc::Receiver<BackpackWsCmd>,
    event_tx: mpsc::Sender<BackpackWsEvent>,
    metrics: Arc<BackpackWsMetrics>,
) {
    let mut epoch: u64 = 0;
    let mut backoff = std::mem::take(&mut cfg.reconnect_backoff);

    loop {
        match cmd_rx.try_recv() {
            Ok(BackpackWsCmd::Shutdown) | Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }

        epoch += 1;
        metrics.connection_epoch.store(epoch, Ordering::Relaxed);
        let mut parse_state = BackpackWsParseState::default();

        let (mut ws, _) = match connect_async_with_config(&cfg.endpoint_url, None, true).await {
            Ok(conn) => conn,
            Err(err) => {
                metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx
                    .send(BackpackWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("Backpack WS connect failed: {err}"),
                    })
                    .await;
                if !cfg.auto_reconnect || !backoff_or_shutdown(&mut backoff, &mut cmd_rx).await {
                    break;
                }
                continue;
            }
        };
        let connected_at = Instant::now();

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let sub_id = format!("aleph-sub-{epoch}");
        let sub_msg = match build_subscribe_message(&cfg, now_ms, Some(&sub_id)) {
            Ok(s) => s,
            Err(err) => {
                metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx
                    .send(BackpackWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("Backpack subscribe build error: {err}"),
                    })
                    .await;
                break;
            }
        };

        if let Err(err) = ws.send(Message::Text(sub_msg.into())).await {
            metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(BackpackWsEvent::StreamLost {
                    connection_epoch: epoch,
                    reason: format!("Backpack subscribe send failed: {err}"),
                })
                .await;
            if !cfg.auto_reconnect || !backoff_or_shutdown(&mut backoff, &mut cmd_rx).await {
                break;
            }
            continue;
        }

        // `Connected` is emitted when the acknowledgement arrives (see `handle_backpack_frame`).
        parse_state.expect_subscribe_ack(sub_id, epoch);
        let ack_sleep = tokio::time::sleep(cfg.subscribe_ack_timeout);
        tokio::pin!(ack_sleep);

        let stale_sleep = tokio::time::sleep(
            cfg.stale_timeout
                .unwrap_or_else(|| Duration::from_secs(86_400)),
        );
        tokio::pin!(stale_sleep);

        let mut ping_interval = tokio::time::interval_at(
            Instant::now() + cfg.ping_interval,
            cfg.ping_interval.max(Duration::from_millis(5)),
        );
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut lost_reason: Option<String> = None;
        let mut shutdown = false;

        loop {
            tokio::select! {
                biased;

                msg_opt = ws.next() => {
                    match msg_opt {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                            match handle_backpack_frame(text.as_str(), &mut parse_state) {
                                Ok(Some(ev)) => {
                                    match &ev {
                                        BackpackWsEvent::BookTicker(_) => {
                                            metrics.ticker_updates.fetch_add(1, Ordering::Relaxed);
                                        }
                                        BackpackWsEvent::DepthUpdate(_) => {
                                            metrics.depth_updates.fetch_add(1, Ordering::Relaxed);
                                        }
                                        BackpackWsEvent::OrderUpdate(_) => {
                                            metrics.order_updates.fetch_add(1, Ordering::Relaxed);
                                        }
                                        BackpackWsEvent::Connected { .. }
                                        | BackpackWsEvent::StreamLost { .. } => {}
                                    }
                                    if event_tx.send(ev).await.is_err() {
                                        shutdown = true;
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    lost_reason = Some(format!("Backpack WS frame error: {err}"));
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                            if let Err(err) = ws.send(Message::Pong(payload)).await {
                                lost_reason = Some(format!("Backpack WS pong failed: {err}"));
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let code = frame.map(|f| u16::from(f.code));
                            lost_reason = Some(format!("Backpack WS closed (code={code:?})"));
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            lost_reason = Some(format!("Backpack WS read error: {err}"));
                            break;
                        }
                        None => {
                            lost_reason = Some("Backpack WS stream ended unexpectedly".to_owned());
                            break;
                        }
                    }
                }

                _ = ping_interval.tick() => {
                    if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                        lost_reason = Some(format!("Backpack WS ping failed: {err}"));
                        break;
                    }
                }

                _ = &mut stale_sleep, if cfg.stale_timeout.is_some() => {
                    lost_reason = Some("Backpack WS stale timeout".to_owned());
                    break;
                }

                _ = &mut ack_sleep, if parse_state.awaiting_subscribe_ack() => {
                    lost_reason = Some("Backpack WS subscribe acknowledgement timeout".to_owned());
                    break;
                }

                cmd = cmd_rx.recv() => {
                    if matches!(cmd, Some(BackpackWsCmd::Shutdown) | None) {
                        shutdown = true;
                        let _ = ws.close(None).await;
                        break;
                    }
                }
            }
        }

        if shutdown {
            break;
        }

        if connected_at.elapsed() >= backoff.stable_after() {
            backoff.reset();
        }

        if let Some(reason) = lost_reason {
            metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(BackpackWsEvent::StreamLost {
                    connection_epoch: epoch,
                    reason,
                })
                .await;
        }

        if !cfg.auto_reconnect || !backoff_or_shutdown(&mut backoff, &mut cmd_rx).await {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use ed25519_dalek::{Signature, SigningKey, Verifier};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[tokio::test]
    async fn authenticated_ws_verifies_subscribe_signature_parses_streams_and_emits_stream_lost() {
        let key = SigningKey::from_bytes(&[41_u8; 32]);
        let verifying = key.verifying_key();
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            let msg = ws.next().await.unwrap().unwrap();
            let sub_txt = match msg {
                Message::Text(t) => t,
                other => panic!("expected text subscribe, got {other:?}"),
            };
            let sub_json: serde_json::Value = serde_json::from_str(sub_txt.as_str()).unwrap();
            assert_eq!(sub_json["method"], "SUBSCRIBE");
            assert_eq!(
                sub_json["params"],
                json!([
                    "bookTicker.SOL_USDC_PERP",
                    "depth.SOL_USDC_PERP",
                    "account.orderUpdate.SOL_USDC_PERP"
                ])
            );
            let sig_arr = sub_json["signature"].as_array().unwrap();
            assert_eq!(sig_arr.len(), 4);
            let api_key = sig_arr[0].as_str().unwrap();
            let sig_b64 = sig_arr[1].as_str().unwrap();
            let ts = sig_arr[2].as_str().unwrap();
            let win = sig_arr[3].as_str().unwrap();
            assert_eq!(api_key, BASE64.encode(verifying.as_bytes()));
            let sig = Signature::from_slice(&BASE64.decode(sig_b64).unwrap()).unwrap();
            let payload = format!("instruction=subscribe&timestamp={ts}&window={win}");
            verifying.verify(payload.as_bytes(), &sig).unwrap();
            // Acknowledge the subscribe with the echoed request id.
            assert_eq!(sub_json["id"], "aleph-sub-1");
            ws.send(Message::Text(
                json!({"error": null, "id": sub_json["id"]})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            // BookTicker update.
            ws.send(Message::Text(
                json!({
                    "stream": "bookTicker.SOL_USDC_PERP",
                    "data": {
                        "e": "bookTicker",
                        "E": 1794325133000001_u64,
                        "T": 1794325133000000_u64,
                        "s": "SOL_USDC_PERP",
                        "b": "140.10",
                        "B": "10.0",
                        "a": "140.20",
                        "A": "8.0",
                        "u": 1001
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Depth delta 1.
            ws.send(Message::Text(
                json!({
                    "stream": "depth.SOL_USDC_PERP",
                    "data": {
                        "e": "depth",
                        "E": 1794325133000100_u64,
                        "T": 1794325133000090_u64,
                        "s": "SOL_USDC_PERP",
                        "U": 1002,
                        "u": 1003,
                        "b": [["140.15", "2.5"]],
                        "a": [["140.25", "0"]]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Authenticated orderUpdate.
            ws.send(Message::Text(
                json!({
                    "stream": "account.orderUpdate.SOL_USDC_PERP",
                    "data": {
                        "e": "orderFill",
                        "E": 1794325133000200_u64,
                        "T": 1794325133000190_u64,
                        "s": "SOL_USDC_PERP",
                        "i": "bp-ord-99",
                        "c": 77,
                        "S": "Bid",
                        "o": "Limit",
                        "f": "GTC",
                        "q": "2.0",
                        "p": "140.15",
                        "X": "PartiallyFilled",
                        "l": "0.5",
                        "z": "0.5",
                        "L": "140.15",
                        "t": 555,
                        "m": true,
                        "n": "0.01",
                        "N": "USDC",
                        "r": false,
                        "y": true,
                        "O": "USER",
                        "V": "RejectTaker",
                        "Z": "70.075"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Inject depth sequence gap (expected 1004, send U=1010) -> fail-closed StreamLost.
            ws.send(Message::Text(
                json!({
                    "stream": "depth.SOL_USDC_PERP",
                    "data": {
                        "e": "depth",
                        "E": 1794325133000300_u64,
                        "T": 1794325133000290_u64,
                        "s": "SOL_USDC_PERP",
                        "U": 1010,
                        "u": 1011,
                        "b": [],
                        "a": []
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        });

        let mut cfg = BackpackWsConfig::with_url(
            format!("ws://{addr}"),
            vec![
                BackpackWsStream::BookTicker("SOL_USDC_PERP".into()),
                BackpackWsStream::Depth("SOL_USDC_PERP".into()),
                BackpackWsStream::OrderUpdateSymbol("SOL_USDC_PERP".into()),
            ],
            Some(signer),
        )
        .unwrap();
        cfg.auto_reconnect = false;
        let mut client = BackpackWsClient::spawn(cfg);

        assert!(matches!(
            client.recv().await,
            Some(BackpackWsEvent::Connected {
                connection_epoch: 1
            })
        ));
        match client.recv().await.unwrap() {
            BackpackWsEvent::BookTicker(tick) => {
                assert_eq!(tick.symbol, "SOL_USDC_PERP");
                assert_eq!(tick.bid_price, Some("140.10".parse::<Decimal>().unwrap()));
                assert_eq!(tick.ask_price, Some("140.20".parse::<Decimal>().unwrap()));
                assert_eq!(tick.event_time_us, 1_794_325_133_000_001);
            }
            other => panic!("expected BookTicker, got {other:?}"),
        }
        match client.recv().await.unwrap() {
            BackpackWsEvent::DepthUpdate(d) => {
                assert_eq!(d.first_update_id, 1002);
                assert_eq!(d.last_update_id, 1003);
            }
            other => panic!("expected DepthUpdate, got {other:?}"),
        }
        match client.recv().await.unwrap() {
            BackpackWsEvent::OrderUpdate(ord) => {
                assert_eq!(ord.order_id, "bp-ord-99");
                assert_eq!(ord.status, "PartiallyFilled");
                assert_eq!(ord.is_maker, Some(true));
                assert_eq!(ord.fee_symbol.as_deref(), Some("USDC"));
                assert_eq!(ord.post_only, Some(true));
                assert_eq!(ord.origin.as_deref(), Some("USER"));
                assert_eq!(ord.trigger_price, None);
            }
            other => panic!("expected OrderUpdate, got {other:?}"),
        }
        match client.recv().await.unwrap() {
            BackpackWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("sequence gap"), "unexpected: {reason}");
            }
            other => panic!("expected StreamLost on depth gap, got {other:?}"),
        }

        client.shutdown().await;
        srv.await.unwrap();
    }

    #[test]
    fn connected_is_emitted_only_for_the_pending_subscribe_ack() {
        let mut state = BackpackWsParseState::default();
        let ack = |id: &str| json!({"error": null, "id": id}).to_string();
        // No pending subscribe: acknowledgements are ignored.
        assert_eq!(
            handle_backpack_frame(&ack("aleph-sub-3"), &mut state).unwrap(),
            None
        );
        state.expect_subscribe_ack("aleph-sub-3", 3);
        assert!(state.awaiting_subscribe_ack());
        // Another request's id or an id-less frame does not signal readiness.
        assert_eq!(
            handle_backpack_frame(&ack("other"), &mut state).unwrap(),
            None
        );
        assert_eq!(
            handle_backpack_frame(r#"{"error":null}"#, &mut state).unwrap(),
            None
        );
        assert_eq!(
            handle_backpack_frame(&ack("aleph-sub-3"), &mut state).unwrap(),
            Some(BackpackWsEvent::Connected {
                connection_epoch: 3
            })
        );
        assert!(!state.awaiting_subscribe_ack());
        // Duplicate acknowledgement: no second Connected.
        assert_eq!(
            handle_backpack_frame(&ack("aleph-sub-3"), &mut state).unwrap(),
            None
        );
        // A rejected subscribe is an error frame and fails closed.
        state.expect_subscribe_ack("aleph-sub-4", 4);
        let rejected =
            json!({"error": {"code": "INVALID_CLIENT_REQUEST", "message": "x"}, "id": "aleph-sub-4"})
                .to_string();
        assert!(handle_backpack_frame(&rejected, &mut state).is_err());
    }

    #[test]
    fn subscribe_message_carries_id_and_rejects_out_of_range_window() {
        let key = SigningKey::from_bytes(&[42_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let mut cfg =
            BackpackWsConfig::new(vec![BackpackWsStream::OrderUpdateAll], Some(signer)).unwrap();
        let msg: serde_json::Value = serde_json::from_str(
            &build_subscribe_message(&cfg, 1_794_325_133_000, Some("aleph-sub-1")).unwrap(),
        )
        .unwrap();
        assert_eq!(msg["id"], "aleph-sub-1");
        assert_eq!(msg["signature"][3], "5000");
        for bad in [0, super::super::signing::MAX_WINDOW_MS + 1, 600_001] {
            cfg.window_ms = bad;
            assert!(
                build_subscribe_message(&cfg, 1_794_325_133_000, None).is_err(),
                "{bad}"
            );
        }
        cfg.window_ms = super::super::signing::MAX_WINDOW_MS;
        assert!(build_subscribe_message(&cfg, 1_794_325_133_000, None).is_ok());
    }

    #[tokio::test]
    async fn missing_subscribe_ack_times_out_without_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let _sub = ws.next().await;
            // Never acknowledge; hold the socket until the client gives up.
            while let Some(Ok(_)) = ws.next().await {}
        });
        let mut cfg = BackpackWsConfig::with_url(
            format!("ws://{addr}"),
            vec![BackpackWsStream::BookTicker("SOL_USDC".into())],
            None,
        )
        .unwrap();
        cfg.auto_reconnect = false;
        cfg.subscribe_ack_timeout = Duration::from_millis(50);
        let mut client = BackpackWsClient::spawn(cfg);
        match client.recv().await.unwrap() {
            BackpackWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("acknowledgement timeout"), "{reason}");
            }
            other => panic!("expected StreamLost, got {other:?}"),
        }
        client.shutdown().await;
        srv.abort();
    }

    #[test]
    fn private_stream_config_requires_signer_and_rejects_crossed_book_ticker() {
        assert!(BackpackWsConfig::new(vec![BackpackWsStream::OrderUpdateAll], None).is_err());
        let mut state = BackpackWsParseState::default();
        let crossed = json!({
            "stream": "bookTicker.BTC_USDC_PERP",
            "data": {
                "e": "bookTicker",
                "E": 1794325133000001_u64,
                "T": 1794325133000000_u64,
                "s": "BTC_USDC_PERP",
                "b": "90010",
                "B": "1",
                "a": "90005",
                "A": "1",
                "u": 1
            }
        })
        .to_string();
        assert!(handle_backpack_frame(&crossed, &mut state).is_err());
    }

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn depth(
        u_first: u64,
        u_last: u64,
        bids: &[(&str, &str)],
        asks: &[(&str, &str)],
    ) -> BackpackDepthUpdate {
        BackpackDepthUpdate {
            symbol: "SOL_USDC".into(),
            first_update_id: u_first,
            last_update_id: u_last,
            bids: bids.iter().map(|(p, q)| (dec(p), dec(q))).collect(),
            asks: asks.iter().map(|(p, q)| (dec(p), dec(q))).collect(),
            event_time_us: 1_730_225_495_648_996,
            engine_time_us: 1_730_225_495_647_080,
        }
    }

    fn snapshot(last_update_id: u64) -> BackpackDepthSnapshot {
        BackpackDepthSnapshot {
            last_update_id,
            timestamp_us: 1_684_026_955_123_456,
            bids: vec![
                (dec("20.5"), dec("499.555")),
                (dec("20.12"), dec("255.123")),
            ],
            asks: vec![(dec("21.9"), dec("500.123")), (dec("22.1"), dec("2321.11"))],
        }
    }

    #[test]
    fn trigger_order_update_maps_p_to_trigger_price_and_y_to_post_only() {
        let mut state = BackpackWsParseState::default();
        // triggerPlaced for a stop: P is a STRING trigger price; it must not kill the stream.
        let raw = json!({
            "stream": "account.orderUpdate",
            "data": {
                "e": "triggerPlaced", "E": 1730225495648996_u64, "T": 1730225495647080_u64,
                "s": "SOL_USDC_PERP", "i": "1111343026172067", "S": "Ask", "o": "MARKET",
                "f": "GTC", "q": "1.5", "X": "TriggerPending", "z": "0", "Z": "0",
                "P": "135.25", "B": "MarkPrice", "Y": "1.5", "O": "USER",
                "V": "RejectTaker", "r": true, "t": null
            }
        })
        .to_string();
        match handle_backpack_frame(&raw, &mut state).unwrap() {
            Some(BackpackWsEvent::OrderUpdate(upd)) => {
                assert_eq!(upd.event_type, "triggerPlaced");
                assert_eq!(upd.trigger_price, Some(dec("135.25")));
                assert_eq!(upd.trigger_by.as_deref(), Some("MarkPrice"));
                assert_eq!(upd.trigger_quantity, Some(dec("1.5")));
                assert_eq!(upd.post_only, None);
                assert_eq!(upd.origin.as_deref(), Some("USER"));
                assert_eq!(upd.trade_id, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        // Liquidation-origin fill keeps origin and post-only.
        let raw = json!({
            "stream": "account.orderUpdate",
            "data": {
                "e": "orderExpired", "E": 1730225495648996_u64, "T": 1730225495647080_u64,
                "s": "SOL_USDC_PERP", "i": "2", "S": "Bid", "o": "LIMIT", "f": "GTC",
                "p": "140", "q": "1", "X": "Expired", "z": "0", "Z": "0", "y": true,
                "O": "LIQUIDATION_AUTOCLOSE", "R": "PostOnlyTaker", "V": "RejectTaker",
                "r": false, "t": null
            }
        })
        .to_string();
        match handle_backpack_frame(&raw, &mut state).unwrap() {
            Some(BackpackWsEvent::OrderUpdate(upd)) => {
                assert_eq!(upd.post_only, Some(true));
                assert_eq!(upd.origin.as_deref(), Some("LIQUIDATION_AUTOCLOSE"));
                assert_eq!(upd.expiry_reason.as_deref(), Some("PostOnlyTaker"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn book_ticker_with_null_side_is_an_event_not_a_disconnect() {
        let mut state = BackpackWsParseState::default();
        let raw = json!({
            "stream": "bookTicker.SOL_USDC",
            "data": {"e": "bookTicker", "E": 1730225495648996_u64, "T": 1730225495647080_u64,
                     "s": "SOL_USDC", "a": null, "A": null, "b": "20.5", "B": "10", "u": 7}
        })
        .to_string();
        match handle_backpack_frame(&raw, &mut state).unwrap() {
            Some(BackpackWsEvent::BookTicker(t)) => {
                assert_eq!(t.ask_price, None);
                assert_eq!(t.ask_qty, None);
                assert_eq!(t.bid_price, Some(dec("20.5")));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Price present but quantity null is malformed.
        let bad = json!({
            "stream": "bookTicker.SOL_USDC",
            "data": {"e": "bookTicker", "E": 1_u64, "T": 1_u64, "s": "SOL_USDC",
                     "a": "21", "A": null, "b": null, "B": null, "u": 8}
        })
        .to_string();
        assert!(handle_backpack_frame(&bad, &mut state).is_err());
    }

    #[test]
    fn error_frame_reason_is_summarized_without_raw_content() {
        let mut state = BackpackWsParseState::default();
        let raw = json!({"id": null, "error": {"code": "INVALID_SIGNATURE",
                         "message": "echo of signed payload"}})
        .to_string();
        let err = handle_backpack_frame(&raw, &mut state)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Backpack WS error frame (code=INVALID_SIGNATURE)");
        assert!(!err.contains("echo"));
    }

    #[test]
    fn depth_sync_buffers_until_snapshot_and_requires_straddling_first_delta() {
        let mut sync = BackpackDepthSync::new("SOL_USDC");
        assert!(
            !sync
                .push_delta(depth(95, 99, &[("20.4", "1")], &[]))
                .unwrap()
        );
        assert!(
            !sync
                .push_delta(depth(100, 102, &[("20.6", "2")], &[]))
                .unwrap()
        );
        assert!(
            !sync
                .push_delta(depth(103, 103, &[], &[("21.9", "0")]))
                .unwrap()
        );
        assert_eq!(sync.buffered(), 3);
        assert_eq!(
            sync.best_bid(),
            None,
            "unsynced book must not expose levels"
        );

        // Snapshot lastUpdateId=100: delta [95,99] is covered, [100,102] straddles 101.
        sync.apply_snapshot(&snapshot(100)).unwrap();
        assert!(sync.is_synced());
        assert_eq!(sync.last_update_id(), Some(103));
        assert_eq!(sync.best_bid(), Some((dec("20.6"), dec("2"))));
        assert_eq!(sync.best_ask(), Some((dec("22.1"), dec("2321.11"))));

        // Contiguous live delta applies; a gap resets to unsynced.
        assert!(
            sync.push_delta(depth(104, 104, &[("20.7", "1")], &[]))
                .unwrap()
        );
        assert!(sync.push_delta(depth(106, 106, &[], &[])).is_err());
        assert!(!sync.is_synced());
        assert_eq!(sync.best_bid(), None);
    }

    #[test]
    fn depth_sync_rejects_snapshot_older_than_buffered_stream_and_overflow() {
        let mut sync = BackpackDepthSync::new("SOL_USDC");
        sync.push_delta(depth(200, 205, &[], &[])).unwrap();
        // Snapshot 150: first remaining delta has U=200 > 151 -> misaligned, must refetch.
        let err = sync.apply_snapshot(&snapshot(150)).unwrap_err().to_string();
        assert!(err.contains("misaligned"), "{err}");
        assert!(!sync.is_synced());

        let mut small = BackpackDepthSync::with_buffer("SOL_USDC", 2);
        small.push_delta(depth(1, 1, &[], &[])).unwrap();
        small.push_delta(depth(2, 2, &[], &[])).unwrap();
        assert!(small.push_delta(depth(3, 3, &[], &[])).is_err());
        assert_eq!(small.buffered(), 0);

        // A delta that crosses the aligned book fails closed.
        let mut sync = BackpackDepthSync::new("SOL_USDC");
        sync.apply_snapshot(&snapshot(10)).unwrap();
        assert!(
            sync.push_delta(depth(11, 11, &[("22.0", "1")], &[]))
                .is_err()
        );
        assert!(!sync.is_synced());
    }

    #[test]
    fn parse_state_sequence_check_uses_checked_increment() {
        let mut state = BackpackWsParseState::default();
        state
            .depth_last_update_id
            .insert("SOL_USDC".to_owned(), u64::MAX);
        let raw = json!({
            "stream": "depth.SOL_USDC",
            "data": {"e": "depth", "E": 1_u64, "T": 1_u64, "s": "SOL_USDC",
                     "U": 1, "u": 1, "b": [], "a": []}
        })
        .to_string();
        let err = handle_backpack_frame(&raw, &mut state)
            .unwrap_err()
            .to_string();
        assert!(err.contains("overflow"), "{err}");
    }

    #[tokio::test]
    async fn reconnect_backs_off_between_connect_failures() {
        let addr = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let mut cfg = BackpackWsConfig::with_url(
            format!("ws://{addr}"),
            vec![BackpackWsStream::BookTicker("SOL_USDC".into())],
            None,
        )
        .unwrap();
        cfg.reconnect_backoff = ReconnectBackoff::with_limits(
            Duration::from_millis(40),
            Duration::from_millis(400),
            Duration::from_secs(60),
        );
        let mut client = BackpackWsClient::spawn(cfg);
        let mut stamps = Vec::new();
        for _ in 0..4 {
            match client.recv().await.unwrap() {
                BackpackWsEvent::StreamLost { reason, .. } => {
                    assert!(reason.contains("connect failed"));
                    stamps.push(Instant::now());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let gaps: Vec<_> = stamps.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] >= Duration::from_millis(20), "{gaps:?}");
        assert!(gaps[2] >= Duration::from_millis(80), "{gaps:?}");
        client.shutdown().await;
    }
}
