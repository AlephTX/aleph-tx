//! Public L2 orderbook and private account WebSocket client for BULK.
//!
//! - Mainnet endpoint: `wss://mainnet-ws1.bulk.trade`
//! - Testnet endpoint: `wss://exchange-ws1.bulk.trade`
//! - Keeps [`crate::exchanges::bulk::BulkInfo`] untouched for HTTP BBO fallback when
//!   [`BulkWsEvent::StreamLost`] is emitted.
//!
//! Wire contract (<https://docs.bulk.trade/api-reference/ws-account.md>,
//! <https://docs.bulk.trade/api-reference/ws-market-data.md>): every account message is
//! `{"type":"account","data":{"type":<kind>,...},"topic":"account.<user>"}` and is dispatched
//! on `data.type`. Account kinds this client does not model are surfaced as
//! [`BulkWsEvent::AccountUnhandled`] and counted, never dropped silently.

use crate::exchanges::bulk::{BestBidAsk, BulkInfo, Level};
use crate::transport::ReconnectBackoff;
use anyhow::{Context, Result, bail, ensure};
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

pub const BULK_MAINNET_WS_URL: &str = "wss://mainnet-ws1.bulk.trade";
pub const BULK_TESTNET_WS_URL: &str = "wss://exchange-ws1.bulk.trade";

const EPOCH_MS_RANGE: std::ops::Range<u64> = 1_000_000_000_000..10_000_000_000_000;
const NS_PER_MS: u64 = 1_000_000;

/// Target BULK WebSocket network environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkNetwork {
    Mainnet,
    Testnet,
}

impl BulkNetwork {
    pub const fn ws_url(self) -> &'static str {
        match self {
            Self::Mainnet => BULK_MAINNET_WS_URL,
            Self::Testnet => BULK_TESTNET_WS_URL,
        }
    }
}

fn validate_symbol(symbol: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&symbol.len())
            && symbol
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "Invalid BULK market symbol: {symbol:?}"
    );
    Ok(())
}

fn normalize_timestamp_ms(raw: u64) -> Result<u64> {
    let ts_ms = if EPOCH_MS_RANGE.contains(&raw) {
        raw
    } else {
        raw / NS_PER_MS
    };
    ensure!(
        EPOCH_MS_RANGE.contains(&ts_ms),
        "Invalid BULK timestamp: {raw}"
    );
    Ok(ts_ms)
}

/// Venue timestamp in epoch nanoseconds. Account `ts` is documented in nanoseconds; a value
/// already in milliseconds is scaled so ordering stays comparable.
fn normalize_timestamp_ns(raw: u64) -> Result<u64> {
    normalize_timestamp_ms(raw)?;
    if EPOCH_MS_RANGE.contains(&raw) {
        raw.checked_mul(NS_PER_MS)
            .context("BULK timestamp overflow")
    } else {
        Ok(raw)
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
        NumOrStr::Str(s) => s
            .trim()
            .parse::<Decimal>()
            .map_err(serde::de::Error::custom),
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

/// Validated price-size level on a BULK L2 orderbook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkBookLevel {
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub px: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub sz: Decimal,
}

impl From<&BulkBookLevel> for Level {
    fn from(value: &BulkBookLevel) -> Self {
        Self {
            px: value.px,
            sz: value.sz,
        }
    }
}

/// Validated BBO snapshot emitted from [`BulkL2Book`] on every snapshot or delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkBestBidAsk {
    pub symbol: String,
    pub timestamp_ms: u64,
    pub bid: Option<BulkBookLevel>,
    pub ask: Option<BulkBookLevel>,
    pub is_snapshot: bool,
}

impl BulkBestBidAsk {
    /// Convert into [`crate::exchanges::bulk::BestBidAsk`] for unified BBO consumers.
    pub fn to_best_bid_ask(&self) -> BestBidAsk {
        BestBidAsk {
            symbol: self.symbol.clone(),
            timestamp_ms: self.timestamp_ms,
            bid: self.bid.as_ref().map(Level::from),
            ask: self.ask.as_ref().map(Level::from),
        }
    }
}

/// Default bound on `l2Delta` frames buffered per symbol while an `l2Snapshot` resync is
/// pending. Snapshots are periodic (every 200 ms per the docs), so reaching it means
/// snapshots stopped arriving; the resync then restarts (see [`BulkL2Book::buffer_resync_delta`]).
pub const DEFAULT_BULK_RESYNC_BUFFER: usize = 4_096;

/// One `l2Delta` batch held while the book waits for a resync snapshot.
#[derive(Debug, Clone)]
struct BufferedDelta {
    timestamp_ms: u64,
    bids: Vec<BulkBookLevel>,
    asks: Vec<BulkBookLevel>,
}

/// Result of [`BulkL2Book::buffer_resync_delta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkResyncBuffer {
    /// First delta without a book: the caller must request an `l2Snapshot`.
    Started,
    Buffered,
    /// The buffer was full: buffered deltas were discarded and the resync restarted. A
    /// snapshot must now be newer than every discarded delta.
    Restarted,
}

/// In-memory L2 orderbook for a single BULK perpetual symbol with atomic, fail-closed updates.
#[derive(Debug, Clone)]
pub struct BulkL2Book {
    symbol: String,
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    last_timestamp_ms: u64,
    has_snapshot: bool,
    resync_requested: bool,
    snapshot_timestamp_ms: u64,
    /// Deltas received while a resync is pending, in arrival order.
    resync_buffer: Vec<BufferedDelta>,
    max_resync_buffer: usize,
    /// Highest venue timestamp of a book change this connection may not hold: the first
    /// buffered delta (changes from before the subscription can share or precede it) and
    /// every delta discarded on buffer overflow. A resync snapshot is accepted only when
    /// strictly newer, because BULK documents no tie rule for equal timestamps.
    resync_watermark_ms: u64,
}

impl BulkL2Book {
    pub fn new(symbol: impl Into<String>) -> Result<Self> {
        let symbol = symbol.into();
        validate_symbol(&symbol)?;
        Ok(Self {
            symbol,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            last_timestamp_ms: 0,
            has_snapshot: false,
            resync_requested: false,
            snapshot_timestamp_ms: 0,
            resync_buffer: Vec::new(),
            max_resync_buffer: DEFAULT_BULK_RESYNC_BUFFER,
            resync_watermark_ms: 0,
        })
    }

    /// Override the resync delta buffer bound (minimum 1).
    pub fn with_resync_buffer_limit(mut self, max_buffered: usize) -> Self {
        self.max_resync_buffer = max_buffered.max(1);
        self
    }

    /// Deltas currently buffered for a pending resync.
    pub fn resync_buffered(&self) -> usize {
        self.resync_buffer.len()
    }

    pub fn symbol(&self) -> &str {
        &self.symbol
    }

    pub fn has_snapshot(&self) -> bool {
        self.has_snapshot
    }

    pub fn last_timestamp_ms(&self) -> u64 {
        self.last_timestamp_ms
    }

    /// Best bid (`px`, `sz`) if present.
    pub fn best_bid(&self) -> Option<BulkBookLevel> {
        self.bids
            .iter()
            .next_back()
            .map(|(px, sz)| BulkBookLevel { px: *px, sz: *sz })
    }

    /// Best ask (`px`, `sz`) if present.
    pub fn best_ask(&self) -> Option<BulkBookLevel> {
        self.asks
            .iter()
            .next()
            .map(|(px, sz)| BulkBookLevel { px: *px, sz: *sz })
    }

    pub fn bid_levels_len(&self) -> usize {
        self.bids.len()
    }

    pub fn ask_levels_len(&self) -> usize {
        self.asks.len()
    }

    pub fn best_bid_ask(&self) -> BestBidAsk {
        BestBidAsk {
            symbol: self.symbol.clone(),
            timestamp_ms: self.last_timestamp_ms,
            bid: self.best_bid().as_ref().map(Level::from),
            ask: self.best_ask().as_ref().map(Level::from),
        }
    }

    /// Replace the book atomically from an `l2Snapshot` payload, rejecting non-positive prices,
    /// negative sizes, or crossed books without mutating prior valid state on error.
    pub fn apply_snapshot(
        &mut self,
        timestamp_ms: u64,
        bid_levels: &[BulkBookLevel],
        ask_levels: &[BulkBookLevel],
    ) -> Result<BulkBestBidAsk> {
        let mut next_bids = BTreeMap::new();
        let mut next_asks = BTreeMap::new();

        for level in bid_levels {
            ensure!(
                level.px > Decimal::ZERO && level.sz >= Decimal::ZERO,
                "invalid BULK snapshot bid level px={} sz={}",
                level.px,
                level.sz
            );
            if level.sz > Decimal::ZERO {
                next_bids.insert(level.px, level.sz);
            }
        }
        for level in ask_levels {
            ensure!(
                level.px > Decimal::ZERO && level.sz >= Decimal::ZERO,
                "invalid BULK snapshot ask level px={} sz={}",
                level.px,
                level.sz
            );
            if level.sz > Decimal::ZERO {
                next_asks.insert(level.px, level.sz);
            }
        }

        validate_not_crossed(&next_bids, &next_asks)?;

        self.bids = next_bids;
        self.asks = next_asks;
        self.last_timestamp_ms = timestamp_ms;
        self.has_snapshot = true;
        self.resync_requested = false;
        self.snapshot_timestamp_ms = timestamp_ms;
        self.resync_buffer.clear();
        self.resync_watermark_ms = 0;

        Ok(BulkBestBidAsk {
            symbol: self.symbol.clone(),
            timestamp_ms,
            bid: self.best_bid(),
            ask: self.best_ask(),
            is_snapshot: true,
        })
    }

    /// Whether an `l2Snapshot` resync has been requested and not yet satisfied.
    pub fn resync_requested(&self) -> bool {
        self.resync_requested
    }

