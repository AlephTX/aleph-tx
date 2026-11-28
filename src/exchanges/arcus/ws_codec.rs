//! Arcus WebSocket RPC (`post` / `get`) envelope serializer and response classifier.
//!
//! Aligns strictly with `docs/VENUE_AGNOSTIC_EXECUTION_INFRA_DESIGN_2026_11_28.md` §2.2A & §2.2B:
//! - Exact `modifyOrder` canonical Ed25519 signing payload (`op = 3`, lexical keys, `g = goodTilTime_us * 1000`).
//! - Exact `modifyOrder` JSON payload (`side`, `goodTilTime`, `clientTime`, `reduceOnly`, NO `orderSide`, NO `orderType`).
//! - Response classifier separating `202 ACK`, `200 Confirmed`, `OrderTransmissionFailed`
//!   (`errorType == "Transmission"` -> retryable unsent), `429 RateLimitedError` (`reason`, `retryAfterMs`),
//!   `ORDER_NOT_FOUND`, synchronous rejections, and `Uncertain`.

pub use super::private_ws::encode_ws_get_orders;
use super::{Market, Side, SignedRequest, TimeInForce, validate_price_tick};
use crate::transport::{PriorityLane, RejectEffect, http_rest::RateLimitReason};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signer, SigningKey};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};

/// Engine `rejectionReason`s that, on a `modifyOrder`, remove the original order as well
/// (modify-order.md: "If the engine rejects the modified order (for example
/// `POST_ONLY_WOULD_CROSS` or `MODIFY_SIZE_ALREADY_FILLED`), the original order is removed
/// too"). Other modify rejects are not listed: `ORDER_NOT_FOUND_FOR_MODIFY` is buffered and
/// may still replace a late placement with the modify's parameters (modify-order.md: "if
/// the target placement arrives shortly after, it is canceled (`MODIFY_CANCELED`) and
/// replaced with the modify's parameters"), `MODIFY_TPSL_NOT_SUPPORTED` leaves the TPSL
/// live, and `MODIFY_SUPERSEDED_BY_CANCEL` ends through the cancel's own terminal event.
const MODIFY_REJECTS_REMOVING_ORIGINAL: &[&str] =
    &["POST_ONLY_WOULD_CROSS", "MODIFY_SIZE_ALREADY_FILLED"];

/// Codes classified as a deterministic rejection even without an HTTP 4xx status. Being a
/// rejection says nothing about the original order; see [`reject_effect`].
const DETERMINISTIC_REJECT_CODES: &[&str] = &[
    "POST_ONLY_WOULD_CROSS",
    "MODIFY_SIZE_ALREADY_FILLED",
    "ORDER_NOT_FOUND_FOR_MODIFY",
    "MODIFY_TPSL_NOT_SUPPORTED",
    "MODIFY_SUPERSEDED_BY_CANCEL",
    "MARKET_POST_ONLY",
    "INVALID_SIGNATURE",
];

/// Supported Arcus WS `post` request types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArcusWsPostType {
    #[serde(rename = "placeOrder")]
    PlaceOrder,
    #[serde(rename = "modifyOrder")]
    ModifyOrder,
    #[serde(rename = "cancelOrder")]
    CancelOrder,
    /// Wire name is `cancelAllOrders` (orderoperations.md "Supported `post` methods"); the WS
    /// gateway does not accept the shorter `cancelAll`.
    #[serde(rename = "cancelAllOrders")]
    CancelAll,
    #[serde(rename = "scheduleCancel")]
    ScheduleCancel,
}

impl ArcusWsPostType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlaceOrder => "placeOrder",
            Self::ModifyOrder => "modifyOrder",
            Self::CancelOrder => "cancelOrder",
            Self::CancelAll => "cancelAllOrders",
            Self::ScheduleCancel => "scheduleCancel",
        }
    }

    pub const fn default_lane(self) -> PriorityLane {
        match self {
            Self::CancelOrder | Self::CancelAll | Self::ScheduleCancel => PriorityLane::Lane0High,
            Self::PlaceOrder | Self::ModifyOrder => PriorityLane::Lane1Normal,
        }
    }
}

/// Target identity for `modifyOrder` (mutually exclusive `orderId` or `clientId`).
///
/// The official docs conflict. modify-order.md requires "exactly one of `orderId` or
/// `clientId`" in the body and signs `(exactly one of id / c)`. authentication.md says
/// "For `modifyOrder`, `id` is **always required**". Only [`Self::OrderId`] satisfies both,
/// so callers should prefer it once the `202` / `orders` stream has supplied the server id.
/// [`Self::ClientId`] is kept for the modify-order.md form; if the venue enforces the
/// authentication.md rule, the request fails validation with HTTP `400`, which leaves the
/// original order untouched ([`RejectEffect::OriginalSurvives`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArcusModifyTarget<'a> {
    OrderId(&'a str),
    ClientId(&'a str),
}

/// Parameters for an Arcus `modifyOrder` (`op = 3`) request.
#[derive(Debug, Clone)]
pub struct ArcusModifyOrder<'a> {
    pub target: ArcusModifyTarget<'a>,
    pub side: Side,
    /// Total order quantity (including already-filled quantity).
    pub quantity: Decimal,
    pub price: Decimal,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    /// The resting order's microsecond `goodTilTime` from its placement. Required:
    /// modify-order.md says "echo the resting order's `goodTilTime` from placement" and "If
    /// it differs from the resting order's value, the order takes the new expiry", so a
    /// default would silently re-date the order. `None` is refused.
    ///
    /// The same field text also says the value "must be at least one month ahead of the
    /// current system timestamp", which an echoed value stops meeting once the order has
    /// rested past its last month. Only a past value is refused locally; a nearer value is
    /// left to the venue, whose HTTP `400` "leaves the original order untouched".
    pub good_til_time_us: Option<u64>,
}

/// Outbound signed Arcus WS RPC payload ready for connection-local `id` assignment.
#[derive(Debug, Clone)]
pub struct ArcusWsSignedPost {
    pub request_type: ArcusWsPostType,
    pub client_id: Option<String>,
    pub order_id: Option<String>,
    pub reduce_only: bool,
    pub api_key: String,
    pub timestamp_ns: u64,
    pub signature: String,
    pub payload: serde_json::Value,
}

