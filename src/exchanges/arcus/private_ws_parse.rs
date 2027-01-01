//! Zero-DOM frame scanning and payload parsers for [`super::ArcusPrivateWs`].
//!
//! Uses [`crate::exchanges::ws_json_fast`] so keepalives, heartbeats, degraded notices,
//! and unknown channels execute with zero heap allocations, while active `orders`,
//! `userFills`, `positions`, and `account` frames deserialize directly from borrowed
//! JSON sub-slices without constructing or cloning `serde_json::Value` trees.

use super::{
    ArcusWsAccountSnapshot, ArcusWsFill, ArcusWsOrder, PrivateChannel,
    deserialize_decimal_flexible, deserialize_opt_u64_flexible,
};
use crate::exchanges::ws_json_fast::{
    FastObjectScan, is_json_null, parse_bool, parse_cow_str, parse_u64, pick_fields,
    scan_top_level_fields, starts_with_arr, starts_with_obj,
};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::borrow::Cow;

const ARCUS_TOP_KEYS: [&str; 15] = [
    "type",
    "isSnapshot",
    "contents",
    "channel",
    "reason",
    "retryAfterMs",
    "method",
    "id",
    "result",
    "data",
    "response",
    "message",
    "error",
    "sequenceNumber",
    "accountIndex",
];

/// Zero-DOM classification of an Arcus private WS text frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArcusPrivateFastClass {
    Keepalive,
    Degraded,
    UnknownChannel,
    NonObject,
    Stateful,
    Malformed,
}

pub(super) struct ArcusPrivateEnvelope<'a> {
    pub(super) msg_type: Option<&'a str>,
    pub(super) is_snapshot: Option<&'a str>,
    pub(super) contents: Option<&'a str>,
    pub(super) channel: Option<&'a str>,
    pub(super) reason: Option<&'a str>,
    pub(super) retry_after_ms: Option<&'a str>,
    pub(super) method: Option<&'a str>,
    pub(super) id: Option<&'a str>,
    pub(super) result: Option<&'a str>,
    pub(super) data: Option<&'a str>,
    pub(super) response: Option<&'a str>,
    pub(super) message: Option<&'a str>,
    pub(super) error: Option<&'a str>,
    pub(super) sequence_number: Option<&'a str>,
    pub(super) account_index: Option<&'a str>,
}

impl<'a> ArcusPrivateEnvelope<'a> {
    #[inline]
    pub(super) fn msg_type_cow(&self) -> Cow<'a, str> {
        self.msg_type
            .and_then(parse_cow_str)
            .unwrap_or(Cow::Borrowed(""))
    }

    #[inline]
    pub(super) fn channel_cow(&self) -> Option<Cow<'a, str>> {
        self.channel.and_then(parse_cow_str)
    }

    #[inline]
    pub(super) fn rpc_id(&self) -> Option<u64> {
        self.id.and_then(parse_u64)
    }

    #[inline]
    pub(super) fn method_cow(&self) -> Cow<'a, str> {
        self.method
            .and_then(parse_cow_str)
            .unwrap_or(Cow::Borrowed(""))
    }

    #[inline]
    pub(super) fn rpc_body_has_open_orders(&self, raw: &'a str) -> bool {
        let body = self
            .result
            .or(self.data)
            .or(self.response)
            .or(self.contents)
            .unwrap_or(raw);
        starts_with_obj(body)
            && pick_fields(body, ["openOrders"])
                .ok()
                .is_some_and(|[open]| open.is_some())
    }

    #[inline]
    pub(super) fn error_message(&self) -> Cow<'a, str> {
        let err_raw = self.message.or_else(|| {
            self.error.map(|e| {
                pick_fields(e, ["message"])
                    .ok()
                    .and_then(|[m]| m)
                    .unwrap_or(e)
            })
        });
        err_raw
            .and_then(parse_cow_str)
            .unwrap_or(Cow::Borrowed("private WS error"))
    }
}