    /// Hold an `l2Delta` received while the book has no snapshot, validating its levels.
    ///
    /// The book enters resync on the first call. When the buffer is full, every buffered
    /// delta and this one are discarded and the resync watermark moves to the newest of
    /// them, so only a later periodic snapshot can rebuild the book
    /// ([`BulkResyncBuffer::Restarted`]). The `l2Snapshot` topic stays subscribed.
    pub fn buffer_resync_delta(
        &mut self,
        timestamp_ms: u64,
        bid_deltas: Vec<BulkBookLevel>,
        ask_deltas: Vec<BulkBookLevel>,
    ) -> Result<BulkResyncBuffer> {
        ensure!(
            !self.has_snapshot,
            "BULK resync buffer used for {} while the book is live",
            self.symbol
        );
        for level in bid_deltas.iter().chain(ask_deltas.iter()) {
            ensure!(
                level.px > Decimal::ZERO && level.sz >= Decimal::ZERO,
                "invalid BULK delta level px={} sz={}",
                level.px,
                level.sz
            );
        }
        let started = !self.resync_requested;
        self.resync_requested = true;
        if self.resync_buffer.len() >= self.max_resync_buffer {
            let newest = self
                .resync_buffer
                .iter()
                .map(|d| d.timestamp_ms)
                .fold(timestamp_ms, u64::max);
            self.resync_watermark_ms = self.resync_watermark_ms.max(newest);
            self.resync_buffer.clear();
            return Ok(BulkResyncBuffer::Restarted);
        }
        if self.resync_buffer.is_empty() {
            self.resync_watermark_ms = self.resync_watermark_ms.max(timestamp_ms);
        }
        self.resync_buffer.push(BufferedDelta {
            timestamp_ms,
            bids: bid_deltas,
            asks: ask_deltas,
        });
        Ok(if started {
            BulkResyncBuffer::Started
        } else {
            BulkResyncBuffer::Buffered
        })
    }

    /// Rebuild the book from a resync `l2Snapshot` and the buffered deltas.
    ///
    /// Returns `Ok(None)` and keeps waiting when the snapshot is not strictly newer than the
    /// resync watermark: it could predate a change this connection never received. Periodic
    /// snapshots arrive every 200 ms, so a newer one follows.
    ///
    /// Otherwise buffered deltas with `timestamp >= snapshot timestamp` are replayed in
    /// arrival order; older ones are already reflected in the snapshot. BULK publishes no
    /// sequence numbers and documents no rule for a delta stamped in the same millisecond
    /// as a snapshot (<https://docs.bulk.trade/api-reference/ws-market-data.md>, "L2
    /// Snapshot Stream" and "L2 Delta Stream"), so equal timestamps are replayed: delta
    /// sizes are absolute (`sz: 0` removes the level), so re-applying a change the snapshot
    /// already holds, followed by every later change in order, yields the same book, while
    /// skipping it could lose a change. The snapshot and the replay are staged and
    /// validated together; only the final, uncrossed book is committed.
    pub fn apply_resync_snapshot(
        &mut self,
        timestamp_ms: u64,
        bid_levels: &[BulkBookLevel],
        ask_levels: &[BulkBookLevel],
    ) -> Result<Option<BulkBestBidAsk>> {
        if self.resync_watermark_ms > 0 && timestamp_ms <= self.resync_watermark_ms {
            return Ok(None);
        }
        let mut staged = Self::new(self.symbol.clone())?;
        staged.apply_snapshot(timestamp_ms, bid_levels, ask_levels)?;
        let mut last_ts = timestamp_ms;
        for delta in self
            .resync_buffer
            .iter()
            .filter(|d| d.timestamp_ms >= timestamp_ms)
        {
            apply_levels_in_place(&mut staged.bids, &delta.bids);
            apply_levels_in_place(&mut staged.asks, &delta.asks);
            last_ts = last_ts.max(delta.timestamp_ms);
        }
        validate_not_crossed(&staged.bids, &staged.asks)?;

        self.bids = staged.bids;
        self.asks = staged.asks;
        self.last_timestamp_ms = last_ts;
        self.has_snapshot = true;
        self.resync_requested = false;
        self.snapshot_timestamp_ms = timestamp_ms;
        self.resync_buffer.clear();
        self.resync_watermark_ms = 0;
        Ok(Some(BulkBestBidAsk {
            symbol: self.symbol.clone(),
            timestamp_ms: last_ts,
            bid: self.best_bid(),
            ask: self.best_ask(),
            is_snapshot: true,
        }))
    }

    /// Venue timestamp (ms) of the snapshot the book was last rebuilt from.
    pub fn snapshot_timestamp_ms(&self) -> u64 {
        self.snapshot_timestamp_ms
    }

    /// Atomically apply an `l2Delta` update. If any level is malformed (`px <= 0` or `sz < 0`)
    /// or the resulting BBO is crossed (`best_bid >= best_ask`), the book is NOT mutated.
    ///
    /// Validation runs against the post-delta best levels computed from the current maps and
    /// the (small) delta slices, so the maps are mutated in place only after every check has
    /// passed. No per-delta clone of either side is taken.
    pub fn apply_delta(
        &mut self,
        timestamp_ms: u64,
        bid_deltas: &[BulkBookLevel],
        ask_deltas: &[BulkBookLevel],
    ) -> Result<BulkBestBidAsk> {
        ensure!(
            self.has_snapshot,
            "received BULK l2Delta for {} before initial l2Snapshot",
            self.symbol
        );

        for level in bid_deltas {
            ensure!(
                level.px > Decimal::ZERO && level.sz >= Decimal::ZERO,
                "invalid BULK delta bid level px={} sz={}",
                level.px,
                level.sz
            );
        }
        for level in ask_deltas {
            ensure!(
                level.px > Decimal::ZERO && level.sz >= Decimal::ZERO,
                "invalid BULK delta ask level px={} sz={}",
                level.px,
                level.sz
            );
        }

        let next_best_bid = post_delta_best(&self.bids, bid_deltas, true);
        let next_best_ask = post_delta_best(&self.asks, ask_deltas, false);
        if let (Some(best_bid), Some(best_ask)) = (next_best_bid, next_best_ask) {
            ensure!(
                best_bid < best_ask,
                "crossed BULK book: best_bid={best_bid} >= best_ask={best_ask}"
            );
        }

        apply_levels_in_place(&mut self.bids, bid_deltas);
        apply_levels_in_place(&mut self.asks, ask_deltas);
        self.last_timestamp_ms = timestamp_ms;

        Ok(BulkBestBidAsk {
            symbol: self.symbol.clone(),
            timestamp_ms,
            bid: self.best_bid(),
            ask: self.best_ask(),
            is_snapshot: false,
        })
    }
}

/// Best price on one side after applying `deltas` (later entries for the same price win),
/// without mutating `side`. `highest` selects bids (max) versus asks (min).
fn post_delta_best(
    side: &BTreeMap<Decimal, Decimal>,
    deltas: &[BulkBookLevel],
    highest: bool,
) -> Option<Decimal> {
    let is_last_for_px = |idx: usize| deltas[idx + 1..].iter().all(|l| l.px != deltas[idx].px);
    let better = |a: Decimal, b: Decimal| if highest { a > b } else { a < b };

    let mut best: Option<Decimal> = None;
    for (idx, level) in deltas.iter().enumerate() {
        if level.sz > Decimal::ZERO
            && is_last_for_px(idx)
            && best.is_none_or(|cur| better(level.px, cur))
        {
            best = Some(level.px);
        }
    }

    // The first resting price that the delta does not touch is the best untouched level;
    // touched prices are already accounted for above (kept if positive, removed if zero).
    let untouched = |px: &&Decimal| deltas.iter().all(|l| l.px != **px);
    let resting_best = if highest {
        side.keys().rev().find(untouched)
    } else {
        side.keys().find(untouched)
    };
    if let Some(px) = resting_best
        && best.is_none_or(|cur| better(*px, cur))
    {
        best = Some(*px);
    }
    best
}

fn apply_levels_in_place(side: &mut BTreeMap<Decimal, Decimal>, deltas: &[BulkBookLevel]) {
    for level in deltas {
        if level.sz == Decimal::ZERO {
            side.remove(&level.px);
        } else {
            side.insert(level.px, level.sz);
        }
    }
}

fn validate_not_crossed(
    bids: &BTreeMap<Decimal, Decimal>,
    asks: &BTreeMap<Decimal, Decimal>,
) -> Result<()> {
    if let (Some((best_bid, _)), Some((best_ask, _))) =
        (bids.iter().next_back(), asks.iter().next())
    {
        ensure!(
            best_bid < best_ask,
            "crossed BULK book: best_bid={best_bid} >= best_ask={best_ask}"
        );
    }
    Ok(())
}

/// Order side derived from BULK's signed sizes (`origSz`/`sz` negative = sell).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkSide {
    Buy,
    Sell,
}

/// BULK order status, mapped from the official `orderUpdate` status table
/// (<https://docs.bulk.trade/api-reference/ws-account.md#order-status-values>).
///
/// Unknown strings are preserved as [`BulkOrderStatus::Other`] and treated as non-terminal so
/// the OMS keeps the reservation until an authoritative terminal state or a REST reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkOrderStatus {
    Pending,
    Placed,
    Resting,
    Working,
    Modified,
    Triggered,
    Filled,
    PartiallyFilled,
    Cancelled,
    CancelledRiskLimit,
    CancelledSelfCrossing,
    CancelledReduceOnly,
    CancelledIoc,
    RejectedCrossing,
    RejectedDuplicate,
    RejectedRiskLimit,
    RejectedInvalid,
    SiblingCancelled,
    TriggerFailed,
    Other(String),
}

