//! Single-pass Hyperliquid WebSocket `post` frame classifier and zero-copy action payload slicer.
//!
//! Avoids double `serde_json::from_str` parsing and `serde_json::Value::to_string()` re-serialization
//! on the execution ack hot path while preserving last-wins duplicate-key semantics and exact
//! `PostOutcome` classification parity with the reference DOM classifier.

use super::RequestShape;
use crate::transport::{
    RejectEffect,
    http_rest::RateLimitReason,
    ws_exec::{PostOutcome, WsRpcReply},
};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::fmt;

const JSON_WS: [char; 4] = [' ', '\t', '\n', '\r'];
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

fn starts_with_obj(raw: &str) -> bool {
    raw.trim_start_matches(JSON_WS).starts_with('{')
}

fn starts_with_arr(raw: &str) -> bool {
    raw.trim_start_matches(JSON_WS).starts_with('[')
}

fn parse_cow_str<'a>(raw: &'a RawValue) -> Option<Cow<'a, str>> {
    serde_json::from_str::<Cow<'a, str>>(raw.get()).ok()
}

fn parse_u64(raw: &RawValue) -> Option<u64> {
    serde_json::from_str::<u64>(raw.get()).ok()
}

fn deserialize_seeded<'de, S: DeserializeSeed<'de>>(
    raw: &'de str,
    seed: S,
) -> Result<S::Value, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw);
    let val = seed.deserialize(&mut de)?;
    de.end()?;
    Ok(val)
}

/// Extract up to `N` named top-level JSON object fields as borrowed `&RawValue`s in a single pass
/// using last-wins duplicate-key semantics matching `serde_json::Value`.
fn pick_fields<'de, const N: usize>(
    raw: &'de str,
    keys: [&'static str; N],
) -> Result<[Option<&'de RawValue>; N], serde_json::Error> {
    struct PickSeed<const N: usize>([&'static str; N]);
    impl<'de, const N: usize> DeserializeSeed<'de> for PickSeed<N> {
        type Value = [Option<&'de RawValue>; N];
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            struct V<const N: usize>([&'static str; N]);
            impl<'de, const N: usize> Visitor<'de> for V<N> {
                type Value = [Option<&'de RawValue>; N];
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("JSON object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = [None; N];
                    while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                        if let Some(idx) = self.0.iter().position(|&want| want == k.as_ref()) {
                            out[idx] = Some(map.next_value::<&'de RawValue>()?);
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(out)
                }
            }
            deserializer.deserialize_map(V(self.0))
        }
    }
    deserialize_seeded(raw, PickSeed(keys))
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        val = (val << 4) | u16::from(d);
    }
    Some(val)
}

/// Zero-allocation linear byte pre-check matching `serde_json::Value`'s container recursion
/// limit (`128` levels), IEEE-754 `f64` number range, and UTF-16 surrogate-pair / string-escape
/// checks that `serde_json`'s `IgnoredAny` and `&RawValue` intentionally skip.
///
/// Normal frames (numbers without `e`/`E` and length `<= 300`, shallow nesting, plain strings)
/// perform zero allocations and zero `serde_json::Number` parses.
fn within_serde_value_limits(raw: &str) -> bool {
    const MAX_CONTAINER_DEPTH: usize = 128;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'"' => {
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => {
                            if i + 1 >= bytes.len() {
                                return false;
                            }
                            match bytes[i + 1] {
                                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                                    i += 2;
                                }
                                b'u' => {
                                    let Some(u1) = bytes.get(i + 2..i + 6).and_then(parse_hex4)
                                    else {
                                        return false;
                                    };
                                    if (0xDC00..=0xDFFF).contains(&u1) {
                                        return false;
                                    }
                                    if (0xD800..=0xDBFF).contains(&u1) {
                                        if bytes.get(i + 6..i + 8) != Some(b"\\u") {
                                            return false;
                                        }
                                        let Some(u2) =
                                            bytes.get(i + 8..i + 12).and_then(parse_hex4)
                                        else {
                                            return false;
                                        };
                                        if !(0xDC00..=0xDFFF).contains(&u2) {
                                            return false;
                                        }
                                        i += 12;
                                    } else {
                                        i += 6;
                                    }
                                }
                                _ => return false,
                            }
                        }
                        b'"' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        c if c < 0x20 => return false,
                        _ => i += 1,
                    }
                }
                if !closed {
                    return false;
                }
            }
            b'{' | b'[' => {
                depth += 1;
                if depth >= MAX_CONTAINER_DEPTH {
                    return false;
                }
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                let mut has_exp = false;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'0'..=b'9' | b'.' | b'+' | b'-' => i += 1,
                        b'e' | b'E' => {
                            has_exp = true;
                            i += 1;
                        }
                        _ => break,
                    }
                }
                if (has_exp || (i - start) > 300)
                    && serde_json::from_str::<serde_json::Number>(&raw[start..i]).is_err()
                {
                    return false;
                }
            }
            _ => i += 1,
        }
    }
    true
}

