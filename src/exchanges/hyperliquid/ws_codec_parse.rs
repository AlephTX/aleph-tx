//! Single-pass Hyperliquid WebSocket `post` frame classifier and zero-copy action payload slicer.
//!
//! Avoids double `serde_json::from_str` parsing and `serde_json::Value::to_string()` re-serialization
//! on the execution ack hot path while preserving last-wins duplicate-key semantics and exact
//! `PostOutcome` classification parity with the reference DOM classifier.

use super::RequestShape;
use crate::exchanges::ws_json_fast::{
    FastObjectScan, JSON_WS, JsonScanError, parse_cow_str, parse_u64, pick_fields,
    scan_top_level_fields, starts_with_arr, starts_with_obj, visit_array_raw,
};
use crate::transport::{
    RejectEffect,
    http_rest::RateLimitReason,
    ws_exec::{PostOutcome, WsRpcReply},
};
use std::borrow::Cow;

const HL_RATE_LIMIT_PREFIXES: [&str; 2] = ["too many requests", "too many cumulative requests"];

/// Result of single-pass Hyperliquid WS frame classification.
///
/// For `channel == "post"` with `data.response.type == "action"`, a valid `u64` `data.id`, and a
/// present `data.response.payload`, `action_payload` borrows the exact wire JSON slice directly
/// from `frame_text` with zero re-serialization or intermediate allocation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ObservedWsReply<'a> {
    pub reply: WsRpcReply,
    pub action_payload: Option<(u64, &'a str)>,
}

/// Parse the leading 3-digit HTTP status of an error string such as `"429 Too Many Requests"`.
pub(crate) fn leading_http_status(message: &str) -> Option<u16> {
    let token = message
        .trim_start()
        .split(|c: char| c.is_ascii_whitespace() || c == ':')
        .next()?;
    if token.len() != 3 || !token.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    token.parse().ok().filter(|s| (100..600).contains(s))
}

/// A rate limit is recognised only by a leading HTTP `429` status or a message that opens
/// with one of [`HL_RATE_LIMIT_PREFIXES`]. Substrings are never trusted.
pub(crate) fn is_rate_limit_message(msg: &str) -> bool {
    if leading_http_status(msg) == Some(429) {
        return true;
    }
    let trimmed = msg.trim_start();
    HL_RATE_LIMIT_PREFIXES.iter().any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

fn rate_limited(message: String) -> PostOutcome {
    PostOutcome::RateLimited429 {
        reason: RateLimitReason::Ip,
        retry_after_ms: 1_000,
        message,
    }
}

fn is_definite_refusal(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 499
}

/// Single-pass Hyperliquid WS frame classifier (`channel == "post"` or `"error"`).
pub(super) fn classify_frame_observed<'a>(
    raw: &'a str,
    shape_of: impl FnOnce(u64) -> Option<RequestShape>,
) -> ObservedWsReply<'a> {
    let [channel_raw, data_raw] = match scan_top_level_fields(raw, ["channel", "data"]) {
        FastObjectScan::Malformed => return malformed_reply(),
        FastObjectScan::NonObjectValid => {
            return ObservedWsReply {
                reply: WsRpcReply::NonRpcFrame,
                action_payload: None,
            };
        }
        FastObjectScan::Fields(fields) => fields,
    };

    match channel_raw.and_then(parse_cow_str).as_deref() {
        Some("post") => {}
        Some("error") => {
            let data_val = data_raw.and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok());
            let id = data_val
                .as_ref()
                .and_then(|d| d.get("id"))
                .and_then(|v| v.as_u64());
            let message = data_val
                .as_ref()
                .and_then(extract_message)
                .unwrap_or_else(|| "Hyperliquid WS error frame".to_owned());
            return ObservedWsReply {
                reply: WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::Uncertain {
                        status: leading_http_status(&message),
                        message,
                    },
                },
                action_payload: None,
            };
        }
        _ => {
            return ObservedWsReply {
                reply: WsRpcReply::NonRpcFrame,
                action_payload: None,
            };
        }
    }

    let [id_raw, response_raw] = data_raw
        .filter(|d| starts_with_obj(d))
        .and_then(|d| pick_fields(d, ["id", "response"]).ok())
        .unwrap_or([None, None]);
    let id = id_raw.and_then(parse_u64);
    let shape = id.and_then(shape_of);
    let Some(response_raw) = response_raw else {
        return ObservedWsReply {
            reply: WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Uncertain {
                    status: None,
                    message: "Hyperliquid post reply without data.response".to_owned(),
                },
            },
            action_payload: None,
        };
    };

    let [kind_raw, payload_raw] = if starts_with_obj(response_raw) {
        pick_fields(response_raw, ["type", "payload"]).unwrap_or([None, None])
    } else {
        [None, None]
    };
    let kind = kind_raw.and_then(parse_cow_str);

    let (outcome, action_payload) = match kind.as_deref() {
        Some("action") => {
            let captured = id.zip(payload_raw);
            let outcome = match payload_raw {
                Some(p) => classify_action_payload_raw(p, shape),
                None => classify_action_payload_value(&serde_json::Value::Null, shape),
            };
            (outcome, captured)
        }
        Some("error") => {
            let val = payload_raw
                .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
                .unwrap_or(serde_json::Value::Null);
            (classify_error_payload(&val), None)
        }
        other => (
            PostOutcome::Uncertain {
                status: None,
                message: format!("unexpected Hyperliquid post response type {other:?}"),
            },
            None,
        ),
    };

    ObservedWsReply {
        reply: WsRpcReply::Outcome { id, outcome },
        action_payload,
    }
}