impl BulkOrderStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "pending" => Self::Pending,
            "placed" => Self::Placed,
            "resting" => Self::Resting,
            "working" => Self::Working,
            "modified" => Self::Modified,
            "triggered" => Self::Triggered,
            "filled" => Self::Filled,
            "partiallyFilled" => Self::PartiallyFilled,
            "cancelled" => Self::Cancelled,
            "cancelledRiskLimit" => Self::CancelledRiskLimit,
            "cancelledSelfCrossing" => Self::CancelledSelfCrossing,
            "cancelledReduceOnly" => Self::CancelledReduceOnly,
            "cancelledIoc" => Self::CancelledIoc,
            "rejectedCrossing" => Self::RejectedCrossing,
            "rejectedDuplicate" => Self::RejectedDuplicate,
            "rejectedRiskLimit" => Self::RejectedRiskLimit,
            "rejectedInvalid" => Self::RejectedInvalid,
            "siblingCancelled" => Self::SiblingCancelled,
            "triggerFailed" => Self::TriggerFailed,
            other => Self::Other(other.to_owned()),
        }
    }

    /// `Terminal` column of the official status table. `partiallyFilled` is terminal on BULK
    /// (partially filled and done); `working` is the live partial-fill state. Releasing risk
    /// still requires the matching fill coverage, not this flag alone.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Filled
                | Self::PartiallyFilled
                | Self::Cancelled
                | Self::CancelledRiskLimit
                | Self::CancelledSelfCrossing
                | Self::CancelledReduceOnly
                | Self::CancelledIoc
                | Self::RejectedCrossing
                | Self::RejectedDuplicate
                | Self::RejectedRiskLimit
                | Self::RejectedInvalid
                | Self::SiblingCancelled
                | Self::TriggerFailed
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireOrderUpdate {
    sym: String,
    #[serde(deserialize_with = "deserialize_string_or_u64")]
    oid: String,
    #[serde(default)]
    ot: Option<String>,
    status: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    px: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    orig_sz: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    sz: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    fill_sz: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    vwap: Option<Decimal>,
    #[serde(default)]
    tif: Option<String>,
    #[serde(default)]
    r: Option<bool>,
    #[serde(default)]
    mk: Option<bool>,
    #[serde(default)]
    side: Option<String>,
    ts: u64,
    #[serde(default)]
    reason: Option<String>,
}

/// Private order update from BULK `account` stream (`data.type == "orderUpdate"`).
///
/// Sizes are unsigned here; the sign of the wire `origSz`/`sz` is carried in [`Self::side`].
/// Trigger baskets (`ot: "trigger"`) carry `origSz == sz == 0` and have no side
/// ([`Self::side`] is `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkOrderUpdate {
    pub symbol: String,
    pub order_id: String,
    pub order_type: Option<String>,
    pub side: Option<BulkSide>,
    pub price: Option<Decimal>,
    pub original_size: Decimal,
    pub remaining_size: Decimal,
    pub filled_size: Option<Decimal>,
    pub vwap: Option<Decimal>,
    pub time_in_force: Option<String>,
    pub reduce_only: Option<bool>,
    pub maker: Option<bool>,
    pub status: BulkOrderStatus,
    /// Venue event timestamp normalized to epoch milliseconds (wire `ts` is nanoseconds).
    pub timestamp_ms: u64,
    /// Venue event timestamp in epoch nanoseconds, as sent. Use it to order updates that
    /// share a millisecond; `timestamp_ms` truncates them to equal values.
    pub timestamp_ns: u64,
    pub reason: Option<String>,
}

impl TryFrom<WireOrderUpdate> for BulkOrderUpdate {
    type Error = anyhow::Error;

    fn try_from(w: WireOrderUpdate) -> Result<Self> {
        let explicit_side = match w.side.as_deref() {
            None => None,
            Some("B" | "b" | "buy" | "Buy" | "bid" | "Bid") => Some(BulkSide::Buy),
            Some("A" | "a" | "S" | "s" | "sell" | "Sell" | "ask" | "Ask") => Some(BulkSide::Sell),
            Some(other) => bail!("unknown BULK orderUpdate side {other:?}"),
        };
        let signed_side = |v: Decimal| {
            if v > Decimal::ZERO {
                Some(BulkSide::Buy)
            } else if v < Decimal::ZERO {
                Some(BulkSide::Sell)
            } else {
                None
            }
        };
        let sign_side = signed_side(w.orig_sz).or_else(|| signed_side(w.sz));
        if let (Some(a), Some(b)) = (explicit_side, sign_side) {
            ensure!(a == b, "BULK orderUpdate side disagrees with signed size");
        }
        let fill_sz = w.fill_sz;
        if let Some(f) = fill_sz {
            ensure!(f >= Decimal::ZERO, "negative BULK orderUpdate fillSz {f}");
        }
        Ok(Self {
            symbol: w.sym,
            order_id: w.oid,
            order_type: w.ot,
            side: explicit_side.or(sign_side),
            price: w.px,
            original_size: w.orig_sz.abs(),
            remaining_size: w.sz.abs(),
            filled_size: fill_sz,
            vwap: w.vwap,
            time_in_force: w.tif,
            reduce_only: w.r,
            maker: w.mk,
            status: BulkOrderStatus::parse(&w.status),
            timestamp_ms: normalize_timestamp_ms(w.ts)?,
            timestamp_ns: normalize_timestamp_ns(w.ts)?,
            reason: w.reason,
        })
    }
}

/// Private execution from BULK `account` stream (`data.type == "fill"`).
///
/// `trade_id` is the opaque `<slot>:<event-sequence>` execution ID shared by maker, taker and
/// isolated rows of one execution; dedupe on (`order_id`, `trade_id`). `fee` is the exact
/// venue value for this row and must not be re-derived from bps.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkFill {
    pub trade_id: String,
    pub symbol: String,
    #[serde(deserialize_with = "deserialize_string_or_u64")]
    pub order_id: String,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub fee: Option<Decimal>,
    /// `true` if the TAKER bought (venue semantics); not necessarily this row's side.
    #[serde(default)]
    pub is_buy: Option<bool>,
    #[serde(default)]
    pub maker: Option<bool>,
    #[serde(default)]
    pub reason_code: Option<u8>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Raw venue timestamp (nanoseconds per docs); see [`Self::timestamp_ms`].
    pub timestamp: u64,
}

impl BulkFill {
    pub fn timestamp_ms(&self) -> Result<u64> {
        normalize_timestamp_ms(self.timestamp)
    }
}

/// Position row from BULK `positionUpdate` deltas and `accountSnapshot.positions`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkPosition {
    pub symbol: String,
    /// Signed position size (positive = long, negative = short).
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    /// VWAP entry price (wire `price`).
    #[serde(
        default,
        rename = "price",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub entry_price: Option<Decimal>,
    /// Fair/mark price (wire `fairPrice`).
    #[serde(
        default,
        rename = "fairPrice",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub mark_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub notional: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub realized_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub unrealized_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub liquidation_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub fees: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub funding: Option<Decimal>,
    #[serde(default)]
    pub iso: Option<bool>,
}

/// Open order row inside `accountSnapshot.openOrders` (long field names, nanosecond `timestamp`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkSnapshotOrder {
    pub symbol: String,
    #[serde(deserialize_with = "deserialize_string_or_u64")]
    pub order_id: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub price: Option<Decimal>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub original_size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub filled_size: Option<Decimal>,
    #[serde(default)]
    pub maker: Option<bool>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default)]
    pub order_type: Option<String>,
    #[serde(default)]
    pub tif: Option<String>,
    pub status: String,
    pub timestamp: u64,
    #[serde(default)]
    pub iso: Option<bool>,
}

/// Initial `accountSnapshot` sent once per `account` subscription. Treat it as the
/// authoritative reset point for positions and open orders after every (re)connect.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkAccountSnapshot {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub positions: Vec<BulkPosition>,
    #[serde(default)]
    pub open_orders: Vec<BulkSnapshotOrder>,
}

/// Normalized events emitted by [`BulkWsClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkWsEvent {
    Book(BulkBestBidAsk),
    OrderUpdate(BulkOrderUpdate),
    Fill(BulkFill),
    Position(BulkPosition),
    AccountSnapshot(Box<BulkAccountSnapshot>),
    /// A well-formed `account` message whose `data.type` this client does not model
    /// (for example `marginUpdate`, `liquidation`, `adl`, `cancelOneRejected`). Surfaced so
    /// consumers can reconcile; `liquidation`/`adl` in particular imply position changes.
    AccountUnhandled {
        data_type: String,
    },
    /// The book for `symbol` lost continuity (delta before snapshot), or the resync delta
    /// buffer overflowed and was discarded. Deltas are buffered until an `l2Snapshot` newer
    /// than every unbuffered change arrives; fall back to HTTP BBO meanwhile.
    BookResyncRequested {
        symbol: String,
    },
    StreamLost {
        connection_epoch: u64,
        reason: String,
    },
}

/// Configuration for [`BulkWsClient`].
#[derive(Debug, Clone)]
pub struct BulkWsConfig {
    pub endpoint_url: String,
    pub symbols: Vec<String>,
    pub user: Option<String>,
    pub ping_interval: Duration,
    /// Reconnect when no frame (data, server ping, or pong) arrives for this long. BULK sends
    /// a transport ping every 30 s, so an idle account-only socket is healthy for up to ~30 s
    /// between frames; keep this comfortably above that (default 45 s).
    pub stale_timeout: Option<Duration>,
    /// Capped exponential backoff with jitter between reconnects. BULK allows 45 new
    /// connection attempts per minute per IP, shared with every other client on the host.
    pub reconnect_backoff: ReconnectBackoff,
    pub event_channel_capacity: usize,
    pub auto_reconnect: bool,
}

impl BulkWsConfig {
    pub fn new(network: BulkNetwork, symbols: Vec<String>, user: Option<String>) -> Result<Self> {
        Self::with_url(network.ws_url(), symbols, user)
    }

    pub fn with_url(
        endpoint_url: impl Into<String>,
        symbols: Vec<String>,
        user: Option<String>,
    ) -> Result<Self> {
        let endpoint_url = endpoint_url.into();
        ensure!(
            endpoint_url.starts_with("wss://") || endpoint_url.starts_with("ws://"),
            "Invalid BULK WebSocket URL: {endpoint_url:?}"
        );
        for symbol in &symbols {
            validate_symbol(symbol)?;
        }
        if let Some(u) = &user {
            ensure!(!u.trim().is_empty(), "BULK user address must not be empty");
        }
        ensure!(
            !symbols.is_empty() || user.is_some(),
            "BULK WS requires at least one symbol or user account subscription"
        );
        Ok(Self {
            endpoint_url,
            symbols,
            user,
            ping_interval: Duration::from_secs(20),
            stale_timeout: Some(Duration::from_secs(45)),
            reconnect_backoff: ReconnectBackoff::new(),
            event_channel_capacity: 1_024,
            auto_reconnect: true,
        })
    }
}