impl ArcusWsSignedPost {
    /// Convert a REST [`SignedRequest`] into a WS `post` payload.
    pub fn from_signed_request(request: SignedRequest) -> Result<Self> {
        let request_type = match request.path {
            "/v1/placeOrder" => ArcusWsPostType::PlaceOrder,
            "/v1/modifyOrder" => ArcusWsPostType::ModifyOrder,
            "/v1/cancelOrder" => ArcusWsPostType::CancelOrder,
            "/v1/cancelAllOrders" | "/v1/cancelAll" => ArcusWsPostType::CancelAll,
            "/v1/scheduleCancel" => ArcusWsPostType::ScheduleCancel,
            other => bail!("Unsupported Arcus signed path for WS post: {other}"),
        };
        let client_id = request
            .body
            .get("clientId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let order_id = request
            .body
            .get("orderId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let reduce_only = request
            .body
            .get("reduceOnly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(Self {
            request_type,
            client_id,
            order_id,
            reduce_only,
            api_key: request.api_key,
            timestamp_ns: request.timestamp_ns,
            signature: request.signature,
            payload: request.body,
        })
    }

    pub fn lane(&self) -> PriorityLane {
        if self.reduce_only {
            PriorityLane::Lane0High
        } else {
            self.request_type.default_lane()
        }
    }

    /// Encode the complete Arcus WS `"post"` JSON envelope for connection-scoped `id`.
    pub fn encode_envelope(&self, id: u64) -> Result<String> {
        ensure!(id > 0, "Arcus WS post id must be >= 1");
        #[derive(Serialize)]
        struct Envelope<'a> {
            #[serde(rename = "type")]
            msg_type: &'static str,
            id: u64,
            request: Request<'a>,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Request<'a> {
            #[serde(rename = "type")]
            req_type: &'static str,
            payload: &'a serde_json::Value,
            api_key: &'a str,
            timestamp: String,
            signature: &'a str,
        }
        Ok(serde_json::to_string(&Envelope {
            msg_type: "post",
            id,
            request: Request {
                req_type: self.request_type.as_str(),
                payload: &self.payload,
                api_key: &self.api_key,
                timestamp: self.timestamp_ns.to_string(),
                signature: &self.signature,
            },
        })?)
    }
}

/// Standalone WS signer helper for `modifyOrder` (`op = 3`) matching §2.2A.
pub struct ArcusWsModifySigner {
    key: SigningKey,
    address: String,
    account_index: u8,
}

impl ArcusWsModifySigner {
    pub fn new(key: SigningKey, address: &str, account_index: u8) -> Result<Self> {
        super::super::hyperliquid::validate_hex(address, 20)?;
        ensure!(
            account_index < 10,
            "Arcus account index must be 0 through 9"
        );
        Ok(Self {
            key,
            address: address.to_ascii_lowercase(),
            account_index,
        })
    }

    /// Sign and build an exact Arcus WS `modifyOrder` payload per §2.2A.
    pub fn prepare_modify(
        &self,
        market: &Market,
        order: ArcusModifyOrder<'_>,
        timestamp_ns: u64,
    ) -> Result<ArcusWsSignedPost> {
        ensure!(timestamp_ns > 0, "Arcus timestamp must be positive");
        ensure!(
            market.status == "ONLINE" && market.contract_type == "PERPETUAL",
            "Arcus market is not an online perpetual"
        );
        let p = validate_price_tick(order.price, market.tick_size, &market.tick_tiers)?;
        let q = positive_units(order.quantity, market.step_size)?;
        ensure!(
            order.quantity >= market.min_order_size
                && order.quantity <= market.max_order_size
                && (order.reduce_only
                    || order
                        .quantity
                        .checked_mul(order.price)
                        .context("Arcus notional overflow")?
                        >= market.min_order_notional),
            "Arcus modify size/notional outside market limits"
        );

        // Echo of the placement expiry (see `ArcusModifyOrder::good_til_time_us`). An expiry
        // at or before `clientTime` can only fail or expire the replacement immediately.
        let expiry_us = order
            .good_til_time_us
            .context("Arcus modify requires the resting order's goodTilTime from placement")?;
        ensure!(
            expiry_us > timestamp_ns / 1_000,
            "Arcus modify goodTilTime must be after clientTime"
        );
        let expiry_ns = expiry_us
            .checked_mul(1_000)
            .context("Arcus expiry ns overflow")?;

        let (c, id, client_id, order_id) = match order.target {
            ArcusModifyTarget::ClientId(cid) => {
                super::validate_client_id(cid)?;
                (Some(cid), None, Some(cid.to_owned()), None)
            }
            ArcusModifyTarget::OrderId(oid) => {
                super::validate_id(oid)?;
                (None, Some(oid), None, Some(oid.to_owned()))
            }
        };

        // Canonical lexical payload for op = 3:
        // {"ad":"0x…","ai":N,[,"c":"…"],"ct":N,"g":N,[,"id":"…"],"m":N,"op":3,"p":N,"q":N,"r":0|1,"s":N,"t":N,"v":1}
        #[derive(Serialize)]
        struct CanonicalModify<'a> {
            ad: &'a str,
            ai: u8,
            #[serde(skip_serializing_if = "Option::is_none")]
            c: Option<&'a str>,
            ct: u64,
            g: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<&'a str>,
            m: u16,
            op: u8,
            p: u64,
            q: u64,
            r: u8,
            s: u8,
            t: u8,
            v: u8,
        }
        let canonical = CanonicalModify {
            ad: &self.address,
            ai: self.account_index,
            c,
            ct: timestamp_ns,
            g: expiry_ns,
            id,
            m: market.market_id,
            op: 3,
            p,
            q,
            r: u8::from(order.reduce_only),
            s: order.side as u8,
            t: order.time_in_force as u8,
            v: 1,
        };
        let canonical_bytes = serde_json::to_vec(&canonical)?;
        let api_key = hex::encode(self.key.verifying_key().to_bytes());
        let signature = hex::encode(self.key.sign(&canonical_bytes).to_bytes());

        // Exact §2.2A JSON body: `side` (NOT `orderSide`), NO `orderType`,
        // `goodTilTime`, `clientTime`, `reduceOnly`, and `orderId` XOR `clientId`.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct ModifyPayload<'a> {
            address: &'a str,
            account_index: u8,
            market_id: u16,
            #[serde(skip_serializing_if = "Option::is_none")]
            order_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            client_id: Option<&'a str>,
            quantity: String,
            price: String,
            side: Side,
            time_in_force: TimeInForce,
            reduce_only: bool,
            good_til_time: String,
            client_time: String,
        }
        let payload = serde_json::to_value(ModifyPayload {
            address: &self.address,
            account_index: self.account_index,
            market_id: market.market_id,
            order_id: id,
            client_id: c,
            quantity: order.quantity.normalize().to_string(),
            price: order.price.normalize().to_string(),
            side: order.side,
            time_in_force: order.time_in_force,
            reduce_only: order.reduce_only,
            good_til_time: expiry_us.to_string(),
            client_time: timestamp_ns.to_string(),
        })?;

        Ok(ArcusWsSignedPost {
            request_type: ArcusWsPostType::ModifyOrder,
            client_id,
            order_id,
            reduce_only: order.reduce_only,
            api_key,
            timestamp_ns,
            signature,
            payload,
        })
    }
}

fn positive_units(value: Decimal, step: Decimal) -> Result<u64> {
    ensure!(
        value > Decimal::ZERO
            && step > Decimal::ZERO
            && value.checked_rem(step) == Some(Decimal::ZERO),
        "Arcus price/size must align exactly to its market increment"
    );
    value
        .checked_div(step)
        .and_then(|q| q.to_u64())
        .context("Arcus tick or quantity overflow")
}