/// Single-pass Hyperliquid WS frame classifier (`channel == "post"` or `"error"`).
pub(super) fn classify_frame_observed<'a>(
    raw: &'a str,
    shape_of: impl FnOnce(u64) -> Option<RequestShape>,
) -> ObservedWsReply<'a> {
    if !within_serde_value_limits(raw) {
        return malformed_reply();
    }
    if !starts_with_obj(raw) {
        return match serde_json::from_str::<IgnoredAny>(raw) {
            Ok(_) => ObservedWsReply {
                reply: WsRpcReply::NonRpcFrame,
                action_payload: None,
            },
            Err(_) => malformed_reply(),
        };
    }
    let Ok([channel_raw, data_raw]) = pick_fields(raw, ["channel", "data"]) else {
        return malformed_reply();
    };

    match channel_raw.and_then(parse_cow_str).as_deref() {
        Some("post") => {}
        Some("error") => {
            let data_val =
                data_raw.and_then(|d| serde_json::from_str::<serde_json::Value>(d.get()).ok());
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
        .filter(|d| starts_with_obj(d.get()))
        .and_then(|d| pick_fields(d.get(), ["id", "response"]).ok())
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

    let [kind_raw, payload_raw] = if starts_with_obj(response_raw.get()) {
        pick_fields(response_raw.get(), ["type", "payload"]).unwrap_or([None, None])
    } else {
        [None, None]
    };
    let kind = kind_raw.and_then(parse_cow_str);

    let (outcome, action_payload) = match kind.as_deref() {
        Some("action") => {
            let captured = id.zip(payload_raw.map(RawValue::get));
            let outcome = match payload_raw {
                Some(p) => classify_action_payload_raw(p, shape),
                None => classify_action_payload_value(&serde_json::Value::Null, shape),
            };
            (outcome, captured)
        }
        Some("error") => {
            let val = payload_raw
                .and_then(|p| serde_json::from_str::<serde_json::Value>(p.get()).ok())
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

fn classify_action_payload_raw(payload_raw: &RawValue, shape: Option<RequestShape>) -> PostOutcome {
    if starts_with_obj(payload_raw.get())
        && let Some(fast) = try_classify_fast_ok_action(payload_raw.get(), shape)
    {
        return fast;
    }
    let val = serde_json::from_str::<serde_json::Value>(payload_raw.get())
        .unwrap_or(serde_json::Value::Null);
    classify_action_payload_value(&val, shape)
}

enum FastItemStatus<'a> {
    Accepted {
        label: &'static str,
        oid: Option<u64>,
    },
    Error(Cow<'a, str>),
    Unrecognized(&'a RawValue),
}

fn parse_oid_object(raw: &RawValue) -> Option<u64> {
    if !starts_with_obj(raw.get()) {
        return None;
    }
    let [oid_raw] = pick_fields(raw.get(), ["oid"]).ok()?;
    parse_u64(oid_raw?)
}

fn parse_fast_item_status<'a>(raw: &'a RawValue) -> FastItemStatus<'a> {
    let text = raw.get().trim_start_matches(JSON_WS);
    if text.starts_with('"') {
        return match serde_json::from_str::<Cow<'a, str>>(text) {
            Ok(s) if s == "success" => FastItemStatus::Accepted {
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

struct StatusesSummarySeed;

impl<'de> DeserializeSeed<'de> for StatusesSummarySeed {
    type Value = StatusesSummary<'de>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = StatusesSummary<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("statuses array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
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
                while let Some(elem) = seq.next_element::<&'de RawValue>()? {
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
                }
                Ok(s)
            }
        }
        deserializer.deserialize_seq(V)
    }
}

fn is_transmission_raw(err_type: Option<&RawValue>, code: Option<&RawValue>) -> bool {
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
    response_raw: Option<&RawValue>,
    shape: Option<RequestShape>,
) -> PostOutcome {
    let statuses_raw = response_raw
        .filter(|r| starts_with_obj(r.get()))
        .and_then(|r| pick_fields(r.get(), ["data"]).ok())
        .and_then(|[d]| d)
        .filter(|d| starts_with_obj(d.get()))
        .and_then(|d| pick_fields(d.get(), ["statuses"]).ok())
        .and_then(|[s]| s)
        .filter(|s| starts_with_arr(s.get()));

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

    let Ok(summary) = deserialize_seeded(statuses_raw.get(), StatusesSummarySeed) else {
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
                let formatted = serde_json::from_str::<serde_json::Value>(raw_item.get())
                    .map(|v| v.to_string())
                    .unwrap_or_else(|_| raw_item.get().to_owned());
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