#[derive(Debug, Default)]
pub struct BulkWsMetrics {
    pub connection_epoch: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub books_applied: AtomicU64,
    pub order_updates: AtomicU64,
    pub fills: AtomicU64,
    pub positions: AtomicU64,
    pub account_snapshots: AtomicU64,
    /// `account` messages with a `data.type` this client does not model.
    pub account_unhandled: AtomicU64,
    pub book_resyncs: AtomicU64,
}

/// Build the official BULK subscription frames for `l2Delta` market books and optional `account` user stream.
pub fn build_subscribe_messages(cfg: &BulkWsConfig) -> Result<Vec<String>> {
    #[derive(Serialize)]
    #[serde(tag = "type")]
    enum SubItem<'a> {
        #[serde(rename = "l2Delta")]
        L2Delta { symbol: &'a str },
        #[serde(rename = "account")]
        Account { user: &'a str },
    }
    #[derive(Serialize)]
    struct SubscribeMsg<'a> {
        method: &'static str,
        subscription: Vec<SubItem<'a>>,
    }

    let mut out = Vec::new();
    if !cfg.symbols.is_empty() {
        let items = cfg
            .symbols
            .iter()
            .map(|s| SubItem::L2Delta { symbol: s.as_str() })
            .collect();
        out.push(serde_json::to_string(&SubscribeMsg {
            method: "subscribe",
            subscription: items,
        })?);
    }
    if let Some(user) = &cfg.user {
        out.push(serde_json::to_string(&SubscribeMsg {
            method: "subscribe",
            subscription: vec![SubItem::Account {
                user: user.as_str(),
            }],
        })?);
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireBookPayload {
    symbol: String,
    #[serde(default)]
    update_type: Option<String>,
    timestamp: u64,
    levels: [Vec<BulkBookLevel>; 2],
}

/// Subscribe frame for a one-shot `l2Snapshot` resync of `symbol`. `nlevels` is omitted; the
/// docs do not state the default depth, so deeper levels may be truncated, but the BBO is
/// exact and later deltas keep it current.
pub fn build_l2_snapshot_subscribe(symbol: &str) -> Result<String> {
    validate_symbol(symbol)?;
    Ok(serde_json::json!({
        "method": "subscribe",
        "subscription": [{"type": "l2Snapshot", "symbol": symbol}],
    })
    .to_string())
}

/// Unsubscribe frame for the `l2snapshot.<symbol>` topic once a resync snapshot was applied.
pub fn build_l2_snapshot_unsubscribe(symbol: &str) -> Result<String> {
    validate_symbol(symbol)?;
    Ok(serde_json::json!({
        "method": "unsubscribe",
        "topic": format!("l2snapshot.{symbol}"),
    })
    .to_string())
}

/// Short, non-sensitive description of a server error frame. The raw frame is never copied
/// into [`BulkWsEvent::StreamLost`] reasons or logs because it may echo request content.
fn summarize_error_frame(val: &serde_json::Value) -> String {
    let code = ["code", "errorCode", "error"]
        .iter()
        .filter_map(|k| val.get(*k).and_then(|v| v.as_str()))
        .find(|s| {
            (1..=32).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        });
    match code {
        Some(code) => format!("BULK WebSocket error frame (code={code})"),
        None => "BULK WebSocket error frame".to_owned(),
    }
}

/// Parse a raw BULK WS JSON text frame and update per-symbol L2 books atomically.
///
/// Book continuity: BULK publishes no book sequence numbers. A frame is a snapshot when its
/// `updateType` is `"snapshot"` (the `l2Delta` subscription opens with one), else when its
/// envelope `type` is `l2Snapshot`. A delta for a book without a snapshot does not tear the
/// socket down; instead one `l2Snapshot` subscribe is queued in `outbound`, a
/// [`BulkWsEvent::BookResyncRequested`] is emitted, and deltas are buffered (bounded, see
/// [`BulkL2Book::buffer_resync_delta`]) until a snapshot strictly newer than the first
/// buffered delta arrives. The book is then rebuilt from that snapshot plus the buffered
/// deltas stamped at or after it, in arrival order ([`BulkL2Book::apply_resync_snapshot`]),
/// and the `l2snapshot` topic is unsubscribed. Once live, deltas stamped before the applied
/// snapshot are dropped: the snapshot already contains them and their absolute sizes would
/// regress it.
pub fn handle_bulk_frame(
    raw: &str,
    cfg: &BulkWsConfig,
    books: &mut HashMap<String, BulkL2Book>,
    events: &mut Vec<BulkWsEvent>,
    outbound: &mut Vec<String>,
) -> Result<()> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("invalid BULK WebSocket JSON frame")?;

    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let channel = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");

    if matches!(
        msg_type,
        "ping" | "pong" | "subscriptionResponse" | "unsubscribeResponse"
    ) {
        return Ok(());
    }
    if msg_type == "error" || channel == "error" || val.get("error").is_some_and(|e| !e.is_null()) {
        bail!("{}", summarize_error_frame(&val));
    }

    match msg_type {
        "l2Snapshot" | "l2Delta" => handle_book_frame(&val, msg_type, books, events, outbound),
        "account" => handle_account_frame(&val, cfg, events),
        _ => Ok(()),
    }
}

fn handle_book_frame(
    val: &serde_json::Value,
    msg_type: &str,
    books: &mut HashMap<String, BulkL2Book>,
    events: &mut Vec<BulkWsEvent>,
    outbound: &mut Vec<String>,
) -> Result<()> {
    let book_val = val
        .get("data")
        .and_then(|d| d.get("book").or(Some(d)))
        .context("missing BULK book data payload")?;
    let wire = WireBookPayload::deserialize(book_val).context("invalid BULK l2 book payload")?;
    let is_snapshot = match (msg_type, wire.update_type.as_deref()) {
        (_, Some("snapshot")) => true,
        ("l2Delta", Some("delta") | None) => false,
        ("l2Snapshot", None) => true,
        (_, Some(ut)) => bail!("mismatched BULK updateType {ut:?} for {msg_type}"),
        _ => unreachable!("msg_type is l2Snapshot or l2Delta"),
    };
    let book = books
        .get_mut(&wire.symbol)
        .with_context(|| format!("unsubscribed BULK book symbol: {}", wire.symbol))?;
    let ts_ms = normalize_timestamp_ms(wire.timestamp)?;
    let [bids, asks] = wire.levels;

    if is_snapshot {
        let was_resync = book.resync_requested();
        if msg_type == "l2Snapshot" {
            // Periodic `l2Snapshot` frames still in flight after the resync unsubscribe would
            // replace a live delta-maintained book with an older picture; only accept them
            // while a snapshot is needed.
            if book.has_snapshot() {
                return Ok(());
            }
            // The `l2snapshot` topic is not ordered with `l2delta`: rebuild from the
            // snapshot plus the buffered deltas, or keep waiting for a newer snapshot.
            let Some(bbo) = book.apply_resync_snapshot(ts_ms, &bids, &asks)? else {
                return Ok(());
            };
            if was_resync {
                outbound.push(build_l2_snapshot_unsubscribe(&wire.symbol)?);
            }
            events.push(BulkWsEvent::Book(bbo));
            return Ok(());
        }
        // `l2Delta` frame with `updateType: "snapshot"`: same topic as the deltas, so every
        // buffered delta precedes it and is already contained in it.
        let bbo = book.apply_snapshot(ts_ms, &bids, &asks)?;
        if was_resync {
            outbound.push(build_l2_snapshot_unsubscribe(&wire.symbol)?);
        }
        events.push(BulkWsEvent::Book(bbo));
        return Ok(());
    }

    if !book.has_snapshot() {
        match book.buffer_resync_delta(ts_ms, bids, asks)? {
            BulkResyncBuffer::Started => {
                outbound.push(build_l2_snapshot_subscribe(&wire.symbol)?);
                events.push(BulkWsEvent::BookResyncRequested {
                    symbol: wire.symbol,
                });
            }
            BulkResyncBuffer::Restarted => {
                events.push(BulkWsEvent::BookResyncRequested {
                    symbol: wire.symbol,
                });
            }
            BulkResyncBuffer::Buffered => {}
        }
        return Ok(());
    }
    if ts_ms < book.snapshot_timestamp_ms() {
        return Ok(());
    }
    events.push(BulkWsEvent::Book(book.apply_delta(ts_ms, &bids, &asks)?));
    Ok(())
}

/// Dispatch `{"type":"account","data":{"type":<kind>,...},"topic":"account.<user>"}`.
fn handle_account_frame(
    val: &serde_json::Value,
    cfg: &BulkWsConfig,
    events: &mut Vec<BulkWsEvent>,
) -> Result<()> {
    let expected_user = cfg
        .user
        .as_deref()
        .context("unexpected BULK account message without user subscription")?;
    if let Some(topic) = val.get("topic").and_then(|v| v.as_str()) {
        // Base58 pubkeys are case-sensitive: compare exactly.
        ensure!(
            topic.strip_prefix("account.") == Some(expected_user),
            "BULK account topic does not match subscribed user"
        );
    }
    let data = val.get("data").context("missing BULK account data")?;
    let data_type = data
        .get("type")
        .and_then(|v| v.as_str())
        .context("missing BULK account data.type")?;
    match data_type {
        "orderUpdate" => {
            let wire =
                WireOrderUpdate::deserialize(data).context("invalid BULK orderUpdate payload")?;
            events.push(BulkWsEvent::OrderUpdate(BulkOrderUpdate::try_from(wire)?));
        }
        "fill" => {
            let fill = BulkFill::deserialize(data).context("invalid BULK fill payload")?;
            ensure!(
                !fill.trade_id.is_empty() && fill.size > Decimal::ZERO,
                "BULK fill missing tradeId or positive size"
            );
            fill.timestamp_ms()?;
            events.push(BulkWsEvent::Fill(fill));
        }
        "positionUpdate" => {
            let pos =
                BulkPosition::deserialize(data).context("invalid BULK positionUpdate payload")?;
            events.push(BulkWsEvent::Position(pos));
        }
        "accountSnapshot" => {
            let snap = BulkAccountSnapshot::deserialize(data)
                .context("invalid BULK accountSnapshot payload")?;
            events.push(BulkWsEvent::AccountSnapshot(Box::new(snap)));
        }
        other => {
            let data_type = if (1..=48).contains(&other.len())
                && other.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                other.to_owned()
            } else {
                "<invalid>".to_owned()
            };
            events.push(BulkWsEvent::AccountUnhandled { data_type });
        }
    }
    Ok(())
}

