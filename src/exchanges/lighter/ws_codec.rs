//! Lighter WebSocket execution (`jsonapi/sendtx` / `jsonapi/sendtxbatch`) codec
//! and response classifier for both Lighter Core and Lighter Robinhood domains.
//!
//! Wire format (docs.lighter.xyz `api/websocket` "Send Tx" / "Send Batch Tx", and the
//! official `lighter-python` `examples/utils.py` `ws_send_tx` / `ws_send_batch_tx`):
//! - Single tx: `id` is a STRING and `tx_info` is the signed tx JSON object:
//!   `{"type":"jsonapi/sendtx","data":{"id":"<id>","tx_type":<u8>,"tx_info":{...}}}`
//! - Batch tx (<= 50 items): `tx_types` and `tx_infos` are JSON-encoded STRINGS of
//!   arrays (`json.dumps(tx_types)`, `json.dumps(tx_infos)`), and each `tx_infos`
//!   element is the signed tx JSON string:
//!   `{"type":"jsonapi/sendtxbatch","data":{"id":"<id>","tx_types":"[14,15]","tx_infos":"[\"{..}\",\"{..}\"]"}}`
//!
//! Replies without an `id`:
//! - The docs list `id` as optional on error replies. A reply without an `id` cannot be
//!   matched to an in-flight request, so the codec still returns
//!   [`WsRpcReply::Outcome`] with `id: None` (never [`WsRpcReply::NonRpcFrame`]) and the
//!   transport surfaces it as `WsExecEvent::UnmatchedProtocolError` whose message carries
//!   the classified outcome (code, status, message). Callers must treat every request
//!   in flight on that connection as `Uncertain` until the transport's per-request
//!   timeout or REST reconciliation resolves it; an id-less rate-limit reply must also
//!   pause sending, because the transport cannot apply its cooldown to an unknown id.
//!
//! Safety invariants:
//! - Cancels (`is_cancel == true`) route to [`PriorityLane::Lane0High`].
//! - Batch size is bounded to `1..=50` (`MAX_LIGHTER_BATCH_SIZE`).
//! - `client_order_index` is validated within `1..=(1<<48)-1` (`0` is null/invalid).
//! - Local coalescing (`is_cancel_for`) returns `None` because Lighter signed
//!   transactions carry sequential per-lane nonces; dropping a signed Lane-1 tx
//!   locally would leave a nonce gap ahead of subsequent signed transactions.
//! - HTTP/WS `429` / `405` and Lighter code `23000` map to `RateLimited429` with
//!   a `60_000 ms` fallback cooldown when `retryAfterMs` is absent (single tx only; a batch
//!   error, rate limit included, is `Uncertain`, see [`LighterWsCodec`]).
//! - Lighter documents no "never sent" marker, so no reply maps to
//!   `PostOutcome::TransmissionFailed` (which would permit a resend).

use super::error::{LighterErrorCode, LighterErrorResponse};
use super::trading::LighterDomain;
use crate::transport::{
    PriorityLane, RejectEffect,
    http_rest::RateLimitReason,
    ws_exec::{PostOutcome, WsPostCodec, WsRpcReply},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

/// Lighter Core mainnet WS stream (docs.lighter.xyz `api/websocket`).
pub const LIGHTER_CORE_MAINNET_WS_URL: &str = "wss://mainnet.zklighter.elliot.ai/stream";
/// Lighter Core testnet WS stream (docs.lighter.xyz `api/websocket`).
pub const LIGHTER_CORE_TESTNET_WS_URL: &str = "wss://api.testnet.lighter.xyz/stream";
/// Robinhood Chain mainnet WS stream (docs.lighter.xyz `api/websocket`).
pub const LIGHTER_RH_MAINNET_WS_URL: &str = "wss://api.rh.lighter.xyz/stream";
/// Robinhood Chain testnet WS stream (docs.lighter.xyz `api/websocket`). There is no
/// [`LighterDomain`] variant for it yet, so it is reachable only as an explicit endpoint
/// and [`domain_for_ws_url`] does not map it to a domain.
pub const LIGHTER_RH_TESTNET_WS_URL: &str = "wss://api.rh-testnet.lighter.xyz/stream";
/// Older Core testnet host still returned by `LighterDomain::ws_url`; accepted when
/// mapping an explicit URL back to its domain.
const LEGACY_CORE_TESTNET_WS_URL: &str = "wss://testnet.zklighter.elliot.ai/stream";

/// Documented WS stream URL for `domain`.
///
/// Use this instead of `LighterDomain::ws_url`, whose Core testnet host predates the
/// current docs.
pub const fn lighter_ws_url(domain: LighterDomain) -> &'static str {
    match domain {
        LighterDomain::CoreMainnet => LIGHTER_CORE_MAINNET_WS_URL,
        LighterDomain::RobinhoodMainnet => LIGHTER_RH_MAINNET_WS_URL,
        LighterDomain::CoreTestnet => LIGHTER_CORE_TESTNET_WS_URL,
    }
}

/// Maximum transactions permitted in a single Lighter `jsonapi/sendtxbatch` frame.
pub const MAX_LIGHTER_BATCH_SIZE: usize = 50;

/// Maximum valid Lighter `client_order_index` (`(1 << 48) - 1`; `0` is null/reserved).
pub const MAX_CLIENT_ORDER_INDEX: i64 = (1_i64 << 48) - 1;

/// Default Lighter rate-limit cooldown in milliseconds when `retryAfterMs` is omitted (`60s`).
pub const DEFAULT_LIGHTER_RATE_LIMIT_COOLDOWN_MS: u64 = 60_000;

/// Endpoint selector for Lighter WebSocket execution and private streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterWsEndpoint {
    Domain(LighterDomain),
    Explicit(String),
}

impl LighterWsEndpoint {
    /// Select the official WS stream endpoint for a [`LighterDomain`].
    pub const fn from_domain(domain: LighterDomain) -> Self {
        Self::Domain(domain)
    }

    /// Select an explicit `ws://` or `wss://` endpoint URL (e.g., local test server or proxy).
    pub fn explicit(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let trimmed = url.trim();
        ensure!(
            trimmed.starts_with("wss://") || trimmed.starts_with("ws://"),
            "Lighter WS endpoint must use ws:// or wss:// scheme"
        );
        ensure!(
            trimmed.len() > "wss://".len(),
            "Lighter WS endpoint URL host must not be empty"
        );
        Ok(Self::Explicit(trimmed.to_owned()))
    }

    /// Resolve the effective WebSocket URL string.
    pub fn ws_url(&self) -> &str {
        match self {
            Self::Domain(domain) => lighter_ws_url(*domain),
            Self::Explicit(url) => url.as_str(),
        }
    }

    /// Return the matching [`LighterDomain`] when this endpoint matches an official domain URL.
    pub fn domain(&self) -> Option<LighterDomain> {
        match self {
            Self::Domain(domain) => Some(*domain),
            Self::Explicit(url) => domain_for_ws_url(url),
        }
    }
}

impl From<LighterDomain> for LighterWsEndpoint {
    fn from(domain: LighterDomain) -> Self {
        Self::Domain(domain)
    }
}

/// Map an official Lighter WS URL back to its [`LighterDomain`].
pub fn domain_for_ws_url(url: &str) -> Option<LighterDomain> {
    let normalized = url.trim().trim_end_matches('/');
    match normalized {
        LIGHTER_CORE_MAINNET_WS_URL => Some(LighterDomain::CoreMainnet),
        LIGHTER_RH_MAINNET_WS_URL => Some(LighterDomain::RobinhoodMainnet),
        LIGHTER_CORE_TESTNET_WS_URL | LEGACY_CORE_TESTNET_WS_URL => {
            Some(LighterDomain::CoreTestnet)
        }
        _ => None,
    }
}

