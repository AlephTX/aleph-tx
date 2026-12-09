//! Event-driven Rust WebSocket subscriber for Arcus private streams
//! (`orders`, `userFills`, `positions`, `account`).
//!
//! Aligns with `docs/VENUE_AGNOSTIC_EXECUTION_INFRA_DESIGN_2026_11_28.md` §2.2B & §5 Phase 1B:
//! - Connects via `tokio-tungstenite` (`rustls-tls-webpki-roots` + `TCP_NODELAY`), with
//!   configurable endpoint URL so `MockWsServer` (`ws://127.0.0.1:port`) tests exercise
//!   the exact production parser and sequence tracker.
//! - Separates `openOrders` and `recentClosedOrders` in `orders` snapshots (never merges!).
//! - Normalizes `GTT` / `GTC` timeInForce equivalence.
//! - Parses `positions` as either Map (`{"15": {...}}`) on snapshot or Array (`[{...}]`) on live deltas.
//! - Handles `account` 5s full resnapshots and `{"noActivity": true}` sentinel.
//! - Tracks the account-scoped shared `sequenceNumber` (see [`AccountSequenceTracker`]):
//!   uncovered `orders` gaps trigger an in-band WS
//!   `{"type":"get","id":N,"request":{"type":"orders",...}}` reconcile (retried on `429` /
//!   `5xx`), and uncovered `userFills` gaps, regressions, and disconnects emit
//!   `PrivateWsEvent::StreamLost` so the consumer backfills over REST.
//! - Ignores `degraded` subscribe frames; the server retries and later sends `subscribed`.
//! - Reconnects with capped exponential backoff and jitter.
//! - Performs proactive graceful rollover before Arcus's `24h` auto-close (`82_800s` default).

use super::{Network, Side};
use crate::transport::ReconnectBackoff;
use anyhow::{Context, Result, anyhow, ensure};
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

/// Default proactive connection rollover age (`23h`, safely below Arcus's `24h` auto-close).
///
/// Defined here so the live private stream does not depend on `crate::transport`;
/// `transport` re-exports it.
pub const DEFAULT_MAX_CONNECTION_AGE: Duration = Duration::from_secs(82_800);

/// Encode an in-band WS `get` request for `orders` reconciliation (§2.2B).
pub fn encode_ws_get_orders(
    id: u64,
    address: &str,
    account_index: u8,
    market: Option<&str>,
) -> Result<String> {
    ensure!(id > 0, "Arcus WS get id must be >= 1");
    ensure!(
        account_index < 10,
        "Arcus account index must be 0 through 9"
    );
    #[derive(Serialize)]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        msg_type: &'static str,
        id: u64,
        request: Request<'a>,
    }
    #[derive(Serialize)]
    struct Request<'a> {
        #[serde(rename = "type")]
        req_type: &'static str,
        payload: Payload<'a>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Payload<'a> {
        address: &'a str,
        account_index: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        market: Option<&'a str>,
    }
    Ok(serde_json::to_string(&Envelope {
        msg_type: "get",
        id,
        request: Request {
            req_type: "orders",
            payload: Payload {
                address,
                account_index,
                market,
            },
        },
    })?)
}

/// Arcus private WS channel names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivateChannel {
    Orders = 0,
    UserFills = 1,
    Positions = 2,
    Account = 3,
}

impl PrivateChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Orders => "orders",
            Self::UserFills => "userFills",
            Self::Positions => "positions",
            Self::Account => "account",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "orders" => Some(Self::Orders),
            "userFills" => Some(Self::UserFills),
            "positions" => Some(Self::Positions),
            "account" => Some(Self::Account),
            _ => None,
        }
    }
}

/// Normalized Arcus time-in-force treating wire `"GTT"` and `"GTC"` identically (§2.2B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArcusTimeInForce {
    Gtt,
    Fok,
    Ioc,
    Alo,
    Other(String),
}

impl ArcusTimeInForce {
    pub fn from_wire(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("GTT") || raw.eq_ignore_ascii_case("GTC") {
            Self::Gtt
        } else if raw.eq_ignore_ascii_case("FOK") {
            Self::Fok
        } else if raw.eq_ignore_ascii_case("IOC") {
            Self::Ioc
        } else if raw.eq_ignore_ascii_case("ALO") {
            Self::Alo
        } else {
            Self::Other(raw.to_owned())
        }
    }

    pub const fn is_gtt_equivalent(&self) -> bool {
        matches!(self, Self::Gtt)
    }
}

impl<'de> Deserialize<'de> for ArcusTimeInForce {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_wire(&raw))
    }
}

fn deserialize_decimal_flexible<'de, D>(deserializer: D) -> std::result::Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Str(String),
        Float(f64),
        Int(i64),
        Uint(u64),
    }
    match NumOrStr::deserialize(deserializer)? {
        NumOrStr::Str(s) => s.parse::<Decimal>().map_err(serde::de::Error::custom),
        NumOrStr::Float(f) => Decimal::try_from(f).map_err(serde::de::Error::custom),
        NumOrStr::Int(i) => Ok(Decimal::from(i)),
        NumOrStr::Uint(u) => Ok(Decimal::from(u)),
    }
}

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
            if s.trim().is_empty() {
                Ok(None)
            } else {
                s.parse::<Decimal>()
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

fn deserialize_u64_flexible<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum U64OrStr {
        Num(u64),
        Str(String),
    }
    match U64OrStr::deserialize(deserializer)? {
        U64OrStr::Num(n) => Ok(n),
        U64OrStr::Str(s) => s.trim().parse::<u64>().map_err(serde::de::Error::custom),
    }
}

