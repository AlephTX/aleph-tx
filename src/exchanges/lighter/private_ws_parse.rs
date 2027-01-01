//! Zero-DOM frame scanning and payload parsers for [`super::LighterPrivateWs`].
//!
//! Uses [`crate::exchanges::ws_json_fast`] so keepalives (`ping`/`pong`/`connected`/
//! `heartbeat`) and unrelated channels execute with zero heap allocations, while active
//! `orders`, `trades`, `position`, and `positions` frames deserialize directly from
//! borrowed JSON sub-slices without constructing or cloning `serde_json::Value` trees.

use super::{
    ChannelKind, LighterWsFill, LighterWsOrder, LighterWsPosition, LighterWsPositionWire,
    validate_orders_account,
};
use crate::exchanges::ws_json_fast::{
    FastObjectScan, is_json_null, parse_cow_str, parse_i64, parse_u64, pick_fields,
    scan_top_level_fields, starts_with_arr, starts_with_obj,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::BTreeMap;

const LIGHTER_TOP_KEYS: [&str; 10] = [
    "type",
    "error",
    "code",
    "channel",
    "account",
    "transaction_time",
    "trades",
    "orders",
    "position",
    "positions",
];

/// Zero-DOM classification of a Lighter private WS text frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LighterPrivateFastClass {
    SendPong,
    Keepalive,
    UnknownOrUnsubscribed,
    NonObject,
    Stateful,
    Malformed,
}

pub(super) struct LighterPrivateEnvelope<'a> {
    pub(super) msg_type: Option<&'a str>,
    pub(super) error: Option<&'a str>,
    pub(super) code: Option<&'a str>,
    pub(super) channel: Option<&'a str>,
    pub(super) account: Option<&'a str>,
    pub(super) transaction_time: Option<&'a str>,
    pub(super) trades: Option<&'a str>,
    pub(super) orders: Option<&'a str>,
    pub(super) position: Option<&'a str>,
    pub(super) positions: Option<&'a str>,
}

impl<'a> LighterPrivateEnvelope<'a> {
    #[inline]
    pub(super) fn msg_type_cow(&self) -> Cow<'a, str> {
        self.msg_type
            .and_then(parse_cow_str)
            .unwrap_or(Cow::Borrowed(""))
    }

    #[inline]
    pub(super) fn has_non_null_error(&self) -> bool {
        self.error.is_some_and(|e| !is_json_null(e))
    }

    #[inline]
    pub(super) fn error_code(&self) -> Option<i64> {
        self.code
            .or_else(|| {
                self.error
                    .and_then(|e| pick_fields(e, ["code"]).ok().and_then(|[c]| c))
            })
            .and_then(parse_i64)
    }

    #[inline]
    pub(super) fn channel_cow(&self) -> Option<Cow<'a, str>> {
        self.channel.and_then(parse_cow_str)
    }

    #[inline]
    pub(super) fn account(&self) -> Option<i64> {
        self.account.and_then(parse_i64)
    }

    #[inline]
    pub(super) fn transaction_time(&self) -> Option<u64> {
        self.transaction_time.and_then(parse_u64).filter(|&t| t > 0)
    }
}

pub(super) fn scan_lighter_private_envelope<'a>(
    raw: &'a str,
) -> std::result::Result<Option<LighterPrivateEnvelope<'a>>, ()> {
    match scan_top_level_fields(raw, LIGHTER_TOP_KEYS) {
        FastObjectScan::Fields(
            [
                msg_type,
                error,
                code,
                channel,
                account,
                transaction_time,
                trades,
                orders,
                position,
                positions,
            ],
        ) => Ok(Some(LighterPrivateEnvelope {
            msg_type,
            error,
            code,
            channel,
            account,
            transaction_time,
            trades,
            orders,
            position,
            positions,
        })),
        FastObjectScan::NonObjectValid => Ok(None),
        FastObjectScan::Malformed => Err(()),
    }
}

/// Classify a Lighter private WS frame on the single-pass zero-DOM fast path.
pub fn classify_lighter_private_frame(raw: &str) -> LighterPrivateFastClass {
    let env = match scan_lighter_private_envelope(raw) {
        Ok(Some(env)) => env,
        Ok(None) => return LighterPrivateFastClass::NonObject,
        Err(()) => return LighterPrivateFastClass::Malformed,
    };
    let msg_type = env.msg_type_cow();
    if msg_type == "ping" {
        return LighterPrivateFastClass::SendPong;
    }
    if matches!(msg_type.as_ref(), "connected" | "pong" | "heartbeat") {
        return LighterPrivateFastClass::Keepalive;
    }
    if msg_type == "error" || env.has_non_null_error() {
        return LighterPrivateFastClass::Stateful;
    }
    match env.channel_cow() {
        Some(ch) if ChannelKind::parse(msg_type.as_ref(), ch.as_ref()).is_some() => {
            LighterPrivateFastClass::Stateful
        }
        _ => LighterPrivateFastClass::UnknownOrUnsubscribed,
    }
}

fn finalize_orders(
    mut orders: Vec<LighterWsOrder>,
    expected_account_index: i64,
) -> Result<Vec<LighterWsOrder>> {
    for order in &mut orders {
        if order.order_id.is_empty() {
            order.order_id = order.order_index.to_string();
        }
    }
    validate_orders_account(&orders, expected_account_index)?;
    Ok(orders)
}