fn malformed_reply<'a>() -> ObservedWsReply<'a> {
    ObservedWsReply {
        reply: WsRpcReply::Outcome {
            id: None,
            outcome: PostOutcome::Uncertain {
                status: None,
                message: "malformed JSON WS frame".to_owned(),
            },
        },
        action_payload: None,
    }
}

fn classify_action_payload_raw(payload_raw: &str, shape: Option<RequestShape>) -> PostOutcome {
    if starts_with_obj(payload_raw)
        && let Some(fast) = try_classify_fast_ok_action(payload_raw, shape)
    {
        return fast;
    }
    let val =
        serde_json::from_str::<serde_json::Value>(payload_raw).unwrap_or(serde_json::Value::Null);
    classify_action_payload_value(&val, shape)
}

enum FastItemStatus<'a> {
    Accepted {
        label: &'static str,
        oid: Option<u64>,
    },
    Error(Cow<'a, str>),
    Unrecognized(&'a str),
}

fn parse_oid_object(raw: &str) -> Option<u64> {
    if !starts_with_obj(raw) {
        return None;
    }
    let [oid_raw] = pick_fields(raw, ["oid"]).ok()?;
    parse_u64(oid_raw?)
}

fn parse_fast_item_status<'a>(raw: &'a str) -> FastItemStatus<'a> {
    let text = raw.trim_start_matches(JSON_WS);
    if text.starts_with('"') {
        return match parse_cow_str(text) {
            Some(s) if s == "success" => FastItemStatus::Accepted {
                label: "success",
                oid: None,
            },
            _ => FastItemStatus::Unrecognized(raw),
        };
    }
    if !text.starts_with('{') {
        return FastItemStatus::Unrecognized(raw);
    }
    let Ok([err_raw, resting_raw, filled_raw]) = pick_fields(text, ["error", "resting", "filled"])
    else {
        return FastItemStatus::Unrecognized(raw);
    };
    if let Some(err) = err_raw.and_then(parse_cow_str) {
        return FastItemStatus::Error(err);
    }
    if let Some(oid) = resting_raw.and_then(parse_oid_object) {
        return FastItemStatus::Accepted {
            label: "resting",
            oid: Some(oid),
        };
    }
    if let Some(oid) = filled_raw.and_then(parse_oid_object) {
        return FastItemStatus::Accepted {
            label: "filled",
            oid: Some(oid),
        };
    }
    FastItemStatus::Unrecognized(raw)
}

struct StatusesSummary<'a> {
    count: usize,
    first: Option<FastItemStatus<'a>>,
    accepted: usize,
    refused: usize,
    unrecognized: usize,
    common_label: Option<&'static str>,
    labels_differ: bool,
    first_error: Option<Cow<'a, str>>,
}