/// Classification of an inbound Arcus WS RPC response frame.
///
/// Every `200` and `202` order-mutation reply is an acknowledgement only (cancel-order.md:
/// "Treat both the `202` and `200` HTTP bodies as request acknowledgements; all definitive
/// state lives on the WebSocket"). No variant here authorizes releasing risk; terminal
/// evidence comes from the `orders` / `userFills` channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArcusWsResponseClass {
    /// Frame is a streaming channel/heartbeat frame rather than a `post`/`get` response.
    NotRpcResponse,
    /// Gateway accepted request (`202` / `ACK`), order is NOT yet guaranteed resting on book.
    ///
    /// A cancel echoes exactly one of `orderId` / `clientId`, so a cancel by client id may
    /// carry no `order_id`. Only acks of id-free methods (`cancelAllOrders`,
    /// `scheduleCancel`, `setLeverage`, `adjustIsolatedMargin`) may carry neither; a
    /// `placeOrder` / `modifyOrder` / `cancelOrder` ack without an id is
    /// [`Self::Uncertain`].
    Accepted202 {
        id: Option<u64>,
        order_id: Option<String>,
        client_id: Option<String>,
    },
    /// `200` reply whose body `status` is not `REJECTED`. For a cancel this may read
    /// `CANCELED` or `FILLED`; the docs call it best-effort enrichment, so `status` is
    /// informational and never terminal evidence.
    Confirmed200 {
        id: Option<u64>,
        order_id: Option<String>,
        client_id: Option<String>,
        status: String,
    },
    /// Gateway failed to transmit order to matching engine (`errorType == "Transmission"`): safe to retry.
    OrderTransmissionFailed {
        id: Option<u64>,
        client_id: Option<String>,
        message: String,
    },
    /// Rate-limit error (`429` / `RateLimitedError`) with exact millisecond backoff.
    RateLimited429 {
        id: Option<u64>,
        reason: RateLimitReason,
        retry_after_ms: u64,
        client_ids: Vec<String>,
        message: String,
    },
    /// Venue reported `ORDER_NOT_FOUND` (must NOT release Pre-ACK/202 cancel reserve in OMS).
    OrderNotFound {
        id: Option<u64>,
        client_id: Option<String>,
        order_id: Option<String>,
        message: String,
    },
    /// Deterministic rejection: HTTP 400/401/403/422, a `200` body with `status: REJECTED`,
    /// or a known engine `rejectionReason`. `effect` says what happened to the original
    /// order; see [`reject_effect`]. For a `modifyOrder`, [`RejectEffect::Unknown`] means
    /// the original or its replacement may be live: reserve `max(old, new)` until the
    /// `orders` channel resolves it (for example `ORDER_NOT_FOUND_FOR_MODIFY`, which is
    /// buffered and may still apply).
    Rejected {
        id: Option<u64>,
        status: Option<u16>,
        code: Option<String>,
        message: String,
        effect: RejectEffect,
    },
    /// `get orders` reconciliation payload.
    GetOrdersResponse {
        id: Option<u64>,
        raw_payload: serde_json::Value,
    },
    /// Any ambiguous or malformed response (including non-monotonic ID errors without `id`).
    Uncertain {
        id: Option<u64>,
        status: Option<u16>,
        message: String,
    },
}

/// What a rejection did to the original order.
///
/// - HTTP `4xx` (other than `429`, classified earlier) is a gateway refusal that never
///   reached the engine, so the original survives. modify-order.md: "a request rejected with
///   HTTP `400` leaves the original order untouched"; its `401` (missing or invalid API key,
///   stale `clientTime`) and `403` (address / `accountIndex` mismatch, account blocked) are
///   gateway checks of the same request ahead of the engine, which modify-order.md says is
///   only reached once "the signed request was validated by the gateway and forwarded".
/// - An engine reject of a `modifyOrder` (status `200` or absent, no `error` object) with
///   `POST_ONLY_WOULD_CROSS` or `MODIFY_SIZE_ALREADY_FILLED` removes the original too
///   (modify-order.md: "If the engine rejects the modified order ... the original order is
///   removed too"). This needs the echoed `method`; without it the request kind is unknown.
/// - Anything else is [`RejectEffect::Unknown`], which keeps the reservation until the
///   `orders` channel shows the outcome. For a `modifyOrder`, `Unknown` means the original
///   or its replacement may be live, so the reservation must cover `max(old, new)`. That
///   includes `ORDER_NOT_FOUND_FOR_MODIFY`, which is buffered and may still replace a late
///   placement with the modify's parameters.
pub fn reject_effect(method: &str, status: Option<u16>, code: Option<&str>) -> RejectEffect {
    engine_reject_effect(method, status, false, code)
}

fn engine_reject_effect(
    method: &str,
    status: Option<u16>,
    has_error_object: bool,
    code: Option<&str>,
) -> RejectEffect {
    match status {
        Some(429) => RejectEffect::Unknown,
        Some(400..=499) => RejectEffect::OriginalSurvives,
        None | Some(200)
            if !has_error_object
                && method == ArcusWsPostType::ModifyOrder.as_str()
                && code.is_some_and(|c| MODIFY_REJECTS_REMOVING_ORIGINAL.contains(&c)) =>
        {
            RejectEffect::OriginalRemoved
        }
        _ => RejectEffect::Unknown,
    }
}