pub(super) fn parse_orders_raw(
    raw: Option<&str>,
    expected_account_index: i64,
) -> Result<Vec<LighterWsOrder>> {
    let Some(s) = raw.filter(|s| !is_json_null(s)) else {
        return Ok(Vec::new());
    };
    let orders = if starts_with_arr(s) {
        serde_json::from_str::<Vec<LighterWsOrder>>(s).context("invalid Lighter WS orders array")?
    } else if starts_with_obj(s) {
        if pick_fields(s, ["order_index"])
            .ok()
            .is_some_and(|[idx]| idx.is_some())
        {
            vec![
                serde_json::from_str::<LighterWsOrder>(s)
                    .context("invalid Lighter WS single order object")?,
            ]
        } else {
            let map: BTreeMap<String, Vec<LighterWsOrder>> =
                serde_json::from_str(s).context("invalid Lighter WS orders map")?;
            map.into_values().flatten().collect()
        }
    } else {
        bail!("unexpected Lighter WS orders payload shape");
    };
    finalize_orders(orders, expected_account_index)
}

pub(super) fn parse_trades_raw(raw: Option<&str>) -> Result<Vec<LighterWsFill>> {
    let Some(s) = raw.filter(|s| !is_json_null(s)) else {
        return Ok(Vec::new());
    };
    if starts_with_arr(s) {
        serde_json::from_str::<Vec<LighterWsFill>>(s).context("invalid Lighter WS trades array")
    } else if starts_with_obj(s)
        && pick_fields(s, ["trade_id"])
            .ok()
            .is_some_and(|[tid]| tid.is_none())
    {
        let map: BTreeMap<String, Vec<LighterWsFill>> =
            serde_json::from_str(s).context("invalid Lighter WS trades map")?;
        Ok(map.into_values().flatten().collect())
    } else {
        Ok(vec![
            serde_json::from_str::<LighterWsFill>(s)
                .context("invalid Lighter WS single trade object")?,
        ])
    }
}

pub(super) fn parse_positions_raw(raw: &str) -> Result<Vec<LighterWsPosition>> {
    if is_json_null(raw) {
        return Ok(Vec::new());
    }
    if starts_with_arr(raw) {
        let items: Vec<LighterWsPositionWire> =
            serde_json::from_str(raw).context("invalid Lighter WS positions array")?;
        return items
            .into_iter()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    if starts_with_obj(raw) {
        if pick_fields(raw, ["market_id"])
            .ok()
            .is_some_and(|[mkt]| mkt.is_some())
        {
            let single: LighterWsPositionWire =
                serde_json::from_str(raw).context("invalid Lighter WS single position")?;
            return Ok(vec![single.into_position()?]);
        }
        let map: BTreeMap<String, LighterWsPositionWire> =
            serde_json::from_str(raw).context("invalid Lighter WS positions map")?;
        return map
            .into_values()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    bail!("unexpected Lighter WS positions payload shape")
}

/// Parse Lighter `orders` field supporting flat array (`[...]`), market-keyed map
/// (`{"0": [...], "15": [...]}`), or single object (`{...}`) without cloning the `Value`.
pub fn parse_orders_field(
    val: Option<&serde_json::Value>,
    expected_account_index: i64,
) -> Result<Vec<LighterWsOrder>> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let orders = if v.is_array() {
        Vec::<LighterWsOrder>::deserialize(v).context("invalid Lighter WS orders array")?
    } else if let Some(obj) = v.as_object() {
        if obj.contains_key("order_index") {
            vec![LighterWsOrder::deserialize(v).context("invalid Lighter WS single order object")?]
        } else {
            let map = BTreeMap::<String, Vec<LighterWsOrder>>::deserialize(v)
                .context("invalid Lighter WS orders map")?;
            map.into_values().flatten().collect()
        }
    } else {
        bail!("unexpected Lighter WS orders payload shape");
    };
    finalize_orders(orders, expected_account_index)
}

/// Parse Lighter `trades` (array, single object, or market-keyed map) into typed
/// [`LighterWsFill`] structs without cloning the `Value`.
pub fn parse_trades_field(val: Option<&serde_json::Value>) -> Result<Vec<LighterWsFill>> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    if v.is_array() {
        Vec::<LighterWsFill>::deserialize(v).context("invalid Lighter WS trades array")
    } else if v
        .as_object()
        .is_some_and(|obj| !obj.contains_key("trade_id"))
    {
        let map = BTreeMap::<String, Vec<LighterWsFill>>::deserialize(v)
            .context("invalid Lighter WS trades map")?;
        Ok(map.into_values().flatten().collect())
    } else {
        Ok(vec![
            LighterWsFill::deserialize(v).context("invalid Lighter WS single trade object")?,
        ])
    }
}

/// Parse Lighter `position` / `positions` payload supporting single object, array,
/// or market-keyed map (`{"0": {...}, "15": {...}}`) without cloning the `Value`.
pub fn parse_positions_value(val: &serde_json::Value) -> Result<Vec<LighterWsPosition>> {
    if val.is_null() {
        return Ok(Vec::new());
    }
    if val.is_array() {
        let items = Vec::<LighterWsPositionWire>::deserialize(val)
            .context("invalid Lighter WS positions array")?;
        return items
            .into_iter()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    if let Some(obj) = val.as_object() {
        if obj.contains_key("market_id") {
            let single = LighterWsPositionWire::deserialize(val)
                .context("invalid Lighter WS single position")?;
            return Ok(vec![single.into_position()?]);
        }
        let map = BTreeMap::<String, LighterWsPositionWire>::deserialize(val)
            .context("invalid Lighter WS positions map")?;
        return map
            .into_values()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    bail!("unexpected Lighter WS positions payload shape")
}