fn summarize_statuses_array<'a>(raw: &'a str) -> Result<StatusesSummary<'a>, JsonScanError> {
    let mut s = StatusesSummary {
        count: 0,
        first: None,
        accepted: 0,
        refused: 0,
        unrecognized: 0,
        common_label: None,
        labels_differ: false,
        first_error: None,
    };
    visit_array_raw(raw, |elem| {
        let parsed = parse_fast_item_status(elem);
        match &parsed {
            FastItemStatus::Accepted { label, .. } => {
                s.accepted += 1;
                match s.common_label {
                    None => s.common_label = Some(*label),
                    Some(prev) if prev != *label => s.labels_differ = true,
                    Some(_) => {}
                }
            }
            FastItemStatus::Error(err) => {
                s.refused += 1;
                if s.first_error.is_none() {
                    s.first_error = Some(err.clone());
                }
            }
            FastItemStatus::Unrecognized(_) => s.unrecognized += 1,
        }
        if s.count == 0 {
            s.first = Some(parsed);
        }
        s.count += 1;
    })?;
    Ok(s)
}

fn is_transmission_raw(err_type: Option<&str>, code: Option<&str>) -> bool {
    err_type
        .and_then(parse_cow_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("Transmission"))
        || code.and_then(parse_cow_str).as_deref() == Some("OrderTransmissionFailed")
}

fn try_classify_fast_ok_action(
    payload_str: &str,
    shape: Option<RequestShape>,
) -> Option<PostOutcome> {
    let [status_raw, response_raw, err_type_raw, code_raw] =
        pick_fields(payload_str, ["status", "response", "errorType", "code"]).ok()?;
    if is_transmission_raw(err_type_raw, code_raw) {
        return None;
    }
    if status_raw.and_then(parse_cow_str).as_deref() != Some("ok") {
        return None;
    }
    Some(classify_ok_response_raw(response_raw, shape))
}

fn classify_ok_response_raw(
    response_raw: Option<&str>,
    shape: Option<RequestShape>,
) -> PostOutcome {
    let statuses_raw = response_raw
        .filter(|r| starts_with_obj(r))
        .and_then(|r| pick_fields(r, ["data"]).ok())
        .and_then(|[d]| d)
        .filter(|d| starts_with_obj(d))
        .and_then(|d| pick_fields(d, ["statuses"]).ok())
        .and_then(|[s]| s)
        .filter(|s| starts_with_arr(s));

    let Some(statuses_raw) = statuses_raw else {
        if let Some(shape) = shape.filter(|s| s.kind.expects_statuses()) {
            return PostOutcome::Uncertain {
                status: Some(200),
                message: format!(
                    "Hyperliquid ok reply without statuses for a {:?} action",
                    shape.kind
                ),
            };
        }
        return PostOutcome::Confirmed200 {
            order_id: None,
            client_id: None,
            status: "ok".to_owned(),
        };
    };

    let Ok(summary) = summarize_statuses_array(statuses_raw) else {
        return PostOutcome::Uncertain {
            status: Some(200),
            message: "malformed Hyperliquid statuses array".to_owned(),
        };
    };
    let expected = shape.map_or(summary.count, |s| s.items);
    if summary.count == 0 || summary.count != expected {
        return PostOutcome::Uncertain {
            status: Some(200),
            message: format!(
                "Hyperliquid statuses count {} does not match {expected} request items",
                summary.count
            ),
        };
    }
    if summary.count == 1
        && let Some(item) = summary.first
    {
        return match item {
            FastItemStatus::Accepted { label, oid } => PostOutcome::Confirmed200 {
                order_id: oid.map(|o| o.to_string()),
                client_id: None,
                status: label.to_owned(),
            },
            FastItemStatus::Error(err) if is_rate_limit_message(&err) => {
                rate_limited(err.into_owned())
            }
            FastItemStatus::Error(err) => PostOutcome::Rejected {
                status: Some(200),
                code: Some("ACTION_STATUS_ERROR".to_owned()),
                message: err.into_owned(),
                effect: shape.map_or(RejectEffect::Unknown, |s| s.kind.item_error_effect()),
            },
            FastItemStatus::Unrecognized(raw_item) => {
                let formatted = serde_json::from_str::<serde_json::Value>(raw_item)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| raw_item.to_owned());
                PostOutcome::Uncertain {
                    status: Some(200),
                    message: format!("unrecognized Hyperliquid status entry: {formatted}"),
                }
            }
        };
    }
    if summary.accepted == summary.count {
        let status = if summary.labels_differ {
            "ok"
        } else {
            summary.common_label.unwrap_or("ok")
        };
        return PostOutcome::Confirmed200 {
            order_id: None,
            client_id: None,
            status: status.to_owned(),
        };
    }
    PostOutcome::Uncertain {
        status: Some(200),
        message: format!(
            "Hyperliquid batch of {}: {} accepted, {} refused, {} unrecognized; reconcile each item (first error: {})",
            summary.count,
            summary.accepted,
            summary.refused,
            summary.unrecognized,
            summary.first_error.as_deref().unwrap_or("none")
        ),
    }
}