/// Resolve an endpoint URL from a [`LighterDomain`] and optional explicit override.
pub fn resolve_lighter_ws_url(domain: LighterDomain, explicit_url: Option<&str>) -> Result<String> {
    match explicit_url {
        Some(url) => Ok(LighterWsEndpoint::explicit(url)?.ws_url().to_owned()),
        None => Ok(lighter_ws_url(domain).to_owned()),
    }
}

/// Validate a Lighter `client_order_index` against the official `1..=(1<<48)-1` range.
pub fn validate_client_order_index(client_order_index: i64) -> Result<()> {
    ensure!(
        (1..=MAX_CLIENT_ORDER_INDEX).contains(&client_order_index),
        "Lighter client_order_index {client_order_index} out of valid range 1..={MAX_CLIENT_ORDER_INDEX}"
    );
    Ok(())
}

fn validate_tx_info_value(tx_info: &serde_json::Value) -> Result<()> {
    match tx_info {
        serde_json::Value::Null => bail!("Lighter tx_info must not be null"),
        serde_json::Value::String(raw) => {
            ensure!(
                !raw.trim().is_empty(),
                "Lighter tx_info string must not be empty"
            );
            if let Ok(serde_json::Value::Object(obj)) =
                serde_json::from_str::<serde_json::Value>(raw)
                && let Some(coi) = obj.get("ClientOrderIndex").and_then(|v| v.as_i64())
            {
                validate_client_order_index(coi)?;
            }
            Ok(())
        }
        serde_json::Value::Object(obj) => {
            if let Some(coi) = obj.get("ClientOrderIndex").and_then(|v| v.as_i64()) {
                validate_client_order_index(coi)?;
            }
            Ok(())
        }
        _ => bail!("Lighter tx_info must be a JSON string or object"),
    }
}

/// Outbound Lighter WebSocket transaction operation (`jsonapi/sendtx` or `jsonapi/sendtxbatch`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterWsOp {
    SendTx {
        tx_type: u8,
        tx_info: serde_json::Value,
        client_order_index: Option<i64>,
        local_request_tag: Option<String>,
        is_cancel: bool,
    },
    SendTxBatch {
        tx_types: Vec<u8>,
        tx_infos: Vec<serde_json::Value>,
        is_cancel: bool,
    },
}

mod constructors;

impl LighterWsOp {
    /// Validate operation invariants (`client_order_index` range and batch bounds).
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::SendTx {
                tx_info,
                client_order_index,
                ..
            } => {
                if let Some(coi) = client_order_index {
                    validate_client_order_index(*coi)?;
                }
                validate_tx_info_value(tx_info)?;
                Ok(())
            }
            Self::SendTxBatch {
                tx_types, tx_infos, ..
            } => {
                ensure!(
                    !tx_types.is_empty(),
                    "Lighter sendtxbatch must contain at least 1 transaction"
                );
                ensure!(
                    tx_types.len() == tx_infos.len(),
                    "Lighter sendtxbatch tx_types len ({}) != tx_infos len ({})",
                    tx_types.len(),
                    tx_infos.len()
                );
                ensure!(
                    tx_types.len() <= MAX_LIGHTER_BATCH_SIZE,
                    "Lighter sendtxbatch size {} exceeds limit {}",
                    tx_types.len(),
                    MAX_LIGHTER_BATCH_SIZE
                );
                for info in tx_infos {
                    validate_tx_info_value(info)?;
                }
                Ok(())
            }
        }
    }

    /// Priority lane for [`crate::transport::ws_exec::WsExecutionTransport`].
    pub const fn lane(&self) -> PriorityLane {
        let is_cancel = match self {
            Self::SendTx { is_cancel, .. } | Self::SendTxBatch { is_cancel, .. } => *is_cancel,
        };
        if is_cancel {
            PriorityLane::Lane0High
        } else {
            PriorityLane::Lane1Normal
        }
    }

    /// Encode the official Lighter WebSocket `jsonapi/sendtx` or `jsonapi/sendtxbatch` frame.
    ///
    /// Wire contract (docs `api/websocket`, SDK `ws_send_tx` / `ws_send_batch_tx`):
    /// `id` is a string; single `tx_info` is the signed tx JSON object (a string
    /// `tx_info` is embedded verbatim as raw JSON, so its signed field order is kept);
    /// batch `tx_types` / `tx_infos` are JSON-encoded strings of arrays and every
    /// `tx_infos` element is the signed tx JSON string. The reply `id` echoes the string,
    /// which [`classify_lighter_ws_value`] parses back to `u64`.
    pub fn encode_frame(&self, id: u64) -> Result<String> {
        ensure!(id > 0, "Lighter WS request id must be >= 1");
        self.validate()?;
        let id = id.to_string();

        match self {
            Self::SendTx {
                tx_type, tx_info, ..
            } => {
                #[derive(Serialize)]
                struct Envelope<'a> {
                    #[serde(rename = "type")]
                    msg_type: &'static str,
                    data: Data<'a>,
                }
                #[derive(Serialize)]
                struct Data<'a> {
                    id: &'a str,
                    tx_type: u8,
                    tx_info: &'a RawValue,
                }
                let tx_info_raw = tx_info_raw_json(tx_info)?;
                serde_json::to_string(&Envelope {
                    msg_type: "jsonapi/sendtx",
                    data: Data {
                        id: &id,
                        tx_type: *tx_type,
                        tx_info: &tx_info_raw,
                    },
                })
                .context("failed to serialize Lighter jsonapi/sendtx frame")
            }
            Self::SendTxBatch {
                tx_types, tx_infos, ..
            } => {
                #[derive(Serialize)]
                struct Envelope<'a> {
                    #[serde(rename = "type")]
                    msg_type: &'static str,
                    data: Data<'a>,
                }
                #[derive(Serialize)]
                struct Data<'a> {
                    id: &'a str,
                    tx_types: String,
                    tx_infos: String,
                }
                let info_strings = tx_infos
                    .iter()
                    .map(tx_info_json_string)
                    .collect::<Result<Vec<_>>>()?;
                serde_json::to_string(&Envelope {
                    msg_type: "jsonapi/sendtxbatch",
                    data: Data {
                        id: &id,
                        tx_types: serde_json::to_string(tx_types)
                            .context("failed to encode Lighter tx_types")?,
                        tx_infos: serde_json::to_string(&info_strings)
                            .context("failed to encode Lighter tx_infos")?,
                    },
                })
                .context("failed to serialize Lighter jsonapi/sendtxbatch frame")
            }
        }
    }
}

/// Signed tx JSON text: a string `tx_info` is the signer output and is used verbatim;
/// an object is serialized.
fn tx_info_json_string(tx_info: &serde_json::Value) -> Result<String> {
    match tx_info {
        serde_json::Value::String(raw) => Ok(raw.trim().to_owned()),
        serde_json::Value::Object(_) => {
            serde_json::to_string(tx_info).context("failed to encode Lighter tx_info")
        }
        _ => bail!("Lighter tx_info must be a JSON string or object"),
    }
}

/// `tx_info` as a raw JSON object for single `jsonapi/sendtx` (SDK: `json.loads(tx_info)`).
fn tx_info_raw_json(tx_info: &serde_json::Value) -> Result<Box<RawValue>> {
    let text = tx_info_json_string(tx_info)?;
    let raw = RawValue::from_string(text).context("Lighter tx_info string is not valid JSON")?;
    ensure!(
        raw.get().starts_with('{'),
        "Lighter tx_info must encode a JSON object"
    );
    Ok(raw)
}