/// True when `token` appears in `haystack` as a whole identifier, so `ORDER_NOT_FOUND`
/// does not match inside `ORDER_NOT_FOUND_FOR_MODIFY`.
fn contains_code_token(haystack: &str, token: &str) -> bool {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    haystack.match_indices(token).any(|(start, _)| {
        let before = haystack[..start].chars().next_back();
        let after = haystack[start + token.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// Classify a raw Arcus WS text frame as an RPC response (or `NotRpcResponse`).
pub fn classify_ws_response(raw: &str) -> ArcusWsResponseClass {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return ArcusWsResponseClass::Uncertain {
            id: None,
            status: None,
            message: "malformed JSON WS frame".to_owned(),
        };
    };
    classify_ws_value(&val)
}

/// Classify a parsed Arcus WS frame.
///
/// Accepts the documented RPC response (`{"method","id","status","result"|"error":{..}}`,
/// orderoperations.md "RPC Response") as well as the flat legacy shapes with top-level or
/// `data`-nested fields, which the mock venue and older fixtures emit.
pub fn classify_ws_value(val: &serde_json::Value) -> ArcusWsResponseClass {
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    // `degraded` is a pending-subscription notice (websocket.md "Degraded subscribe"), not an
    // RPC reply.
    if matches!(
        msg_type,
        "connected"
            | "subscribed"
            | "unsubscribed"
            | "degraded"
            | "channel_data"
            | "pong"
            | "ping"
            | "heartbeat"
    ) {
        return ArcusWsResponseClass::NotRpcResponse;
    }

    let id = val.get("id").and_then(|v| v.as_u64());
    // Ignore public frames that carry string market id (`"id": "BTC-USD"`) without RPC type.
    if val.get("id").is_some_and(|v| v.is_string()) && msg_type.is_empty() {
        return ArcusWsResponseClass::NotRpcResponse;
    }

    // Arcus WS RPC envelopes may nest payload under `result` (live `get orders`),
    // `data`, `response`, or `payload`.
    let body = val
        .get("result")
        .or_else(|| val.get("data"))
        .or_else(|| val.get("response"))
        .or_else(|| val.get("payload"))
        .unwrap_or(val);
    // Documented failure shape: `"error": {"type","message","errorType","retryAfterMs",..}`.
    let err_obj = val
        .get("error")
        .filter(|v| v.is_object())
        .or_else(|| body.get("error").filter(|v| v.is_object()));

    let http_status = val
        .get("status")
        .and_then(|v| v.as_u64())
        .or_else(|| body.get("httpStatus").and_then(|v| v.as_u64()))
        .and_then(|s| u16::try_from(s).ok());

    let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let has_err_fields = val.get("error").is_some_and(|v| !v.is_null())
        || val.get("errorType").is_some_and(|v| !v.is_null())
        || body.get("error").is_some_and(|v| !v.is_null())
        || body.get("errorType").is_some_and(|v| !v.is_null());
    if msg_type != "error"
        && !has_err_fields
        && http_status.is_none_or(|s| s == 200)
        && body.get("openOrders").is_some()
        && (msg_type == "get" || method == "orders")
    {
        return ArcusWsResponseClass::GetOrdersResponse {
            id,
            raw_payload: body.clone(),
        };
    }

    let str_field = |obj: &serde_json::Value, key: &str| -> Option<String> {
        obj.get(key).and_then(|v| v.as_str()).map(str::to_owned)
    };
    let err_field = |key: &str| err_obj.and_then(|e| str_field(e, key));
    let u64_field = |key: &str| {
        err_obj
            .and_then(|e| e.get(key))
            .or_else(|| body.get(key))
            .or_else(|| val.get(key))
            .and_then(|v| v.as_u64())
    };

    let error_type = err_field("errorType")
        .or_else(|| str_field(body, "errorType"))
        .or_else(|| str_field(val, "errorType"));
    let rejection_reason =
        str_field(body, "rejectionReason").or_else(|| str_field(val, "rejectionReason"));
    let code = str_field(body, "code")
        .or_else(|| str_field(val, "code"))
        .or_else(|| rejection_reason.clone())
        .or_else(|| error_type.clone().filter(|t| t != "Transmission"));
    let err_str = str_field(body, "error")
        .or_else(|| str_field(val, "error"))
        .or_else(|| err_field("type"));
    let msg_str = err_field("message")
        .or_else(|| str_field(body, "message"))
        .or_else(|| str_field(val, "message"));
    let status_str = str_field(body, "status").or_else(|| {
        val.get("status")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    });
    let client_id = str_field(body, "clientId").or_else(|| str_field(val, "clientId"));
    let order_id = str_field(body, "orderId")
        .or_else(|| str_field(val, "orderId"))
        .filter(|s| !s.is_empty());

    let combined_msg = msg_str
        .clone()
        .or_else(|| err_str.clone())
        .or_else(|| code.clone())
        .unwrap_or_default();
    let message_or = |fallback: &str| {
        if combined_msg.is_empty() {
            fallback.to_owned()
        } else {
            combined_msg.clone()
        }
    };

    // 1. OrderTransmissionFailed -> guaranteed unsent, retryable!
    if error_type.as_deref() == Some("Transmission")
        || code.as_deref() == Some("OrderTransmissionFailed")
        || err_str.as_deref() == Some("OrderTransmissionFailed")
    {
        return ArcusWsResponseClass::OrderTransmissionFailed {
            id,
            client_id,
            message: message_or("OrderTransmissionFailed"),
        };
    }

    // 2. 429 RateLimitedError
    if http_status == Some(429)
        || code.as_deref() == Some("RateLimitedError")
        || err_str.as_deref() == Some("RateLimitedError")
        || error_type.as_deref() == Some("RateLimit")
    {
        let reason_raw = err_field("reason")
            .or_else(|| str_field(body, "reason"))
            .or_else(|| str_field(val, "reason"));
        let retry_after_ms = u64_field("retryAfterMs").unwrap_or(1_000);
        let mut client_ids = Vec::new();
        if let Some(arr) = err_obj
            .and_then(|e| e.get("clientIds"))
            .or_else(|| body.get("clientIds"))
            .or_else(|| val.get("clientIds"))
            .and_then(|v| v.as_array())
        {
            for item in arr {
                if let Some(s) = item.as_str() {
                    client_ids.push(s.to_owned());
                }
            }
        }
        if let Some(cid) = &client_id
            && !client_ids.iter().any(|c| c == cid)
        {
            client_ids.push(cid.clone());
        }
        return ArcusWsResponseClass::RateLimited429 {
            id,
            reason: RateLimitReason::parse(reason_raw.as_deref()),
            retry_after_ms,
            client_ids,
            message: message_or("RateLimitedError"),
        };
    }

    // 3. ORDER_NOT_FOUND (cancel only). Matched as a whole token: the modify reason
    // `ORDER_NOT_FOUND_FOR_MODIFY` is a buffered reject, not a missing cancel target.
    if code.as_deref() == Some("ORDER_NOT_FOUND")
        || err_str.as_deref() == Some("ORDER_NOT_FOUND")
        || contains_code_token(&combined_msg, "ORDER_NOT_FOUND")
    {
        return ArcusWsResponseClass::OrderNotFound {
            id,
            client_id,
            order_id,
            message: message_or("ORDER_NOT_FOUND"),
        };
    }

    // 4. 202 ACK. Cancel acks echo exactly one of `orderId` / `clientId` (cancel-order.md),
    // and cancel-all acks read `CANCEL_ALL_ACKNOWLEDGED` with neither.
    // Any error marker (an `error` / `errorType` field of any JSON type, or an error frame)
    // rules out a success class: such a reply falls through to rejection or `Uncertain`.
    let error_marked = msg_type == "error" || has_err_fields;
    let ack_status = status_str
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("ACK") || s.ends_with("ACKNOWLEDGED"));
    if !error_marked
        && (http_status == Some(202) || (ack_status && http_status.is_none_or(|s| s == 200)))
    {
        // Only methods whose documented ack carries no order id may omit both ids
        // (cancel-all-open-orders.md: `CANCEL_ALL_ACKNOWLEDGED`; orderoperations.md:
        // `setLeverage` / `adjustIsolatedMargin` reply `status: ACK`). A `placeOrder` /
        // `modifyOrder` / `cancelOrder` ack is documented to echo `orderId` / `clientId`
        // (modify-order.md "In both cases the body echoes `orderId` / `clientId`"), so one
        // without either cannot be correlated, however well-formed its `status: ACK`. A
        // reply without `method` (legacy flat shape) is accepted only with
        // `CANCEL_ALL_ACKNOWLEDGED`, the one documented id-free ack status.
        let id_free_ack = matches!(
            method,
            "cancelAllOrders" | "scheduleCancel" | "setLeverage" | "adjustIsolatedMargin"
        ) || (method.is_empty()
            && status_str
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("CANCEL_ALL_ACKNOWLEDGED")));
        if order_id.is_some() || client_id.is_some() || id_free_ack {
            return ArcusWsResponseClass::Accepted202 {
                id,
                order_id,
                client_id,
            };
        }
        return ArcusWsResponseClass::Uncertain {
            id,
            status: http_status.or(Some(202)),
            message: "202 ACK missing orderId and clientId".to_owned(),
        };
    }

    // 5. Deterministic rejection: HTTP 4xx, a `200` whose body says `REJECTED`, or a known
    // engine reason. Checked before the `200` branch so engine rejects are reachable.
    let status_rejected = status_str
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("REJECTED"));
    let ok_or_absent = http_status.is_none_or(|s| s == 200);
    if matches!(http_status, Some(400 | 401 | 403 | 422))
        || (ok_or_absent && err_obj.is_none() && (status_rejected || rejection_reason.is_some()))
        || code
            .as_deref()
            .is_some_and(|c| DETERMINISTIC_REJECT_CODES.contains(&c))
    {
        return ArcusWsResponseClass::Rejected {
            id,
            status: http_status,
            effect: engine_reject_effect(method, http_status, err_obj.is_some(), code.as_deref()),
            code,
            message: message_or("request rejected"),
        };
    }

    // 6. `200` acknowledgement. `CANCELED` / `FILLED` on a cancel is best-effort state and
    // is carried in `status` only; the OMS waits for the `orders` channel.
    if !error_marked
        && (http_status == Some(200)
            || (http_status.is_none()
                && status_str.as_deref().is_some_and(|s| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        "ok" | "open"
                            | "success"
                            | "canceled"
                            | "cancelled"
                            | "filled"
                            | "scheduled"
                            | "disarmed"
                    )
                })))
    {
        return ArcusWsResponseClass::Confirmed200 {
            id,
            order_id,
            client_id,
            status: status_str.unwrap_or_else(|| "OK".to_owned()),
        };
    }

    // 7. Monotonic ID / generic `error` frame or 5xx -> Uncertain unless explicitly 4xx.
    if error_marked || err_str.is_some() || err_obj.is_some() || http_status.is_some() {
        return ArcusWsResponseClass::Uncertain {
            id,
            status: http_status,
            message: message_or("unclassified WS error response"),
        };
    }

    ArcusWsResponseClass::NotRpcResponse
}