enum BulkWsCmd {
    Shutdown,
}

/// Event-driven BULK WebSocket client with HTTP `BulkInfo::bbo` fallback helper.
pub struct BulkWsClient {
    cmd_tx: mpsc::Sender<BulkWsCmd>,
    event_rx: mpsc::Receiver<BulkWsEvent>,
    metrics: Arc<BulkWsMetrics>,
    join: Option<JoinHandle<()>>,
}

impl BulkWsClient {
    pub fn spawn(cfg: BulkWsConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(16));
        let metrics = Arc::new(BulkWsMetrics::default());
        let m = Arc::clone(&metrics);
        let join = tokio::spawn(run_bulk_ws_loop(cfg, cmd_rx, event_tx, m));
        Self {
            cmd_tx,
            event_rx,
            metrics,
            join: Some(join),
        }
    }

    pub async fn recv(&mut self) -> Option<BulkWsEvent> {
        self.event_rx.recv().await
    }

    pub fn metrics(&self) -> &BulkWsMetrics {
        &self.metrics
    }

    /// Fetch authoritative REST BBO via [`BulkInfo::bbo`] when [`BulkWsEvent::StreamLost`] occurs.
    pub async fn fallback_http_bbo(info: &BulkInfo, symbol: &str) -> Result<BestBidAsk> {
        info.bbo(symbol).await
    }

    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(BulkWsCmd::Shutdown).await;
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for BulkWsClient {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

/// Wait out one backoff step. Returns `false` when the client was shut down meanwhile.
async fn backoff_or_shutdown(
    backoff: &mut ReconnectBackoff,
    cmd_rx: &mut mpsc::Receiver<BulkWsCmd>,
) -> bool {
    let delay = backoff.next_delay();
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        cmd = cmd_rx.recv() => !matches!(cmd, Some(BulkWsCmd::Shutdown) | None),
    }
}