/// Classification of an inbound Lighter WS frame relative to `jsonapi/sendtx` RPCs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterWsResponseClass {
    /// Subscription, channel update, connected banner, or heartbeat frame.
    NotRpcResponse,
    /// Transaction(s) accepted (`code == 200` / `status == 200`).
    Confirmed {
        id: Option<u64>,
        tx_hashes: Vec<String>,
        status: String,
    },
    /// Rate limited (`429`, `405`, or Lighter code `23000`) with millisecond backoff.
    RateLimited429 {
        id: Option<u64>,
        reason: RateLimitReason,
        retry_after_ms: u64,
        message: String,
    },
    /// Deterministic rejection (e.g. Lighter `21104` / `21711` / `21120` / `21301` / `21706` / `21739` or HTTP `400`/`401`/`403`/`422`).
    /// There is no transmission-failure class: Lighter documents no "never sent" marker.
    Rejected {
        id: Option<u64>,
        status: Option<u16>,
        code: Option<i32>,
        error_code: LighterErrorCode,
        message: String,
    },
    /// Ambiguous, 5xx, or malformed RPC response.
    Uncertain {
        id: Option<u64>,
        status: Option<u16>,
        message: String,
    },
}

fn extract_u64_field(val: &serde_json::Value, key: &str) -> Option<u64> {
    let field = val.get(key)?;
    field
        .as_u64()
        .or_else(|| field.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn extract_i32_field(val: &serde_json::Value, key: &str) -> Option<i32> {
    let field = val.get(key)?;
    field
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .or_else(|| field.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
}

fn extract_str_field(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key).and_then(|v| v.as_str()).map(str::to_owned)
}

fn extract_tx_hashes(val: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["tx_hash", "txHash", "tx_hashes", "txHashes"] {
        let Some(field) = val.get(key) else {
            continue;
        };
        if let Some(s) = field.as_str()
            && !s.is_empty()
        {
            out.push(s.to_owned());
        } else if let Some(arr) = field.as_array() {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.is_empty()
                {
                    out.push(s.to_owned());
                }
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn is_non_rpc_message_type(msg_type: &str) -> bool {
    matches!(
        msg_type,
        "connected" | "pong" | "ping" | "heartbeat" | "subscribed" | "unsubscribed"
    ) || msg_type.starts_with("subscribed/")
        || msg_type.starts_with("update/")
        || msg_type.starts_with("unsubscribed/")
}

/// Classify a raw Lighter WS JSON frame via the shared zero-DOM streaming pre-filter.
pub fn classify_lighter_ws_response(raw: &str) -> LighterWsResponseClass {
    use crate::exchanges::ws_json_fast::{FastObjectScan, parse_cow_str, scan_top_level_fields};
    let malformed = || LighterWsResponseClass::Uncertain {
        id: None,
        status: None,
        message: "malformed JSON WS frame".to_owned(),
    };
    let [type_raw] = match scan_top_level_fields(raw, ["type"]) {
        FastObjectScan::Malformed => return malformed(),
        FastObjectScan::NonObjectValid => return LighterWsResponseClass::NotRpcResponse,
        FastObjectScan::Fields(fields) => fields,
    };
    if type_raw
        .and_then(parse_cow_str)
        .as_deref()
        .is_some_and(is_non_rpc_message_type)
    {
        return LighterWsResponseClass::NotRpcResponse;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return malformed();
    };
    classify_lighter_ws_value(&val)
}

/// Classify a parsed Lighter WS JSON value.
pub fn classify_lighter_ws_value(val: &serde_json::Value) -> LighterWsResponseClass {
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if is_non_rpc_message_type(msg_type) {
        return LighterWsResponseClass::NotRpcResponse;
    }

    let body = val
        .get("data")
        .or_else(|| val.get("result"))
        .or_else(|| val.get("response"))
        .unwrap_or(val);
    let err_obj = body
        .get("error")
        .filter(|v| v.is_object())
        .or_else(|| val.get("error").filter(|v| v.is_object()));

    let id = extract_u64_field(body, "id")
        .or_else(|| extract_u64_field(val, "id"))
        .or_else(|| err_obj.and_then(|e| extract_u64_field(e, "id")));

    let http_status = extract_u64_field(val, "status")
        .or_else(|| extract_u64_field(body, "status"))
        .or_else(|| extract_u64_field(body, "httpStatus"))
        .or_else(|| err_obj.and_then(|e| extract_u64_field(e, "status")))
        .and_then(|s| u16::try_from(s).ok());

    let numeric_code = err_obj
        .and_then(|e| extract_i32_field(e, "code"))
        .or_else(|| extract_i32_field(body, "code"))
        .or_else(|| extract_i32_field(val, "code"));

    let str_code = err_obj
        .and_then(|e| extract_str_field(e, "code"))
        .or_else(|| extract_str_field(body, "code"))
        .or_else(|| extract_str_field(val, "code"));

    let error_type = err_obj
        .and_then(|e| extract_str_field(e, "errorType"))
        .or_else(|| extract_str_field(body, "errorType"))
        .or_else(|| extract_str_field(val, "errorType"));

    let error_str = extract_str_field(body, "error").or_else(|| extract_str_field(val, "error"));

    let message = err_obj
        .and_then(|e| extract_str_field(e, "message"))
        .or_else(|| extract_str_field(body, "message"))
        .or_else(|| extract_str_field(val, "message"))
        .or_else(|| error_str.clone())
        .or_else(|| str_code.clone())
        .unwrap_or_default();

    // 1. No transmission-failure class. Lighter documents no marker proving a tx was never
    //    sent, and `PostOutcome::TransmissionFailed` permits a resend, so markers borrowed
    //    from other venues (`errorType: "Transmission"`, `OrderTransmissionFailed`,
    //    `type: "transmission_error"`) are classified like any other error below.

    // 2. Rate limits: HTTP 429, HTTP 405 (Lighter standard bucket cooldown), or Lighter code 23000.
    let is_rate_limited = matches!(http_status, Some(429 | 405))
        || matches!(numeric_code, Some(429 | 405 | 23000))
        || error_type.as_deref() == Some("RateLimit")
        || str_code.as_deref() == Some("RateLimitedError")
        || error_str.as_deref() == Some("RateLimitedError");
    if is_rate_limited {
        let retry_after_ms = err_obj
            .and_then(|e| {
                extract_u64_field(e, "retryAfterMs")
                    .or_else(|| extract_u64_field(e, "retry_after_ms"))
            })
            .or_else(|| {
                extract_u64_field(body, "retryAfterMs")
                    .or_else(|| extract_u64_field(body, "retry_after_ms"))
            })
            .or_else(|| {
                extract_u64_field(val, "retryAfterMs")
                    .or_else(|| extract_u64_field(val, "retry_after_ms"))
            })
            .or_else(|| {
                extract_u64_field(body, "retry_after")
                    .or_else(|| extract_u64_field(val, "retry_after"))
                    .map(|secs| secs.saturating_mul(1_000))
            })
            .unwrap_or(DEFAULT_LIGHTER_RATE_LIMIT_COOLDOWN_MS);

        let reason_raw = err_obj
            .and_then(|e| extract_str_field(e, "reason"))
            .or_else(|| extract_str_field(body, "reason"))
            .or_else(|| extract_str_field(val, "reason"));
        let reason = if reason_raw.is_some() {
            RateLimitReason::parse(reason_raw.as_deref())
        } else if http_status == Some(405) || numeric_code == Some(405) {
            RateLimitReason::Unknown("http_405".to_owned())
        } else {
            RateLimitReason::parse(None)
        };

        let is_405 = http_status == Some(405) || numeric_code == Some(405);
        let msg = if message.is_empty() {
            if is_405 {
                "Lighter WS rate limited (HTTP 405)".to_owned()
            } else {
                "Lighter WS rate limited (429)".to_owned()
            }
        } else if is_405
            && !matches!(&reason, RateLimitReason::Unknown(r) if r == "http_405")
            && !super::rest_guard::RestWafCircuitBreaker::is_waf_or_405(None, &message)
        {
            format!("{message} (HTTP 405)")
        } else {
            message
        };

        return LighterWsResponseClass::RateLimited429 {
            id,
            reason,
            retry_after_ms,
            message: msg,
        };
    }

    let has_error = msg_type == "error"
        || msg_type.ends_with("_error")
        || err_obj.is_some()
        || error_str.is_some()
        || error_type.is_some()
        || numeric_code.is_some_and(|c| c != 200)
        || http_status.is_some_and(|s| s != 200);

    // 3. Successful jsonapi/sendtx or jsonapi/sendtxbatch confirmation.
    let tx_hashes = extract_tx_hashes(body);
    let tx_hashes = if tx_hashes.is_empty() {
        extract_tx_hashes(val)
    } else {
        tx_hashes
    };
    let status_str = extract_str_field(body, "status").or_else(|| extract_str_field(val, "status"));
    let is_ok_status = numeric_code == Some(200)
        || http_status == Some(200)
        || status_str.as_deref().is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "ok" | "success" | "accepted"
            )
        })
        || (matches!(msg_type, "jsonapi/sendtx" | "jsonapi/sendtxbatch") && !has_error);

    if !has_error && (is_ok_status || !tx_hashes.is_empty()) {
        return LighterWsResponseClass::Confirmed {
            id,
            tx_hashes,
            status: status_str.unwrap_or_else(|| "OK".to_owned()),
        };
    }

    // 4. Deterministic rejections (Lighter typed error codes or HTTP 400/401/403/422).
    let parsed_err = numeric_code
        .map(|code| LighterErrorResponse {
            code,
            message: (!message.is_empty()).then_some(message.clone()),
        })
        .map(|r| r.error_code())
        .unwrap_or(LighterErrorCode::Unknown);

    // Every documented `21xxx` code is a venue refusal of the tx (docs.lighter.xyz "Data
    // Structures, Constants and Errors"); its effect on the target order is decided by
    // `lighter_reject_effect`, not here.
    let is_deterministic_rejection = parsed_err != LighterErrorCode::Unknown
        || numeric_code.is_some_and(|c| (21_000..=21_999).contains(&c))
        || matches!(http_status, Some(400 | 401 | 403 | 422))
        || matches!(numeric_code, Some(400 | 401 | 403 | 422));

    if is_deterministic_rejection {
        return LighterWsResponseClass::Rejected {
            id,
            status: http_status,
            code: numeric_code,
            error_code: parsed_err,
            message: if message.is_empty() {
                "Lighter WS request rejected".to_owned()
            } else {
                message
            },
        };
    }

    // 5. Any remaining error / 5xx -> Uncertain.
    if has_error {
        return LighterWsResponseClass::Uncertain {
            id,
            status: http_status,
            message: if message.is_empty() {
                "unclassified Lighter WS error".to_owned()
            } else {
                message
            },
        };
    }

    // Ignore non-RPC frames (e.g. channel payloads without an explicit `type`).
    LighterWsResponseClass::NotRpcResponse
}

/// Lighter error codes that refuse a single transaction during signature, API-key, nonce or
/// expiry validation, before the transaction is sequenced or executed (docs.lighter.xyz
/// "Data Structures, Constants and Errors": `21104` "invalid nonce", `21108` "invalid
/// PublicKey", `21109` "api key not found", `21110` "invalid api key index", `21120`
/// "invalid signature", `21711` "invalid expiry"). Such a refusal says nothing about the
/// target order's state; it only proves the refused tx did not touch it.
pub const LIGHTER_PRE_SEQUENCING_CODES: [i32; 6] = [21_104, 21_108, 21_109, 21_110, 21_120, 21_711];

/// Batch size refusal: "up to 50 transactions in a single message. Larger batches are
/// rejected with error `21514`" (docs.lighter.xyz `api/websocket` "Send Batch Tx"). The
/// only batch refusal the docs describe as applying to the whole message.
pub const LIGHTER_BATCH_TOO_LARGE_CODE: i32 = 21_514;

/// What a classified Lighter rejection did to the original order.
///
/// Only the pre-sequencing validation codes in [`LIGHTER_PRE_SEQUENCING_CODES`] yield
/// [`RejectEffect::OriginalSurvives`] for a single tx. Every other `21xxx` refusal is
/// execution-dependent: a refused cancel may mean the target was already filled or
/// cancelled (`21600`, `21709`, `21715`), and a margin refusal (`21739`) is decided against
/// live account state, so they stay [`RejectEffect::Unknown`]. A batch is `OriginalSurvives`
/// only for the documented whole-message size refusal `21514`; [`LighterWsCodec`] reports
/// any other batch error as `Uncertain` because batch atomicity is undocumented. HTTP-only
/// `4xx` replies without a Lighter code do not say where the request stopped and stay
/// `Unknown`. Neither value releases a reservation; only `OriginalRemoved` would, and
/// Lighter never reports that.
pub fn lighter_reject_effect(code: Option<i32>, is_batch: bool) -> RejectEffect {
    match code {
        Some(c) if !is_batch && LIGHTER_PRE_SEQUENCING_CODES.contains(&c) => {
            RejectEffect::OriginalSurvives
        }
        Some(LIGHTER_BATCH_TOO_LARGE_CODE) if is_batch => RejectEffect::OriginalSurvives,
        _ => RejectEffect::Unknown,
    }
}

/// Most request ids whose shape [`LighterWsCodec`] remembers. Live ids are bounded by the
/// transport's in-flight cap; the bound only limits ids orphaned by ACK timeouts.
const MAX_TRACKED_REQUEST_SHAPES: usize = 1_024;

/// Whether an encoded request was a single `jsonapi/sendtx` or a `jsonapi/sendtxbatch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LighterRequestShape {
    Single,
    Batch,
}

/// [`WsPostCodec`] adapter for Lighter Core and Lighter Robinhood WebSocket execution.
///
/// Remembers each encoded request's shape by `id`, because a reply need not carry the
/// request type: "Errors need not contain a `type` field; an optional `id` identifies the
/// request" (docs.lighter.xyz `api/websocket`). The transport restarts ids at `1` on every
/// connection, so encoding id `1` drops shapes orphaned by the previous connection; a reply
/// on the new socket always follows the new encode of its id. A reply whose id is unknown
/// or absent is judged without a shape: its refusal effect is `Unknown`.
#[derive(Debug, Default)]
pub struct LighterWsCodec {
    shapes: Mutex<BTreeMap<u64, LighterRequestShape>>,
}

impl LighterWsCodec {
    pub fn new() -> Self {
        Self::default()
    }

    fn remember(&self, id: u64, shape: LighterRequestShape) {
        let mut shapes = self.shapes.lock().unwrap_or_else(PoisonError::into_inner);
        if id == 1 {
            shapes.clear();
        }
        shapes.insert(id, shape);
        while shapes.len() > MAX_TRACKED_REQUEST_SHAPES {
            shapes.pop_first();
        }
    }

    fn take_shape(&self, id: u64) -> Option<LighterRequestShape> {
        self.shapes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
    }
}

/// Batch refusals other than [`LIGHTER_BATCH_TOO_LARGE_CODE`], including batch rate limits,
/// may have been applied in part, so they are `Uncertain` and the OMS reconciles each item.
fn batch_error_outcome(status: Option<u16>, code: Option<i32>, message: String) -> PostOutcome {
    PostOutcome::Uncertain {
        status,
        message: format!(
            "Lighter sendtxbatch error (code={}); batch atomicity is undocumented, reconcile \
             every item: {message}",
            code.map_or_else(|| "none".to_owned(), |c| c.to_string())
        ),
    }
}

impl WsPostCodec<LighterWsOp> for LighterWsCodec {
    fn encode_post(&self, id: u64, op: &LighterWsOp) -> Result<String> {
        let encoded = op.encode_frame(id)?;
        let shape = match op {
            LighterWsOp::SendTx { .. } => LighterRequestShape::Single,
            LighterWsOp::SendTxBatch { .. } => LighterRequestShape::Batch,
        };
        self.remember(id, shape);
        Ok(encoded)
    }

    /// Classify one inbound frame. Replies without an `id` are still returned as
    /// [`WsRpcReply::Outcome`] so the transport surfaces them (see the module docs).
    ///
    /// A reply is a batch reply when its id was encoded as a batch on this connection or
    /// its envelope says `"type":"jsonapi/sendtxbatch"`. Any batch error except `21514`
    /// is `Uncertain`.
    fn classify_response(&self, frame_text: &str) -> WsRpcReply {
        let parsed = serde_json::from_str::<serde_json::Value>(frame_text);
        let envelope_batch = parsed
            .as_ref()
            .is_ok_and(|v| v.get("type").and_then(|t| t.as_str()) == Some("jsonapi/sendtxbatch"));
        let class = match &parsed {
            Ok(val) => classify_lighter_ws_value(val),
            Err(_) => LighterWsResponseClass::Uncertain {
                id: None,
                status: None,
                message: "malformed JSON WS frame".to_owned(),
            },
        };
        let shape = match &class {
            LighterWsResponseClass::NotRpcResponse => None,
            LighterWsResponseClass::Confirmed { id, .. }
            | LighterWsResponseClass::RateLimited429 { id, .. }
            | LighterWsResponseClass::Rejected { id, .. }
            | LighterWsResponseClass::Uncertain { id, .. } => id.and_then(|id| self.take_shape(id)),
        };
        let shape = if envelope_batch {
            Some(LighterRequestShape::Batch)
        } else {
            shape
        };
        let is_batch = shape == Some(LighterRequestShape::Batch);
        match class {
            LighterWsResponseClass::NotRpcResponse => WsRpcReply::NonRpcFrame,
            LighterWsResponseClass::Confirmed {
                id,
                tx_hashes,
                status,
            } => WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Confirmed200 {
                    order_id: if tx_hashes.is_empty() {
                        None
                    } else {
                        Some(tx_hashes.join(","))
                    },
                    client_id: None,
                    status,
                },
            },
            LighterWsResponseClass::RateLimited429 {
                id,
                reason,
                retry_after_ms,
                message,
            } => WsRpcReply::Outcome {
                id,
                outcome: if is_batch {
                    batch_error_outcome(None, Some(23_000), format!("rate limited: {message}"))
                } else {
                    PostOutcome::RateLimited429 {
                        reason,
                        retry_after_ms,
                        message,
                    }
                },
            },
            LighterWsResponseClass::Rejected {
                id,
                status,
                code,
                message,
                ..
            } => WsRpcReply::Outcome {
                id,
                outcome: if is_batch && code != Some(LIGHTER_BATCH_TOO_LARGE_CODE) {
                    batch_error_outcome(status, code, message)
                } else {
                    PostOutcome::Rejected {
                        status,
                        code: code.map(|c| c.to_string()),
                        message,
                        effect: match shape {
                            Some(_) => lighter_reject_effect(code, is_batch),
                            None => RejectEffect::Unknown,
                        },
                    }
                },
            },
            LighterWsResponseClass::Uncertain {
                id,
                status,
                message,
            } => WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Uncertain { status, message },
            },
        }
    }

    fn is_place_for(&self, op: &LighterWsOp, client_id: &str) -> bool {
        let Ok(target_coi) = client_id.parse::<i64>() else {
            return false;
        };
        matches!(
            op,
            LighterWsOp::SendTx {
                client_order_index: Some(coi),
                is_cancel: false,
                ..
            } if *coi == target_coi
        )
    }

    fn is_cancel_for<'a>(&self, _op: &'a LighterWsOp) -> Option<&'a str> {
        // Lighter transactions carry sequential per-lane nonces inside `tx_info`:
        // evicting a queued signed Lane-1 tx locally would create a nonce hole.
        None
    }

    fn lane_of(&self, op: &LighterWsOp) -> PriorityLane {
        op.lane()
    }

    fn client_id_of<'a>(&self, op: &'a LighterWsOp) -> Option<&'a str> {
        match op {
            LighterWsOp::SendTx {
                local_request_tag, ..
            } => local_request_tag.as_deref(),
            LighterWsOp::SendTxBatch { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::ws_exec::{WsExecEvent, WsExecutionConfig, WsExecutionTransport};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use std::{future::Future, net::SocketAddr, sync::Arc};
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

    struct TestWsServer {
        addr: SocketAddr,
        task: JoinHandle<()>,
    }

    impl TestWsServer {
        async fn start<F, Fut>(handler: F) -> Self
        where
            F: Fn(WebSocketStream<TcpStream>) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = ()> + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handler = Arc::new(handler);
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let _ = stream.set_nodelay(true);
                    let h = Arc::clone(&handler);
                    tokio::spawn(async move {
                        if let Ok(ws) = accept_async(stream).await {
                            h(ws).await;
                        }
                    });
                }
            });
            Self { addr, task }
        }

        fn ws_url(&self) -> String {
            format!("ws://{}", self.addr)
        }
    }

    impl Drop for TestWsServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[test]
    fn endpoint_selection_matches_official_core_robinhood_and_testnet_urls() {
        assert_eq!(
            LighterWsEndpoint::from_domain(LighterDomain::CoreMainnet).ws_url(),
            "wss://mainnet.zklighter.elliot.ai/stream"
        );
        assert_eq!(
            LighterWsEndpoint::from_domain(LighterDomain::RobinhoodMainnet).ws_url(),
            "wss://api.rh.lighter.xyz/stream"
        );
        // docs.lighter.xyz `api/websocket`: "Lighter testnet | wss://api.testnet.lighter.xyz/stream".
        assert_eq!(
            LighterWsEndpoint::from_domain(LighterDomain::CoreTestnet).ws_url(),
            "wss://api.testnet.lighter.xyz/stream"
        );
        assert_eq!(
            resolve_lighter_ws_url(LighterDomain::CoreTestnet, None).unwrap(),
            "wss://api.testnet.lighter.xyz/stream"
        );
        assert_eq!(
            domain_for_ws_url("wss://testnet.zklighter.elliot.ai/stream"),
            Some(LighterDomain::CoreTestnet)
        );
        // Robinhood testnet is documented but has no domain variant: explicit only.
        let rh_testnet = LighterWsEndpoint::explicit(LIGHTER_RH_TESTNET_WS_URL).unwrap();
        assert_eq!(
            rh_testnet.ws_url(),
            "wss://api.rh-testnet.lighter.xyz/stream"
        );
        assert_eq!(rh_testnet.domain(), None);
        assert_eq!(
            LighterWsEndpoint::explicit("wss://api.rh.lighter.xyz/stream")
                .unwrap()
                .domain(),
            Some(LighterDomain::RobinhoodMainnet)
        );
        assert_eq!(
            resolve_lighter_ws_url(
                LighterDomain::CoreMainnet,
                Some("ws://127.0.0.1:9001/stream")
            )
            .unwrap(),
            "ws://127.0.0.1:9001/stream"
        );
        assert!(LighterWsEndpoint::explicit("https://api.rh.lighter.xyz").is_err());
    }

    #[test]
    fn single_and_batch_encode_and_enforce_bounds_and_lane0() {
        let single_place = LighterWsOp::send_tx(
            14,
            json!({"AccountIndex": 7, "ClientOrderIndex": 12345, "Nonce": 1}),
            Some(12345),
            false,
        )
        .unwrap();
        assert_eq!(single_place.lane(), PriorityLane::Lane1Normal);
        let encoded: serde_json::Value =
            serde_json::from_str(&LighterWsCodec::new().encode_post(1, &single_place).unwrap())
                .unwrap();
        assert_eq!(encoded["type"], "jsonapi/sendtx");
        // docs: `"id": STRING`.
        assert_eq!(encoded["data"]["id"], "1");
        assert_eq!(encoded["data"]["tx_type"], 14);
        assert_eq!(encoded["data"]["tx_info"]["ClientOrderIndex"], 12345);

        let single_cancel = LighterWsOp::send_tx(
            15,
            json!({"AccountIndex": 7, "Index": 999, "Nonce": 2}),
            None,
            true,
        )
        .unwrap();
        assert_eq!(single_cancel.lane(), PriorityLane::Lane0High);

        let batch = LighterWsOp::send_tx_batch(
            vec![14, 15],
            vec![
                json!({"ClientOrderIndex": 1001, "Nonce": 3}),
                json!({"Index": 1002, "Nonce": 4}),
            ],
            false,
        )
        .unwrap();
        assert_eq!(batch.lane(), PriorityLane::Lane1Normal);
        let batch_json: serde_json::Value =
            serde_json::from_str(&LighterWsCodec::new().encode_post(2, &batch).unwrap()).unwrap();
        assert_eq!(batch_json["type"], "jsonapi/sendtxbatch");
        assert_eq!(batch_json["data"]["id"], "2");
        // docs: `"tx_types": "[INTEGER]"`, `"tx_infos": "[tx_info]"`; SDK `json.dumps(...)`.
        assert_eq!(batch_json["data"]["tx_types"], "[14,15]");
        let infos: Vec<String> =
            serde_json::from_str(batch_json["data"]["tx_infos"].as_str().unwrap()).unwrap();
        assert_eq!(infos.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&infos[0]).unwrap();
        assert_eq!(first, json!({"ClientOrderIndex": 1001, "Nonce": 3}));

        // Cancel batch routes to Lane 0.
        let cancel_batch = LighterWsOp::send_tx_batch(
            vec![15; 50],
            vec![json!({"Index": 1, "Nonce": 5}); 50],
            true,
        )
        .unwrap();
        assert_eq!(cancel_batch.lane(), PriorityLane::Lane0High);

        // Boundary violations fail closed.
        assert!(
            LighterWsOp::send_tx(14, json!({"Nonce": 1}), Some(0), false).is_err(),
            "client_order_index = 0 must be rejected"
        );
        assert!(
            LighterWsOp::send_tx(
                14,
                json!({"Nonce": 1}),
                Some(MAX_CLIENT_ORDER_INDEX + 1),
                false
            )
            .is_err(),
            "client_order_index >= 1<<48 must be rejected"
        );
        assert!(
            LighterWsOp::send_tx(14, json!({"Nonce": 1}), Some(MAX_CLIENT_ORDER_INDEX), false)
                .is_ok()
        );
        assert!(LighterWsOp::send_tx_batch(vec![], vec![], false).is_err());
        assert!(
            LighterWsOp::send_tx_batch(
                vec![14; 51],
                vec![json!({"ClientOrderIndex": 1}); 51],
                false
            )
            .is_err(),
            "batch > 50 must be rejected"
        );
        assert!(
            LighterWsOp::send_tx_batch(vec![14, 15], vec![json!({"Nonce": 1})], false).is_err()
        );
    }

    #[test]
    fn response_classifier_handles_429_405_fallback_transmission_and_rejections() {
        let codec = LighterWsCodec::new();

        assert_eq!(
            codec.classify_response(r#"{"type":"connected","session":"s1"}"#),
            WsRpcReply::NonRpcFrame
        );
        assert_eq!(
            codec.classify_response(
                r#"{"type":"update/account_all_orders","channel":"account_all_orders:1","orders":{}}"#
            ),
            WsRpcReply::NonRpcFrame
        );

        assert_eq!(
            codec.classify_response(
                r#"{"type":"jsonapi/sendtx","data":{"id":3,"code":200,"tx_hash":"0xabc"}}"#
            ),
            WsRpcReply::Outcome {
                id: Some(3),
                outcome: PostOutcome::Confirmed200 {
                    order_id: Some("0xabc".to_owned()),
                    client_id: None,
                    status: "OK".to_owned(),
                },
            }
        );

        // 429 without retryAfterMs falls back to 60_000 ms.
        assert_eq!(
            codec.classify_response(
                r#"{"type":"error","id":4,"status":429,"message":"Too Many Requests"}"#
            ),
            WsRpcReply::Outcome {
                id: Some(4),
                outcome: PostOutcome::RateLimited429 {
                    reason: RateLimitReason::Unknown("unknown".to_owned()),
                    retry_after_ms: 60_000,
                    message: "Too Many Requests".to_owned(),
                },
            }
        );

        // 405 without retryAfterMs also classifies as RateLimited429 with 60_000 ms fallback.
        assert_eq!(
            codec.classify_response(
                r#"{"id":5,"error":{"code":405,"message":"standard account limit"}}"#
            ),
            WsRpcReply::Outcome {
                id: Some(5),
                outcome: PostOutcome::RateLimited429 {
                    reason: RateLimitReason::Unknown("http_405".to_owned()),
                    retry_after_ms: 60_000,
                    message: "standard account limit".to_owned(),
                },
            }
        );

        // A batch rate limit is Uncertain (batch atomicity is undocumented).
        assert!(matches!(
            codec.classify_response(
                r#"{"type":"jsonapi/sendtxbatch","data":{"id":6,"status":429,"message":"slow down"}}"#
            ),
            WsRpcReply::Outcome {
                id: Some(6),
                outcome: PostOutcome::Uncertain { .. }
            }
        ));

        // Explicit retryAfterMs overrides fallback.
        assert_eq!(
            codec.classify_response(
                r#"{"type":"jsonapi/sendtx","data":{"id":6,"status":429,"reason":"ip","retryAfterMs":12500,"message":"slow down"}}"#
            ),
            WsRpcReply::Outcome {
                id: Some(6),
                outcome: PostOutcome::RateLimited429 {
                    reason: RateLimitReason::Ip,
                    retry_after_ms: 12_500,
                    message: "slow down".to_owned(),
                },
            }
        );

        // Undocumented "never sent" markers are not trusted: they would permit a resend.
        for frame in [
            r#"{"type":"error","id":7,"errorType":"Transmission","message":"unsent"}"#,
            r#"{"id":7,"error":{"code":"OrderTransmissionFailed"}}"#,
            r#"{"id":7,"error":"OrderTransmissionFailed"}"#,
            r#"{"type":"transmission_error","id":7,"message":"unsent"}"#,
        ] {
            assert!(
                matches!(
                    codec.classify_response(frame),
                    WsRpcReply::Outcome {
                        id: Some(7),
                        outcome: PostOutcome::Uncertain { .. }
                    }
                ),
                "{frame}"
            );
        }

        // Lighter deterministic invalid nonce error (21104).
        assert_eq!(
            codec.classify_response(r#"{"id":8,"error":{"code":21104,"message":"invalid nonce"}}"#),
            WsRpcReply::Outcome {
                id: Some(8),
                outcome: PostOutcome::Rejected {
                    status: None,
                    code: Some("21104".to_owned()),
                    message: "invalid nonce".to_owned(),
                    // Id 8 was never encoded by this codec: the request shape is unknown.
                    effect: RejectEffect::Unknown,
                },
            }
        );
    }

    #[tokio::test]
    async fn transport_sends_single_and_batch_frames_and_routes_cancel_lane0() {
        let server = TestWsServer::start(|mut ws| async move {
            let _ = ws
                .send(Message::Text(r#"{"type":"connected"}"#.into()))
                .await;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                let id: u64 = v["data"]["id"].as_str().unwrap().parse().unwrap();
                let reply = match v["type"].as_str().unwrap() {
                    "jsonapi/sendtx" => json!({
                        "type": "jsonapi/sendtx",
                        "data": {"id": id.to_string(), "code": 200, "tx_hash": format!("tx-{id}")}
                    }),
                    "jsonapi/sendtxbatch" => json!({
                        "type": "jsonapi/sendtxbatch",
                        "data": {"id": id.to_string(), "code": 200, "tx_hash": [format!("tx-{id}-a"), format!("tx-{id}-b")]}
                    }),
                    other => panic!("unexpected frame type: {other}"),
                };
                let _ = ws.send(Message::Text(reply.to_string().into())).await;
            }
        })
        .await;

        let mut cfg = WsExecutionConfig::new(server.ws_url());
        cfg.auto_reconnect = false;
        let (transport, mut rx) = WsExecutionTransport::spawn(cfg, LighterWsCodec::new()).unwrap();

        match rx.recv().await.unwrap() {
            WsExecEvent::Connected { .. } => {}
            other => panic!("expected Connected, got {other:?}"),
        }

        transport
            .submit(
                LighterWsOp::send_tx(
                    14,
                    json!({"AccountIndex": 1, "ClientOrderIndex": 77, "Nonce": 1}),
                    Some(77),
                    false,
                )
                .unwrap(),
                [0; 7],
            )
            .await
            .unwrap();

        transport
            .submit(
                LighterWsOp::send_tx_batch(
                    vec![14, 15],
                    vec![
                        json!({"ClientOrderIndex": 78, "Nonce": 2}),
                        json!({"Index": 99, "Nonce": 3}),
                    ],
                    true,
                )
                .unwrap(),
                [0; 7],
            )
            .await
            .unwrap();

        let mut confirmed = Vec::new();
        while confirmed.len() < 2 {
            match rx.recv().await.unwrap() {
                WsExecEvent::PostOutcome { outcome, .. } => confirmed.push(outcome),
                WsExecEvent::PostSent { .. } => {}
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(matches!(
            confirmed[0],
            PostOutcome::Confirmed200 {
                order_id: Some(_),
                ..
            }
        ));
        assert!(matches!(
            confirmed[1],
            PostOutcome::Confirmed200 {
                order_id: Some(_),
                ..
            }
        ));

        transport.shutdown().await;
    }

    #[tokio::test]
    async fn transport_mock_server_classifies_429_405_and_preempts_lane0_for_both_domains() {
        for domain in [LighterDomain::CoreMainnet, LighterDomain::RobinhoodMainnet] {
            // Confirm domain resolves to distinct official WS URL, overridable for mock server.
            let official = LighterWsEndpoint::from_domain(domain);
            assert!(official.ws_url().starts_with("wss://"));
            let seen_tx_types = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
            let seen_srv = Arc::clone(&seen_tx_types);

            let server = TestWsServer::start(move |mut ws| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let _ = ws
                        .send(Message::Text(r#"{"type":"connected"}"#.into()))
                        .await;
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let v: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                        let id: u64 = v["data"]["id"].as_str().unwrap().parse().unwrap();
                        let msg_type = v["type"].as_str().unwrap().to_owned();
                        seen_srv.lock().await.push(msg_type.clone());
                        let reply = match id {
                            1 => json!({
                                "type": "error",
                                "id": 1,
                                "status": 429,
                                "message": "ip rate limit"
                            }),
                            2 => json!({
                                "id": 2,
                                "error": {"code": 405, "message": "account cooldown"}
                            }),
                            _ => json!({
                                "type": msg_type,
                                "data": {"id": id, "code": 200, "tx_hash": format!("ok-{id}")}
                            }),
                        };
                        let _ = ws.send(Message::Text(reply.to_string().into())).await;
                    }
                }
            })
            .await;

            let mock_url = resolve_lighter_ws_url(domain, Some(&server.ws_url())).unwrap();
            let mut cfg = WsExecutionConfig::new(mock_url);
            cfg.auto_reconnect = false;
            let (transport, mut rx) =
                WsExecutionTransport::spawn(cfg, LighterWsCodec::new()).unwrap();

            assert!(matches!(
                rx.recv().await.unwrap(),
                WsExecEvent::Connected { .. }
            ));

            // Single (Lane 1) and batch (Lane 0) are queued; the batch is written first.
            transport
                .submit(
                    LighterWsOp::send_tx(14, json!({"Nonce": 1}), Some(101), false).unwrap(),
                    [0; 7],
                )
                .await
                .unwrap();
            transport
                .submit(
                    LighterWsOp::send_tx_batch(
                        vec![15],
                        vec![json!({"Index": 55, "Nonce": 2})],
                        true,
                    )
                    .unwrap(),
                    [0; 7],
                )
                .await
                .unwrap();

            let mut outcomes = Vec::new();
            while outcomes.len() < 2 {
                if let WsExecEvent::PostOutcome { id, outcome, .. } = rx.recv().await.unwrap() {
                    outcomes.push((id, outcome));
                }
            }
            outcomes.sort_by_key(|(id, _)| *id);
            // The Lane-0 cancel batch is written first (id 1): a batch rate limit is
            // Uncertain because batch atomicity is undocumented.
            assert_eq!(outcomes[0].0, 1);
            assert!(
                matches!(&outcomes[0].1, PostOutcome::Uncertain { message, .. } if message.contains("ip rate limit")),
                "{:?}",
                outcomes[0]
            );
            assert_eq!(
                outcomes[1],
                (
                    2,
                    PostOutcome::RateLimited429 {
                        reason: RateLimitReason::Unknown("http_405".to_owned()),
                        retry_after_ms: 60_000,
                        message: "account cooldown".to_owned(),
                    }
                )
            );

            // Verify offline Lane-0 preemption ordering when both Lane-1 and Lane-0 are queued.
            let place = LighterWsOp::send_tx(14, json!({"Nonce": 3}), Some(102), false).unwrap();
            let cancel =
                LighterWsOp::send_tx(15, json!({"Index": 56, "Nonce": 4}), None, true).unwrap();
            assert_eq!(
                LighterWsCodec::new().lane_of(&place),
                PriorityLane::Lane1Normal
            );
            assert_eq!(
                LighterWsCodec::new().lane_of(&cancel),
                PriorityLane::Lane0High
            );
            assert!(LighterWsCodec::new().is_place_for(&place, "102"));
            assert!(!LighterWsCodec::new().is_place_for(&cancel, "102"));
            assert_eq!(LighterWsCodec::new().is_cancel_for(&cancel), None);

            transport.shutdown().await;
            // Cancel batch (Lane 0) preempts non-cancel single sendtx (Lane 1) on the wire.
            assert_eq!(
                *seen_tx_types.lock().await,
                vec![
                    "jsonapi/sendtxbatch".to_owned(),
                    "jsonapi/sendtx".to_owned()
                ]
            );
        }
    }

    #[test]
    fn string_tx_info_is_embedded_verbatim_and_batch_infos_are_json_strings() {
        // Signer output is a JSON string; single sendtx embeds it as an object without
        // reordering fields (SDK: `json.loads(tx_info)`).
        let signed = r#"{"Nonce":9,"AccountIndex":7,"ClientOrderIndex":55}"#;
        let op = LighterWsOp::send_tx(14, json!(signed), Some(55), false).unwrap();
        let frame = op.encode_frame(17).unwrap();
        assert_eq!(
            frame,
            format!(
                r#"{{"type":"jsonapi/sendtx","data":{{"id":"17","tx_type":14,"tx_info":{signed}}}}}"#
            )
        );

        let batch = LighterWsOp::send_tx_batch(
            vec![14, 15],
            vec![json!(signed), json!({"Index": 3})],
            true,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&batch.encode_frame(18).unwrap()).unwrap();
        assert_eq!(v["data"]["id"], "18");
        assert_eq!(v["data"]["tx_types"], "[14,15]");
        let infos: Vec<String> =
            serde_json::from_str(v["data"]["tx_infos"].as_str().unwrap()).unwrap();
        assert_eq!(infos, vec![signed.to_owned(), r#"{"Index":3}"#.to_owned()]);

        assert!(
            LighterWsOp::send_tx(14, json!("not json"), None, false)
                .unwrap()
                .encode_frame(1)
                .is_err()
        );
    }

    fn outcome_of(reply: WsRpcReply) -> PostOutcome {
        match reply {
            WsRpcReply::Outcome { outcome, .. } => outcome,
            other => panic!("expected an outcome, got {other:?}"),
        }
    }

    fn single(nonce: i64) -> LighterWsOp {
        LighterWsOp::send_tx(15, json!({"Index": 9, "Nonce": nonce}), None, true).unwrap()
    }

    fn batch(nonce: i64) -> LighterWsOp {
        LighterWsOp::send_tx_batch(
            vec![15, 15],
            vec![
                json!({"Index": 9, "Nonce": nonce}),
                json!({"Index": 10, "Nonce": nonce + 1}),
            ],
            true,
        )
        .unwrap()
    }

    #[test]
    fn reject_effect_is_original_survives_only_for_documented_pre_sequencing_codes() {
        let codec = LighterWsCodec::new();
        let effect = |id: u64, code: i32| {
            codec.encode_post(id, &single(id as i64)).unwrap();
            match outcome_of(codec.classify_response(&format!(
                r#"{{"id":"{id}","error":{{"code":{code},"message":"x"}}}}"#
            ))) {
                PostOutcome::Rejected { effect, .. } => effect,
                other => panic!("expected Rejected for {code}, got {other:?}"),
            }
        };
        for (id, code) in [(1, 21_104), (2, 21_120), (3, 21_711), (4, 21_109)] {
            assert_eq!(effect(id, code), RejectEffect::OriginalSurvives, "{code}");
        }
        // Execution-dependent refusals: a refused cancel of a filled or cancelled order
        // (21600 / 21709 / 21715) or a margin check (21739) say nothing certain.
        for (id, code) in [(5, 21_715), (6, 21_709), (7, 21_600), (8, 21_739)] {
            assert_eq!(effect(id, code), RejectEffect::Unknown, "{code}");
        }
        assert_eq!(
            lighter_reject_effect(Some(21_715), false),
            RejectEffect::Unknown
        );
        assert_eq!(
            lighter_reject_effect(Some(21_514), true),
            RejectEffect::OriginalSurvives
        );
        assert_eq!(
            lighter_reject_effect(Some(21_104), true),
            RejectEffect::Unknown
        );
        assert_eq!(lighter_reject_effect(None, false), RejectEffect::Unknown);
        assert_eq!(
            outcome_of(codec.classify_response(r#"{"id":"9","status":403,"message":"forbidden"}"#)),
            PostOutcome::Rejected {
                status: Some(403),
                code: None,
                message: "forbidden".to_owned(),
                effect: RejectEffect::Unknown,
            }
        );
    }

    /// Review repro: Lighter errors need not carry `type`, so a typeless error to a batch
    /// must not be read as a single-tx refusal that leaves every original untouched.
    #[test]
    fn typeless_batch_error_is_uncertain_by_remembered_request_id() {
        let codec = LighterWsCodec::new();
        codec.encode_post(1, &single(1)).unwrap();
        codec.encode_post(7, &batch(2)).unwrap();
        let typeless = r#"{"id":"7","error":{"code":21104,"message":"invalid nonce"}}"#;
        match outcome_of(codec.classify_response(typeless)) {
            PostOutcome::Uncertain { message, .. } => {
                assert!(message.contains("21104"), "{message}");
                assert!(message.contains("atomicity"), "{message}");
            }
            other => panic!("expected Uncertain, got {other:?}"),
        }
        // A batch rate limit is not a clean refusal either.
        codec.encode_post(8, &batch(4)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(r#"{"id":"8","error":{"code":23000}}"#)),
            PostOutcome::Uncertain { .. }
        ));
        // The documented whole-message size refusal stays a refusal.
        codec.encode_post(9, &batch(6)).unwrap();
        assert_eq!(
            outcome_of(codec.classify_response(
                r#"{"id":"9","error":{"code":21514,"message":"batch too large"}}"#
            )),
            PostOutcome::Rejected {
                status: None,
                code: Some("21514".to_owned()),
                message: "batch too large".to_owned(),
                effect: RejectEffect::OriginalSurvives,
            }
        );
        // Shapes are consumed by their reply and cleared when a new connection encodes id 1.
        assert!(codec.shapes.lock().unwrap().contains_key(&1));
        codec.encode_post(5, &batch(8)).unwrap();
        codec.encode_post(1, &single(10)).unwrap();
        assert_eq!(codec.shapes.lock().unwrap().len(), 1);
        assert!(matches!(
            outcome_of(codec.classify_response(r#"{"id":"5","error":{"code":21104}}"#)),
            PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        for id in 2..(MAX_TRACKED_REQUEST_SHAPES as u64 + 50) {
            codec.encode_post(id, &single(id as i64)).unwrap();
        }
        assert!(codec.shapes.lock().unwrap().len() <= MAX_TRACKED_REQUEST_SHAPES);
    }

    #[test]
    fn idless_error_frame_is_an_outcome_not_a_non_rpc_frame() {
        let codec = LighterWsCodec::new();
        // docs: `error: {code, message}` with optional `id`. Without an id the request
        // (and whether it was a batch) is unknown, so the effect is Unknown.
        assert_eq!(
            codec.classify_response(r#"{"error":{"code":21104,"message":"invalid nonce"}}"#),
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Rejected {
                    status: None,
                    code: Some("21104".to_owned()),
                    message: "invalid nonce".to_owned(),
                    effect: RejectEffect::Unknown,
                },
            }
        );
        assert!(matches!(
            codec.classify_response(r#"{"type":"error","message":"internal"}"#),
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Uncertain { .. }
            }
        ));
    }

    #[tokio::test]
    async fn transport_surfaces_idless_error_reply_to_the_caller() {
        let server = TestWsServer::start(|mut ws| async move {
            let _ = ws
                .send(Message::Text(r#"{"type":"connected"}"#.into()))
                .await;
            while let Some(Ok(Message::Text(_))) = ws.next().await {
                let _ = ws
                    .send(Message::Text(
                        r#"{"error":{"code":21120,"message":"invalid signature"}}"#.into(),
                    ))
                    .await;
            }
        })
        .await;
        let mut cfg = WsExecutionConfig::new(server.ws_url());
        cfg.auto_reconnect = false;
        let (transport, mut rx) = WsExecutionTransport::spawn(cfg, LighterWsCodec::new()).unwrap();
        assert!(matches!(
            rx.recv().await.unwrap(),
            WsExecEvent::Connected { .. }
        ));
        transport
            .submit(
                LighterWsOp::send_tx(14, json!({"Nonce": 1}), Some(9), false).unwrap(),
                [0; 7],
            )
            .await
            .unwrap();
        let message = loop {
            match rx.recv().await.unwrap() {
                WsExecEvent::UnmatchedProtocolError { message, .. } => break message,
                WsExecEvent::PostSent { .. } => {}
                other => panic!("unexpected event: {other:?}"),
            }
        };
        assert!(message.contains("21120"), "{message}");
        transport.shutdown().await;
    }
}
