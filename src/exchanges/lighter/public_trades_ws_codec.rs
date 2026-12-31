//! Pure zero-DOM frame parser and `(market_id, trade_id)` deduplicator for Lighter public trade WS.

use super::super::valid_market_id;
use super::LighterPublicTrade;
use crate::exchanges::ws_json_fast::{ZeroCopyCowStr, deserialize_seeded, is_valid_json_value};
use anyhow::{Result, ensure};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fmt;

const EPOCH_SECS_MIN: i64 = 1_000_000_000;
const EPOCH_SECS_MAX: i64 = 10_000_000_000;
const EPOCH_MS_MIN: i64 = 1_000_000_000_000;
const EPOCH_MS_MAX: i64 = 10_000_000_000_000;

/// Bounded FIFO deduplicator keyed by `(market_id, trade_id)` matching lakehouse identity rules.
pub(crate) struct TradeDedup {
    seen: HashSet<(i64, i64)>,
    order: VecDeque<(i64, i64)>,
    cap: usize,
}

impl TradeDedup {
    pub(crate) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        let init = cap.min(1_024);
        Self {
            // Double initial HashSet capacity so sliding-window evictions keep items <= buckets/2,
            // allowing hashbrown to rehash tombstones in-place with zero steady-state allocations.
            seen: HashSet::with_capacity(init.saturating_mul(2)),
            order: VecDeque::with_capacity(init),
            cap,
        }
    }

    pub(crate) fn insert_if_new(&mut self, market_id: i64, trade_id: i64) -> bool {
        let key = (market_id, trade_id);
        if trade_id <= 0 || !valid_market_id(market_id) || self.seen.contains(&key) {
            return false;
        }
        while self.order.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        self.seen.insert(key);
        self.order.push_back(key);
        true
    }
}

fn parse_trade_channel_market(raw_channel: &str) -> Option<i64> {
    let trimmed = raw_channel.trim();
    let tail = trimmed
        .strip_prefix("trade/")
        .or_else(|| trimmed.strip_prefix("trade:"))?;
    let id = tail.parse::<i64>().ok()?;
    valid_market_id(id).then_some(id)
}

fn normalize_exchange_ts_ms(raw: Option<i64>) -> Option<u64> {
    match raw? {
        v if (EPOCH_MS_MIN..EPOCH_MS_MAX).contains(&v) => Some(v as u64),
        v if (EPOCH_SECS_MIN..EPOCH_SECS_MAX).contains(&v) => Some((v as u64) * 1_000),
        _ => None,
    }
}

/// Zero-DOM detector for a non-null JSON field (`error`) matching `Option<Value>::is_some_and(|v| !v.is_null())`.
#[derive(Debug, Default, Clone, Copy)]
struct NonNullFlag(bool);

impl<'de> Deserialize<'de> for NonNullFlag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NonNullFlag;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(false))
            }
            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(false))
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(true))
            }
            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(true))
            }
            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(true))
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(true))
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(NonNullFlag(true))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(NonNullFlag(true))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(NonNullFlag(true))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Zero-DOM parser for a strictly positive `i64` encoded as JSON integer or string.
#[derive(Debug, Default, Clone, Copy)]
struct FlexPositiveI64(Option<i64>);