/// Default venue-codec adapter connecting [`ArcusWsSignedPost`] to [`crate::transport::ws_exec::WsExecutionTransport`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ArcusWsCodec;

impl crate::transport::ws_exec::WsPostCodec<ArcusWsSignedPost> for ArcusWsCodec {
    fn encode_post(&self, id: u64, op: &ArcusWsSignedPost) -> Result<String> {
        op.encode_envelope(id)
    }

    fn classify_response(&self, frame_text: &str) -> crate::transport::ws_exec::WsRpcReply {
        use crate::transport::ws_exec::PostOutcome;
        match classify_ws_response(frame_text) {
            ArcusWsResponseClass::NotRpcResponse => {
                crate::transport::ws_exec::WsRpcReply::NonRpcFrame
            }
            ArcusWsResponseClass::Accepted202 {
                id,
                order_id,
                client_id,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Accepted202 {
                    order_id,
                    client_id,
                },
            },
            ArcusWsResponseClass::Confirmed200 {
                id,
                order_id,
                client_id,
                status,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Confirmed200 {
                    order_id,
                    client_id,
                    status,
                },
            },
            ArcusWsResponseClass::OrderTransmissionFailed {
                id,
                client_id: _,
                message,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::TransmissionFailed { message },
            },
            ArcusWsResponseClass::RateLimited429 {
                id,
                reason,
                retry_after_ms,
                client_ids: _,
                message,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::RateLimited429 {
                    reason,
                    retry_after_ms,
                    message,
                },
            },
            ArcusWsResponseClass::OrderNotFound {
                id,
                client_id,
                order_id,
                message,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::OrderNotFound {
                    client_id,
                    order_id,
                    message,
                },
            },
            ArcusWsResponseClass::Rejected {
                id,
                status,
                code,
                message,
                effect,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Rejected {
                    status,
                    code,
                    message,
                    effect,
                },
            },
            ArcusWsResponseClass::GetOrdersResponse { id, raw_payload: _ } => {
                crate::transport::ws_exec::WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::Confirmed200 {
                        order_id: None,
                        client_id: None,
                        status: "GET_ORDERS".to_owned(),
                    },
                }
            }
            ArcusWsResponseClass::Uncertain {
                id,
                status,
                message,
            } => crate::transport::ws_exec::WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Uncertain { status, message },
            },
        }
    }

    fn is_place_for(&self, op: &ArcusWsSignedPost, client_id: &str) -> bool {
        op.request_type == ArcusWsPostType::PlaceOrder && op.client_id.as_deref() == Some(client_id)
    }

    fn is_cancel_for<'a>(&self, op: &'a ArcusWsSignedPost) -> Option<&'a str> {
        if op.request_type == ArcusWsPostType::CancelOrder {
            op.client_id.as_deref()
        } else {
            None
        }
    }

    fn lane_of(&self, op: &ArcusWsSignedPost) -> PriorityLane {
        op.lane()
    }

    fn client_id_of<'a>(&self, op: &'a ArcusWsSignedPost) -> Option<&'a str> {
        op.client_id.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::arcus::{ArcusSigner, LimitOrder};
    use ed25519_dalek::{Signature, Verifier};

    const ADDRESS: &str = "0x11111111111111111111111111111111111111Ab";
    const TS: u64 = 1_800_000_000_000_000_000;

    fn test_market() -> Market {
        serde_json::from_value(serde_json::json!({
            "marketId": 15,
            "marketDisplayName": "NVDA-USD",
            "status": "ONLINE",
            "type": "PERPETUAL",
            "baseAsset": "NVDA",
            "quoteAsset": "USD",
            "tickSize": "0.01",
            "stepSize": "0.01",
            "minOrderSize": "0.01",
            "maxOrderSize": "1000",
            "minOrderNotional": "5"
        }))
        .unwrap()
    }

    #[test]
    fn modify_order_ws_envelope_matches_section_2_2_a_exact_schema_and_op3_sig() {
        let key = SigningKey::from_bytes(&[9; 32]);
        let verifying = key.verifying_key();
        let ws_signer = ArcusWsModifySigner::new(key, ADDRESS, 3).unwrap();
        let post = ws_signer
            .prepare_modify(
                &test_market(),
                ArcusModifyOrder {
                    target: ArcusModifyTarget::ClientId("a-0001-000000000007"),
                    side: Side::Buy,
                    quantity: Decimal::new(150, 2),
                    price: Decimal::new(12550, 2),
                    time_in_force: TimeInForce::Alo,
                    reduce_only: true,
                    good_til_time_us: Some(1_803_456_000_000_000),
                },
                TS,
            )
            .unwrap();

        let encoded = post.encode_envelope(7).unwrap();
        let v: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(v["type"], "post");
        assert_eq!(v["id"], 7);
        assert_eq!(v["request"]["type"], "modifyOrder");
        assert_eq!(v["request"]["timestamp"], TS.to_string());

        let payload = &v["request"]["payload"];
        assert_eq!(payload["address"], ADDRESS.to_ascii_lowercase());
        assert_eq!(payload["accountIndex"], 3);
        assert_eq!(payload["marketId"], 15);
        assert_eq!(payload["clientId"], "a-0001-000000000007");
        assert!(payload.get("orderId").is_none());
        assert_eq!(payload["side"], "BUY");
        assert!(payload.get("orderSide").is_none());
        assert!(payload.get("orderType").is_none());
        assert_eq!(payload["quantity"], "1.5");
        assert_eq!(payload["price"], "125.5");
        assert_eq!(payload["timeInForce"], "ALO");
        assert_eq!(payload["reduceOnly"], true);
        assert_eq!(payload["goodTilTime"], "1803456000000000");
        assert_eq!(payload["clientTime"], TS.to_string());

        let canonical = br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":3,"c":"a-0001-000000000007","ct":1800000000000000000,"g":1803456000000000000,"m":15,"op":3,"p":12550,"q":150,"r":1,"s":0,"t":3,"v":1}"#;
        let sig = Signature::from_slice(&hex::decode(&post.signature).unwrap()).unwrap();
        verifying.verify(canonical, &sig).unwrap();
    }

    #[test]
    fn place_cancel_schedule_and_get_envelopes_encode_cleanly() {
        let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ADDRESS, 1).unwrap();
        let market = test_market();
        let place = signer
            .place_limit(
                &market,
                LimitOrder {
                    side: Side::Sell,
                    quantity: Decimal::new(10, 2),
                    price: Decimal::new(12500, 2),
                    time_in_force: TimeInForce::Gtt,
                    reduce_only: false,
                    client_id: "a-0001-000000000001",
                },
                TS,
            )
            .unwrap();
        let ws_place = ArcusWsSignedPost::from_signed_request(place).unwrap();
        assert_eq!(ws_place.lane(), PriorityLane::Lane1Normal);
        let env: serde_json::Value =
            serde_json::from_str(&ws_place.encode_envelope(1).unwrap()).unwrap();
        assert_eq!(env["request"]["type"], "placeOrder");
        assert_eq!(env["request"]["payload"]["orderSide"], "SELL");

        let cancel = signer
            .cancel_by_client_id(15, "a-0001-000000000001", TS + 1)
            .unwrap();
        let ws_cancel = ArcusWsSignedPost::from_signed_request(cancel).unwrap();
        assert_eq!(ws_cancel.lane(), PriorityLane::Lane0High);

        // Regression: the WS post method is `cancelAllOrders` (orderoperations.md), not
        // `cancelAll`, which the gateway does not list.
        let cancel_all = signer.cancel_all(Some(15), TS + 2).unwrap();
        let ws_cancel_all = ArcusWsSignedPost::from_signed_request(cancel_all).unwrap();
        assert_eq!(ws_cancel_all.request_type, ArcusWsPostType::CancelAll);
        assert_eq!(ws_cancel_all.lane(), PriorityLane::Lane0High);
        let ca: serde_json::Value =
            serde_json::from_str(&ws_cancel_all.encode_envelope(2).unwrap()).unwrap();
        assert_eq!(ca["request"]["type"], "cancelAllOrders");
        assert_eq!(
            serde_json::to_value(ArcusWsPostType::CancelAll).unwrap(),
            "cancelAllOrders"
        );

        let get_orders = encode_ws_get_orders(42, ADDRESS, 1, Some("NVDA-USD")).unwrap();
        let get_v: serde_json::Value = serde_json::from_str(&get_orders).unwrap();
        assert_eq!(get_v["type"], "get");
        assert_eq!(get_v["id"], 42);
        assert_eq!(get_v["request"]["type"], "orders");
        assert_eq!(get_v["request"]["payload"]["accountIndex"], 1);
        assert_eq!(get_v["request"]["payload"]["market"], "NVDA-USD");
    }

    #[test]
    fn response_classifier_separates_202_transmission_429_not_found_and_uncertain() {
        assert_eq!(
            classify_ws_response(
                r#"{"type":"post","id":3,"status":202,"data":{"orderId":"ord-99","clientId":"cid-1","status":"ACK"}}"#
            ),
            ArcusWsResponseClass::Accepted202 {
                id: Some(3),
                order_id: Some("ord-99".into()),
                client_id: Some("cid-1".into()),
            }
        );

        assert_eq!(
            classify_ws_response(
                r#"{"type":"error","id":4,"errorType":"Transmission","error":"OrderTransmissionFailed","clientId":"cid-2"}"#
            ),
            ArcusWsResponseClass::OrderTransmissionFailed {
                id: Some(4),
                client_id: Some("cid-2".into()),
                message: "OrderTransmissionFailed".into(),
            }
        );

        assert_eq!(
            classify_ws_response(
                r#"{"type":"error","id":5,"status":429,"code":"RateLimitedError","reason":"account_empty","retryAfterMs":450,"clientIds":["cid-3"]}"#
            ),
            ArcusWsResponseClass::RateLimited429 {
                id: Some(5),
                reason: RateLimitReason::AccountEmpty,
                retry_after_ms: 450,
                client_ids: vec!["cid-3".into()],
                message: "RateLimitedError".into(),
            }
        );

        assert_eq!(
            classify_ws_response(
                r#"{"type":"error","id":6,"status":404,"code":"ORDER_NOT_FOUND","clientId":"cid-4"}"#
            ),
            ArcusWsResponseClass::OrderNotFound {
                id: Some(6),
                client_id: Some("cid-4".into()),
                order_id: None,
                message: "ORDER_NOT_FOUND".into(),
            }
        );

        assert!(matches!(
            classify_ws_response(r#"{"type":"error","message":"non-monotonic id"}"#),
            ArcusWsResponseClass::Uncertain { id: None, .. }
        ));

        // P1 fix: failed `get orders` MUST NOT classify as GetOrdersResponse / Confirmed200.
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"orders","id":7,"status":429,"errorType":"RateLimit","error":"RateLimitedError","reason":"ip","retryAfterMs":250}"#
            ),
            ArcusWsResponseClass::RateLimited429 { id: Some(7), .. }
        ));
        use crate::transport::ws_exec::WsPostCodec;
        let codec = ArcusWsCodec;
        assert!(matches!(
            codec.classify_response(
                r#"{"method":"orders","id":8,"status":500,"error":"internal error"}"#
            ),
            crate::transport::ws_exec::WsRpcReply::Outcome {
                id: Some(8),
                outcome: crate::transport::ws_exec::PostOutcome::Uncertain { .. },
            }
        ));
    }

    fn outcome_of(frame: &str) -> crate::transport::ws_exec::PostOutcome {
        use crate::transport::ws_exec::{WsPostCodec, WsRpcReply};
        match ArcusWsCodec.classify_response(frame) {
            WsRpcReply::Outcome { outcome, .. } => outcome,
            WsRpcReply::NonRpcFrame => panic!("expected RPC outcome for {frame}"),
        }
    }

    #[test]
    fn cancel_202_echoing_only_client_id_is_an_ack_not_uncertain() {
        use crate::transport::ws_exec::PostOutcome;
        // cancel-order.md: the body "echoes exactly one of `orderId` ... or `clientId`".
        let frame = r#"{"method":"cancelOrder","id":11,"status":202,"result":{"clientId":"a-0001-000000000001","marketId":15,"marketDisplayName":"NVDA-USD","status":"CANCEL_ACKNOWLEDGED","updateTime":1800000000000000}}"#;
        assert_eq!(
            classify_ws_response(frame),
            ArcusWsResponseClass::Accepted202 {
                id: Some(11),
                order_id: None,
                client_id: Some("a-0001-000000000001".into()),
            }
        );
        assert_eq!(
            outcome_of(frame),
            PostOutcome::Accepted202 {
                order_id: None,
                client_id: Some("a-0001-000000000001".into()),
            }
        );
        // cancel-all-open-orders.md: `202` with `CANCEL_ALL_ACKNOWLEDGED` and no order ids.
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"cancelAllOrders","id":12,"status":202,"result":{"status":"CANCEL_ALL_ACKNOWLEDGED"}}"#
            ),
            ArcusWsResponseClass::Accepted202 {
                id: Some(12),
                order_id: None,
                client_id: None,
            }
        ));
        // A `placeOrder` ack without either id is still uncorrelatable.
        assert!(matches!(
            classify_ws_response(r#"{"method":"placeOrder","id":13,"status":202,"result":{}}"#),
            ArcusWsResponseClass::Uncertain { id: Some(13), .. }
        ));
    }

    #[test]
    fn error_marked_replies_are_never_success_classes() {
        // A flat string `error`, a string `errorType`, or an error frame must never be read
        // as `Confirmed200` / `Accepted202`, whatever the status says.
        let frames = [
            r#"{"method":"cancelOrder","id":21,"status":200,"orderId":"o-1","error":"INTERNAL_TIMEOUT"}"#,
            r#"{"method":"cancelOrder","id":21,"status":200,"orderId":"o-1","errorType":"Internal"}"#,
            r#"{"type":"error","method":"cancelOrder","id":21,"status":200,"orderId":"o-1"}"#,
            r#"{"method":"cancelOrder","id":21,"status":202,"clientId":"c-1","error":"INTERNAL_TIMEOUT"}"#,
            r#"{"type":"error","method":"cancelAllOrders","id":21,"status":202}"#,
            r#"{"id":21,"status":"CANCELED","orderId":"o-1","error":"INTERNAL_TIMEOUT"}"#,
        ];
        for frame in frames {
            assert!(
                matches!(
                    classify_ws_response(frame),
                    ArcusWsResponseClass::Uncertain { id: Some(21), .. }
                ),
                "{frame} -> {:?}",
                classify_ws_response(frame)
            );
        }
        // Explicit JSON `null` on `error` / `errorType` does not invalidate a valid 200/202 ack.
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"cancelOrder","id":22,"status":200,"orderId":"o-1","error":null,"errorType":null}"#,
            ),
            ArcusWsResponseClass::Confirmed200 {
                id: Some(22),
                order_id: Some(_),
                ..
            }
        ));
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"placeOrder","id":23,"status":202,"clientId":"c-1","error":null}"#,
            ),
            ArcusWsResponseClass::Accepted202 { id: Some(23), .. }
        ));
    }

    #[test]
    fn documented_ack_shape_without_ids_is_uncertain_for_order_writes() {
        use crate::transport::ws_exec::PostOutcome;
        // orderoperations.md "RPC Response" shape with the ids stripped. Used to classify as
        // `Accepted202 { None, None }` because `status: ACK` alone made it "id-free".
        for method in ["placeOrder", "modifyOrder", "cancelOrder"] {
            let frame = format!(
                r#"{{"method":"{method}","id":14,"status":202,"result":{{"status":"ACK"}}}}"#
            );
            assert!(
                matches!(
                    classify_ws_response(&frame),
                    ArcusWsResponseClass::Uncertain {
                        id: Some(14),
                        status: Some(202),
                        ..
                    }
                ),
                "{method}"
            );
            assert!(matches!(outcome_of(&frame), PostOutcome::Uncertain { .. }));
        }
        // The same shape for a documented id-free method stays an ack.
        for method in ["scheduleCancel", "setLeverage", "adjustIsolatedMargin"] {
            let frame = format!(
                r#"{{"method":"{method}","id":15,"status":202,"result":{{"status":"ACK"}}}}"#
            );
            assert!(
                matches!(
                    classify_ws_response(&frame),
                    ArcusWsResponseClass::Accepted202 {
                        id: Some(15),
                        order_id: None,
                        client_id: None,
                    }
                ),
                "{method}"
            );
        }
        // Without `method`, only the documented cancel-all status is id-free.
        assert!(matches!(
            classify_ws_response(r#"{"type":"post","id":16,"status":202,"data":{"status":"ACK"}}"#),
            ArcusWsResponseClass::Uncertain { id: Some(16), .. }
        ));
        assert!(matches!(
            classify_ws_response(
                r#"{"type":"post","id":17,"status":202,"data":{"status":"CANCEL_ALL_ACKNOWLEDGED"}}"#
            ),
            ArcusWsResponseClass::Accepted202 { id: Some(17), .. }
        ));
    }

    #[test]
    fn status_200_parses_body_status_and_rejected_is_a_reject_with_effect() {
        use crate::transport::ws_exec::PostOutcome;
        // Cancel `200` with `REJECTED` + `rejectionReason` used to be `Confirmed200`.
        // `MARKET_HALTED` is a documented reason (cancel-order.md rejection table).
        let rejected_cancel = r#"{"method":"cancelOrder","id":21,"status":200,"result":{"orderId":"ord-7","status":"REJECTED","rejectionReason":"MARKET_HALTED"}}"#;
        assert_eq!(
            outcome_of(rejected_cancel),
            PostOutcome::Rejected {
                status: Some(200),
                code: Some("MARKET_HALTED".into()),
                message: "MARKET_HALTED".into(),
                effect: RejectEffect::Unknown,
            }
        );
        // Engine reject of a modify removes the original (modify-order.md).
        let rejected_modify = r#"{"method":"modifyOrder","id":22,"status":200,"result":{"orderId":"ord-8","status":"REJECTED","rejectionReason":"POST_ONLY_WOULD_CROSS"}}"#;
        assert!(matches!(
            outcome_of(rejected_modify),
            PostOutcome::Rejected {
                code: Some(ref c),
                effect: RejectEffect::OriginalRemoved,
                ..
            } if c == "POST_ONLY_WOULD_CROSS"
        ));
        let already_filled = r#"{"method":"modifyOrder","id":23,"status":200,"result":{"orderId":"ord-9","status":"REJECTED","rejectionReason":"MODIFY_SIZE_ALREADY_FILLED"}}"#;
        assert!(matches!(
            outcome_of(already_filled),
            PostOutcome::Rejected {
                effect: RejectEffect::OriginalRemoved,
                ..
            }
        ));
        // FILLED / CANCELED on a cancel stay acknowledgements carrying the status.
        for st in ["FILLED", "CANCELED"] {
            let frame = format!(
                r#"{{"method":"cancelOrder","id":24,"status":200,"result":{{"orderId":"ord-10","status":"{st}"}}}}"#
            );
            assert_eq!(
                outcome_of(&frame),
                PostOutcome::Confirmed200 {
                    order_id: Some("ord-10".into()),
                    client_id: None,
                    status: st.into(),
                }
            );
        }
    }

    #[test]
    fn reject_effect_distinguishes_http_400_engine_modify_reject_and_unknown() {
        use crate::transport::ws_exec::PostOutcome;
        // HTTP 400 leaves the original untouched, even with a modify engine-style code.
        let bad_request = r#"{"method":"modifyOrder","id":31,"status":400,"error":{"type":"InvalidRequest","message":"orderId and clientId are mutually exclusive","errorType":"InvalidRequest"}}"#;
        assert!(matches!(
            outcome_of(bad_request),
            PostOutcome::Rejected {
                status: Some(400),
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));
        // Engine reason without a 4xx and without `method`: request kind unknown -> Unknown.
        assert!(matches!(
            outcome_of(r#"{"id":32,"rejectionReason":"POST_ONLY_WOULD_CROSS"}"#),
            PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        // Buffered modify miss neither removes nor is ORDER_NOT_FOUND.
        assert!(matches!(
            outcome_of(
                r#"{"method":"modifyOrder","id":33,"status":200,"result":{"status":"REJECTED","rejectionReason":"ORDER_NOT_FOUND_FOR_MODIFY"}}"#
            ),
            PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        // modify-order.md: `403` is an address / `accountIndex` / blocked-account check by the
        // gateway, `401` a key or `clientTime` check; neither reaches the engine, so the
        // original survives even with an engine-style code. The old classifier said Removed.
        for st in [401, 403, 422] {
            assert_eq!(
                reject_effect("modifyOrder", Some(st), Some("POST_ONLY_WOULD_CROSS")),
                RejectEffect::OriginalSurvives,
                "status {st}"
            );
        }
        let forbidden = r#"{"method":"modifyOrder","id":34,"status":403,"error":{"type":"Forbidden","message":"accountIndex not authorized"}}"#;
        assert!(matches!(
            outcome_of(forbidden),
            PostOutcome::Rejected {
                status: Some(403),
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));
        // 5xx and 429 say nothing about the engine.
        for st in [429, 500, 502, 503] {
            assert_eq!(
                reject_effect("modifyOrder", Some(st), Some("POST_ONLY_WOULD_CROSS")),
                RejectEffect::Unknown,
                "status {st}"
            );
        }
        let gateway_5xx =
            r#"{"method":"modifyOrder","id":35,"status":503,"code":"POST_ONLY_WOULD_CROSS"}"#;
        assert!(matches!(
            outcome_of(gateway_5xx),
            PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        // An engine-style reason inside an error object is not an engine reject.
        let wrapped = r#"{"method":"modifyOrder","id":36,"status":200,"error":{"type":"X","message":"m"},"result":{"rejectionReason":"POST_ONLY_WOULD_CROSS"}}"#;
        assert!(!matches!(
            outcome_of(wrapped),
            PostOutcome::Rejected {
                effect: RejectEffect::OriginalRemoved,
                ..
            }
        ));
        assert_eq!(
            reject_effect("modifyOrder", Some(200), Some("POST_ONLY_WOULD_CROSS")),
            RejectEffect::OriginalRemoved
        );
        assert_eq!(
            reject_effect("modifyOrder", None, Some("ORDER_NOT_FOUND_FOR_MODIFY")),
            RejectEffect::Unknown
        );
        assert_eq!(
            reject_effect("placeOrder", None, Some("POST_ONLY_WOULD_CROSS")),
            RejectEffect::Unknown
        );
    }

    #[test]
    fn documented_nested_error_object_parses_transmission_and_429_retry() {
        // orderoperations.md "RPC Response": failures carry an `error` object.
        let transmission = r#"{"method":"placeOrder","id":41,"status":503,"error":{"type":"OrderTransmissionFailed","message":"order not delivered to engine","errorType":"Transmission","errorSource":"gateway"}}"#;
        assert_eq!(
            classify_ws_response(transmission),
            ArcusWsResponseClass::OrderTransmissionFailed {
                id: Some(41),
                client_id: None,
                message: "order not delivered to engine".into(),
            }
        );
        let limited = r#"{"method":"placeOrder","id":42,"status":429,"error":{"type":"RateLimitedError","message":"rate limited","errorType":"RateLimited","reason":"account_empty","retryAfterMs":850,"clientIds":["cid-9"]}}"#;
        assert_eq!(
            classify_ws_response(limited),
            ArcusWsResponseClass::RateLimited429 {
                id: Some(42),
                reason: RateLimitReason::AccountEmpty,
                retry_after_ms: 850,
                client_ids: vec!["cid-9".into()],
                message: "rate limited".into(),
            }
        );
        // A nested 5xx error is still Uncertain, never a Confirmed200.
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"cancelOrder","id":43,"status":500,"error":{"type":"Internal","message":"boom"}}"#
            ),
            ArcusWsResponseClass::Uncertain {
                id: Some(43),
                status: Some(500),
                ..
            }
        ));
    }

    #[test]
    fn order_not_found_does_not_match_order_not_found_for_modify() {
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"modifyOrder","id":51,"status":404,"error":{"type":"NotFound","message":"ORDER_NOT_FOUND_FOR_MODIFY: target not on book"}}"#
            ),
            ArcusWsResponseClass::Uncertain { id: Some(51), .. }
        ));
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"modifyOrder","id":52,"status":200,"result":{"status":"REJECTED","rejectionReason":"ORDER_NOT_FOUND_FOR_MODIFY"}}"#
            ),
            ArcusWsResponseClass::Rejected { id: Some(52), .. }
        ));
        assert!(matches!(
            classify_ws_response(
                r#"{"method":"cancelOrder","id":53,"status":404,"error":{"type":"NotFound","message":"cancel failed: ORDER_NOT_FOUND"}}"#
            ),
            ArcusWsResponseClass::OrderNotFound { id: Some(53), .. }
        ));
        assert!(contains_code_token("x ORDER_NOT_FOUND.", "ORDER_NOT_FOUND"));
        assert!(!contains_code_token(
            "ORDER_NOT_FOUND_FOR_MODIFY",
            "ORDER_NOT_FOUND"
        ));
    }

    #[test]
    fn degraded_subscribe_frame_is_not_an_rpc_response() {
        assert_eq!(
            classify_ws_response(
                r#"{"type":"degraded","channel":"orders","id":"0xabc","accountIndex":0,"reason":"snapshot_stale","retryAfterMs":500}"#
            ),
            ArcusWsResponseClass::NotRpcResponse
        );
    }

    #[test]
    fn modify_requires_echoed_good_til_time_in_the_future() {
        let signer =
            ArcusWsModifySigner::new(SigningKey::from_bytes(&[9; 32]), ADDRESS, 0).unwrap();
        let order = |gtt| ArcusModifyOrder {
            target: ArcusModifyTarget::OrderId("78ca798fe0ba44f6"),
            side: Side::Buy,
            quantity: Decimal::new(150, 2),
            price: Decimal::new(12550, 2),
            time_in_force: TimeInForce::Alo,
            reduce_only: false,
            good_til_time_us: Some(gtt),
        };
        let now_us = TS / 1_000;
        const DAY_US: u64 = 86_400 * 1_000_000;
        // A 40-day order modified after 10 days echoes an expiry 30 days out. The old 31-day
        // floor refused it, making the order unmodifiable after ~9 days.
        let ok = signer
            .prepare_modify(&test_market(), order(now_us + 30 * DAY_US), TS)
            .unwrap();
        assert_eq!(ok.order_id.as_deref(), Some("78ca798fe0ba44f6"));
        assert!(ok.payload.get("clientId").is_none());
        assert_eq!(
            ok.payload["goodTilTime"],
            (now_us + 30 * DAY_US).to_string(),
            "the echoed expiry is sent unchanged"
        );
        // Past or current expiry is refused locally.
        for gtt in [now_us, now_us - 1] {
            let err = signer
                .prepare_modify(&test_market(), order(gtt), TS)
                .unwrap_err();
            assert!(err.to_string().contains("after clientTime"), "{err}");
        }
        // No silent default: `None` used to sign `now + 40d` and re-date the order.
        let err = signer
            .prepare_modify(
                &test_market(),
                ArcusModifyOrder {
                    good_til_time_us: None,
                    ..order(0)
                },
                TS,
            )
            .unwrap_err();
        assert!(err.to_string().contains("from placement"), "{err}");
    }
}