fn deserialize_opt_u64_flexible<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptU64 {
        Null,
        Num(u64),
        Str(String),
    }
    match Option::<OptU64>::deserialize(deserializer)? {
        None | Some(OptU64::Null) => Ok(None),
        Some(OptU64::Num(n)) => Ok(Some(n)),
        Some(OptU64::Str(s)) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Order side on Arcus private streams (`"BUY"` / `"SELL"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum PrivateOrderSide {
    Buy,
    Sell,
}

impl From<PrivateOrderSide> for Side {
    fn from(s: PrivateOrderSide) -> Self {
        match s {
            PrivateOrderSide::Buy => Self::Buy,
            PrivateOrderSide::Sell => Self::Sell,
        }
    }
}

/// Order entry from Arcus `orders` WS stream (`openOrders`, `recentClosedOrders`, or delta).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcusWsOrder {
    pub order_id: String,
    #[serde(default)]
    pub client_id: Option<String>,
    pub market_id: u16,
    #[serde(default)]
    pub market_display_name: Option<String>,
    pub side: PrivateOrderSide,
    pub status: String,
    #[serde(default)]
    pub time_in_force: Option<ArcusTimeInForce>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub original_size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub remaining_size: Decimal,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub good_til_time: Option<u64>,
    #[serde(default)]
    pub cancel_reason: Option<String>,
    #[serde(default)]
    pub rejection_reason: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub sequence_number: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub created_at: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub updated_at: Option<u64>,
}

/// Liquidation metadata attached to a fill when liquidation or ADL occurs (§2.2B).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcusLiquidationInfo {
    pub method: String,
    pub liquidated_user: String,
}

/// Fill entry from Arcus `userFills` WS stream.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcusWsFill {
    pub trade_id: String,
    pub order_id: String,
    pub market_id: u16,
    #[serde(default)]
    pub market_display_name: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    pub side: PrivateOrderSide,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub original_size: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub fee: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub closed_pnl: Option<Decimal>,
    pub role: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub remaining_size: Option<Decimal>,
    #[serde(default)]
    pub position_effect: Option<String>,
    #[serde(deserialize_with = "deserialize_u64_flexible")]
    pub created_at: u64,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub sequence_number: Option<u64>,
    #[serde(default)]
    pub liquidation: Option<ArcusLiquidationInfo>,
}

/// Position entry from Arcus `positions` WS stream (Map on snapshot, Array on live update).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcusWsPosition {
    pub market_id: u16,
    #[serde(default)]
    pub market_display_name: String,
    #[serde(default)]
    pub side: String,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub entry_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub unrealized_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub sequence_number: Option<u64>,
}

/// Account snapshot from Arcus `account` WS stream (every 5s when active).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArcusWsAccountSnapshot {
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub account_index: Option<u8>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub account_equity: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub free_collateral: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub net_quote_balance: Decimal,
    #[serde(
        default,
        alias = "sequenceNumber",
        deserialize_with = "deserialize_opt_u64_flexible"
    )]
    pub last_sequence_id: Option<u64>,
}

/// Events emitted by [`ArcusPrivateWs`] over a bounded `mpsc` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivateWsEvent {
    Connected {
        connection_epoch: u64,
    },
    GracefulReconnect {
        connection_epoch: u64,
        reason: &'static str,
    },
    StreamLost {
        connection_epoch: u64,
        reason: String,
    },
    /// Snapshot of `orders` keeping `open_orders` and `recent_closed_orders` strictly separate.
    OrdersSnapshot {
        open_orders: Vec<ArcusWsOrder>,
        recent_closed_orders: Vec<ArcusWsOrder>,
        sequence_number: Option<u64>,
    },
    OrderUpdates {
        orders: Vec<ArcusWsOrder>,
        sequence_number: Option<u64>,
    },
    /// Response to an in-band WS `{"type":"get","id":N,"request":{"type":"orders",...}}` query.
    ///
    /// The documented `get orders` result carries no snapshot sequence, so `sequence_number`
    /// is usually `None` and the result is **unordered** relative to `OrderUpdates`. The
    /// consumer must not let it overwrite newer terminal state. As a guard, `open_orders`
    /// omits any order that received an `orders` delta after the request was sent unless the
    /// row's own `sequenceNumber` is at least that delta's. `recent_closed_orders` is passed
    /// through unchanged because terminal rows cannot be made stale by a later delta.
    OrdersReconciled {
        id: Option<u64>,
        open_orders: Vec<ArcusWsOrder>,
        recent_closed_orders: Vec<ArcusWsOrder>,
        sequence_number: Option<u64>,
    },
    /// An in-band `get orders` was sent for an uncovered `orders` sequence gap. Emitted again
    /// with a new `id` each time a failed (`429` / `5xx`) request is retried.
    ReconciliationRequested {
        id: u64,
        prev_seq: u64,
        new_seq: u64,
    },
    FillsSnapshot {
        fills: Vec<ArcusWsFill>,
        sequence_number: Option<u64>,
    },
    FillUpdates {
        fills: Vec<ArcusWsFill>,
        sequence_number: Option<u64>,
    },
    PositionsUpdate {
        is_snapshot: bool,
        positions: Vec<ArcusWsPosition>,
        sequence_number: Option<u64>,
    },
    AccountSnapshot(ArcusWsAccountSnapshot),
    AccountNoActivity {
        account_index: u8,
        sequence_number: Option<u64>,
    },
}

/// Configuration for [`ArcusPrivateWs`].
#[derive(Debug, Clone)]
pub struct ArcusPrivateWsConfig {
    pub endpoint_url: String,
    pub address: String,
    pub account_index: u8,
    pub market: Option<String>,
    pub n_fills: Option<u32>,
    pub fills_snapshot: bool,
    pub channels: Vec<PrivateChannel>,
    pub max_connection_age: Duration,
    pub ping_interval: Duration,
    pub stale_timeout: Option<Duration>,
    /// Base delay of the capped exponential reconnect backoff ([`ReconnectBackoff`]). Arcus
    /// allows 50 new connections per minute per IP (rate-limits.md), shared with every
    /// other client on the host, so failures back off instead of retrying at this interval.
    pub reconnect_backoff: Duration,
    /// Upper bound of the reconnect backoff.
    pub reconnect_backoff_max: Duration,
    /// Connection uptime after which the reconnect backoff resets.
    pub reconnect_stable_after: Duration,
    /// How long each `userFills` sequence gap may wait for sibling-channel frames to account
    /// for it before the stream is declared lost (see [`AccountSequenceTracker`]). Every gap
    /// gets its own deadline.
    pub fills_gap_grace: Duration,
    /// Check `userFills` sequence gaps (default `false`).
    ///
    /// websocket.md "Sequence numbers" lists `Order.sequenceNumber`, `AccountUpdate` and the
    /// `account` / `positions` `lastSequenceId` under the per-account counter, but not
    /// `userFills.sequenceNumber`, and it does not say whether a fill, its order update and
    /// its position update consume one number or three. If the guess is wrong, a normal fill
    /// cycle leaves numbers unaccounted for and every fill ends in `StreamLost` and a
    /// reconnect. Enable this only after a live capture shows fill rows on the account
    /// counter, with a distinct number per fill, order and position row. Only effective with
    /// `orders` also subscribed.
    pub check_fills_gaps: bool,
    /// Deadline for an in-band `get orders` reply. A request without a reply by then counts
    /// as a failed attempt and is retried (see `GET_ORDERS_MAX_ATTEMPTS`).
    pub get_orders_timeout: Duration,
    pub event_channel_capacity: usize,
    pub command_channel_capacity: usize,
    pub auto_reconnect: bool,
}

impl ArcusPrivateWsConfig {
    pub fn default_ws_url(network: Network) -> &'static str {
        match network {
            Network::Mainnet => "wss://api.arcus.xyz/v1/ws",
            Network::Testnet => "wss://api.testnet.arcus.xyz/v1/ws",
        }
    }

    pub fn new(endpoint_url: impl Into<String>, address: &str, account_index: u8) -> Result<Self> {
        super::super::hyperliquid::validate_hex(address, 20)?;
        ensure!(
            account_index < 10,
            "Arcus account index must be 0 through 9"
        );
        Ok(Self {
            endpoint_url: endpoint_url.into(),
            address: address.to_ascii_lowercase(),
            account_index,
            market: None,
            n_fills: None,
            fills_snapshot: true,
            channels: vec![
                PrivateChannel::Orders,
                PrivateChannel::UserFills,
                PrivateChannel::Positions,
                PrivateChannel::Account,
            ],
            max_connection_age: DEFAULT_MAX_CONNECTION_AGE,
            ping_interval: Duration::from_secs(15),
            stale_timeout: None,
            reconnect_backoff: Duration::from_millis(200),
            reconnect_backoff_max: Duration::from_secs(30),
            reconnect_stable_after: Duration::from_secs(60),
            fills_gap_grace: Duration::from_secs(2),
            check_fills_gaps: false,
            get_orders_timeout: Duration::from_secs(5),
            event_channel_capacity: 1024,
            command_channel_capacity: 64,
            auto_reconnect: true,
        })
    }
}

/// Most disjoint sequence ranges kept per coverage set; the lowest are dropped first.
const MAX_TRACKED_SEQ_RANGES: usize = 4_096;
/// Most unobserved sequence numbers a `userFills` gap may wait on before it is declared lost.
const MAX_PENDING_FILLS_GAP: u64 = 4_096;

/// Inclusive, disjoint, coalesced `u64` ranges.
#[derive(Debug, Default)]
struct SeqRanges {
    ranges: BTreeMap<u64, u64>,
}

impl SeqRanges {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    fn total(&self) -> u64 {
        self.ranges
            .iter()
            .map(|(a, b)| b - a + 1)
            .fold(0, u64::saturating_add)
    }

    fn insert(&mut self, s: u64) {
        let mut start = s;
        if let Some((&a, &b)) = self.ranges.range(..=s).next_back() {
            if s <= b {
                return;
            }
            if b.checked_add(1) == Some(s) {
                start = a;
            }
        }
        let mut end = s;
        if let Some(next) = s.checked_add(1)
            && let Some(e) = self.ranges.remove(&next)
        {
            end = e;
        }
        self.ranges.insert(start, end);
        while self.ranges.len() > MAX_TRACKED_SEQ_RANGES {
            self.ranges.pop_first();
        }
    }

    /// Insert `[lo, hi]`, which must lie above every stored number.
    fn push_above(&mut self, lo: u64, hi: u64) {
        debug_assert!(lo <= hi);
        debug_assert!(self.ranges.last_key_value().is_none_or(|(_, &b)| b < lo));
        self.ranges.insert(lo, hi);
    }

    fn remove(&mut self, s: u64) {
        if let Some((&a, &b)) = self.ranges.range(..=s).next_back()
            && s <= b
        {
            self.ranges.remove(&a);
            if a < s {
                self.ranges.insert(a, s - 1);
            }
            if s < b {
                self.ranges.insert(s + 1, b);
            }
        }
    }

    /// Drop every number `<= hi`.
    fn remove_through(&mut self, hi: u64) {
        let Some(cut) = hi.checked_add(1) else {
            self.ranges.clear();
            return;
        };
        let mut tail = self.ranges.split_off(&cut);
        if let Some((_, &b)) = self.ranges.iter().next_back()
            && b >= cut
        {
            tail.insert(cut, b);
        }
        self.ranges = tail;
    }

    /// True when any stored number lies in `[lo, hi]`.
    fn intersects(&self, lo: u64, hi: u64) -> bool {
        lo <= hi
            && self
                .ranges
                .range(..=hi)
                .next_back()
                .is_some_and(|(_, &b)| b >= lo)
    }

    /// Sub-ranges of `[lo, hi]` not covered by any stored range.
    fn uncovered(&self, lo: u64, hi: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        if lo > hi {
            return out;
        }
        let mut cur = lo;
        if let Some((_, &b)) = self.ranges.range(..=lo).next_back()
            && b >= lo
        {
            if b >= hi {
                return out;
            }
            cur = b + 1;
        }
        for (&a, &b) in self.ranges.range(cur..=hi) {
            if a > cur {
                out.push((cur, a - 1));
            }
            if b >= hi {
                return out;
            }
            cur = b + 1;
        }
        out.push((cur, hi));
        out
    }
}

/// One sequenced row of a private delta frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencedRow<'a> {
    pub seq: u64,
    /// The row's number accounts for a `userFills` gap by itself: an `orders` row that
    /// cannot have produced a fill (resting, canceled, rejected with nothing filled).
    pub covers_fills: bool,
    /// `orders` rows: the order the row belongs to. A fill-capable row (filled, liquidated,
    /// or partially filled) accounts for its number once a fill of this order has been
    /// observed on this connection. `userFills` rows: the filled order.
    pub order_id: Option<&'a str>,
}

impl SequencedRow<'static> {
    pub const fn fill_capable(seq: u64) -> Self {
        Self {
            seq,
            covers_fills: false,
            order_id: None,
        }
    }
}

impl<'a> SequencedRow<'a> {
    /// A fill-capable row of `order_id` (an `orders` row) or a fill of it (`userFills`).
    pub const fn for_order(seq: u64, order_id: &'a str) -> Self {
        Self {
            seq,
            covers_fills: false,
            order_id: Some(order_id),
        }
    }
}

/// Most order ids remembered per connection as "has an observed fill", and most fill-capable
/// `orders` numbers waiting for their order's fill. Overflow clears the set, which can only
/// leave numbers unaccounted for (a false gap), never hide one.
const MAX_FILL_ORDER_TRACKING: usize = 4_096;

/// Per-connection tracker of the account-scoped `sequenceNumber` across the 4 Arcus private
/// channels.
///
/// Arcus documents one per-account counter shared by `Order.sequenceNumber`,
/// `AccountUpdate.sequenceNumber`, and the `account` / `positions` `lastSequenceId`
/// (websocket.md "Sequence numbers"). Events the subscribed channels do not show (other
/// markets under a `market` filter, transfers, funding) also consume it, so each channel sees
/// forward jumps in normal operation. The old tracker excused an `orders` jump whenever any
/// sibling had reached `seq - 1`, and the 5 s `account` re-snapshot raised that mark, so
/// almost every real gap was hidden. This tracker checks coverage number by number:
///
/// - A delta below the channel's last delta is a [`SequenceDisposition::Regression`].
/// - Rows at or below the channel's latest snapshot sequence are already reflected in the
///   snapshot ([`SequenceDisposition::Stale`]); websocket.md says the counter can be "used to
///   discard updates already contained in a snapshot".
/// - `orders`: each skipped number must have been seen on a `positions` or `userFills` delta,
///   otherwise a `get orders` reconcile is requested. `account` snapshots never cover a gap:
///   they prove a number was used, not which channel's event it was.
/// - `userFills` (off by default, see [`ArcusPrivateWsConfig::check_fills_gaps`]): each
///   skipped number must be accounted for by another event. A number counts as accounted for
///   when it was consumed by a `positions` row, by an `orders` row that cannot have produced
///   a fill ([`SequencedRow::covers_fills`]), or by a fill-capable `orders` row of an order
///   whose fill was observed on this connection. A normal fill cycle (order row, fill row,
///   position row on distinct numbers) therefore leaves no hole, while a dropped fill's own
///   number stays unaccounted. Unaccounted numbers stay pending because sibling channels
///   are not ordered against each other; the stream loop declares the stream lost
///   (reconnect, consumer REST backfill) if any remain after `fills_gap_grace`, measured per
///   gap. `userFills` snapshots carry no sequence (get-fills.md: "Only present on streaming
///   updates"), so the first live fill is the baseline.
///
/// Unverified assumption: the docs do not list `userFills.sequenceNumber` under the
/// per-account counter, and do not say whether a fill and its order and position updates
/// use distinct numbers. The rule above relies on distinct numbers: if a fill shared its
/// number with its `positions` or `orders` row, a dropped fill would look accounted for.
/// That is why the check is off by default. If the first live fill is more than
/// [`MAX_PENDING_FILLS_GAP`] away from the account counter, the fill counter is treated as
/// a different domain for the rest of the connection and only regressions are checked.
///
/// A dropped `orders` row whose number also appears on a fill or position row is treated as
/// covered: that event is a fill, which `userFills` delivers. Events outside the subscribed
/// view (funding, transfers, other markets) cannot be proven and cost a false gap: one
/// in-band reconcile for `orders`, or one reconnect with backoff and a consumer REST
/// backfill for `userFills`. Without an `orders` subscription a fill gap can never be
/// covered, so the stream loop disables fill gap checks ([`Self::set_fills_gap_checks`]).
#[derive(Debug, Default)]
pub struct AccountSequenceTracker {
    shared_high_water: Option<u64>,
    channel_last: [Option<u64>; 4],
    snapshot_seq: [Option<u64>; 4],
    /// Gap baseline from snapshot rows when the snapshot states no sequence. Never used to
    /// discard deltas, only to detect a gap between the snapshot and the first delta.
    baseline: [Option<u64>; 4],
    last_delta: [Option<u64>; 4],
    /// Highest number seen outside `userFills`, used for the fill-domain check.
    account_high_water: Option<u64>,
    /// `positions` / `userFills` numbers above the `orders` watermark.
    orders_cover: SeqRanges,
    /// Numbers above the `userFills` watermark accounted for by `positions` rows, non-fill
    /// `orders` rows, or fill-capable `orders` rows of an order with an observed fill.
    fills_cover: SeqRanges,
    /// Numbers skipped by `userFills` and not yet covered.
    missing_fills: SeqRanges,
    /// Order ids with a fill observed on this connection.
    filled_orders: std::collections::HashSet<String>,
    /// Fill-capable `orders` numbers waiting for a fill of their order, by order id.
    awaiting_fill: HashMap<String, Vec<u64>>,
    awaiting_fill_len: usize,
    /// Bounds `(lo, hi)` of `userFills` gaps opened since the last
    /// [`Self::take_new_fills_gaps`], so each gap can get its own grace deadline.
    new_fills_gaps: Vec<(u64, u64)>,
    fills_gap: Option<(u64, u64)>,
    /// Fill gaps are not checked: no covering channel, or a different counter domain.
    fills_gap_unchecked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceDisposition {
    Accept,
    /// Every row is at or below the channel's snapshot sequence and is already reflected.
    Stale {
        snapshot_seq: u64,
        new_seq: u64,
    },
    /// `orders` skipped uncovered numbers; send `get orders` and keep the stream.
    TriggerOrdersReconcile {
        prev_seq: u64,
        new_seq: u64,
    },
    /// `userFills` skipped uncovered numbers; see
    /// [`AccountSequenceTracker::unresolved_fills_gap`].
    FillsGapPending {
        prev_seq: u64,
        new_seq: u64,
    },
    /// `userFills` gap too large to track; the stream must be treated as lost.
    FillsGap {
        prev_seq: u64,
        new_seq: u64,
    },
    Regression {
        prev_seq: u64,
        new_seq: u64,
    },
}

impl AccountSequenceTracker {
    pub fn reset_for_connection(&mut self) {
        *self = Self::default();
    }

    pub fn shared_high_water(&self) -> Option<u64> {
        self.shared_high_water
    }

    pub fn channel_last(&self, channel: PrivateChannel) -> Option<u64> {
        self.channel_last[channel as usize]
    }

    /// Latest snapshot sequence on `channel` for this connection.
    pub fn snapshot_seq(&self, channel: PrivateChannel) -> Option<u64> {
        self.snapshot_seq[channel as usize]
    }

    /// The `userFills` gap `(prev, new)` still waiting on uncovered numbers, if any.
    pub fn unresolved_fills_gap(&self) -> Option<(u64, u64)> {
        if self.missing_fills.is_empty() {
            None
        } else {
            self.fills_gap
        }
    }

    /// Record fills from a `userFills` snapshot. They carry no sequence, but they prove a
    /// fill of each order, so a later catch-up `FILLED` row of that order is accounted for.
    pub fn observe_snapshot_fills<'a>(&mut self, order_ids: impl IntoIterator<Item = &'a str>) {
        let mark = self.watermark(PrivateChannel::UserFills);
        for oid in order_ids {
            self.note_fill_of(oid, mark);
        }
    }

    /// Drain the bounds of `userFills` gaps opened since the previous call.
    pub fn take_new_fills_gaps(&mut self) -> Vec<(u64, u64)> {
        std::mem::take(&mut self.new_fills_gaps)
    }

    /// True while any number in `[lo, hi]` skipped by `userFills` is still unaccounted for.
    pub fn fills_gap_unresolved_in(&self, lo: u64, hi: u64) -> bool {
        self.missing_fills.intersects(lo, hi)
    }

    /// True when `userFills` gaps are not being checked for this connection.
    pub fn fills_gap_unchecked(&self) -> bool {
        self.fills_gap_unchecked
    }

    /// Enable or disable `userFills` gap checks. Call after [`Self::reset_for_connection`].
    pub fn set_fills_gap_checks(&mut self, enabled: bool) {
        self.fills_gap_unchecked = !enabled;
    }

    fn watermark(&self, channel: PrivateChannel) -> Option<u64> {
        let idx = channel as usize;
        [
            self.last_delta[idx],
            self.snapshot_seq[idx],
            self.baseline[idx],
        ]
        .into_iter()
        .flatten()
        .max()
    }

    /// Record the highest row sequence of a snapshot that states no sequence of its own.
    ///
    /// The snapshot was taken no earlier than its newest row, so a later delta that skips
    /// numbers above this baseline is still a gap. Rows are not proof of what the snapshot
    /// omitted (`recentClosedOrders` is capped), so nothing is discarded against it.
    pub fn observe_snapshot_rows(&mut self, channel: PrivateChannel, row_max: Option<u64>) {
        let Some(seq) = row_max else {
            return;
        };
        if channel == PrivateChannel::UserFills {
            return;
        }
        let idx = channel as usize;
        self.baseline[idx] = Some(self.baseline[idx].map_or(seq, |b| b.max(seq)));
        self.bump(channel, seq);
        if channel == PrivateChannel::Orders {
            self.orders_cover.remove_through(seq);
        }
    }

    fn bump(&mut self, channel: PrivateChannel, seq: u64) {
        let idx = channel as usize;
        self.channel_last[idx] = Some(self.channel_last[idx].map_or(seq, |p| p.max(seq)));
        self.shared_high_water = Some(self.shared_high_water.map_or(seq, |h| h.max(seq)));
        if channel != PrivateChannel::UserFills {
            self.account_high_water = Some(self.account_high_water.map_or(seq, |h| h.max(seq)));
        }
    }

    /// Mark `s` as consumed by a non-fill event for the `userFills` gap check.
    fn account_for_fill_number(&mut self, s: u64, fills_mark: Option<u64>) {
        self.missing_fills.remove(s);
        if fills_mark.is_none_or(|w| s > w) {
            self.fills_cover.insert(s);
        }
    }

    /// Record a fill of `order_id` and release the fill-capable `orders` numbers waiting on it.
    fn note_fill_of(&mut self, order_id: &str, fills_mark: Option<u64>) {
        if let Some(waiting) = self.awaiting_fill.remove(order_id) {
            self.awaiting_fill_len = self.awaiting_fill_len.saturating_sub(waiting.len());
            for s in waiting {
                self.account_for_fill_number(s, fills_mark);
            }
        }
        if !self.filled_orders.contains(order_id) {
            if self.filled_orders.len() >= MAX_FILL_ORDER_TRACKING {
                self.filled_orders.clear();
            }
            self.filled_orders.insert(order_id.to_owned());
        }
    }

    fn note_rows(&mut self, channel: PrivateChannel, rows: &[SequencedRow<'_>]) {
        let orders_mark = self.watermark(PrivateChannel::Orders);
        let fills_mark = self.watermark(PrivateChannel::UserFills);
        for row in rows {
            let s = row.seq;
            if channel != PrivateChannel::Orders && orders_mark.is_none_or(|w| s > w) {
                self.orders_cover.insert(s);
            }
            match channel {
                // A position update is a separate event with its own number.
                PrivateChannel::Positions => self.account_for_fill_number(s, fills_mark),
                PrivateChannel::Orders if row.covers_fills => {
                    self.account_for_fill_number(s, fills_mark);
                }
                // A fill-capable order row is the order-side record of a fill. Its number is
                // accounted for once that order's fill is seen; until then it may be the
                // number of the missing fill itself.
                PrivateChannel::Orders => match row.order_id {
                    Some(oid) if self.filled_orders.contains(oid) => {
                        self.account_for_fill_number(s, fills_mark);
                    }
                    Some(oid) => {
                        if self.awaiting_fill_len >= MAX_FILL_ORDER_TRACKING {
                            self.awaiting_fill.clear();
                            self.awaiting_fill_len = 0;
                        }
                        self.awaiting_fill
                            .entry(oid.to_owned())
                            .or_default()
                            .push(s);
                        self.awaiting_fill_len += 1;
                    }
                    None => {}
                },
                PrivateChannel::UserFills | PrivateChannel::Account => {}
            }
        }
        if self.missing_fills.is_empty() {
            self.fills_gap = None;
        }
    }

    /// `account` frames are full re-snapshots; an equal sequence is normal while idle.
    pub fn observe_account_snapshot(&mut self, seq: Option<u64>) -> SequenceDisposition {
        let Some(seq) = seq else {
            return SequenceDisposition::Accept;
        };
        if let Some(prev) = self.channel_last[PrivateChannel::Account as usize]
            && seq < prev
        {
            return SequenceDisposition::Regression {
                prev_seq: prev,
                new_seq: seq,
            };
        }
        self.snapshot_seq[PrivateChannel::Account as usize] = Some(seq);
        self.bump(PrivateChannel::Account, seq);
        SequenceDisposition::Accept
    }

    /// Record a snapshot (or `get orders` result) sequence. `userFills` snapshots are
    /// ignored: Arcus sends no sequence on them.
    pub fn observe_snapshot(&mut self, channel: PrivateChannel, seq: Option<u64>) {
        let Some(seq) = seq else {
            return;
        };
        if channel == PrivateChannel::UserFills {
            return;
        }
        let idx = channel as usize;
        self.snapshot_seq[idx] = Some(self.snapshot_seq[idx].map_or(seq, |s| s.max(seq)));
        self.bump(channel, seq);
        if channel == PrivateChannel::Orders {
            self.orders_cover.remove_through(seq);
        }
    }

    /// Single-sequence form kept for callers that classify one number at a time.
    pub fn observe(
        &mut self,
        channel: PrivateChannel,
        seq: Option<u64>,
        is_snapshot: bool,
    ) -> SequenceDisposition {
        let Some(seq) = seq else {
            return SequenceDisposition::Accept;
        };
        if is_snapshot {
            self.observe_snapshot(channel, Some(seq));
            return SequenceDisposition::Accept;
        }
        self.observe_rows(channel, &[SequencedRow::fill_capable(seq)])
    }

    /// Classify a delta frame whose rows carry the sequence numbers `seqs`.
    ///
    /// Rows at or below the channel's snapshot sequence are already reflected in the snapshot;
    /// callers drop them (see [`Self::snapshot_seq`]) and they are never a regression. Only the
    /// remaining rows are checked against the last delta.
    pub fn observe_rows(
        &mut self,
        channel: PrivateChannel,
        rows: &[SequencedRow],
    ) -> SequenceDisposition {
        let idx = channel as usize;
        let snap = self.snapshot_seq[idx];
        let (stale, live): (Vec<SequencedRow>, Vec<SequencedRow>) = rows
            .iter()
            .partition(|r| snap.is_some_and(|snap| r.seq <= snap));
        self.note_rows(channel, &stale);
        let mut seqs: Vec<u64> = live.iter().map(|r| r.seq).collect();
        seqs.sort_unstable();
        seqs.dedup();
        let (Some(&min_seq), Some(&max_seq)) = (seqs.first(), seqs.last()) else {
            return match (snap, stale.iter().map(|r| r.seq).max()) {
                (Some(snapshot_seq), Some(new_seq)) => SequenceDisposition::Stale {
                    snapshot_seq,
                    new_seq,
                },
                _ => SequenceDisposition::Accept,
            };
        };

        if let Some(last) = self.last_delta[idx]
            && min_seq < last
        {
            return SequenceDisposition::Regression {
                prev_seq: last,
                new_seq: min_seq,
            };
        }

        if channel == PrivateChannel::UserFills
            && self.last_delta[idx].is_none()
            && self
                .account_high_water
                .is_some_and(|h| h.abs_diff(min_seq) > MAX_PENDING_FILLS_GAP)
        {
            self.fills_gap_unchecked = true;
        }

        let prev = self.watermark(channel);
        // Holes between the watermark and the frame's own rows.
        let mut holes: Vec<(u64, u64)> = Vec::new();
        if let Some(p) = prev {
            let mut expected = p.saturating_add(1);
            for &s in seqs.iter().filter(|&&s| s > p) {
                if s > expected {
                    holes.push((expected, s - 1));
                }
                expected = s.saturating_add(1);
            }
        }
        if channel == PrivateChannel::UserFills {
            // Release the order rows of these fills before checking the holes: in a normal
            // cycle the order row (and position row) numbers sit next to the fill's.
            for row in &live {
                if let Some(oid) = row.order_id {
                    self.note_fill_of(oid, prev);
                }
            }
        }
        self.last_delta[idx] = Some(max_seq);
        self.bump(channel, max_seq);
        self.note_rows(channel, &live);

        let disposition = match (channel, prev) {
            (PrivateChannel::Orders, Some(p)) => {
                if holes
                    .iter()
                    .any(|&(a, b)| !self.orders_cover.uncovered(a, b).is_empty())
                {
                    SequenceDisposition::TriggerOrdersReconcile {
                        prev_seq: p,
                        new_seq: max_seq,
                    }
                } else {
                    SequenceDisposition::Accept
                }
            }
            (PrivateChannel::UserFills, Some(p)) if !self.fills_gap_unchecked => {
                let uncovered: Vec<(u64, u64)> = holes
                    .iter()
                    .flat_map(|&(a, b)| self.fills_cover.uncovered(a, b))
                    .collect();
                let count = uncovered
                    .iter()
                    .map(|(a, b)| b - a + 1)
                    .fold(0, u64::saturating_add);
                if count == 0 {
                    SequenceDisposition::Accept
                } else if count.saturating_add(self.missing_fills.total()) > MAX_PENDING_FILLS_GAP {
                    SequenceDisposition::FillsGap {
                        prev_seq: p,
                        new_seq: max_seq,
                    }
                } else {
                    if let (Some(&(lo, _)), Some(&(_, hi))) = (uncovered.first(), uncovered.last())
                    {
                        self.new_fills_gaps.push((lo, hi));
                    }
                    for (a, b) in uncovered {
                        self.missing_fills.push_above(a, b);
                    }
                    self.fills_gap = Some(
                        self.fills_gap
                            .map_or((p, max_seq), |(first, _)| (first, max_seq)),
                    );
                    SequenceDisposition::FillsGapPending {
                        prev_seq: p,
                        new_seq: max_seq,
                    }
                }
            }
            _ => SequenceDisposition::Accept,
        };
        match channel {
            PrivateChannel::Orders => self.orders_cover.remove_through(max_seq),
            PrivateChannel::UserFills => self.fills_cover.remove_through(max_seq),
            PrivateChannel::Positions | PrivateChannel::Account => {}
        }
        disposition
    }
}

#[derive(Debug, Default)]
pub struct PrivateWsMetrics {
    pub connection_epoch: AtomicU64,
    pub graceful_reconnects: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub reconciliations_sent: AtomicU64,
}

#[derive(Debug)]
enum PrivateWsCmd {
    GetOrders { market: Option<String> },
    Shutdown,
}

/// Handle to a running [`ArcusPrivateWs`] event-driven subscriber task.
pub struct ArcusPrivateWs {
    cmd_tx: mpsc::Sender<PrivateWsCmd>,
    metrics: Arc<PrivateWsMetrics>,
    worker: Option<JoinHandle<()>>,
}

impl ArcusPrivateWs {
    pub fn spawn(cfg: ArcusPrivateWsConfig) -> Result<(Self, mpsc::Receiver<PrivateWsEvent>)> {
        ensure!(!cfg.channels.is_empty(), "at least one channel required");
        ensure!(
            !cfg.max_connection_age.is_zero(),
            "max_connection_age must be > 0"
        );
        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.command_channel_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(1));
        let metrics = Arc::new(PrivateWsMetrics::default());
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

    pub async fn request_orders_reconciliation(&self, market: Option<String>) -> Result<()> {
        self.cmd_tx
            .send(PrivateWsCmd::GetOrders { market })
            .await
            .map_err(|_| anyhow!("ArcusPrivateWs closed"))
    }

    pub fn metrics(&self) -> &PrivateWsMetrics {
        &self.metrics
    }

    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(PrivateWsCmd::Shutdown).await;
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for ArcusPrivateWs {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.cmd_tx.try_send(PrivateWsCmd::Shutdown);
            drop(worker);
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeMessage<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    channel: &'static str,
    /// Verified live in Phase 0A: Arcus private `subscribe` uses `"id": "<address>"` + `"accountIndex"`.
    id: &'a str,
    account_index: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    market: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    n_fills: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<bool>,
}

fn build_subscribe_messages(cfg: &ArcusPrivateWsConfig) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(cfg.channels.len());
    for &ch in &cfg.channels {
        let msg = match ch {
            PrivateChannel::Orders => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: cfg.market.as_deref(),
                n_fills: None,
                snapshot: None,
            },
            PrivateChannel::UserFills => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: cfg.market.as_deref(),
                n_fills: cfg.n_fills,
                snapshot: (!cfg.fills_snapshot).then_some(false),
            },
            PrivateChannel::Positions | PrivateChannel::Account => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: None,
                n_fills: None,
                snapshot: None,
            },
        };
        out.push(serde_json::to_string(&msg)?);
    }
    Ok(out)
}

/// Backoff for a failed in-band `get orders` (rate limit or gateway error). The RPC is exempt
/// from the outbound message rate (rate-limits.md) but a `429` still asks the client to wait.
const GET_ORDERS_RETRY_BASE: Duration = Duration::from_millis(250);
const GET_ORDERS_RETRY_MAX: Duration = Duration::from_secs(10);
/// Failed `get orders` attempts tolerated for one gap before the stream is declared lost.
const GET_ORDERS_MAX_ATTEMPTS: u32 = 5;

/// Most per-order snapshot sequences remembered per connection before the map is cleared.
const MAX_SNAPSHOT_ROW_SEQS: usize = 16_384;
/// Most order ids tracked as touched while a `get orders` is in flight. Past this the
/// replies in flight cannot be ordered against the deltas and are retried instead.
const MAX_TOUCHED_ORDERS: usize = 16_384;
/// Most timed-out request ids remembered so their late replies are ignored.
const MAX_ABANDONED_GETS: usize = 64;
/// Most manual `get orders` requests queued while disconnected (deduplicated by market).
const MAX_QUEUED_MANUAL_GETS: usize = 8;

/// One in-band `get orders` awaiting its reply.
#[derive(Debug, Clone)]
struct InFlightGet {
    origin: ReconcileOrigin,
    deadline: Instant,
}

/// Per-connection state for in-band `get orders` requests and snapshot catch-up.
#[derive(Debug, Default)]
struct ConnState {
    /// Request ids in flight, with the gap that caused them (`None` for manual requests)
    /// and the reply deadline.
    in_flight: HashMap<u64, InFlightGet>,
    /// Ids whose reply deadline passed. A late reply is ignored because it cannot be
    /// ordered against deltas seen after the deadline; the retry replaces it.
    abandoned: std::collections::BTreeSet<u64>,
    /// Failed reconcile waiting for its retry deadline.
    retry: Option<(Instant, ReconcileOrigin)>,
    /// Consecutive failed attempts for the current conn.
    attempts: u32,
    /// A gap seen while a reconcile was in flight or waiting; reconciled after it completes.
    rerun: Option<(u64, u64)>,
    /// Newest `orders` delta sequence per order id received while a reconcile was in flight.
    touched: HashMap<String, Option<u64>>,
    /// `touched` hit [`MAX_TOUCHED_ORDERS`]; replies in flight are treated as failed.
    touched_overflow: bool,
    /// Newest sequence per order id from snapshot / reconcile rows. A delta at or below it
    /// is already reflected in that row.
    snapshot_row_seq: HashMap<String, u64>,
}

fn merge_gap(a: Option<(u64, u64)>, b: (u64, u64)) -> (u64, u64) {
    a.map_or(b, |(p, n)| (p.min(b.0), n.max(b.1)))
}

/// Delay before retrying a failed `get orders`: exponential in `attempts`, at least the
/// venue's `retryAfterMs`, never above [`GET_ORDERS_RETRY_MAX`]. The venue value is clamped
/// so a hostile or corrupt `retryAfterMs` cannot overflow `Instant` or stall the stream.
fn get_orders_retry_delay(attempts: u32, retry_after_ms: Option<u64>) -> Duration {
    let exp = GET_ORDERS_RETRY_BASE
        .saturating_mul(1_u32 << attempts.min(8))
        .min(GET_ORDERS_RETRY_MAX);
    exp.max(Duration::from_millis(retry_after_ms.unwrap_or(0)))
        .min(GET_ORDERS_RETRY_MAX)
}

impl ConnState {
    fn track_in_flight(&mut self, id: u64, origin: ReconcileOrigin, deadline: Instant) {
        self.in_flight.insert(id, InFlightGet { origin, deadline });
    }

    /// Earliest reply deadline among requests in flight.
    fn next_in_flight_deadline(&self) -> Option<Instant> {
        self.in_flight.values().map(|g| g.deadline).min()
    }

    /// Remove and return requests whose reply deadline is at or before `now`.
    fn take_expired(&mut self, now: Instant) -> Vec<(u64, ReconcileOrigin)> {
        let ids: Vec<u64> = self
            .in_flight
            .iter()
            .filter(|(_, g)| g.deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(g) = self.in_flight.remove(&id) {
                self.abandoned.insert(id);
                while self.abandoned.len() > MAX_ABANDONED_GETS {
                    self.abandoned.pop_first();
                }
                out.push((id, g.origin));
            }
        }
        if self.in_flight.is_empty() {
            self.clear_touched();
        }
        out
    }

    fn clear_touched(&mut self) {
        self.touched.clear();
        self.touched_overflow = false;
    }

    /// Record an `orders` delta that arrived while a `get orders` was in flight.
    fn touch(&mut self, order_id: &str, seq: Option<u64>) {
        if let Some(entry) = self.touched.get_mut(order_id) {
            *entry = (*entry).zip(seq).map(|(a, b)| a.max(b));
            return;
        }
        if self.touched.len() >= MAX_TOUCHED_ORDERS {
            self.touched_overflow = true;
            return;
        }
        self.touched.insert(order_id.to_owned(), seq);
    }

    /// Count a failed attempt and schedule its retry. Returns the retry instant, or the
    /// `StreamLost` reason once [`GET_ORDERS_MAX_ATTEMPTS`] is reached.
    ///
    /// A retry already waiting keeps its gap: the replaced origin's gap is merged into
    /// `rerun`, which runs after the next successful reply.
    fn schedule_retry(
        &mut self,
        origin: ReconcileOrigin,
        retry_after_ms: Option<u64>,
        reason: &str,
    ) -> std::result::Result<Instant, String> {
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts >= GET_ORDERS_MAX_ATTEMPTS {
            return Err(format!(
                "orders reconciliation failed {} times: {reason}",
                self.attempts
            ));
        }
        let delay = get_orders_retry_delay(self.attempts, retry_after_ms);
        tracing::warn!(
            attempt = self.attempts,
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            %reason,
            "Arcus private WS get orders failed; retrying"
        );
        let now = Instant::now();
        let at = now.checked_add(delay).unwrap_or(now);
        if let Some((_, old)) = self.retry.replace((at, origin))
            && let Some(gap) = old.gap
        {
            self.rerun = Some(merge_gap(self.rerun, gap));
        }
        Ok(at)
    }

    fn record_snapshot_rows<'a>(&mut self, rows: impl IntoIterator<Item = &'a ArcusWsOrder>) {
        for o in rows {
            if let Some(s) = o.sequence_number {
                let e = self.snapshot_row_seq.entry(o.order_id.clone()).or_insert(s);
                *e = (*e).max(s);
            }
        }
        if self.snapshot_row_seq.len() > MAX_SNAPSHOT_ROW_SEQS {
            // Losing these floors only stops discarding pre-snapshot deltas by order id; the
            // channel-wide snapshot sequence still applies.
            self.snapshot_row_seq.clear();
        }
    }

    /// Request a reconcile for a gap now, or defer it until the current one completes.
    fn coalesce_gap(&mut self, prev_seq: u64, new_seq: u64) -> FrameAction {
        // Every in-flight request has a reply deadline, so `busy` always clears.
        let busy = self.retry.is_some() || self.in_flight.values().any(|g| g.origin.gap.is_some());
        if busy {
            self.rerun = Some(merge_gap(self.rerun, (prev_seq, new_seq)));
            return FrameAction::None;
        }
        FrameAction::RequestOrdersReconcile { prev_seq, new_seq }
    }
}

#[derive(Debug, Clone)]
struct ReconcileOrigin {
    gap: Option<(u64, u64)>,
    market: Option<String>,
}

async fn send_get_orders<S>(
    ws: &mut S,
    cfg: &ArcusPrivateWsConfig,
    next_rpc_id: &mut u64,
    conn: &mut ConnState,
    origin: ReconcileOrigin,
    event_tx: &mpsc::Sender<PrivateWsEvent>,
    metrics: &PrivateWsMetrics,
) -> std::result::Result<(), String>
where
    S: futures::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let id = *next_rpc_id;
    *next_rpc_id = next_rpc_id.saturating_add(1);
    let req = encode_ws_get_orders(
        id,
        &cfg.address,
        cfg.account_index,
        origin.market.as_deref().or(cfg.market.as_deref()),
    )
    .map_err(|err| format!("get orders encode failed: {err}"))?;
    ws.send(Message::Text(req.into()))
        .await
        .map_err(|err| format!("get orders send failed: {err}"))?;
    metrics.reconciliations_sent.fetch_add(1, Ordering::Relaxed);
    if let Some((prev_seq, new_seq)) = origin.gap {
        let _ = event_tx
            .send(PrivateWsEvent::ReconciliationRequested {
                id,
                prev_seq,
                new_seq,
            })
            .await;
    }
    let now = Instant::now();
    let deadline = now.checked_add(cfg.get_orders_timeout).unwrap_or(now);
    conn.track_in_flight(id, origin, deadline);
    Ok(())
}

/// Queue a manual `get orders` for the next connection, deduplicated by market and bounded.
/// An account-wide request (`None`) already covers every market.
fn queue_manual_get(queue: &mut Vec<Option<String>>, market: Option<String>) {
    if queue.iter().any(|m| m.is_none() || *m == market) {
        return;
    }
    if market.is_none() || queue.len() >= MAX_QUEUED_MANUAL_GETS {
        queue.clear();
        queue.push(None);
        return;
    }
    queue.push(market);
}

async fn run_private_ws_loop(
    cfg: ArcusPrivateWsConfig,
    mut cmd_rx: mpsc::Receiver<PrivateWsCmd>,
    event_tx: mpsc::Sender<PrivateWsEvent>,
    metrics: Arc<PrivateWsMetrics>,
) {
    let mut seq_tracker = AccountSequenceTracker::default();
    let mut epoch: u64 = 0;
    // Arcus counts every new connection, including rejected ones, against 50/min per IP
    // (rate-limits.md), so failures back off exponentially. A rollover is not a failure.
    let mut backoff = ReconnectBackoff::with_limits(
        cfg.reconnect_backoff,
        cfg.reconnect_backoff_max,
        cfg.reconnect_stable_after,
    );
    // Rollover order is break-before-make: the old socket closes before the new one opens.
    // Make-before-break would need two live subscriptions merged across sequence domains,
    // which the consumer's single-stream recovery cannot express. The gap is closed by the
    // consumer, which treats `GracefulReconnect` like `StreamLost` and backfills.
    let mut pending_delay: Option<Duration> = None;
    // Manual `get orders` requested while disconnected; sent once the next connection is up.
    let mut queued_gets: Vec<Option<String>> = Vec::new();

    'outer: loop {
        // Sleep the whole backoff. A `get orders` request is queued for the next connection
        // instead of cutting the sleep short: a consumer that asks for reconciliation on
        // every `StreamLost` would otherwise turn the backoff into a reconnect storm against
        // the 50 new connections/min per IP limit (rate-limits.md). Only shutdown interrupts.
        if let Some(delay) = pending_delay.take() {
            let now = Instant::now();
            let backoff_sleep = tokio::time::sleep_until(now.checked_add(delay).unwrap_or(now));
            tokio::pin!(backoff_sleep);
            loop {
                tokio::select! {
                    _ = &mut backoff_sleep => break,
                    cmd = cmd_rx.recv() => match cmd {
                        Some(PrivateWsCmd::GetOrders { market }) => {
                            queue_manual_get(&mut queued_gets, market);
                        }
                        Some(PrivateWsCmd::Shutdown) | None => break 'outer,
                    },
                }
            }
        }
        loop {
            match cmd_rx.try_recv() {
                Ok(PrivateWsCmd::Shutdown) | Err(mpsc::error::TryRecvError::Disconnected) => {
                    break 'outer;
                }
                Ok(PrivateWsCmd::GetOrders { market }) => {
                    queue_manual_get(&mut queued_gets, market);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
            }
        }

        epoch += 1;
        metrics.connection_epoch.store(epoch, Ordering::Relaxed);
        seq_tracker.reset_for_connection();
        // Fill gaps are proven only against `orders` rows; without that channel any gap
        // would be uncoverable and every jump a false loss.
        seq_tracker.set_fills_gap_checks(
            cfg.check_fills_gaps && cfg.channels.contains(&PrivateChannel::Orders),
        );

        let (mut ws, _) = match connect_async_with_config(&cfg.endpoint_url, None, true).await {
            Ok(conn) => conn,
            Err(err) => {
                metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx
                    .send(PrivateWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("WS connect failed: {err}"),
                    })
                    .await;
                if !cfg.auto_reconnect {
                    break;
                }
                pending_delay = Some(backoff.next_delay());
                continue;
            }
        };
        let connected_at = Instant::now();

        let subs = match build_subscribe_messages(&cfg) {
            Ok(s) => s,
            Err(err) => {
                let _ = event_tx
                    .send(PrivateWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("subscribe serialization error: {err}"),
                    })
                    .await;
                break;
            }
        };
        let mut sub_err: Option<String> = None;
        for sub in subs {
            if let Err(err) = ws.send(Message::Text(sub.into())).await {
                sub_err = Some(format!("subscribe send failed: {err}"));
                break;
            }
        }
        if let Some(reason) = sub_err {
            metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(PrivateWsEvent::StreamLost {
                    connection_epoch: epoch,
                    reason,
                })
                .await;
            if !cfg.auto_reconnect {
                break;
            }
            pending_delay = Some(backoff.next_delay());
            continue;
        }

        let _ = event_tx
            .send(PrivateWsEvent::Connected {
                connection_epoch: epoch,
            })
            .await;
        tracing::info!(
            connection_epoch = epoch,
            channels = cfg.channels.len(),
            "Arcus private WS connected"
        );

        let mut next_rpc_id: u64 = 1;
        let mut conn = ConnState::default();
        let mut queued_send_err: Option<String> = None;
        for market in std::mem::take(&mut queued_gets) {
            let origin = ReconcileOrigin { gap: None, market };
            if let Err(reason) = send_get_orders(
                &mut ws,
                &cfg,
                &mut next_rpc_id,
                &mut conn,
                origin.clone(),
                &event_tx,
                &metrics,
            )
            .await
            {
                // Keep it for the next connection; the request was not written.
                queue_manual_get(&mut queued_gets, origin.market);
                queued_send_err = Some(format!("queued manual {reason}"));
                break;
            }
        }
        if let Some(reason) = queued_send_err {
            metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(PrivateWsEvent::StreamLost {
                    connection_epoch: epoch,
                    reason,
                })
                .await;
            if !cfg.auto_reconnect {
                break;
            }
            pending_delay = Some(backoff.next_delay());
            continue;
        }
        let roll_sleep = tokio::time::sleep(cfg.max_connection_age);
        tokio::pin!(roll_sleep);

        let stale_sleep = tokio::time::sleep(
            cfg.stale_timeout
                .unwrap_or_else(|| Duration::from_secs(86_400)),
        );
        tokio::pin!(stale_sleep);

        // Armed while a `userFills` gap waits for sibling frames, or a reconcile awaits retry.
        let far_future = || Instant::now() + Duration::from_secs(86_400);
        let fills_gap_sleep = tokio::time::sleep_until(far_future());
        tokio::pin!(fills_gap_sleep);
        // Pending `userFills` gaps in arrival order, each with its own deadline.
        let mut fills_gap_deadlines: std::collections::VecDeque<(Instant, (u64, u64))> =
            std::collections::VecDeque::new();
        let retry_sleep = tokio::time::sleep_until(far_future());
        tokio::pin!(retry_sleep);
        // Armed at the earliest reply deadline of an in-flight `get orders`.
        let get_timeout_sleep = tokio::time::sleep_until(far_future());
        tokio::pin!(get_timeout_sleep);

        let mut ping_interval = tokio::time::interval_at(
            Instant::now() + cfg.ping_interval,
            cfg.ping_interval.max(Duration::from_millis(5)),
        );
        ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        if let Some(at) = conn.next_in_flight_deadline() {
            get_timeout_sleep.as_mut().reset(at);
        }

        let mut graceful_roll = false;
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
                            let action = handle_private_frame(
                                text.as_str(),
                                &cfg,
                                &mut seq_tracker,
                                &mut conn,
                                &event_tx,
                            )
                            .await;
                            match action {
                                Ok(FrameAction::None) => {}
                                Ok(FrameAction::RequestOrdersReconcile { prev_seq, new_seq }) => {
                                    let origin = ReconcileOrigin {
                                        gap: Some((prev_seq, new_seq)),
                                        market: None,
                                    };
                                    if let Err(reason) = send_get_orders(
                                        &mut ws,
                                        &cfg,
                                        &mut next_rpc_id,
                                        &mut conn,
                                        origin,
                                        &event_tx,
                                        &metrics,
                                    )
                                    .await
                                    {
                                        lost_reason = Some(reason);
                                        break;
                                    }
                                }
                                Ok(FrameAction::ReconcileFailed { origin, retry_after_ms, reason }) => {
                                    match conn.schedule_retry(origin, retry_after_ms, &reason) {
                                        Ok(at) => retry_sleep.as_mut().reset(at),
                                        Err(reason) => {
                                            lost_reason = Some(reason);
                                            break;
                                        }
                                    }
                                }
                                Ok(FrameAction::StreamLost(reason)) => {
                                    lost_reason = Some(reason);
                                    break;
                                }
                                Err(err) => {
                                    let (frame_type, channel) =
                                        serde_json::from_str::<serde_json::Value>(text.as_str())
                                            .ok()
                                            .map_or_else(
                                                || ("invalid_json".to_owned(), "unknown".to_owned()),
                                                |v| {
                                                    (
                                                        v.get("type")
                                                            .and_then(|x| x.as_str())
                                                            .unwrap_or("unknown")
                                                            .to_owned(),
                                                        v.get("channel")
                                                            .and_then(|x| x.as_str())
                                                            .unwrap_or("none")
                                                            .to_owned(),
                                                    )
                                                },
                                            );
                                    lost_reason = Some(format!(
                                        "private frame parse error (type={frame_type}, channel={channel}): {err:#}"
                                    ));
                                    break;
                                }
                            }
                            // Each new gap gets its own grace deadline; resolved gaps drop out.
                            let now = Instant::now();
                            for gap in seq_tracker.take_new_fills_gaps() {
                                fills_gap_deadlines
                                    .push_back((now.checked_add(cfg.fills_gap_grace).unwrap_or(now), gap));
                            }
                            fills_gap_deadlines
                                .retain(|&(_, (lo, hi))| seq_tracker.fills_gap_unresolved_in(lo, hi));
                            if let Some(&(at, _)) = fills_gap_deadlines.front() {
                                fills_gap_sleep.as_mut().reset(at);
                            }
                            if conn.touched_overflow && !conn.in_flight.is_empty() {
                                // Replies in flight can no longer be ordered against the
                                // deltas; expire them now so they are retried.
                                get_timeout_sleep.as_mut().reset(now);
                            } else if let Some(at) = conn.next_in_flight_deadline() {
                                get_timeout_sleep.as_mut().reset(at);
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                            if let Err(err) = ws.send(Message::Pong(payload)).await {
                                lost_reason = Some(format!("pong write failed: {err}"));
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                        }
                        Some(Ok(Message::Binary(_))) => {}
                        Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Close(frame))) => {
                            lost_reason = Some(format!(
                                "remote close: {}",
                                frame.map(|f| f.reason.to_string()).unwrap_or_else(|| "no reason".to_owned())
                            ));
                            break;
                        }
                        None => {
                            lost_reason = Some("unexpected private WS EOF".to_owned());
                            break;
                        }
                        Some(Err(err)) => {
                            lost_reason = Some(format!("private WS read error: {err}"));
                            break;
                        }
                    }
                }

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PrivateWsCmd::GetOrders { market }) => {
                            let origin = ReconcileOrigin { gap: None, market };
                            if let Err(reason) = send_get_orders(
                                &mut ws,
                                &cfg,
                                &mut next_rpc_id,
                                &mut conn,
                                origin,
                                &event_tx,
                                &metrics,
                            )
                            .await
                            {
                                lost_reason = Some(format!("manual {reason}"));
                                break;
                            }
                            if let Some(at) = conn.next_in_flight_deadline() {
                                get_timeout_sleep.as_mut().reset(at);
                            }
                        }
                        Some(PrivateWsCmd::Shutdown) | None => {
                            shutdown = true;
                            let _ = ws.close(None).await;
                            break;
                        }
                    }
                }

                _ = &mut retry_sleep, if conn.retry.is_some() => {
                    retry_sleep.as_mut().reset(far_future());
                    if let Some((_, origin)) = conn.retry.take()
                        && let Err(reason) = send_get_orders(
                            &mut ws,
                            &cfg,
                            &mut next_rpc_id,
                            &mut conn,
                            origin,
                            &event_tx,
                            &metrics,
                        )
                        .await
                    {
                        lost_reason = Some(reason);
                        break;
                    }
                    if let Some(at) = conn.next_in_flight_deadline() {
                        get_timeout_sleep.as_mut().reset(at);
                    }
                }

                _ = &mut get_timeout_sleep, if !conn.in_flight.is_empty() => {
                    let now = Instant::now();
                    let expired = if conn.touched_overflow {
                        // Expire everything in flight: see `ConnState::touch`.
                        conn.take_expired(far_future())
                    } else {
                        conn.take_expired(now)
                    };
                    let mut lost = None;
                    for (id, origin) in expired {
                        match conn.schedule_retry(
                            origin,
                            None,
                            &format!("get orders id {id} had no usable reply in time"),
                        ) {
                            Ok(at) => retry_sleep.as_mut().reset(at),
                            Err(reason) => {
                                lost = Some(reason);
                                break;
                            }
                        }
                    }
                    if let Some(reason) = lost {
                        lost_reason = Some(reason);
                        break;
                    }
                    get_timeout_sleep
                        .as_mut()
                        .reset(conn.next_in_flight_deadline().unwrap_or_else(far_future));
                }

                _ = &mut fills_gap_sleep, if !fills_gap_deadlines.is_empty() => {
                    let now = Instant::now();
                    fills_gap_deadlines
                        .retain(|&(_, (lo, hi))| seq_tracker.fills_gap_unresolved_in(lo, hi));
                    if let Some(&(at, (lo, hi))) = fills_gap_deadlines.front() {
                        if at <= now {
                            lost_reason = Some(format!(
                                "userFills sequence gap {lo}..={hi} not covered within {:?}",
                                cfg.fills_gap_grace
                            ));
                            let _ = ws.close(None).await;
                            break;
                        }
                        fills_gap_sleep.as_mut().reset(at);
                    } else {
                        fills_gap_sleep.as_mut().reset(far_future());
                    }
                }

                _ = &mut roll_sleep => {
                    graceful_roll = true;
                    let _ = ws.close(None).await;
                    break;
                }

                _ = &mut stale_sleep, if cfg.stale_timeout.is_some() => {
                    lost_reason = Some("private WS stale timeout".to_owned());
                    let _ = ws.close(None).await;
                    break;
                }

                _ = ping_interval.tick() => {
                    if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                        lost_reason = Some(format!("ping send failed: {err}"));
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
        if graceful_roll {
            metrics.graceful_reconnects.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(PrivateWsEvent::GracefulReconnect {
                    connection_epoch: epoch,
                    reason: "max_connection_age",
                })
                .await;
            if !cfg.auto_reconnect {
                break;
            }
            continue;
        }

        let reason = lost_reason.unwrap_or_else(|| "private WS disconnected".to_owned());
        tracing::warn!(
            connection_epoch = epoch,
            %reason,
            "Arcus private WS stream lost; reconnecting"
        );
        metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
        let _ = event_tx
            .send(PrivateWsEvent::StreamLost {
                connection_epoch: epoch,
                reason,
            })
            .await;

        if !cfg.auto_reconnect {
            break;
        }
        pending_delay = Some(backoff.next_delay());
    }
}

enum FrameAction {
    None,
    RequestOrdersReconcile {
        prev_seq: u64,
        new_seq: u64,
    },
    /// A `get orders` reply failed; retry with backoff instead of dropping the stream.
    ReconcileFailed {
        origin: ReconcileOrigin,
        retry_after_ms: Option<u64>,
        reason: String,
    },
    StreamLost(String),
}

/// Sequenced rows of an `orders` delta, marking which may have produced a fill.
fn order_rows(orders: &[ArcusWsOrder]) -> Vec<SequencedRow<'_>> {
    orders
        .iter()
        .filter_map(|o| {
            let up = o.status.to_ascii_uppercase();
            let may_have_filled = matches!(up.as_str(), "FILLED" | "LIQUIDATED" | "ADL")
                || o.remaining_size < o.original_size;
            o.sequence_number.map(|seq| SequencedRow {
                seq,
                covers_fills: !may_have_filled,
                order_id: Some(o.order_id.as_str()),
            })
        })
        .collect()
}

fn max_row_seq<'a>(orders: impl IntoIterator<Item = &'a ArcusWsOrder>) -> Option<u64> {
    orders.into_iter().filter_map(|o| o.sequence_number).max()
}

/// Emit an `OrdersReconciled` for a successful `get orders` reply.
///
/// The documented result has no snapshot sequence, so it is unordered relative to deltas
/// received while it was in flight. Open rows for orders touched by such a delta are
/// dropped unless the row's own `sequenceNumber` proves it is at least as new.
async fn emit_orders_reconciled(
    rpc_body: &serde_json::Value,
    id: Option<u64>,
    seq_tracker: &mut AccountSequenceTracker,
    conn: &mut ConnState,
    touched: &HashMap<String, Option<u64>>,
    event_tx: &mpsc::Sender<PrivateWsEvent>,
) -> Result<()> {
    let (mut open_orders, recent_closed_orders, seq) = parse_orders_snapshot(rpc_body)?;
    open_orders.retain(|o| match touched.get(&o.order_id) {
        None => true,
        Some(delta_seq) => o
            .sequence_number
            .zip(*delta_seq)
            .is_some_and(|(row, delta)| row >= delta),
    });
    match seq {
        Some(s) => seq_tracker.observe_snapshot(PrivateChannel::Orders, Some(s)),
        None => seq_tracker.observe_snapshot_rows(
            PrivateChannel::Orders,
            max_row_seq(open_orders.iter().chain(&recent_closed_orders)),
        ),
    }
    conn.record_snapshot_rows(open_orders.iter().chain(&recent_closed_orders));
    let _ = event_tx
        .send(PrivateWsEvent::OrdersReconciled {
            id,
            open_orders,
            recent_closed_orders,
            sequence_number: seq,
        })
        .await;
    Ok(())
}

async fn handle_private_frame(
    raw: &str,
    cfg: &ArcusPrivateWsConfig,
    seq_tracker: &mut AccountSequenceTracker,
    conn: &mut ConnState,
    event_tx: &mpsc::Sender<PrivateWsEvent>,
) -> Result<FrameAction> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("invalid JSON in private WS frame")?;
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let is_snapshot_flag = val.get("isSnapshot").and_then(|v| v.as_bool()).or_else(|| {
        val.get("contents")
            .and_then(|c| c.get("isSnapshot"))
            .and_then(|v| v.as_bool())
    });

    if matches!(
        msg_type,
        "connected" | "pong" | "ping" | "heartbeat" | "unsubscribed"
    ) {
        return Ok(FrameAction::None);
    }

    // websocket.md "Degraded subscribe": the subscription stays pending, the server keeps
    // retrying, and "No client action is needed". The consumer stays unhealthy meanwhile
    // because its readiness requires the `subscribed` snapshots.
    if msg_type == "degraded" {
        tracing::warn!(
            channel = val.get("channel").and_then(|v| v.as_str()).unwrap_or(""),
            reason = val.get("reason").and_then(|v| v.as_str()).unwrap_or(""),
            retry_after_ms = val
                .get("retryAfterMs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            "Arcus private WS subscription degraded; waiting for snapshot"
        );
        return Ok(FrameAction::None);
    }

    // `get orders` RPC response (`{"method":"orders","id":1,"status":200,"result":{...}}`
    // or `{"type":"get","id":1,"data":{...}}`).
    let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let rpc_body = val
        .get("result")
        .or_else(|| val.get("data"))
        .or_else(|| val.get("response"))
        .or_else(|| val.get("contents"))
        .unwrap_or(&val);
    let rpc_id = val.get("id").and_then(|v| v.as_u64());
    let is_pending_rpc = rpc_id.is_some_and(|id| conn.in_flight.contains_key(&id));
    if msg_type == "get"
        || is_pending_rpc
        || (rpc_id.is_some() && (method == "orders" || rpc_body.get("openOrders").is_some()))
    {
        use super::ws_codec::{ArcusWsResponseClass, classify_ws_value};
        // A reply after its deadline was already counted as a failure and retried.
        if rpc_id.is_some_and(|id| conn.abandoned.remove(&id)) {
            return Ok(FrameAction::None);
        }
        let origin = rpc_id.and_then(|id| conn.in_flight.remove(&id)).map_or(
            ReconcileOrigin {
                gap: None,
                market: None,
            },
            |g| g.origin,
        );
        // Deltas recorded so far are all the ones that can be newer than this reply.
        let touched_overflow = conn.touched_overflow;
        let touched = if conn.in_flight.is_empty() {
            conn.touched_overflow = false;
            std::mem::take(&mut conn.touched)
        } else {
            conn.touched.clone()
        };
        let class = classify_ws_value(&val);
        let rpc_status = val.get("status").and_then(|v| v.as_u64());
        let has_error = msg_type == "error"
            || val.get("error").is_some()
            || val.get("errorType").is_some()
            || rpc_body.get("error").is_some()
            || rpc_body.get("errorType").is_some();
        if touched_overflow {
            return Ok(FrameAction::ReconcileFailed {
                origin,
                retry_after_ms: None,
                reason: format!(
                    "more than {MAX_TOUCHED_ORDERS} orders changed while get orders was in flight"
                ),
            });
        }
        if rpc_body.get("openOrders").is_some() && !has_error && rpc_status.is_none_or(|s| s == 200)
        {
            conn.attempts = 0;
            emit_orders_reconciled(rpc_body, rpc_id, seq_tracker, conn, &touched, event_tx).await?;
            if conn.in_flight.is_empty()
                && conn.retry.is_none()
                && let Some((prev_seq, new_seq)) = conn.rerun.take()
            {
                return Ok(FrameAction::RequestOrdersReconcile { prev_seq, new_seq });
            }
            return Ok(FrameAction::None);
        }
        let retry_after_ms = match &class {
            ArcusWsResponseClass::RateLimited429 { retry_after_ms, .. } => Some(*retry_after_ms),
            _ => None,
        };
        let reason = match class {
            ArcusWsResponseClass::RateLimited429 { message, .. }
            | ArcusWsResponseClass::Rejected { message, .. }
            | ArcusWsResponseClass::Uncertain { message, .. }
            | ArcusWsResponseClass::OrderTransmissionFailed { message, .. } => message,
            _ => "get orders reply without openOrders".to_owned(),
        };
        return Ok(FrameAction::ReconcileFailed {
            origin,
            retry_after_ms,
            reason: format!("status={rpc_status:?}: {reason}"),
        });
    }

    if msg_type == "error" {
        let msg = val
            .get("message")
            .or_else(|| val.get("error").and_then(|e| e.get("message").or(Some(e))))
            .and_then(|v| v.as_str())
            .unwrap_or("private WS error");
        return Ok(FrameAction::StreamLost(msg.to_owned()));
    }

    let is_subscribed = msg_type == "subscribed";
    let is_snapshot = is_snapshot_flag.unwrap_or(is_subscribed);
    let Some(channel_name) = val.get("channel").and_then(|v| v.as_str()) else {
        return Ok(FrameAction::None);
    };
    let Some(channel) = PrivateChannel::parse(channel_name) else {
        return Ok(FrameAction::None);
    };
    let contents = val.get("contents").unwrap_or(&val);
    let envelope_seq = val
        .get("sequenceNumber")
        .and_then(|v| v.as_u64())
        .or_else(|| contents.get("sequenceNumber").and_then(|v| v.as_u64()))
        .or_else(|| contents.get("lastSequenceId").and_then(|v| v.as_u64()));

    match channel {
        PrivateChannel::Orders => {
            if is_snapshot
                || contents.get("openOrders").is_some()
                || contents.get("recentClosedOrders").is_some()
            {
                let (open_orders, recent_closed_orders, snap_seq) =
                    parse_orders_snapshot(contents)?;
                let seq = snap_seq.or(envelope_seq);
                match seq {
                    Some(s) => seq_tracker.observe_snapshot(PrivateChannel::Orders, Some(s)),
                    None => seq_tracker.observe_snapshot_rows(
                        PrivateChannel::Orders,
                        max_row_seq(open_orders.iter().chain(&recent_closed_orders)),
                    ),
                }
                conn.record_snapshot_rows(open_orders.iter().chain(&recent_closed_orders));
                let _ = event_tx
                    .send(PrivateWsEvent::OrdersSnapshot {
                        open_orders,
                        recent_closed_orders,
                        sequence_number: seq,
                    })
                    .await;
                return Ok(FrameAction::None);
            }

            let mut orders = parse_orders_delta(contents)?;
            let mut rows = order_rows(&orders);
            if rows.is_empty()
                && let Some(s) = envelope_seq
            {
                rows.push(SequencedRow::fill_capable(s));
            }
            let disp = seq_tracker.observe_rows(PrivateChannel::Orders, &rows);
            if let SequenceDisposition::Regression { prev_seq, new_seq } = disp {
                return Ok(FrameAction::StreamLost(format!(
                    "orders sequence regression: {new_seq} < {prev_seq}"
                )));
            }
            // Post-snapshot catch-up: rows already reflected in the snapshot (or in the
            // order's own snapshot row) are discarded so they cannot overwrite newer state.
            let snap = seq_tracker.snapshot_seq(PrivateChannel::Orders);
            orders.retain(|o| {
                o.sequence_number.is_none_or(|s| {
                    snap.is_none_or(|snap| s > snap)
                        && conn
                            .snapshot_row_seq
                            .get(&o.order_id)
                            .is_none_or(|&floor| s > floor)
                })
            });
            if !conn.in_flight.is_empty() {
                for o in &orders {
                    conn.touch(&o.order_id, o.sequence_number);
                }
            }
            if !orders.is_empty() {
                let sequence_number = max_row_seq(&orders).or(envelope_seq);
                let _ = event_tx
                    .send(PrivateWsEvent::OrderUpdates {
                        orders,
                        sequence_number,
                    })
                    .await;
            }
            match disp {
                SequenceDisposition::TriggerOrdersReconcile { prev_seq, new_seq } => {
                    Ok(conn.coalesce_gap(prev_seq, new_seq))
                }
                _ => Ok(FrameAction::None),
            }
        }

        PrivateChannel::UserFills => {
            let fills = parse_user_fills(contents, is_subscribed)?;
            let row_seqs: Vec<SequencedRow<'_>> = fills
                .iter()
                .filter_map(|f| {
                    f.sequence_number
                        .map(|s| SequencedRow::for_order(s, f.order_id.as_str()))
                })
                .collect();
            let max_seq = fills
                .iter()
                .filter_map(|f| f.sequence_number)
                .max()
                .or(envelope_seq);
            if is_snapshot || (is_subscribed && fills.is_empty()) {
                seq_tracker.observe_snapshot(PrivateChannel::UserFills, max_seq);
                seq_tracker.observe_snapshot_fills(fills.iter().map(|f| f.order_id.as_str()));
                let _ = event_tx
                    .send(PrivateWsEvent::FillsSnapshot {
                        fills,
                        sequence_number: max_seq,
                    })
                    .await;
                return Ok(FrameAction::None);
            }
            let rows = if row_seqs.is_empty() {
                envelope_seq
                    .map(SequencedRow::fill_capable)
                    .into_iter()
                    .collect()
            } else {
                row_seqs
            };
            let disp = seq_tracker.observe_rows(PrivateChannel::UserFills, &rows);
            if let SequenceDisposition::Regression { prev_seq, new_seq } = disp {
                return Ok(FrameAction::StreamLost(format!(
                    "userFills sequence regression: {new_seq} < {prev_seq}"
                )));
            }
            // Fills are real even when a gap precedes them; deliver them before any loss.
            let _ = event_tx
                .send(PrivateWsEvent::FillUpdates {
                    fills,
                    sequence_number: max_seq,
                })
                .await;
            if let SequenceDisposition::FillsGap { prev_seq, new_seq } = disp {
                return Ok(FrameAction::StreamLost(format!(
                    "userFills sequence gap after {prev_seq} up to {new_seq} is too large to track"
                )));
            }
            Ok(FrameAction::None)
        }

        PrivateChannel::Positions => {
            let (positions, pos_seq) = parse_positions(contents)?;
            let seq = pos_seq.or(envelope_seq);
            if is_snapshot {
                seq_tracker.observe_snapshot(PrivateChannel::Positions, seq);
            } else {
                let mut rows: Vec<SequencedRow> = positions
                    .iter()
                    .filter_map(|p| p.sequence_number)
                    .map(SequencedRow::fill_capable)
                    .collect();
                if rows.is_empty()
                    && let Some(s) = seq
                {
                    rows.push(SequencedRow::fill_capable(s));
                }
                match seq_tracker.observe_rows(PrivateChannel::Positions, &rows) {
                    SequenceDisposition::Regression { prev_seq, new_seq } => {
                        return Ok(FrameAction::StreamLost(format!(
                            "positions sequence regression: {new_seq} < {prev_seq}"
                        )));
                    }
                    // Already contained in the positions snapshot.
                    SequenceDisposition::Stale { .. } => return Ok(FrameAction::None),
                    _ => {}
                }
            }
            let _ = event_tx
                .send(PrivateWsEvent::PositionsUpdate {
                    is_snapshot,
                    positions,
                    sequence_number: seq,
                })
                .await;
            Ok(FrameAction::None)
        }

        PrivateChannel::Account => {
            if contents
                .get("noActivity")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                if let Some(addr) = contents.get("address").and_then(|v| v.as_str()) {
                    ensure!(
                        addr.eq_ignore_ascii_case(&cfg.address),
                        "Arcus noActivity account WS address mismatch"
                    );
                }
                if let Some(idx) = contents.get("accountIndex").and_then(|v| v.as_u64()) {
                    ensure!(
                        idx == u64::from(cfg.account_index),
                        "Arcus noActivity accountIndex mismatch: expected {}, got {idx}",
                        cfg.account_index
                    );
                }
                if let SequenceDisposition::Regression { prev_seq, new_seq } =
                    seq_tracker.observe_account_snapshot(envelope_seq)
                {
                    return Ok(FrameAction::StreamLost(format!(
                        "account sequence regression: {new_seq} < {prev_seq}"
                    )));
                }
                let _ = event_tx
                    .send(PrivateWsEvent::AccountNoActivity {
                        account_index: cfg.account_index,
                        sequence_number: envelope_seq,
                    })
                    .await;
                return Ok(FrameAction::None);
            }

            if !is_snapshot
                && contents.get("accountEquity").is_none()
                && contents.get("equity").is_none()
            {
                if let Some(addr) = contents.get("address").and_then(|v| v.as_str()) {
                    ensure!(
                        addr.eq_ignore_ascii_case(&cfg.address),
                        "Arcus account WS activity address mismatch"
                    );
                }
                if let Some(idx) = contents
                    .get("accountIndex")
                    .or_else(|| val.get("accountIndex"))
                    .and_then(|v| v.as_u64())
                {
                    ensure!(
                        idx == u64::from(cfg.account_index),
                        "Arcus account WS activity accountIndex mismatch: expected {}, got {idx}",
                        cfg.account_index
                    );
                }
                return Ok(FrameAction::None);
            }

            let snap = parse_account_snapshot(contents)?;
            if let Some(addr) = &snap.address {
                ensure!(
                    addr.eq_ignore_ascii_case(&cfg.address),
                    "Arcus account WS address mismatch"
                );
            }
            if let Some(idx) = snap.account_index {
                ensure!(
                    idx == cfg.account_index,
                    "Arcus account WS accountIndex mismatch: expected {}, got {idx}",
                    cfg.account_index
                );
            }
            // `account` emits a full 5 s re-snapshot; repeating the same `lastSequenceId`
            // while idle is normal, and a strict backward step trips StreamLost.
            if let SequenceDisposition::Regression { prev_seq, new_seq } =
                seq_tracker.observe_account_snapshot(snap.last_sequence_id.or(envelope_seq))
            {
                return Ok(FrameAction::StreamLost(format!(
                    "account sequence regression: {new_seq} < {prev_seq}"
                )));
            }
            let _ = event_tx.send(PrivateWsEvent::AccountSnapshot(snap)).await;
            Ok(FrameAction::None)
        }
    }
}

/// Parse an `orders` snapshot keeping `openOrders` and `recentClosedOrders` strictly separate.
pub fn parse_orders_snapshot(
    contents: &serde_json::Value,
) -> Result<(Vec<ArcusWsOrder>, Vec<ArcusWsOrder>, Option<u64>)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct OrdersSnapshotWire {
        #[serde(default)]
        open_orders: Vec<ArcusWsOrder>,
        #[serde(default)]
        recent_closed_orders: Vec<ArcusWsOrder>,
        #[serde(default, alias = "lastSequenceId")]
        sequence_number: Option<u64>,
    }
    let parsed: OrdersSnapshotWire =
        serde_json::from_value(contents.clone()).context("invalid orders snapshot")?;
    Ok((
        parsed.open_orders,
        parsed.recent_closed_orders,
        parsed.sequence_number,
    ))
}

fn parse_orders_delta(contents: &serde_json::Value) -> Result<Vec<ArcusWsOrder>> {
    if contents.is_array() {
        return Ok(serde_json::from_value(contents.clone())?);
    }
    for key in ["orders", "orderUpdates", "updates", "data"] {
        if let Some(arr) = contents.get(key).and_then(|v| v.as_array()) {
            return Ok(serde_json::from_value(serde_json::Value::Array(
                arr.clone(),
            ))?);
        }
    }
    if let Some(obj) = contents.get("order") {
        return Ok(vec![serde_json::from_value(obj.clone())?]);
    }
    if contents.is_object() && contents.get("orderId").is_none() {
        return Ok(Vec::new());
    }
    Ok(vec![serde_json::from_value(contents.clone())?])
}

fn parse_user_fills(c: &serde_json::Value, is_sub: bool) -> Result<Vec<ArcusWsFill>> {
    if c.is_array() {
        return Ok(serde_json::from_value(c.clone())?);
    }
    if let Some(arr) = c.get("fills").filter(|v| v.is_array()) {
        return Ok(serde_json::from_value(arr.clone())?);
    }
    if let Some(obj) = c.get("fill").filter(|v| !v.is_null()) {
        return Ok(vec![serde_json::from_value(obj.clone())?]);
    }
    let no_id = c.get("tradeId").is_none() && c.get("orderId").is_none();
    if is_sub && c.is_object() && no_id && c.get("fills").is_none_or(serde_json::Value::is_null) {
        return Ok(Vec::new());
    }
    Ok(vec![serde_json::from_value(c.clone())?])
}

/// Parse `positions` payload supporting both snapshot Map (`{"15": {...}}`) and
/// live delta single-element Array (`[{...}]`).
pub fn parse_positions(
    contents: &serde_json::Value,
) -> Result<(Vec<ArcusWsPosition>, Option<u64>)> {
    let seq = contents.get("sequenceNumber").and_then(|v| v.as_u64());
    let inner = contents.get("positions").unwrap_or(contents);

    if inner.is_array() {
        let list: Vec<ArcusWsPosition> = serde_json::from_value(inner.clone())?;
        let seq = seq.or_else(|| list.iter().filter_map(|p| p.sequence_number).max());
        return Ok((list, seq));
    }

    if let Some(obj) = inner.as_object() {
        // Distinguish a single position object vs a map keyed by string marketId (`{"15": {...}}`).
        if obj.contains_key("marketId") {
            let single: ArcusWsPosition = serde_json::from_value(inner.clone())?;
            let s = seq.or(single.sequence_number);
            return Ok((vec![single], s));
        }
        let map: BTreeMap<String, ArcusWsPosition> = serde_json::from_value(inner.clone())?;
        let list: Vec<ArcusWsPosition> = map.into_values().collect();
        let s = seq.or_else(|| list.iter().filter_map(|p| p.sequence_number).max());
        return Ok((list, s));
    }

    anyhow::bail!("unexpected positions payload shape")
}

fn parse_account_snapshot(contents: &serde_json::Value) -> Result<ArcusWsAccountSnapshot> {
    // Support both `accountEquity` and `equity` key aliases cleanly.
    let mut normalized = contents.clone();
    if let Some(obj) = normalized.as_object_mut()
        && !obj.contains_key("accountEquity")
        && let Some(eq) = obj.get("equity").cloned()
    {
        obj.insert("accountEquity".to_owned(), eq);
    }
    serde_json::from_value(normalized).context("invalid Arcus account snapshot")
}

#[cfg(test)]
#[path = "private_ws_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sibling_rows_cover_orders_gap_but_high_water_alone_does_not() {
        let mut tracker = AccountSequenceTracker::default();
        tracker.observe_snapshot(PrivateChannel::Orders, Some(100));
        // Sibling deltas 101 and 102 cover exactly those numbers.
        assert_eq!(
            tracker.observe(PrivateChannel::UserFills, Some(101), false),
            SequenceDisposition::Accept
        );
        assert_eq!(
            tracker.observe(PrivateChannel::Positions, Some(102), false),
            SequenceDisposition::Accept
        );
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(103), false),
            SequenceDisposition::Accept
        );
        // Regression for the old near-blind rule: an `account` re-snapshot at 120 raised the
        // shared mark, which used to excuse any `orders` jump up to 121.
        assert_eq!(
            tracker.observe_account_snapshot(Some(120)),
            SequenceDisposition::Accept
        );
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(110), false),
            SequenceDisposition::TriggerOrdersReconcile {
                prev_seq: 103,
                new_seq: 110,
            }
        );
        // A single uncovered number inside otherwise covered siblings still triggers.
        tracker.observe(PrivateChannel::Positions, Some(111), false);
        tracker.observe(PrivateChannel::Positions, Some(113), false);
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(114), false),
            SequenceDisposition::TriggerOrdersReconcile {
                prev_seq: 110,
                new_seq: 114,
            }
        );
        // True backward regression after a delta triggers Regression (`StreamLost`).
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(108), false),
            SequenceDisposition::Regression {
                prev_seq: 114,
                new_seq: 108,
            }
        );
        // `+1` saturates instead of overflowing.
        let mut t = AccountSequenceTracker::default();
        t.observe_snapshot(PrivateChannel::Orders, Some(u64::MAX - 1));
        assert_eq!(
            t.observe(PrivateChannel::Orders, Some(u64::MAX), false),
            SequenceDisposition::Accept
        );
    }

    #[test]
    fn deltas_at_or_below_snapshot_seq_are_stale_not_regression() {
        let mut tracker = AccountSequenceTracker::default();
        tracker.observe_snapshot(PrivateChannel::Orders, Some(500));
        // Catch-up delta already contained in the snapshot.
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(498), false),
            SequenceDisposition::Stale {
                snapshot_seq: 500,
                new_seq: 498,
            }
        );
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(501), false),
            SequenceDisposition::Accept
        );
        // A later re-snapshot (`get orders` with a sequence) moves the floor; an older delta
        // arriving after it is stale, not a regression against delta 501.
        tracker.observe_snapshot(PrivateChannel::Orders, Some(520));
        assert_eq!(
            tracker.observe(PrivateChannel::Orders, Some(519), false),
            SequenceDisposition::Stale {
                snapshot_seq: 520,
                new_seq: 519,
            }
        );
    }

    #[test]
    fn user_fills_gap_is_pending_until_covered_by_non_fill_order_row() {
        let mut tracker = AccountSequenceTracker::default();
        tracker.observe_snapshot(PrivateChannel::Orders, Some(100));
        assert_eq!(
            tracker.observe(PrivateChannel::UserFills, Some(101), false),
            SequenceDisposition::Accept
        );
        // Fill 104 skips 102..=103; `orders` 102 (a resting OPEN) arrived first.
        tracker.observe_rows(
            PrivateChannel::Orders,
            &[SequencedRow {
                seq: 102,
                covers_fills: true,
                order_id: None,
            }],
        );
        assert_eq!(
            tracker.observe(PrivateChannel::UserFills, Some(104), false),
            SequenceDisposition::FillsGapPending {
                prev_seq: 101,
                new_seq: 104,
            }
        );
        assert_eq!(tracker.unresolved_fills_gap(), Some((101, 104)));
        // A fill-capable row (partial fill) of an order with no observed fill never covers a
        // missing fill: 103 may be that order's own missing fill.
        tracker.observe_rows(
            PrivateChannel::Orders,
            &[SequencedRow::for_order(103, "ord-unfilled")],
        );
        assert_eq!(tracker.unresolved_fills_gap(), Some((101, 104)));
        // A position update is its own event and consumes its own number.
        tracker.observe(PrivateChannel::Positions, Some(103), false);
        assert_eq!(tracker.unresolved_fills_gap(), None);

        // Late non-fill order row clears it.
        let mut t = AccountSequenceTracker::default();
        t.observe_snapshot(PrivateChannel::Orders, Some(100));
        t.observe(PrivateChannel::UserFills, Some(101), false);
        assert!(matches!(
            t.observe(PrivateChannel::UserFills, Some(103), false),
            SequenceDisposition::FillsGapPending { .. }
        ));
        t.observe_rows(
            PrivateChannel::Orders,
            &[SequencedRow {
                seq: 102,
                covers_fills: true,
                order_id: None,
            }],
        );
        assert_eq!(t.unresolved_fills_gap(), None);

        // Too large to track -> FillsGap.
        let mut big = AccountSequenceTracker::default();
        big.observe_snapshot(PrivateChannel::Orders, Some(100));
        big.observe(PrivateChannel::UserFills, Some(101), false);
        assert!(matches!(
            big.observe(
                PrivateChannel::UserFills,
                // Skips 102..=102 + MAX: one more than the pending limit.
                Some(103 + MAX_PENDING_FILLS_GAP),
                false
            ),
            SequenceDisposition::FillsGap { .. }
        ));
        // Fill gap checks off (no `orders` subscription): only regressions are checked.
        let mut off = AccountSequenceTracker::default();
        off.set_fills_gap_checks(false);
        off.observe(PrivateChannel::UserFills, Some(10), false);
        assert_eq!(
            off.observe(PrivateChannel::UserFills, Some(50), false),
            SequenceDisposition::Accept
        );
        assert!(matches!(
            off.observe(PrivateChannel::UserFills, Some(40), false),
            SequenceDisposition::Regression { .. }
        ));
    }

    #[test]
    fn seq_ranges_insert_remove_and_uncovered() {
        let mut r = SeqRanges::default();
        for s in [5, 6, 7, 10, 8] {
            r.insert(s);
        }
        assert_eq!(r.uncovered(5, 10), vec![(9, 9)]);
        assert_eq!(r.uncovered(1, 12), vec![(1, 4), (9, 9), (11, 12)]);
        r.remove(6);
        assert_eq!(r.uncovered(5, 8), vec![(6, 6)]);
        r.remove_through(7);
        assert_eq!(r.uncovered(1, 10), vec![(1, 7), (9, 9)]);
        assert_eq!(r.total(), 2);
        r.insert(u64::MAX);
        assert!(r.uncovered(u64::MAX, u64::MAX).is_empty());
        r.remove_through(u64::MAX);
        assert!(r.is_empty());
    }

    #[test]
    fn gtt_and_gtc_normalize_equivalently() {
        assert_eq!(ArcusTimeInForce::from_wire("GTT"), ArcusTimeInForce::Gtt);
        assert_eq!(ArcusTimeInForce::from_wire("GTC"), ArcusTimeInForce::Gtt);
        assert!(ArcusTimeInForce::from_wire("GTC").is_gtt_equivalent());
        assert!(!ArcusTimeInForce::from_wire("ALO").is_gtt_equivalent());
    }

    #[test]
    fn positions_parses_both_map_snapshot_and_array_delta() {
        let map_val = json!({
            "positions": {
                "15": {
                    "marketId": 15,
                    "marketDisplayName": "NVDA-USD",
                    "side": "LONG",
                    "size": "1.25"
                }
            },
            "lastSequenceId": 55
        });
        let (pos_map, _) = parse_positions(&map_val).unwrap();
        assert_eq!(pos_map.len(), 1);
        assert_eq!(pos_map[0].market_id, 15);
        assert_eq!(pos_map[0].size, Decimal::new(125, 2));

        let arr_val = json!({
            "positions": [{
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "SHORT",
                "size": "-0.5",
                "sequenceNumber": 56
            }]
        });
        let (pos_arr, seq) = parse_positions(&arr_val).unwrap();
        assert_eq!(pos_arr.len(), 1);
        assert_eq!(pos_arr[0].size, Decimal::new(-5, 1));
        assert_eq!(seq, Some(56));
    }

    #[tokio::test]
    async fn account_index_mismatch_rejected_fail_closed() {
        let cfg = ArcusPrivateWsConfig::new(
            "wss://api.arcus.xyz/v1/ws",
            "0x11111111111111111111111111111111111111ab",
            2,
        )
        .unwrap();
        let mut tracker = AccountSequenceTracker::default();
        let (tx, _rx) = mpsc::channel(8);
        let bad_frame = json!({
            "type": "channel_data",
            "channel": "account",
            "contents": {
                "isSnapshot": true,
                "address": "0x11111111111111111111111111111111111111ab",
                "accountIndex": 0,
                "accountEquity": "100",
                "freeCollateral": "100",
                "netQuoteBalance": "100",
                "lastSequenceId": 1
            }
        })
        .to_string();
        assert!(
            handle_private_frame(
                &bad_frame,
                &cfg,
                &mut tracker,
                &mut ConnState::default(),
                &tx
            )
            .await
            .is_err()
        );

        // P2 fix: AccountNoActivity also validates address / accountIndex.
        let bad_no_activity = json!({
            "type": "channel_data",
            "channel": "account",
            "contents": {
                "isSnapshot": true,
                "noActivity": true,
                "address": "0x11111111111111111111111111111111111111ab",
                "accountIndex": 1
            }
        })
        .to_string();
        assert!(
            handle_private_frame(
                &bad_no_activity,
                &cfg,
                &mut tracker,
                &mut ConnState::default(),
                &tx
            )
            .await
            .is_err()
        );
    }

    pub(super) const ADDR: &str = "0x11111111111111111111111111111111111111ab";

    pub(super) fn test_cfg() -> ArcusPrivateWsConfig {
        ArcusPrivateWsConfig::new("wss://api.arcus.xyz/v1/ws", ADDR, 0).unwrap()
    }

    pub(super) fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(3_600)
    }

    pub(super) fn order_delta(order_id: &str, status: &str, remaining: &str, seq: u64) -> String {
        json!({
            "type": "channel_data",
            "channel": "orders",
            "id": ADDR,
            "accountIndex": 0,
            "market": "NVDA-USD",
            "contents": {
                "orderId": order_id,
                "clientId": "c1",
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "BUY",
                "status": status,
                "price": "125.00",
                "originalSize": "1.0",
                "remainingSize": remaining,
                "createdAt": 1_712_345_678_000_000_u64,
                "updatedAt": 1_712_345_679_000_000_u64,
                "sequenceNumber": seq
            }
        })
        .to_string()
    }

    fn orders_snapshot(seq: u64, open: serde_json::Value) -> String {
        json!({
            "type": "subscribed",
            "channel": "orders",
            "id": ADDR,
            "accountIndex": 0,
            "contents": {
                "isSnapshot": true,
                "lastSequenceId": seq,
                "openOrders": open,
                "recentClosedOrders": []
            }
        })
        .to_string()
    }

    pub(super) fn open_row(order_id: &str, seq: u64) -> serde_json::Value {
        json!({
            "orderId": order_id, "clientId": "c1", "marketId": 15, "side": "BUY",
            "status": "OPEN", "price": "125.00", "originalSize": "1.0",
            "remainingSize": "1.0", "sequenceNumber": seq
        })
    }

    pub(super) async fn frame(
        raw: &str,
        tracker: &mut AccountSequenceTracker,
        conn: &mut ConnState,
        tx: &mpsc::Sender<PrivateWsEvent>,
    ) -> FrameAction {
        handle_private_frame(raw, &test_cfg(), tracker, conn, tx)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn degraded_subscribe_frame_is_ignored_not_stream_lost() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(8);
        // websocket.md "Degraded subscribe" frame shape.
        let degraded = json!({
            "type": "degraded", "channel": "orders", "id": ADDR, "accountIndex": 0,
            "reason": "snapshot_stale", "retryAfterMs": 500
        })
        .to_string();
        assert!(matches!(
            frame(&degraded, &mut tracker, &mut conn, &tx).await,
            FrameAction::None
        ));
        assert!(rx.try_recv().is_err());
        // The later `subscribed` still delivers the snapshot.
        frame(
            &orders_snapshot(10, json!([])),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        assert!(matches!(
            rx.try_recv(),
            Ok(PrivateWsEvent::OrdersSnapshot { .. })
        ));
    }

    #[tokio::test]
    async fn post_snapshot_catch_up_deltas_are_discarded_not_stream_lost() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(8);
        // The first live delta (501) races ahead of the snapshot frame, then catch-up 499.
        let first = frame(
            &order_delta("ord-1", "OPEN", "1.0", 501),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        assert!(matches!(first, FrameAction::None));
        let _ = rx.try_recv();
        frame(
            &orders_snapshot(500, json!([open_row("ord-1", 500)])),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        let _ = rx.try_recv();
        // Old behaviour: 499 < last delta 501 -> Regression -> StreamLost.
        let action = frame(
            &order_delta("ord-1", "CANCELED", "1.0", 499),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        assert!(matches!(action, FrameAction::None));
        assert!(
            rx.try_recv().is_err(),
            "stale catch-up must not be delivered"
        );
        // A newer delta is still delivered.
        frame(
            &order_delta("ord-1", "CANCELED", "1.0", 502),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        assert!(matches!(
            rx.try_recv(),
            Ok(PrivateWsEvent::OrderUpdates {
                sequence_number: Some(502),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn failed_get_orders_retries_instead_of_killing_the_stream() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        conn.track_in_flight(
            9,
            ReconcileOrigin {
                gap: Some((100, 105)),
                market: None,
            },
            far_deadline(),
        );
        let (tx, mut rx) = mpsc::channel(8);
        // Documented 429 RPC failure.
        let failed_get = json!({
            "method": "orders", "id": 9, "status": 429,
            "error": {"type": "RateLimitedError", "message": "rate limited",
                      "errorType": "RateLimited", "retryAfterMs": 750}
        })
        .to_string();
        match frame(&failed_get, &mut tracker, &mut conn, &tx).await {
            FrameAction::ReconcileFailed {
                origin,
                retry_after_ms,
                ..
            } => {
                assert_eq!(origin.gap, Some((100, 105)));
                assert_eq!(retry_after_ms, Some(750));
            }
            _ => panic!("expected ReconcileFailed"),
        }
        assert!(
            rx.try_recv().is_err(),
            "a failed get must not emit OrdersReconciled"
        );
        assert!(conn.in_flight.is_empty());

        // `isSnapshot` nested inside `contents` still emits snapshot events.
        let nested_pos = json!({
            "type": "channel_data", "channel": "positions",
            "contents": {"isSnapshot": true, "lastSequenceId": 12, "positions": {}}
        })
        .to_string();
        assert!(matches!(
            frame(&nested_pos, &mut tracker, &mut conn, &tx).await,
            FrameAction::None
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PrivateWsEvent::PositionsUpdate {
                is_snapshot: true,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn unordered_reconcile_drops_open_rows_touched_by_newer_deltas() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(8);
        frame(
            &orders_snapshot(100, json!([])),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        let _ = rx.try_recv();
        conn.track_in_flight(
            3,
            ReconcileOrigin {
                gap: Some((100, 105)),
                market: None,
            },
            far_deadline(),
        );
        // While the get is in flight, ord-1 is CANCELED at 106.
        frame(
            &order_delta("ord-1", "CANCELED", "1.0", 106),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        let _ = rx.try_recv();
        // The reply (no snapshot sequence, documented shape) still lists ord-1 OPEN at 104.
        let reply = json!({
            "method": "orders", "id": 3, "status": 200,
            "result": {"openOrders": [open_row("ord-1", 104), open_row("ord-2", 105)],
                       "recentClosedOrders": []}
        })
        .to_string();
        frame(&reply, &mut tracker, &mut conn, &tx).await;
        match rx.try_recv() {
            Ok(PrivateWsEvent::OrdersReconciled {
                id: Some(3),
                open_orders,
                sequence_number: None,
                ..
            }) => {
                let ids: Vec<_> = open_orders.iter().map(|o| o.order_id.as_str()).collect();
                assert_eq!(
                    ids,
                    vec!["ord-2"],
                    "stale OPEN row must not resurrect ord-1"
                );
            }
            other => panic!("expected OrdersReconciled, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn gap_during_inflight_reconcile_is_rerun_after_it_completes() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, _rx) = mpsc::channel(16);
        frame(
            &orders_snapshot(100, json!([])),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        assert!(matches!(
            frame(
                &order_delta("o", "OPEN", "1.0", 105),
                &mut tracker,
                &mut conn,
                &tx
            )
            .await,
            FrameAction::RequestOrdersReconcile {
                prev_seq: 100,
                new_seq: 105
            }
        ));
        conn.track_in_flight(
            1,
            ReconcileOrigin {
                gap: Some((100, 105)),
                market: None,
            },
            far_deadline(),
        );
        // Second gap while the first is in flight: deferred.
        assert!(matches!(
            frame(
                &order_delta("o", "OPEN", "1.0", 110),
                &mut tracker,
                &mut conn,
                &tx
            )
            .await,
            FrameAction::None
        ));
        let reply = json!({"method": "orders", "id": 1, "status": 200,
                           "result": {"openOrders": [], "recentClosedOrders": []}})
        .to_string();
        assert!(matches!(
            frame(&reply, &mut tracker, &mut conn, &tx).await,
            FrameAction::RequestOrdersReconcile {
                prev_seq: 105,
                new_seq: 110
            }
        ));
    }

    #[tokio::test]
    async fn user_fills_gap_without_cover_becomes_pending_and_fill_is_still_delivered() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(8);
        let fill = |trade: &str, seq: u64| {
            json!({
                "type": "channel_data", "channel": "userFills", "id": ADDR, "accountIndex": 0,
                "contents": {"isSnapshot": false, "fills": [{
                    "tradeId": trade, "orderId": "78ca798fe0ba44f6", "marketId": 15,
                    "clientId": "c1", "side": "SELL", "originalSize": "0.01", "size": "0.01",
                    "price": "50000.0", "fee": "0", "closedPnl": "0", "role": "MAKER",
                    "remainingSize": "0", "positionEffect": "OPEN_SHORT",
                    "createdAt": 1_712_345_679_000_000_u64, "sequenceNumber": seq
                }]}
            })
            .to_string()
        };
        frame(
            &orders_snapshot(5000, json!([])),
            &mut tracker,
            &mut conn,
            &tx,
        )
        .await;
        let _ = rx.try_recv();
        frame(&fill("t1", 5001), &mut tracker, &mut conn, &tx).await;
        let _ = rx.try_recv();
        // Old behaviour: only regressions were checked, so 5001 -> 5004 passed silently.
        assert!(matches!(
            frame(&fill("t2", 5004), &mut tracker, &mut conn, &tx).await,
            FrameAction::None
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PrivateWsEvent::FillUpdates { .. })
        ));
        assert_eq!(tracker.unresolved_fills_gap(), Some((5001, 5004)));
    }

    #[test]
    fn config_defaults_keep_200ms_base_and_add_backoff_limits() {
        let cfg = test_cfg();
        assert_eq!(cfg.reconnect_backoff, Duration::from_millis(200));
        assert_eq!(cfg.reconnect_backoff_max, Duration::from_secs(30));
        assert_eq!(cfg.reconnect_stable_after, Duration::from_secs(60));
        assert!(cfg.fills_gap_grace > Duration::ZERO);
    }

    /// Loopback server that records each connection's accept time and its received text
    /// frames. Connections listed in `keep_open` stay up; every other one is closed at once.
    #[allow(clippy::type_complexity)]
    async fn recording_server(
        keep_open: &'static [usize],
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
        Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let accepts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a, f) = (Arc::clone(&accepts), Arc::clone(&frames));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let idx = {
                    let mut acc = a.lock().unwrap();
                    acc.push(std::time::Instant::now());
                    f.lock().unwrap().push(Vec::new());
                    acc.len() - 1
                };
                let f = Arc::clone(&f);
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    if !keep_open.contains(&idx) {
                        let _ = ws.close(None).await;
                        return;
                    }
                    while let Some(Ok(msg)) = ws.next().await {
                        if let Message::Text(t) = msg {
                            f.lock().unwrap()[idx].push(t.to_string());
                        }
                    }
                });
            }
        });
        (url, accepts, frames, task)
    }

    async fn wait_for_accepts(accepts: &std::sync::Mutex<Vec<std::time::Instant>>, n: usize) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while accepts.lock().unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("connections did not arrive");
    }

    #[tokio::test]
    async fn reconnects_back_off_exponentially_instead_of_fixed_interval() {
        let (url, accepts, _, task) = recording_server(&[]).await;
        let base = Duration::from_millis(40);
        let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
        cfg.channels = vec![PrivateChannel::Orders];
        cfg.reconnect_backoff = base;
        cfg.reconnect_backoff_max = Duration::from_secs(5);
        let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
        wait_for_accepts(&accepts, 5).await;
        client.shutdown().await;
        task.abort();
        while rx.try_recv().is_ok() {}
        // Deterministic: a sleep never ends early, and each accept happens before the client
        // sees the close and starts its backoff, so the gap between accepts k and k+1 is at
        // least the k-th delay, which is at least half of `base * 2^k` (equal jitter).
        // A fixed 40 ms interval fails the later bounds (80 ms, 160 ms).
        let acc = accepts.lock().unwrap().clone();
        for k in 0..4 {
            let gap = acc[k + 1].duration_since(acc[k]);
            let floor = base * (1_u32 << k) / 2;
            assert!(gap >= floor, "gap {k}: {gap:?} < {floor:?}");
        }
    }

    #[tokio::test]
    async fn get_orders_during_backoff_is_queued_not_a_reconnect() {
        let (url, accepts, frames, task) = recording_server(&[1]).await;
        let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
        cfg.channels = vec![PrivateChannel::Orders];
        cfg.reconnect_backoff = Duration::from_millis(400);
        cfg.reconnect_backoff_max = Duration::from_millis(400);
        let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
        // Consumer that asks for reconciliation on every StreamLost.
        let lost = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(PrivateWsEvent::StreamLost { .. }) = rx.recv().await {
                    break;
                }
            }
        })
        .await;
        assert!(lost.is_ok(), "first connection should be lost");
        for market in [None, Some("NVDA-USD".to_owned()), None] {
            client.request_orders_reconciliation(market).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        wait_for_accepts(&accepts, 2).await;
        let acc = accepts.lock().unwrap().clone();
        // Old loop: the first command woke the backoff select and reconnected at once.
        assert!(
            acc[1].duration_since(acc[0]) >= Duration::from_millis(200),
            "backoff was cut short: {:?}",
            acc[1].duration_since(acc[0])
        );
        // The queued request runs once on the new connection, after the subscribe.
        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let f = frames.lock().unwrap()[1].clone();
                if f.len() >= 2 {
                    break f;
                }
                drop(f);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("queued get orders never sent");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let sent_all = frames.lock().unwrap()[1].clone();
        let gets: Vec<serde_json::Value> = sent_all
            .iter()
            .map(|t| serde_json::from_str::<serde_json::Value>(t).unwrap())
            .filter(|v| v["type"] == "get")
            .collect();
        assert_eq!(
            gets.len(),
            1,
            "requests deduplicate to one account-wide get: {sent:?}"
        );
        assert_eq!(gets[0]["request"]["type"], "orders");
        assert!(gets[0]["request"]["payload"].get("market").is_none());
        assert_eq!(accepts.lock().unwrap().len(), 2);
        client.shutdown().await;
        task.abort();
    }

    #[tokio::test]
    async fn uncovered_fills_gap_triggers_stream_lost_after_grace() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for _ in 0..2 {
                let _ = ws.next().await;
            }
            let fill = |t: &str, seq: u64| {
                json!({"type": "channel_data", "channel": "userFills", "contents": {"fills": [{
                    "tradeId": t, "orderId": "o1", "marketId": 15, "side": "BUY", "size": "1",
                    "price": "1", "fee": "0", "role": "MAKER", "createdAt": 1_u64,
                    "sequenceNumber": seq}]}})
                .to_string()
            };
            for msg in [
                orders_snapshot(100, json!([])),
                fill("t1", 101),
                fill("t2", 104),
            ] {
                let _ = ws.send(Message::Text(msg.into())).await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
        cfg.channels = vec![PrivateChannel::Orders, PrivateChannel::UserFills];
        cfg.auto_reconnect = false;
        // Off by default (numbering unverified); this test covers the opt-in path.
        cfg.check_fills_gaps = true;
        cfg.fills_gap_grace = Duration::from_millis(100);
        let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
        let mut lost = None;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            if let PrivateWsEvent::StreamLost { reason, .. } = ev {
                lost = Some(reason);
                break;
            }
        }
        let reason = lost.expect("uncovered userFills gap must end in StreamLost");
        assert!(reason.contains("userFills sequence gap"), "{reason}");
        client.shutdown().await;
        server.abort();
    }

    fn fill_frame(trade: &str, order_id: &str, seq: u64) -> String {
        json!({
            "type": "channel_data", "channel": "userFills", "id": ADDR, "accountIndex": 0,
            "contents": {"isSnapshot": false, "fills": [{
                "tradeId": trade, "orderId": order_id, "marketId": 15, "side": "BUY",
                "originalSize": "1.0", "size": "1.0", "price": "125.00", "fee": "0",
                "role": "MAKER", "remainingSize": "0", "createdAt": 1_u64,
                "sequenceNumber": seq
            }]}
        })
        .to_string()
    }

    fn position_frame(seq: u64) -> String {
        json!({
            "type": "channel_data", "channel": "positions", "id": ADDR, "accountIndex": 0,
            "contents": {"lastSequenceId": seq, "positions": [{
                "marketId": 15, "marketDisplayName": "NVDA-USD", "side": "LONG",
                "size": "1.0", "sequenceNumber": seq
            }]}
        })
        .to_string()
    }

    /// Snapshots at 100, then two fill cycles on distinct numbers per row, as in the
    /// canary fixtures (`orders` FILLED 109, `userFills` 108): OPEN, FILLED, fill, position.
    fn fill_cycle_frames(fill_first: bool) -> Vec<String> {
        let positions_snapshot = json!({
            "type": "subscribed", "channel": "positions", "id": ADDR, "accountIndex": 0,
            "contents": {"isSnapshot": true, "lastSequenceId": 100, "positions": {}}
        })
        .to_string();
        let mut out = vec![orders_snapshot(100, json!([])), positions_snapshot];
        for (n, base) in [(1_u64, 101_u64), (2, 105)] {
            let oid = format!("ord-{n}");
            let open = order_delta(&oid, "OPEN", "1.0", base);
            let filled = order_delta(&oid, "FILLED", "0", base + 1);
            let fill = fill_frame(&format!("t{n}"), &oid, base + 2);
            let pos = position_frame(base + 3);
            if fill_first {
                out.extend([fill, pos, open, filled]);
            } else {
                out.extend([open, filled, fill, pos]);
            }
        }
        out
    }

    #[tokio::test]
    async fn full_fill_cycle_with_distinct_numbers_is_not_a_gap_with_check_off_or_on() {
        for check in [false, true] {
            for fill_first in [false, true] {
                let mut tracker = AccountSequenceTracker::default();
                tracker.set_fills_gap_checks(check);
                let mut conn = ConnState::default();
                let (tx, mut rx) = mpsc::channel(64);
                for f in fill_cycle_frames(fill_first) {
                    let action = frame(&f, &mut tracker, &mut conn, &tx).await;
                    assert!(
                        !matches!(action, FrameAction::StreamLost(_)),
                        "check={check} fill_first={fill_first}"
                    );
                }
                // Fill 107 skipped 104 (position), 105 (OPEN) and 106 (FILLED of the
                // filled order): all accounted for. The old tracker left 104 and 106 open.
                assert_eq!(
                    tracker.unresolved_fills_gap(),
                    None,
                    "check={check} fill_first={fill_first}"
                );
                let mut fills = 0;
                while let Ok(ev) = rx.try_recv() {
                    if let PrivateWsEvent::FillUpdates { .. } = ev {
                        fills += 1;
                    }
                }
                assert_eq!(fills, 2);
            }
        }

        // With the check on, a dropped fill is still caught: its own number stays open even
        // though its order and position rows arrive.
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, _rx) = mpsc::channel(64);
        for f in fill_cycle_frames(false) {
            frame(&f, &mut tracker, &mut conn, &tx).await;
        }
        for f in [
            order_delta("ord-3", "OPEN", "1.0", 109),
            order_delta("ord-3", "FILLED", "0", 110),
            // fill 111 for ord-3 is dropped
            position_frame(112),
            order_delta("ord-4", "OPEN", "1.0", 113),
            order_delta("ord-4", "FILLED", "0", 114),
            fill_frame("t4", "ord-4", 115),
            position_frame(116),
        ] {
            frame(&f, &mut tracker, &mut conn, &tx).await;
        }
        assert!(tracker.fills_gap_unresolved_in(111, 111));
        // 110 (FILLED of ord-3, no fill seen) may be the dropped fill's number too.
        assert!(tracker.fills_gap_unresolved_in(110, 110));
        assert!(!tracker.fills_gap_unresolved_in(112, 114));
    }

    #[tokio::test]
    async fn full_fill_cycle_over_the_stream_loop_keeps_the_connection_with_check_off_or_on() {
        for check in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                for _ in 0..3 {
                    let _ = ws.next().await;
                }
                for msg in fill_cycle_frames(true) {
                    let _ = ws.send(Message::Text(msg.into())).await;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let mut cfg = ArcusPrivateWsConfig::new(url, ADDR, 0).unwrap();
            cfg.channels = vec![
                PrivateChannel::Orders,
                PrivateChannel::UserFills,
                PrivateChannel::Positions,
            ];
            cfg.auto_reconnect = false;
            cfg.check_fills_gaps = check;
            cfg.fills_gap_grace = Duration::from_millis(50);
            let (client, mut rx) = ArcusPrivateWs::spawn(cfg).unwrap();
            let mut fills = 0;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
            while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                match ev {
                    PrivateWsEvent::StreamLost { reason, .. } => {
                        panic!("check={check}: normal fill cycle lost the stream: {reason}")
                    }
                    PrivateWsEvent::FillUpdates { .. } => fills += 1,
                    _ => {}
                }
            }
            assert_eq!(fills, 2, "check={check}");
            client.shutdown().await;
            server.abort();
        }
    }

    #[test]
    fn check_fills_gaps_defaults_off() {
        let cfg = test_cfg();
        assert!(!cfg.check_fills_gaps);
        assert!(cfg.get_orders_timeout > Duration::ZERO);
    }

    #[test]
    fn each_fills_gap_reports_its_own_bounds() {
        let mut t = AccountSequenceTracker::default();
        t.observe_snapshot(PrivateChannel::Orders, Some(100));
        t.observe(PrivateChannel::UserFills, Some(101), false);
        t.observe(PrivateChannel::UserFills, Some(103), false);
        assert_eq!(t.take_new_fills_gaps(), vec![(102, 102)]);
        t.observe(PrivateChannel::UserFills, Some(106), false);
        // The second gap is reported separately so the loop gives it a fresh deadline.
        assert_eq!(t.take_new_fills_gaps(), vec![(104, 105)]);
        assert!(t.take_new_fills_gaps().is_empty());
        // Resolving the first gap leaves the second pending on its own.
        t.observe(PrivateChannel::Positions, Some(102), false);
        assert!(!t.fills_gap_unresolved_in(102, 102));
        assert!(t.fills_gap_unresolved_in(104, 105));
        assert!(t.unresolved_fills_gap().is_some());
    }

    #[test]
    fn retry_after_is_clamped_and_a_replaced_retry_keeps_its_gap() {
        // Hostile `retryAfterMs`: used to be `Instant::now() + delay` with no bound.
        assert_eq!(
            get_orders_retry_delay(1, Some(u64::MAX)),
            GET_ORDERS_RETRY_MAX
        );
        assert_eq!(
            get_orders_retry_delay(1, Some(750)),
            Duration::from_millis(750)
        );
        assert_eq!(get_orders_retry_delay(30, None), GET_ORDERS_RETRY_MAX);

        let mut conn = ConnState::default();
        let before = Instant::now();
        let gap = |g| ReconcileOrigin {
            gap: Some(g),
            market: None,
        };
        let at = conn
            .schedule_retry(gap((100, 105)), Some(u64::MAX), "429")
            .unwrap();
        assert!(at <= before + GET_ORDERS_RETRY_MAX + Duration::from_secs(1));
        // A second failure replaces the waiting retry; the first gap moves to `rerun`.
        conn.schedule_retry(gap((110, 120)), None, "500").unwrap();
        assert_eq!(conn.retry.as_ref().unwrap().1.gap, Some((110, 120)));
        assert_eq!(conn.rerun, Some((100, 105)));
        // Attempt limit still ends the stream.
        for _ in 0..2 {
            conn.schedule_retry(gap((1, 2)), None, "x").unwrap();
        }
        assert!(conn.schedule_retry(gap((1, 2)), None, "x").is_err());
    }

    #[tokio::test]
    async fn unanswered_get_orders_expires_and_its_late_reply_is_ignored() {
        let mut tracker = AccountSequenceTracker::default();
        let mut conn = ConnState::default();
        let (tx, mut rx) = mpsc::channel(16);
        let now = Instant::now();
        conn.track_in_flight(
            4,
            ReconcileOrigin {
                gap: Some((100, 105)),
                market: None,
            },
            now,
        );
        conn.touch("ord-1", Some(106));
        // Before the fix nothing expired it, so `coalesce_gap` stayed busy forever.
        assert!(matches!(conn.coalesce_gap(105, 110), FrameAction::None));
        let expired = conn.take_expired(now);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].1.gap, Some((100, 105)));
        assert!(conn.in_flight.is_empty());
        assert!(
            conn.touched.is_empty(),
            "touched is released with the request"
        );
        assert!(matches!(
            conn.coalesce_gap(105, 110),
            FrameAction::RequestOrdersReconcile { .. }
        ));
        // The reply arriving after the deadline is dropped, not applied out of order.
        let late = json!({"method": "orders", "id": 4, "status": 200,
                          "result": {"openOrders": [open_row("ord-1", 104)],
                                     "recentClosedOrders": []}})
        .to_string();
        assert!(matches!(
            frame(&late, &mut tracker, &mut conn, &tx).await,
            FrameAction::None
        ));
        assert!(rx.try_recv().is_err());
    }
}