impl<'de> Deserialize<'de> for FlexPositiveI64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FlexPositiveI64;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("integer or string trade_id")
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64((v > 0).then_some(v)))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(i64::try_from(v).ok().filter(|&id| id > 0)))
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(None))
            }
            fn visit_str<E>(self, s: &str) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(
                    s.trim().parse::<i64>().ok().filter(|&id| id > 0),
                ))
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(None))
            }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(None))
            }
            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveI64(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FlexPositiveI64(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(FlexPositiveI64(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Zero-DOM parser for a strictly positive finite `f64` encoded as JSON number or string.
#[derive(Debug, Default, Clone, Copy)]
struct FlexPositiveF64(Option<f64>);

impl<'de> Deserialize<'de> for FlexPositiveF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FlexPositiveF64;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("number or string float")
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                let parsed = v as f64;
                Ok(FlexPositiveF64(
                    (parsed.is_finite() && parsed > 0.0).then_some(parsed),
                ))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                let parsed = v as f64;
                Ok(FlexPositiveF64(
                    (parsed.is_finite() && parsed > 0.0).then_some(parsed),
                ))
            }
            fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveF64((v.is_finite() && v > 0.0).then_some(v)))
            }
            fn visit_str<E>(self, s: &str) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveF64(
                    s.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v > 0.0),
                ))
            }
            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveF64(None))
            }
            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveF64(None))
            }
            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(FlexPositiveF64(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FlexPositiveF64(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(FlexPositiveF64(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Debug, Default)]
struct ParsedTradeHeader<'a> {
    msg_type: ZeroCopyCowStr<'a>,
    error: NonNullFlag,
    channel: Option<ZeroCopyCowStr<'a>>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct RawTradeRow {
    #[serde(default)]
    trade_id: FlexPositiveI64,
    #[serde(default)]
    market_id: Option<i64>,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    price: FlexPositiveF64,
    #[serde(default)]
    size: FlexPositiveF64,
    #[serde(default)]
    is_maker_ask: Option<bool>,
}

struct TradesIntoVecSeed<'a>(&'a mut Vec<RawTradeRow>);

impl<'de> DeserializeSeed<'de> for TradesIntoVecSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        struct V<'a>(&'a mut Vec<RawTradeRow>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("trades array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while let Some(row) = seq.next_element::<RawTradeRow>()? {
                    self.0.push(row);
                }
                Ok(())
            }
        }
        self.0.clear();
        deserializer.deserialize_seq(V(self.0))
    }
}

/// Single-pass zero-DOM frame deserializer filling `scratch_rows` directly without
/// `RawValue` buffering or `serde_json::Deserializer::ignore_value` heap allocation.
struct TradeFrameSeed<'s> {
    scratch_rows: &'s mut Vec<RawTradeRow>,
}

impl<'de> DeserializeSeed<'de> for TradeFrameSeed<'_> {
    type Value = ParsedTradeHeader<'de>;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        struct V<'s>(&'s mut Vec<RawTradeRow>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ParsedTradeHeader<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Lighter public trade frame object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut hdr = ParsedTradeHeader::default();
                let (mut seen_type, mut seen_error, mut seen_channel, mut seen_trades) =
                    (false, false, false, false);
                while let Some(key) = map.next_key::<ZeroCopyCowStr<'de>>()? {
                    match key.0.as_ref() {
                        "type" => {
                            if seen_type {
                                return Err(de::Error::duplicate_field("type"));
                            }
                            seen_type = true;
                            hdr.msg_type = map.next_value::<ZeroCopyCowStr<'de>>()?;
                        }
                        "error" => {
                            if seen_error {
                                return Err(de::Error::duplicate_field("error"));
                            }
                            seen_error = true;
                            hdr.error = map.next_value::<NonNullFlag>()?;
                        }
                        "channel" => {
                            if seen_channel {
                                return Err(de::Error::duplicate_field("channel"));
                            }
                            seen_channel = true;
                            hdr.channel = map.next_value::<Option<ZeroCopyCowStr<'de>>>()?;
                        }
                        "trades" => {
                            if seen_trades {
                                return Err(de::Error::duplicate_field("trades"));
                            }
                            seen_trades = true;
                            map.next_value_seed(TradesIntoVecSeed(self.0))?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(hdr)
            }
        }
        self.scratch_rows.clear();
        deserializer.deserialize_map(V(self.scratch_rows))
    }
}

/// Non-allocating outcome metadata returned by [`LighterPublicTradeParser::parse_frame_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedTradeFrameMeta {
    Ping,
    Keepalive,
    Processed {
        became_ready: bool,
        skipped_invalid: u64,
        duplicates: u64,
    },
}