pub(super) fn scan_arcus_private_envelope<'a>(
    raw: &'a str,
) -> std::result::Result<Option<ArcusPrivateEnvelope<'a>>, ()> {
    match scan_top_level_fields(raw, ARCUS_TOP_KEYS) {
        FastObjectScan::Fields(
            [
                msg_type,
                is_snapshot,
                contents,
                channel,
                reason,
                retry_after_ms,
                method,
                id,
                result,
                data,
                response,
                message,
                error,
                sequence_number,
                account_index,
            ],
        ) => Ok(Some(ArcusPrivateEnvelope {
            msg_type,
            is_snapshot,
            contents,
            channel,
            reason,
            retry_after_ms,
            method,
            id,
            result,
            data,
            response,
            message,
            error,
            sequence_number,
            account_index,
        })),
        FastObjectScan::NonObjectValid => Ok(None),
        FastObjectScan::Malformed => Err(()),
    }
}

/// Classify an Arcus private WS frame on the single-pass zero-DOM fast path.
pub fn classify_arcus_private_frame(raw: &str) -> ArcusPrivateFastClass {
    let env = match scan_arcus_private_envelope(raw) {
        Ok(Some(env)) => env,
        Ok(None) => return ArcusPrivateFastClass::NonObject,
        Err(()) => return ArcusPrivateFastClass::Malformed,
    };
    let msg_type = env.msg_type_cow();
    if matches!(
        msg_type.as_ref(),
        "connected" | "pong" | "ping" | "heartbeat" | "unsubscribed"
    ) {
        return ArcusPrivateFastClass::Keepalive;
    }
    if msg_type == "degraded" {
        return ArcusPrivateFastClass::Degraded;
    }
    if msg_type == "get" || msg_type == "error" || env.rpc_id().is_some() {
        return ArcusPrivateFastClass::Stateful;
    }
    match env.channel_cow() {
        Some(ch) if PrivateChannel::parse(ch.as_ref()).is_some() => ArcusPrivateFastClass::Stateful,
        _ => ArcusPrivateFastClass::UnknownChannel,
    }
}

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

/// Parse an `orders` snapshot keeping `openOrders` and `recentClosedOrders` strictly separate
/// without cloning the `serde_json::Value` DOM.
pub fn parse_orders_snapshot(
    contents: &serde_json::Value,
) -> Result<(Vec<ArcusWsOrder>, Vec<ArcusWsOrder>, Option<u64>)> {
    let parsed = OrdersSnapshotWire::deserialize(contents).context("invalid orders snapshot")?;
    Ok((
        parsed.open_orders,
        parsed.recent_closed_orders,
        parsed.sequence_number,
    ))
}

pub(super) fn parse_orders_snapshot_raw(
    contents_raw: &str,
) -> Result<(Vec<ArcusWsOrder>, Vec<ArcusWsOrder>, Option<u64>)> {
    let parsed: OrdersSnapshotWire =
        serde_json::from_str(contents_raw).context("invalid orders snapshot")?;
    Ok((
        parsed.open_orders,
        parsed.recent_closed_orders,
        parsed.sequence_number,
    ))
}

pub(super) fn parse_orders_delta_raw(contents_raw: &str) -> Result<Vec<ArcusWsOrder>> {
    if starts_with_arr(contents_raw) {
        return Ok(serde_json::from_str(contents_raw)?);
    }
    if starts_with_obj(contents_raw)
        && let Ok([f_orders, f_ou, f_upd, f_data, f_order, f_oid]) = pick_fields(
            contents_raw,
            [
                "orders",
                "orderUpdates",
                "updates",
                "data",
                "order",
                "orderId",
            ],
        )
    {
        for opt in [f_orders, f_ou, f_upd, f_data] {
            if let Some(arr) = opt.filter(|s| starts_with_arr(s)) {
                return Ok(serde_json::from_str(arr)?);
            }
        }
        if let Some(obj) = f_order {
            return Ok(vec![serde_json::from_str(obj)?]);
        }
        if f_oid.is_none() {
            return Ok(Vec::new());
        }
    }
    Ok(vec![serde_json::from_str(contents_raw)?])
}

