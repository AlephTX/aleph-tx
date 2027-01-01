//! Zero-DOM frame scanning and payload helpers for [`super::HyperliquidPrivateWs`].
//!
//! Uses [`crate::exchanges::ws_json_fast`] so keepalives (`pong`), unknown channels,
//! and `subscriptionResponse` acknowledgements execute with zero heap allocations,
//! while `orderUpdates` and `userFills` deserialize directly from borrowed JSON slices.

use super::{HyperliquidPrivateChannel, HyperliquidPrivateWsConfig, LocatedOrder, UserFill};
use crate::exchanges::ws_json_fast::{
    FastObjectScan, ZeroCopyCowStr, parse_bool, parse_cow_str, pick_fields, scan_top_level_fields,
    starts_with_arr, starts_with_obj,
};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::borrow::Cow;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserFillsPayload<'a> {
    #[serde(default)]
    is_snapshot: Option<bool>,
    #[serde(default, borrow)]
    user: Option<ZeroCopyCowStr<'a>>,
    fills: Vec<UserFill>,
}

/// Zero-DOM classification of a Hyperliquid private WS text frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HyperliquidPrivateFastClass {
    Keepalive,
    SubscriptionAck(HyperliquidPrivateChannel),
    NonObject,
    Stateful,
    Malformed,
}

pub(super) fn subscription_ack_channel_raw(
    data_raw: Option<&str>,
    cfg: &HyperliquidPrivateWsConfig,
) -> Option<HyperliquidPrivateChannel> {
    let data = data_raw?;
    let [f_method, f_sub] = pick_fields(data, ["method", "subscription"]).ok()?;
    if f_method
        .and_then(parse_cow_str)
        .is_some_and(|m| m != "subscribe")
    {
        return None;
    }
    let sub = f_sub?;
    let [f_user, f_type] = pick_fields(sub, ["user", "type"]).ok()?;
    if f_user
        .and_then(parse_cow_str)
        .is_some_and(|u| !u.eq_ignore_ascii_case(&cfg.user))
    {
        return None;
    }
    let channel = match f_type.and_then(parse_cow_str)?.as_ref() {
        "orderUpdates" => HyperliquidPrivateChannel::OrderUpdates,
        "userFills" => HyperliquidPrivateChannel::UserFills,
        _ => return None,
    };
    cfg.channels.contains(&channel).then_some(channel)
}

/// Classify a Hyperliquid private WS frame on the single-pass zero-DOM fast path.
pub fn classify_hyperliquid_private_frame(
    raw: &str,
    cfg: &HyperliquidPrivateWsConfig,
) -> HyperliquidPrivateFastClass {
    let [f_channel, _, f_data] = match scan_top_level_fields(raw, ["channel", "isSnapshot", "data"])
    {
        FastObjectScan::Fields(fields) => fields,
        FastObjectScan::NonObjectValid => return HyperliquidPrivateFastClass::NonObject,
        FastObjectScan::Malformed => return HyperliquidPrivateFastClass::Malformed,
    };
    let channel = f_channel
        .and_then(parse_cow_str)
        .unwrap_or(Cow::Borrowed(""));
    match channel.as_ref() {
        "subscriptionResponse" => subscription_ack_channel_raw(f_data, cfg).map_or(
            HyperliquidPrivateFastClass::Keepalive,
            HyperliquidPrivateFastClass::SubscriptionAck,
        ),
        "error" | "orderUpdates" | "userFills" => HyperliquidPrivateFastClass::Stateful,
        _ => HyperliquidPrivateFastClass::Keepalive,
    }
}

pub(super) fn parse_error_reason(data_raw: Option<&str>) -> String {
    data_raw
        .and_then(|d| {
            parse_cow_str(d).or_else(|| {
                pick_fields(d, ["message"])
                    .ok()
                    .and_then(|[m]| m)
                    .and_then(parse_cow_str)
            })
        })
        .map_or_else(|| "Hyperliquid WS error frame".to_owned(), Cow::into_owned)
}

pub(super) fn parse_order_updates_raw(
    top_snapshot: Option<bool>,
    data_raw: Option<&str>,
) -> Result<(bool, Vec<LocatedOrder>)> {
    let data = data_raw.ok_or_else(|| anyhow!("missing orderUpdates data"))?;
    if starts_with_arr(data) {
        let parsed: Vec<LocatedOrder> =
            serde_json::from_str(data).context("invalid orderUpdates array")?;
        Ok((top_snapshot.unwrap_or(false), parsed))
    } else if starts_with_obj(data) {
        let [data_snap, raw_orders] = pick_fields(data, ["isSnapshot", "orders"])
            .map_err(|()| anyhow!("invalid orderUpdates object"))?;
        let raw_orders =
            raw_orders.ok_or_else(|| anyhow!("missing orders in orderUpdates object"))?;
        let parsed: Vec<LocatedOrder> =
            serde_json::from_str(raw_orders).context("invalid orderUpdates orders list")?;
        Ok((
            top_snapshot
                .or_else(|| data_snap.and_then(parse_bool))
                .unwrap_or(false),
            parsed,
        ))
    } else {
        anyhow::bail!("unexpected orderUpdates data shape");
    }
}

pub(super) fn parse_user_fills_raw(
    top_snapshot: Option<bool>,
    data_raw: Option<&str>,
    expected_user: &str,
) -> Result<(bool, Vec<UserFill>)> {
    let data = data_raw.ok_or_else(|| anyhow!("missing userFills data"))?;
    if starts_with_arr(data) {
        let parsed: Vec<UserFill> =
            serde_json::from_str(data).context("invalid userFills array")?;
        Ok((top_snapshot.unwrap_or(false), parsed))
    } else {
        let parsed: UserFillsPayload<'_> =
            serde_json::from_str(data).context("invalid userFills payload")?;
        if let Some(user) = &parsed.user {
            ensure!(
                user.0.eq_ignore_ascii_case(expected_user),
                "Hyperliquid userFills user mismatch"
            );
        }
        Ok((
            top_snapshot.or(parsed.is_snapshot).unwrap_or(false),
            parsed.fills,
        ))
    }
}