#[cfg(test)]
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
pub enum FrameProtocolError {
    InvalidJson,
    VenueError,
    UnexpectedChannel,
    UpdateBeforeSnapshot,
}

/// Pure sans-IO Lighter public trade WebSocket frame parser reusing internal scratch capacity
/// so steady-state `update/trade` frames allocate zero heap memory.
pub struct LighterPublicTradeParser {
    subscribed: BTreeSet<i64>,
    acked: BTreeSet<i64>,
    ready_emitted: bool,
    dedup: TradeDedup,
    scratch_rows: Vec<RawTradeRow>,
}

impl LighterPublicTradeParser {
    /// Construct a parser for a non-empty list of valid Lighter `market_ids`.
    pub fn new(market_ids: impl IntoIterator<Item = i64>, dedup_cap: usize) -> Result<Self> {
        let mut subscribed = BTreeSet::new();
        for id in market_ids {
            ensure!(
                valid_market_id(id),
                "invalid Lighter public trade market_id {id}"
            );
            subscribed.insert(id);
        }
        ensure!(
            !subscribed.is_empty(),
            "LighterPublicTradeParser requires at least one market_id"
        );
        Ok(Self::from_subscribed(subscribed, dedup_cap))
    }

    pub(crate) fn from_subscribed(subscribed: BTreeSet<i64>, dedup_cap: usize) -> Self {
        Self {
            subscribed,
            acked: BTreeSet::new(),
            ready_emitted: false,
            dedup: TradeDedup::new(dedup_cap),
            scratch_rows: Vec::with_capacity(64),
        }
    }

    /// Reset per-connection snapshot readiness while preserving `subscribed`, `dedup`,
    /// and pre-allocated scratch capacity across reconnects.
    pub fn reset_connection(&mut self) {
        self.acked.clear();
        self.ready_emitted = false;
        self.scratch_rows.clear();
    }