fn record_event_metric(metrics: &BulkWsMetrics, ev: &BulkWsEvent) {
    let counter = match ev {
        BulkWsEvent::Book(_) => &metrics.books_applied,
        BulkWsEvent::OrderUpdate(_) => &metrics.order_updates,
        BulkWsEvent::Fill(_) => &metrics.fills,
        BulkWsEvent::Position(_) => &metrics.positions,
        BulkWsEvent::AccountSnapshot(_) => &metrics.account_snapshots,
        BulkWsEvent::AccountUnhandled { .. } => &metrics.account_unhandled,
        BulkWsEvent::BookResyncRequested { .. } => &metrics.book_resyncs,
        BulkWsEvent::StreamLost { .. } => return,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

async fn run_bulk_ws_loop(
    mut cfg: BulkWsConfig,
    mut cmd_rx: mpsc::Receiver<BulkWsCmd>,
    event_tx: mpsc::Sender<BulkWsEvent>,
    metrics: Arc<BulkWsMetrics>,
) {
    let mut epoch: u64 = 0;
    let mut backoff = std::mem::take(&mut cfg.reconnect_backoff);

    loop {
        match cmd_rx.try_recv() {
            Ok(BulkWsCmd::Shutdown) | Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }

        epoch += 1;
        metrics.connection_epoch.store(epoch, Ordering::Relaxed);

        let mut books = HashMap::new();
        for symbol in &cfg.symbols {
            if let Ok(book) = BulkL2Book::new(symbol) {
                books.insert(symbol.clone(), book);
            }
        }

        let (mut ws, _) = match connect_async_with_config(&cfg.endpoint_url, None, true).await {
            Ok(conn) => conn,
            Err(err) => {
                metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx
                    .send(BulkWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("BULK WS connect failed: {err}"),
                    })
                    .await;
                if !cfg.auto_reconnect || !backoff_or_shutdown(&mut backoff, &mut cmd_rx).await {
                    break;
                }
                continue;
            }
        };
        let connected_at = Instant::now();

        let subs = match build_subscribe_messages(&cfg) {
            Ok(s) => s,
            Err(err) => {
                metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx
                    .send(BulkWsEvent::StreamLost {
                        connection_epoch: epoch,
                        reason: format!("BULK subscribe serialization error: {err}"),
                    })
                    .await;
                break;
            }
        };

        let mut sub_err: Option<String> = None;
        for sub in subs {
            if let Err(err) = ws.send(Message::Text(sub.into())).await {
                sub_err = Some(format!("BULK subscribe send failed: {err}"));
                break;
            }
        }
        if let Some(reason) = sub_err {
            metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
            let _ = event_tx
                .send(BulkWsEvent::StreamLost {
                    connection_epoch: epoch,
                    reason,
                })
                .await;
            if !cfg.auto_reconnect || !backoff_or_shutdown(&mut backoff, &mut cmd_rx).await {
                break;
            }
            continue;
        }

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
        let mut pending = Vec::new();
        let mut outbound = Vec::new();

        'conn: loop {
            tokio::select! {
                biased;

                msg_opt = ws.next() => {
                    match msg_opt {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                            pending.clear();
                            outbound.clear();
                            if let Err(err) = handle_bulk_frame(
                                text.as_str(),
                                &cfg,
                                &mut books,
                                &mut pending,
                                &mut outbound,
                            ) {
                                lost_reason = Some(format!("BULK frame error: {err}"));
                                break;
                            }
                            for frame in outbound.drain(..) {
                                if let Err(err) = ws.send(Message::Text(frame.into())).await {
                                    lost_reason = Some(format!("BULK resync send failed: {err}"));
                                    break 'conn;
                                }
                            }
                            for ev in pending.drain(..) {
                                record_event_metric(&metrics, &ev);
                                if event_tx.send(ev).await.is_err() {
                                    shutdown = true;
                                    break 'conn;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if let Some(stale) = cfg.stale_timeout {
                                stale_sleep.as_mut().reset(Instant::now() + stale);
                            }
                            if let Err(err) = ws.send(Message::Pong(payload)).await {
                                lost_reason = Some(format!("BULK WS pong failed: {err}"));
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
                            lost_reason = Some(format!("BULK WS server closed connection (code={code:?})"));
                            break;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            lost_reason = Some(format!("BULK WS read error: {err}"));
                            break;
                        }
                        None => {
                            lost_reason = Some("BULK WS stream ended unexpectedly".to_owned());
                            break;
                        }
                    }
                }

                _ = ping_interval.tick() => {
                    if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                        lost_reason = Some(format!("BULK WS ping failed: {err}"));
                        break;
                    }
                }

                _ = &mut stale_sleep, if cfg.stale_timeout.is_some() => {
                    lost_reason = Some("BULK WS stale timeout".to_owned());
                    break;
                }

                cmd = cmd_rx.recv() => {
                    if matches!(cmd, Some(BulkWsCmd::Shutdown) | None) {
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
                .send(BulkWsEvent::StreamLost {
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
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn endpoints_and_subscriptions_match_spec() {
        assert_eq!(
            BulkNetwork::Mainnet.ws_url(),
            "wss://mainnet-ws1.bulk.trade"
        );
        assert_eq!(
            BulkNetwork::Testnet.ws_url(),
            "wss://exchange-ws1.bulk.trade"
        );

        let cfg = BulkWsConfig::new(
            BulkNetwork::Mainnet,
            vec!["ETH-USD".into()],
            Some("bulk_synthetic_user_1".into()),
        )
        .unwrap();
        let subs = build_subscribe_messages(&cfg).unwrap();
        assert_eq!(subs.len(), 2);
        let v0: serde_json::Value = serde_json::from_str(&subs[0]).unwrap();
        assert_eq!(
            v0,
            json!({"method":"subscribe","subscription":[{"type":"l2Delta","symbol":"ETH-USD"}]})
        );
        let v1: serde_json::Value = serde_json::from_str(&subs[1]).unwrap();
        assert_eq!(
            v1,
            json!({"method":"subscribe","subscription":[{"type":"account","user":"bulk_synthetic_user_1"}]})
        );
    }

    #[test]
    fn l2_book_applies_snapshot_and_atomic_deltas_and_fails_closed_when_crossed_or_malformed() {
        let mut book = BulkL2Book::new("ETH-USD").unwrap();

        // Delta before snapshot must fail closed.
        assert!(
            book.apply_delta(
                1_794_325_133_400,
                &[BulkBookLevel {
                    px: d("2000"),
                    sz: d("1"),
                }],
                &[],
            )
            .is_err()
        );

        let snap = book
            .apply_snapshot(
                1_794_325_133_390,
                &[
                    BulkBookLevel {
                        px: d("1999.5"),
                        sz: d("2.0"),
                    },
                    BulkBookLevel {
                        px: d("1998.0"),
                        sz: d("5.0"),
                    },
                ],
                &[
                    BulkBookLevel {
                        px: d("2001.0"),
                        sz: d("1.5"),
                    },
                    BulkBookLevel {
                        px: d("2002.0"),
                        sz: d("4.0"),
                    },
                ],
            )
            .unwrap();
        assert!(snap.is_snapshot);
        assert_eq!(snap.bid.as_ref().unwrap().px, d("1999.5"));
        assert_eq!(snap.ask.as_ref().unwrap().px, d("2001.0"));

        // Valid delta deletes 1999.5 (sz == 0) and inserts better bid 2000.0.
        let delta_ok = book
            .apply_delta(
                1_794_325_133_450,
                &[
                    BulkBookLevel {
                        px: d("1999.5"),
                        sz: d("0"),
                    },
                    BulkBookLevel {
                        px: d("2000.0"),
                        sz: d("3.0"),
                    },
                ],
                &[],
            )
            .unwrap();
        assert!(!delta_ok.is_snapshot);
        assert_eq!(delta_ok.bid.as_ref().unwrap().px, d("2000.0"));
        assert_eq!(book.bid_levels_len(), 2);

        // Atomic crossed delta (bid 2001.5 >= ask 2001.0) must reject AND leave prior valid book intact.
        assert!(
            book.apply_delta(
                1_794_325_133_500,
                &[BulkBookLevel {
                    px: d("2001.5"),
                    sz: d("1.0"),
                }],
                &[BulkBookLevel {
                    px: d("2003.0"),
                    sz: d("1.0"),
                }],
            )
            .is_err()
        );
        assert_eq!(book.best_bid().unwrap().px, d("2000.0"));
        assert_eq!(book.ask_levels_len(), 2);

        // Negative size or non-positive price must fail closed atomically.
        assert!(
            book.apply_delta(
                1_794_325_133_510,
                &[BulkBookLevel {
                    px: d("1999.0"),
                    sz: d("-1"),
                }],
                &[],
            )
            .is_err()
        );
        assert!(
            book.apply_delta(
                1_794_325_133_520,
                &[BulkBookLevel {
                    px: d("0"),
                    sz: d("1"),
                }],
                &[],
            )
            .is_err()
        );
        assert_eq!(book.last_timestamp_ms(), 1_794_325_133_450);
    }

    #[tokio::test]
    async fn mock_ws_streams_snapshot_delta_account_and_emits_stream_lost_on_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            let mut seen_subs = Vec::new();
            for _ in 0..2 {
                let msg = ws.next().await.unwrap().unwrap();
                if let Message::Text(txt) = msg {
                    seen_subs
                        .push(serde_json::from_str::<serde_json::Value>(txt.as_str()).unwrap());
                }
            }
            assert_eq!(seen_subs[0]["subscription"][0]["type"], "l2Delta");
            assert_eq!(seen_subs[1]["subscription"][0]["type"], "account");

            ws.send(Message::Text(
                json!({
                    "type": "subscriptionResponse",
                    "topics": ["l2delta.ETH-USD", "account.user1"]
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Initial snapshot (nanosecond timestamp normalized to ms).
            ws.send(Message::Text(
                json!({
                    "type": "l2Snapshot",
                    "topic": "l2snapshot.ETH-USD.20",
                    "data": {
                        "book": {
                            "symbol": "ETH-USD",
                            "updateType": "snapshot",
                            "timestamp": 1794325133390000000_u64,
                            "levels": [
                                [{"px": 1999.0, "sz": 1.0}],
                                [{"px": 2001.0, "sz": 2.0}]
                            ]
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Delta update.
            ws.send(Message::Text(
                json!({
                    "type": "l2Delta",
                    "topic": "l2delta.ETH-USD",
                    "data": {
                        "book": {
                            "symbol": "ETH-USD",
                            "updateType": "delta",
                            "timestamp": 1794325133450_u64,
                            "levels": [
                                [{"px": 1999.0, "sz": 0}, {"px": 2000.5, "sz": 1.5}],
                                []
                            ]
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Account frames in the documented envelope (ws-account.md): sell order (signed
            // sizes), fill, and position update. Synthetic base58-like user.
            for data in [
                json!({
                    "type": "orderUpdate",
                    "ot": "limit",
                    "status": "resting",
                    "sym": "ETH-USD",
                    "oid": "Fpa3oVuL3UzjNANAMZZdmrn6D1Zhk83GmBuJpuAWG51F",
                    "px": 2000.5,
                    "origSz": -1.5,
                    "sz": -1.5,
                    "fillSz": 0.0,
                    "vwap": 0.0,
                    "tif": "gtc",
                    "r": false,
                    "mk": true,
                    "trigger": null,
                    "ts": 1794325133460000000_u64,
                    "reason": null
                }),
                json!({
                    "type": "fill",
                    "tradeId": "34554078:127",
                    "symbol": "ETH-USD",
                    "orderId": "Fpa3oVuL3UzjNANAMZZdmrn6D1Zhk83GmBuJpuAWG51F",
                    "price": 2000.5,
                    "size": 0.5,
                    "fee": 0.35,
                    "isBuy": true,
                    "reasonCode": 0,
                    "counterpartyHint": "5Am6..nVux",
                    "timestamp": 1794325133465000000_u64,
                    "maker": true
                }),
                json!({
                    "type": "positionUpdate",
                    "symbol": "ETH-USD",
                    "size": -0.5,
                    "price": 2000.5,
                    "realizedPnl": 0.0,
                    "unrealizedPnl": 0.25,
                    "fairPrice": 2000.0,
                    "notional": 1000.0,
                    "protection": null
                }),
            ] {
                ws.send(Message::Text(
                    json!({"type": "account", "data": data, "topic": "account.SynthUser111"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }

            // Abruptly close to trigger StreamLost.
            let _ = ws.close(None).await;
        });

        let mut cfg = BulkWsConfig::with_url(
            format!("ws://{addr}"),
            vec!["ETH-USD".into()],
            Some("SynthUser111".into()),
        )
        .unwrap();
        cfg.auto_reconnect = false;
        let mut client = BulkWsClient::spawn(cfg);

        match client.recv().await.unwrap() {
            BulkWsEvent::Book(bbo) => {
                assert!(bbo.is_snapshot);
                assert_eq!(bbo.timestamp_ms, 1_794_325_133_390);
                assert_eq!(bbo.to_best_bid_ask().bid.unwrap().px, d("1999"));
            }
            other => panic!("expected snapshot book event, got {other:?}"),
        }

        match client.recv().await.unwrap() {
            BulkWsEvent::Book(bbo) => {
                assert!(!bbo.is_snapshot);
                assert_eq!(bbo.bid.unwrap().px, d("2000.5"));
                assert_eq!(bbo.ask.unwrap().px, d("2001"));
            }
            other => panic!("expected delta book event, got {other:?}"),
        }

        match client.recv().await.unwrap() {
            BulkWsEvent::OrderUpdate(ord) => {
                assert_eq!(ord.order_id, "Fpa3oVuL3UzjNANAMZZdmrn6D1Zhk83GmBuJpuAWG51F");
                assert_eq!(ord.status, BulkOrderStatus::Resting);
                assert!(!ord.status.is_terminal());
                assert_eq!(ord.side, Some(BulkSide::Sell));
                assert_eq!(ord.original_size, d("1.5"));
                assert_eq!(ord.remaining_size, d("1.5"));
                assert_eq!(ord.price, Some(d("2000.5")));
                assert_eq!(ord.timestamp_ms, 1_794_325_133_460);
                assert_eq!(ord.timestamp_ns, 1_794_325_133_460_000_000);
            }
            other => panic!("expected orderUpdate event, got {other:?}"),
        }

        match client.recv().await.unwrap() {
            BulkWsEvent::Fill(fill) => {
                assert_eq!(fill.trade_id, "34554078:127");
                assert_eq!(fill.size, d("0.5"));
                assert_eq!(fill.fee, Some(d("0.35")));
                assert_eq!(fill.maker, Some(true));
                assert_eq!(fill.timestamp_ms().unwrap(), 1_794_325_133_465);
            }
            other => panic!("expected fill event, got {other:?}"),
        }

        match client.recv().await.unwrap() {
            BulkWsEvent::Position(pos) => {
                assert_eq!(pos.symbol, "ETH-USD");
                assert_eq!(pos.size, d("-0.5"));
                assert_eq!(pos.entry_price, Some(d("2000.5")));
                assert_eq!(pos.mark_price, Some(d("2000")));
            }
            other => panic!("expected position event, got {other:?}"),
        }

        match client.recv().await.unwrap() {
            BulkWsEvent::StreamLost {
                connection_epoch, ..
            } => {
                assert_eq!(connection_epoch, 1);
            }
            other => panic!("expected StreamLost event, got {other:?}"),
        }

        client.shutdown().await;
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn mock_ws_crossed_delta_fails_closed_with_stream_lost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws.next().await;

            ws.send(Message::Text(
                json!({
                    "type": "l2Snapshot",
                    "data": {
                        "book": {
                            "symbol": "BTC-USD",
                            "updateType": "snapshot",
                            "timestamp": 1794325133390_u64,
                            "levels": [
                                [{"px": 90000.0, "sz": 1.0}],
                                [{"px": 90010.0, "sz": 1.0}]
                            ]
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // Send crossed delta (bid 90020 > ask 90010).
            ws.send(Message::Text(
                json!({
                    "type": "l2Delta",
                    "data": {
                        "book": {
                            "symbol": "BTC-USD",
                            "updateType": "delta",
                            "timestamp": 1794325133400_u64,
                            "levels": [
                                [{"px": 90020.0, "sz": 1.0}],
                                []
                            ]
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        });

        let mut cfg =
            BulkWsConfig::with_url(format!("ws://{addr}"), vec!["BTC-USD".into()], None).unwrap();
        cfg.auto_reconnect = false;
        let mut client = BulkWsClient::spawn(cfg);

        assert!(matches!(client.recv().await, Some(BulkWsEvent::Book(_))));
        match client.recv().await {
            Some(BulkWsEvent::StreamLost { reason, .. }) => {
                assert!(reason.contains("crossed BULK book"), "unexpected: {reason}");
            }
            other => panic!("expected StreamLost on crossed delta, got {other:?}"),
        }

        client.shutdown().await;
        srv.await.unwrap();
    }

    fn account_cfg() -> BulkWsConfig {
        BulkWsConfig::with_url(
            "ws://127.0.0.1:1",
            vec!["BTC-USD".into()],
            Some("SynthUser111".into()),
        )
        .unwrap()
    }

    fn account_frame(data: serde_json::Value) -> String {
        json!({"type": "account", "data": data, "topic": "account.SynthUser111"}).to_string()
    }

    fn run_frame(
        raw: &str,
        cfg: &BulkWsConfig,
        books: &mut HashMap<String, BulkL2Book>,
    ) -> Result<(Vec<BulkWsEvent>, Vec<String>)> {
        let mut events = Vec::new();
        let mut outbound = Vec::new();
        handle_bulk_frame(raw, cfg, books, &mut events, &mut outbound)?;
        Ok((events, outbound))
    }

    #[test]
    fn account_envelope_dispatches_on_data_type_with_official_fields() {
        let cfg = account_cfg();
        let mut books = HashMap::new();

        // Doc example "Cancelled Risk Limit" (buy, partially filled, terminal).
        let (ev, _) = run_frame(
            &account_frame(json!({
                "type": "orderUpdate", "ot": "limit", "status": "cancelledRiskLimit",
                "sym": "BTC-USD", "oid": "Fpa3oVuL3UzjNANAMZZdmrn6D1Zhk83GmBuJpuAWG51F",
                "px": 100000.0, "origSz": 0.1, "sz": 0.05, "fillSz": 0.05, "vwap": 100000.0,
                "tif": "gtc", "r": false, "mk": false, "trigger": null,
                "ts": 1763316177219383423_u64, "reason": "Position would exceed max leverage"
            })),
            &cfg,
            &mut books,
        )
        .unwrap();
        match &ev[..] {
            [BulkWsEvent::OrderUpdate(o)] => {
                assert_eq!(o.side, Some(BulkSide::Buy));
                assert_eq!(o.status, BulkOrderStatus::CancelledRiskLimit);
                assert!(o.status.is_terminal());
                assert_eq!(o.filled_size, Some(d("0.05")));
                assert_eq!(o.remaining_size, d("0.05"));
                assert_eq!(o.timestamp_ms, 1_763_316_177_219);
                // Nanosecond precision is kept for intra-millisecond ordering.
                assert_eq!(o.timestamp_ns, 1_763_316_177_219_383_423);
                assert_eq!(
                    o.reason.as_deref(),
                    Some("Position would exceed max leverage")
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // Trigger basket: zero signed sizes have no side and must still parse.
        let (ev, _) = run_frame(
            &account_frame(json!({
                "type": "orderUpdate", "ot": "range", "status": "triggered", "sym": "BTC-USD",
                "oid": "ABC", "px": 0.0, "origSz": 0.0, "sz": 0.0, "fillSz": 0.0, "vwap": 0.0,
                "tif": "gtc", "r": true, "mk": false, "trigger": null,
                "ts": 1763316177219383423_u64
            })),
            &cfg,
            &mut books,
        )
        .unwrap();
        assert!(
            matches!(&ev[..], [BulkWsEvent::OrderUpdate(o)] if o.side.is_none() && !o.status.is_terminal())
        );

        // Every terminal row of the official status table.
        for s in [
            "filled",
            "partiallyFilled",
            "cancelled",
            "cancelledRiskLimit",
            "cancelledSelfCrossing",
            "cancelledReduceOnly",
            "cancelledIoc",
            "rejectedCrossing",
            "rejectedDuplicate",
            "rejectedRiskLimit",
            "rejectedInvalid",
            "siblingCancelled",
            "triggerFailed",
        ] {
            assert!(BulkOrderStatus::parse(s).is_terminal(), "{s}");
        }
        for s in [
            "pending",
            "placed",
            "resting",
            "working",
            "modified",
            "triggered",
            "brandNew",
        ] {
            assert!(!BulkOrderStatus::parse(s).is_terminal(), "{s}");
        }

        // accountSnapshot with positions and openOrders (doc example subset).
        let (ev, _) = run_frame(
            &account_frame(json!({
                "type": "accountSnapshot", "kind": "MasterEOA",
                "margin": {"totalMargin": 100000.0},
                "positions": [{"symbol": "BTC-USD", "size": 0.5, "price": 100000.0,
                               "fairPrice": 101000.0, "iso": false, "protection": null}],
                "openOrders": [{"symbol": "BTC-USD", "orderId": "Fpa3", "price": 102000.0,
                                "originalSize": 0.1, "size": 0.1, "filledSize": 0.0,
                                "vwap": 0.0, "maker": true, "reduceOnly": false,
                                "orderType": "limit", "trigger": null, "tif": "gtc",
                                "status": "placed", "timestamp": 1763316177219383423_u64,
                                "iso": false}]
            })),
            &cfg,
            &mut books,
        )
        .unwrap();
        match &ev[..] {
            [BulkWsEvent::AccountSnapshot(snap)] => {
                assert_eq!(snap.positions.len(), 1);
                assert_eq!(snap.positions[0].size, d("0.5"));
                assert_eq!(snap.open_orders[0].order_id, "Fpa3");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Unknown data.type is surfaced, not silently dropped.
        let (ev, _) = run_frame(
            &account_frame(json!({"type": "liquidation", "symbol": "BTC-USD", "price": 95000.0,
                                  "size": 0.5, "isBuy": false, "timestamp": 1763316177219383423_u64})),
            &cfg,
            &mut books,
        )
        .unwrap();
        assert_eq!(
            ev,
            vec![BulkWsEvent::AccountUnhandled {
                data_type: "liquidation".into()
            }]
        );

        // Topic for another user fails closed.
        let foreign = json!({"type": "account", "data": {"type": "marginUpdate"},
                             "topic": "account.OtherUser"})
        .to_string();
        assert!(run_frame(&foreign, &cfg, &mut books).is_err());
    }

    #[test]
    fn delta_without_snapshot_requests_l2snapshot_resync_instead_of_failing() {
        let cfg = BulkWsConfig::with_url("ws://127.0.0.1:1", vec!["BTC-USD".into()], None).unwrap();
        let mut books =
            HashMap::from([("BTC-USD".to_owned(), BulkL2Book::new("BTC-USD").unwrap())]);
        let delta = |ts: u64, bid: f64| {
            json!({"type": "l2Delta", "data": {"book": {"updateType": "delta", "symbol": "BTC-USD",
                "levels": [[{"px": bid, "sz": 1.0, "n": 0}], []], "timestamp": ts}},
                "topic": "l2delta.BTC-USD"})
            .to_string()
        };

        let (ev, out) = run_frame(&delta(1_699_564_800_000, 102777.0), &cfg, &mut books).unwrap();
        assert_eq!(
            ev,
            vec![BulkWsEvent::BookResyncRequested {
                symbol: "BTC-USD".into()
            }]
        );
        let sub: serde_json::Value = serde_json::from_str(&out[0]).unwrap();
        assert_eq!(
            sub,
            json!({"method": "subscribe", "subscription": [{"type": "l2Snapshot", "symbol": "BTC-USD"}]})
        );
        // Further deltas are buffered without re-requesting.
        let (ev, out) = run_frame(&delta(1_699_564_800_010, 102777.5), &cfg, &mut books).unwrap();
        assert!(ev.is_empty() && out.is_empty());

        // l2Snapshot (doc shape) restores the book and unsubscribes the resync topic.
        let snap = json!({"type": "l2Snapshot", "data": {"book": {"updateType": "snapshot",
            "symbol": "BTC-USD", "levels": [[{"px": 102777.0, "sz": 1.5, "n": 3}],
            [{"px": 102780.0, "sz": 2.0, "n": 4}]], "timestamp": 1_699_564_800_020_u64}},
            "topic": "l2snapshot.BTC-USD"})
        .to_string();
        let (ev, out) = run_frame(&snap, &cfg, &mut books).unwrap();
        assert!(matches!(&ev[..], [BulkWsEvent::Book(b)] if b.is_snapshot));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out[0]).unwrap(),
            json!({"method": "unsubscribe", "topic": "l2snapshot.BTC-USD"})
        );
        // A late periodic l2Snapshot does not overwrite the live book.
        let (ev, _) = run_frame(&snap, &cfg, &mut books).unwrap();
        assert!(ev.is_empty());
        // A stale delta (older than the snapshot) is dropped; a fresh one applies.
        let (ev, _) = run_frame(&delta(1_699_564_800_015, 102778.0), &cfg, &mut books).unwrap();
        assert!(ev.is_empty());
        let (ev, _) = run_frame(&delta(1_699_564_800_030, 102778.0), &cfg, &mut books).unwrap();
        assert!(
            matches!(&ev[..], [BulkWsEvent::Book(b)] if b.bid.as_ref().unwrap().px == d("102778"))
        );
    }

    fn delta_frame(ts: u64, bids: serde_json::Value, asks: serde_json::Value) -> String {
        json!({"type": "l2Delta", "data": {"book": {"updateType": "delta", "symbol": "BTC-USD",
            "levels": [bids, asks], "timestamp": ts}}, "topic": "l2delta.BTC-USD"})
        .to_string()
    }

    fn resync_snapshot_frame(ts: u64, bids: serde_json::Value, asks: serde_json::Value) -> String {
        json!({"type": "l2Snapshot", "data": {"book": {"updateType": "snapshot",
            "symbol": "BTC-USD", "levels": [bids, asks], "timestamp": ts}},
            "topic": "l2snapshot.BTC-USD"})
        .to_string()
    }

    #[test]
    fn resync_replays_buffered_deltas_at_or_after_the_snapshot_in_arrival_order() {
        let cfg = BulkWsConfig::with_url("ws://127.0.0.1:1", vec!["BTC-USD".into()], None).unwrap();
        let mut books =
            HashMap::from([("BTC-USD".to_owned(), BulkL2Book::new("BTC-USD").unwrap())]);
        let t0 = 1_699_564_800_000_u64;

        // Buffered while unsynced: the first delta requests the resync.
        let (ev, out) = run_frame(
            &delta_frame(t0, json!([{"px": 99.0, "sz": 1.0, "n": 0}]), json!([])),
            &cfg,
            &mut books,
        )
        .unwrap();
        assert_eq!(
            ev,
            vec![BulkWsEvent::BookResyncRequested {
                symbol: "BTC-USD".into()
            }]
        );
        assert_eq!(out.len(), 1);
        for (ts, bids, asks) in [
            // Already in the snapshot below (older than it): must not be replayed.
            (t0 + 5, json!([{"px": 98.0, "sz": 7.0, "n": 0}]), json!([])),
            // Same millisecond as the snapshot: replayed (absolute sizes are idempotent).
            (
                t0 + 20,
                json!([{"px": 100.0, "sz": 2.0, "n": 0}]),
                json!([]),
            ),
            // After the snapshot, applied in arrival order: add 102 then remove it.
            (
                t0 + 30,
                json!([]),
                json!([{"px": 102.0, "sz": 4.0, "n": 0}]),
            ),
            (
                t0 + 30,
                json!([]),
                json!([{"px": 102.0, "sz": 0.0, "n": 0}]),
            ),
            (t0 + 40, json!([{"px": 99.0, "sz": 0.0, "n": 0}]), json!([])),
        ] {
            let (ev, out) = run_frame(&delta_frame(ts, bids, asks), &cfg, &mut books).unwrap();
            assert!(ev.is_empty() && out.is_empty());
        }
        assert_eq!(books["BTC-USD"].resync_buffered(), 6);

        // A snapshot not newer than the first buffered delta could miss earlier changes.
        let stale = resync_snapshot_frame(
            t0,
            json!([{"px": 99.0, "sz": 1.0, "n": 1}]),
            json!([{"px": 101.0, "sz": 1.0, "n": 1}]),
        );
        let (ev, out) = run_frame(&stale, &cfg, &mut books).unwrap();
        assert!(ev.is_empty() && out.is_empty());
        assert!(!books["BTC-USD"].has_snapshot());

        // Periodic snapshot taken at t0+20 (after deltas at t0 and t0+5 were dropped by the
        // old implementation) rebuilds the book with the later deltas replayed.
        let snap = resync_snapshot_frame(
            t0 + 20,
            json!([{"px": 99.0, "sz": 1.0, "n": 1}, {"px": 98.0, "sz": 7.0, "n": 1}]),
            json!([{"px": 101.0, "sz": 3.0, "n": 2}, {"px": 103.0, "sz": 1.0, "n": 1}]),
        );
        let (ev, out) = run_frame(&snap, &cfg, &mut books).unwrap();
        assert!(
            matches!(&ev[..], [BulkWsEvent::Book(b)] if b.is_snapshot && b.timestamp_ms == t0 + 40)
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out[0]).unwrap(),
            json!({"method": "unsubscribe", "topic": "l2snapshot.BTC-USD"})
        );
        let book = &books["BTC-USD"];
        assert_eq!(book.resync_buffered(), 0);
        assert_eq!(book.best_bid().unwrap().px, d("100"));
        assert_eq!(book.best_bid().unwrap().sz, d("2"));
        // 99 was removed by the t0+40 delta; 98 is unchanged from the snapshot.
        assert_eq!(book.bid_levels_len(), 2);
        assert_eq!(book.best_ask().unwrap().px, d("101"));
        assert_eq!(book.ask_levels_len(), 2);
        assert_eq!(book.last_timestamp_ms(), t0 + 40);
    }

    #[test]
    fn resync_buffer_overflow_restarts_and_requires_a_newer_snapshot() {
        let cfg = BulkWsConfig::with_url("ws://127.0.0.1:1", vec!["BTC-USD".into()], None).unwrap();
        let mut books = HashMap::from([(
            "BTC-USD".to_owned(),
            BulkL2Book::new("BTC-USD")
                .unwrap()
                .with_resync_buffer_limit(2),
        )]);
        let t0 = 1_699_564_800_000_u64;
        let bid = |px: f64| json!([{"px": px, "sz": 1.0, "n": 0}]);
        run_frame(&delta_frame(t0, bid(99.0), json!([])), &cfg, &mut books).unwrap();
        run_frame(
            &delta_frame(t0 + 10, bid(99.5), json!([])),
            &cfg,
            &mut books,
        )
        .unwrap();
        // Third delta overflows the bound of 2: everything is discarded, resync restarts.
        let (ev, out) = run_frame(
            &delta_frame(t0 + 50, bid(99.7), json!([])),
            &cfg,
            &mut books,
        )
        .unwrap();
        assert_eq!(
            ev,
            vec![BulkWsEvent::BookResyncRequested {
                symbol: "BTC-USD".into()
            }]
        );
        // The l2Snapshot topic is still subscribed; no duplicate subscribe is sent.
        assert!(out.is_empty());
        assert_eq!(books["BTC-USD"].resync_buffered(), 0);

        // A snapshot at or before the newest discarded delta is refused.
        let asks = json!([{"px": 101.0, "sz": 1.0, "n": 1}]);
        let at_watermark = resync_snapshot_frame(t0 + 50, bid(99.0), asks.clone());
        let (ev, _) = run_frame(&at_watermark, &cfg, &mut books).unwrap();
        assert!(ev.is_empty());
        assert!(!books["BTC-USD"].has_snapshot());
        let newer = resync_snapshot_frame(t0 + 60, bid(99.7), asks);
        let (ev, _) = run_frame(&newer, &cfg, &mut books).unwrap();
        assert!(
            matches!(&ev[..], [BulkWsEvent::Book(b)] if b.bid.as_ref().unwrap().px == d("99.7"))
        );
    }

    #[test]
    fn resync_replay_that_crosses_fails_closed_without_mutating_the_book() {
        let mut book = BulkL2Book::new("BTC-USD").unwrap();
        let lvl = |px: &str, sz: &str| BulkBookLevel {
            px: d(px),
            sz: d(sz),
        };
        let t0 = 1_699_564_800_000_u64;
        book.buffer_resync_delta(t0, vec![lvl("99", "1")], vec![])
            .unwrap();
        book.buffer_resync_delta(t0 + 30, vec![lvl("101", "1")], vec![])
            .unwrap();
        assert!(
            book.apply_resync_snapshot(t0 + 20, &[lvl("99", "1")], &[lvl("100.5", "1")])
                .is_err()
        );
        assert!(!book.has_snapshot());
        assert!(book.resync_requested());
        assert_eq!(book.resync_buffered(), 2);
        // Malformed buffered levels are rejected up front.
        assert!(
            book.buffer_resync_delta(t0 + 40, vec![lvl("0", "1")], vec![])
                .is_err()
        );
    }

    #[test]
    fn l2delta_initial_frame_with_snapshot_update_type_is_a_snapshot() {
        let cfg = BulkWsConfig::with_url("ws://127.0.0.1:1", vec!["BTC-USD".into()], None).unwrap();
        let mut books =
            HashMap::from([("BTC-USD".to_owned(), BulkL2Book::new("BTC-USD").unwrap())]);
        let initial = json!({"type": "l2Delta", "data": {"book": {"updateType": "snapshot",
            "symbol": "BTC-USD", "levels": [[{"px": 100.0, "sz": 1.0, "n": 2}],
            [{"px": 101.0, "sz": 1.0, "n": 1}]], "timestamp": 1_699_564_800_000_u64}},
            "topic": "l2delta.BTC-USD"})
        .to_string();
        let (ev, out) = run_frame(&initial, &cfg, &mut books).unwrap();
        assert!(matches!(&ev[..], [BulkWsEvent::Book(b)] if b.is_snapshot));
        assert!(out.is_empty());
        assert!(books["BTC-USD"].has_snapshot());
    }

    #[test]
    fn in_place_delta_validation_matches_staged_semantics() {
        let lvl = |px: &str, sz: &str| BulkBookLevel {
            px: d(px),
            sz: d(sz),
        };
        let mut book = BulkL2Book::new("BTC-USD").unwrap();
        book.apply_snapshot(
            1_700_000_000_000,
            &[lvl("99", "1"), lvl("98", "1")],
            &[lvl("101", "1"), lvl("102", "1")],
        )
        .unwrap();
        // Remove best ask and add a bid at 101.5 in the same batch: would cross 102? no.
        let ok = book
            .apply_delta(1_700_000_000_001, &[lvl("101.5", "1")], &[lvl("101", "0")])
            .unwrap();
        assert_eq!(ok.bid.unwrap().px, d("101.5"));
        assert_eq!(ok.ask.unwrap().px, d("102"));
        // Same price twice in one batch: last entry (removal) wins, so no cross.
        let ok = book
            .apply_delta(
                1_700_000_000_002,
                &[lvl("102.5", "1"), lvl("102.5", "0")],
                &[],
            )
            .unwrap();
        assert_eq!(ok.bid.unwrap().px, d("101.5"));
        // Crossing delta leaves the book untouched (atomic).
        assert!(
            book.apply_delta(1_700_000_000_003, &[lvl("103", "1")], &[])
                .is_err()
        );
        assert_eq!(book.best_bid().unwrap().px, d("101.5"));
        assert_eq!(book.bid_levels_len(), 3);
        assert_eq!(book.last_timestamp_ms(), 1_700_000_000_002);
    }

    #[test]
    fn error_frames_are_summarized_without_raw_content_and_defaults_match_docs() {
        let cfg = account_cfg();
        let mut books = HashMap::new();
        let raw = json!({"type": "error", "code": "BAD_SUB",
                         "message": "secret-ish echo SynthUser111 payload"})
        .to_string();
        let err = run_frame(&raw, &cfg, &mut books).unwrap_err().to_string();
        assert_eq!(err, "BULK WebSocket error frame (code=BAD_SUB)");
        assert!(!err.contains("SynthUser111"));

        // Server pings every 30 s: idle account-only sockets must survive >= 45 s.
        assert!(cfg.stale_timeout.unwrap() >= Duration::from_secs(45));
        assert_eq!(cfg.reconnect_backoff.attempts(), 0);
    }

    #[tokio::test]
    async fn reconnect_uses_growing_backoff_after_connect_failures() {
        // Bind then drop to get a closed 127.0.0.1 port.
        let addr = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let mut cfg =
            BulkWsConfig::with_url(format!("ws://{addr}"), vec!["BTC-USD".into()], None).unwrap();
        cfg.reconnect_backoff = ReconnectBackoff::with_limits(
            Duration::from_millis(40),
            Duration::from_millis(400),
            Duration::from_secs(60),
        );
        let mut client = BulkWsClient::spawn(cfg);
        let mut stamps = Vec::new();
        for _ in 0..4 {
            match client.recv().await.unwrap() {
                BulkWsEvent::StreamLost { reason, .. } => {
                    assert!(reason.contains("connect failed"));
                    stamps.push(Instant::now());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        // Delays are >= base*2^k/2: 20 ms, 40 ms, 80 ms minimum between attempts.
        let gaps: Vec<_> = stamps.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] >= Duration::from_millis(20), "{gaps:?}");
        assert!(gaps[2] >= Duration::from_millis(80), "{gaps:?}");
        client.shutdown().await;
    }
}