pub(super) fn parse_user_fills_raw(contents_raw: &str, is_sub: bool) -> Result<Vec<ArcusWsFill>> {
    if starts_with_arr(contents_raw) {
        return Ok(serde_json::from_str(contents_raw)?);
    }
    if starts_with_obj(contents_raw)
        && let Ok([f_fills, f_fill, f_tid, f_oid]) =
            pick_fields(contents_raw, ["fills", "fill", "tradeId", "orderId"])
    {
        if let Some(arr) = f_fills.filter(|s| starts_with_arr(s)) {
            return Ok(serde_json::from_str(arr)?);
        }
        if let Some(obj) = f_fill.filter(|s| !is_json_null(s)) {
            return Ok(vec![serde_json::from_str(obj)?]);
        }
        let no_id = f_tid.is_none() && f_oid.is_none();
        if is_sub && no_id && f_fills.is_none_or(is_json_null) {
            return Ok(Vec::new());
        }
    }
    Ok(vec![serde_json::from_str(contents_raw)?])
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountSnapshotEquityAliasWire {
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    account_index: Option<u8>,
    #[serde(rename = "equity", deserialize_with = "deserialize_decimal_flexible")]
    account_equity: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    free_collateral: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    net_quote_balance: Decimal,
    #[serde(
        default,
        alias = "sequenceNumber",
        deserialize_with = "deserialize_opt_u64_flexible"
    )]
    last_sequence_id: Option<u64>,
}

pub(super) fn parse_account_snapshot_raw(
    contents_raw: &str,
    has_account_equity: bool,
) -> Result<ArcusWsAccountSnapshot> {
    if has_account_equity {
        return serde_json::from_str(contents_raw).context("invalid Arcus account snapshot");
    }
    let wire: AccountSnapshotEquityAliasWire =
        serde_json::from_str(contents_raw).context("invalid Arcus account snapshot")?;
    Ok(ArcusWsAccountSnapshot {
        address: wire.address,
        account_index: wire.account_index,
        account_equity: wire.account_equity,
        free_collateral: wire.free_collateral,
        net_quote_balance: wire.net_quote_balance,
        last_sequence_id: wire.last_sequence_id,
    })
}

pub(super) fn extract_error_frame_tags<'a>(raw: &'a str) -> (Cow<'a, str>, Cow<'a, str>) {
    match scan_top_level_fields(raw, ["type", "channel"]) {
        FastObjectScan::Fields([t, c]) => (
            t.and_then(parse_cow_str)
                .unwrap_or(Cow::Borrowed("unknown")),
            c.and_then(parse_cow_str).unwrap_or(Cow::Borrowed("none")),
        ),
        FastObjectScan::NonObjectValid => (Cow::Borrowed("unknown"), Cow::Borrowed("none")),
        FastObjectScan::Malformed => (Cow::Borrowed("invalid_json"), Cow::Borrowed("unknown")),
    }
}

pub(super) struct ArcusContentsMeta<'a> {
    pub(super) is_snapshot: Option<bool>,
    pub(super) sequence_number: Option<u64>,
    pub(super) last_sequence_id: Option<u64>,
    pub(super) has_open_orders: bool,
    pub(super) has_recent_closed: bool,
    pub(super) no_activity: bool,
    pub(super) address: Option<Cow<'a, str>>,
    pub(super) account_index_raw: Option<&'a str>,
    pub(super) has_account_equity: bool,
    pub(super) has_equity: bool,
}

pub(super) fn scan_contents_meta<'a>(contents_raw: &'a str) -> ArcusContentsMeta<'a> {
    let [
        c_is_snap,
        c_seq,
        c_last_seq,
        c_open,
        c_closed,
        c_no_act,
        c_addr,
        c_acct_idx,
        c_acct_eq,
        c_eq,
    ] = if starts_with_obj(contents_raw) {
        pick_fields(
            contents_raw,
            [
                "isSnapshot",
                "sequenceNumber",
                "lastSequenceId",
                "openOrders",
                "recentClosedOrders",
                "noActivity",
                "address",
                "accountIndex",
                "accountEquity",
                "equity",
            ],
        )
        .unwrap_or([None; 10])
    } else {
        [None; 10]
    };
    ArcusContentsMeta {
        is_snapshot: c_is_snap.and_then(parse_bool),
        sequence_number: c_seq.and_then(parse_u64),
        last_sequence_id: c_last_seq.and_then(parse_u64),
        has_open_orders: c_open.is_some(),
        has_recent_closed: c_closed.is_some(),
        no_activity: c_no_act.and_then(parse_bool).unwrap_or(false),
        address: c_addr.and_then(parse_cow_str),
        account_index_raw: c_acct_idx,
        has_account_equity: c_acct_eq.is_some(),
        has_equity: c_eq.is_some(),
    }
}