    /// Return `true` once every subscribed channel has received its `subscribed/trade` snapshot.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.ready_emitted
    }

    /// Return the validated set of subscribed Lighter market IDs.
    #[must_use]
    pub fn subscribed(&self) -> &BTreeSet<i64> {
        &self.subscribed
    }

    /// Parse one Lighter public WS frame directly into caller-owned `prints_out` (cleared on
    /// entry) without constructing `serde_json::Value` DOM trees or intermediate row `Vec`s.
    pub fn parse_frame_into(
        &mut self,
        raw: &str,
        received_at_ms: u64,
        prints_out: &mut Vec<LighterPublicTrade>,
    ) -> std::result::Result<ParsedTradeFrameMeta, FrameProtocolError> {
        parse_public_trade_frame_into(
            raw,
            &self.subscribed,
            &mut self.acked,
            &mut self.ready_emitted,
            &mut self.dedup,
            received_at_ms,
            &mut self.scratch_rows,
            prints_out,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_public_trade_frame_into(
    raw: &str,
    subscribed: &BTreeSet<i64>,
    acked: &mut BTreeSet<i64>,
    ready_emitted: &mut bool,
    dedup: &mut TradeDedup,
    received_at_ms: u64,
    scratch_rows: &mut Vec<RawTradeRow>,
    prints_out: &mut Vec<LighterPublicTrade>,
) -> std::result::Result<ParsedTradeFrameMeta, FrameProtocolError> {
    prints_out.clear();
    if !is_valid_json_value(raw) {
        return Err(FrameProtocolError::InvalidJson);
    }
    // Parse header + all trade rows atomically in ONE pass into reusable `scratch_rows`
    // BEFORE checking error branches or mutating `dedup`/`acked`, preserving `InvalidJson` precedence.
    let frame = deserialize_seeded(raw, TradeFrameSeed { scratch_rows })
        .map_err(|_| FrameProtocolError::InvalidJson)?;

    if frame.msg_type.0 == "error" || frame.error.0 {
        return Err(FrameProtocolError::VenueError);
    }
    match frame.msg_type.0.as_ref() {
        "ping" => return Ok(ParsedTradeFrameMeta::Ping),
        "pong" | "connected" => return Ok(ParsedTradeFrameMeta::Keepalive),
        _ => {}
    }
    let is_snapshot = match frame.msg_type.0.as_ref() {
        "subscribed/trade" => true,
        "update/trade" => false,
        _ => return Ok(ParsedTradeFrameMeta::Keepalive),
    };
    let Some(ch_raw) = frame.channel.as_ref().map(|c| c.0.as_ref()) else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    let Some(ch_market) = parse_trade_channel_market(ch_raw) else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    if !subscribed.contains(&ch_market) {
        return Err(FrameProtocolError::UnexpectedChannel);
    }

    if is_snapshot {
        for row in scratch_rows.iter() {
            if row.market_id == Some(ch_market)
                && let Some(tid) = row.trade_id.0
            {
                let _ = dedup.insert_if_new(ch_market, tid);
            }
        }
        acked.insert(ch_market);
        let became_ready = !*ready_emitted && acked.len() == subscribed.len();
        if became_ready {
            *ready_emitted = true;
        }
        return Ok(ParsedTradeFrameMeta::Processed {
            became_ready,
            skipped_invalid: 0,
            duplicates: 0,
        });
    }

    if !acked.contains(&ch_market) {
        return Err(FrameProtocolError::UpdateBeforeSnapshot);
    }

    let mut skipped_invalid = 0_u64;
    let mut duplicates = 0_u64;
    for row in scratch_rows.iter() {
        if row.market_id != Some(ch_market) {
            skipped_invalid += 1;
            continue;
        }
        let Some(trade_id) = row.trade_id.0 else {
            skipped_invalid += 1;
            continue;
        };
        let Some(is_maker_ask) = row.is_maker_ask else {
            skipped_invalid += 1;
            continue;
        };
        let (Some(price), Some(size)) = (row.price.0, row.size.0) else {
            skipped_invalid += 1;
            continue;
        };
        if !dedup.insert_if_new(ch_market, trade_id) {
            duplicates += 1;
            continue;
        }
        prints_out.push(LighterPublicTrade {
            trade_id,
            market_id: ch_market,
            price,
            size,
            is_buy_aggressor: is_maker_ask,
            exchange_ts_ms: normalize_exchange_ts_ms(row.timestamp),
            received_at_ms,
        });
    }
    Ok(ParsedTradeFrameMeta::Processed {
        became_ready: false,
        skipped_invalid,
        duplicates,
    })
}

/// Parse one Lighter public WS frame with strict channel normalization, top-level error detection,
/// `subscribed/trade` dedup seeding, and fail-closed row validation.
#[cfg(test)]
pub(crate) fn parse_public_trade_frame(
    raw: &str,
    subscribed: &BTreeSet<i64>,
    acked: &mut BTreeSet<i64>,
    ready_emitted: &mut bool,
    dedup: &mut TradeDedup,
    received_at_ms: u64,
) -> std::result::Result<ParsedTradeFrame, FrameProtocolError> {
    let mut scratch_rows = Vec::new();
    let mut prints = Vec::new();
    match parse_public_trade_frame_into(
        raw,
        subscribed,
        acked,
        ready_emitted,
        dedup,
        received_at_ms,
        &mut scratch_rows,
        &mut prints,
    )? {
        ParsedTradeFrameMeta::Ping => Ok(ParsedTradeFrame::Ping),
        ParsedTradeFrameMeta::Keepalive => Ok(ParsedTradeFrame::Keepalive),
        ParsedTradeFrameMeta::Processed {
            became_ready,
            skipped_invalid,
            duplicates,
        } => Ok(ParsedTradeFrame::Processed {
            became_ready,
            prints,
            skipped_invalid,
            duplicates,
        }),
    }
}