/// Fallback DOM classifier for non-ok / error / transmission-failure action payloads.
fn classify_action_payload_value(
    payload: &serde_json::Value,
    shape: Option<RequestShape>,
) -> PostOutcome {
    if has_structured_transmission_failure(payload) {
        return PostOutcome::TransmissionFailed {
            message: extract_message(payload)
                .unwrap_or_else(|| "OrderTransmissionFailed".to_owned()),
        };
    }
    match payload.get("status").and_then(|v| v.as_str()) {
        Some("ok") => {
            let raw = serde_json::to_string(payload).unwrap_or_default();
            let resp = pick_fields(&raw, ["response"]).ok().and_then(|[r]| r);
            classify_ok_response_raw(resp, shape)
        }
        Some("err" | "error") => {
            let message = payload
                .get("response")
                .and_then(extract_message)
                .or_else(|| extract_message(payload))
                .unwrap_or_else(|| "Hyperliquid action error".to_owned());
            if is_rate_limit_message(&message) {
                return rate_limited(message);
            }
            PostOutcome::Rejected {
                status: None,
                code: None,
                message,
                effect: shape.map_or(RejectEffect::Unknown, |s| s.kind.action_refusal_effect()),
            }
        }
        _ => {
            let status = extract_http_status(payload);
            let message = extract_message(payload)
                .unwrap_or_else(|| "unrecognized Hyperliquid WS post response".to_owned());
            if status == Some(429) {
                return rate_limited(message);
            }
            PostOutcome::Uncertain { status, message }
        }
    }
}

fn classify_error_payload(payload: &serde_json::Value) -> PostOutcome {
    if has_structured_transmission_failure(payload) {
        return PostOutcome::TransmissionFailed {
            message: extract_message(payload)
                .unwrap_or_else(|| "OrderTransmissionFailed".to_owned()),
        };
    }
    let message = extract_message(payload).unwrap_or_else(|| payload.to_string());
    let status = extract_http_status(payload).or_else(|| leading_http_status(&message));
    match status {
        Some(429) => rate_limited(message),
        Some(s) if is_definite_refusal(s) => PostOutcome::Rejected {
            status: Some(s),
            code: None,
            message,
            effect: RejectEffect::OriginalSurvives,
        },
        _ => PostOutcome::Uncertain { status, message },
    }
}

fn extract_http_status(val: &serde_json::Value) -> Option<u16> {
    val.get("httpStatus")
        .and_then(|v| v.as_u64())
        .or_else(|| val.get("status").and_then(|v| v.as_u64()))
        .and_then(|s| u16::try_from(s).ok())
}

fn extract_message(val: &serde_json::Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return Some(s.to_owned());
    }
    for key in ["message", "error", "response", "reason"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            return Some(s.to_owned());
        }
    }
    None
}

fn has_structured_transmission_failure(val: &serde_json::Value) -> bool {
    val.get("errorType")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("Transmission"))
        || val.get("code").and_then(|v| v.as_str()) == Some("OrderTransmissionFailed")
}

#[cfg(test)]
#[path = "ws_codec_parse_tests.rs"]
mod differential_tests;
