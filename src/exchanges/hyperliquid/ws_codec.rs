//! Hyperliquid WebSocket `post` action encoder, EIP-712 L1 payload wrapper, and reply classifier.
//!
//! Supports Hyperliquid Native Core (e.g. `BTC`), TradeXYZ (`xyz:*`), and Entropy (`io:*`)
//! perpetuals over the shared `wss://api.hyperliquid.xyz/ws` protocol.

use super::model::{
    BatchModifyAction, CancelAction, CancelByCloidAction, Network, OrderAction, OrderWire,
    ScheduleCancelAction, validate_batch_modify_cloids, validate_hex,
};
use super::signing::{HyperliquidSigner, L1Signature};
use crate::transport::{
    PriorityLane, RejectEffect,
    http_rest::RateLimitReason,
    ws_exec::{PostOutcome, WsPostCodec, WsRpcReply},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

/// Return the official Hyperliquid WebSocket URL for `network`.
pub const fn hyperliquid_ws_url(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "wss://api.hyperliquid.xyz/ws",
        Network::Testnet => "wss://api.hyperliquid-testnet.xyz/ws",
    }
}

impl Network {
    /// Official Hyperliquid WebSocket endpoint (`wss://api.hyperliquid.xyz/ws` for Mainnet,
    /// `wss://api.hyperliquid-testnet.xyz/ws` for Testnet).
    pub const fn ws_url(self) -> &'static str {
        hyperliquid_ws_url(self)
    }
}

/// Single-order Hyperliquid `"modify"` L1 action (insertion-ordered fields for MessagePack hashing).
#[derive(Debug, Clone, Serialize)]
pub struct ModifyAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub oid: u64,
    pub order: OrderWire,
}

impl ModifyAction {
    pub fn new(oid: u64, order: OrderWire) -> Result<Self> {
        if let Some(cloid) = &order.c {
            validate_hex(cloid, 16)?;
        }
        Ok(Self {
            kind: "modify",
            oid,
            order,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SignedActionPayload {
    action: Box<RawValue>,
    nonce: u64,
    signature: L1Signature,
    #[serde(skip_serializing_if = "Option::is_none")]
    vault_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_after: Option<u64>,
}

/// Signed L1 action family, used to read its reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Order,
    Cancel,
    Modify,
    BatchModify,
    ScheduleCancel,
}

impl ActionKind {
    /// `order`, `cancel`, `cancelByCloid` and `batchModify` successes carry
    /// `response.data.statuses`; single `modify` and `scheduleCancel` reply `{"type":"default"}`.
    const fn expects_statuses(self) -> bool {
        matches!(self, Self::Order | Self::Cancel | Self::BatchModify)
    }

    /// Effect of an action-level `{"status":"err","response":"..."}` reply: the L1 refused
    /// the whole signed action, so a place, cancel, or schedule changed no order. Hyperliquid
    /// does not document whether a refused modify can leave the original partly applied, so
    /// modify stays `Unknown` and the OMS reconciles it.
    const fn action_refusal_effect(self) -> RejectEffect {
        match self {
            Self::Order | Self::Cancel | Self::ScheduleCancel => RejectEffect::OriginalSurvives,
            Self::Modify | Self::BatchModify => RejectEffect::Unknown,
        }
    }

    /// Effect of a single-item `{"error":"..."}` status. A refused place created nothing.
    /// A refused cancel reports e.g. "Order was never placed, already canceled, or filled.",
    /// so the target's state is unknown; a refused modify is undocumented. Both reconcile.
    const fn item_error_effect(self) -> RejectEffect {
        match self {
            Self::Order => RejectEffect::OriginalSurvives,
            Self::Cancel | Self::Modify | Self::BatchModify | Self::ScheduleCancel => {
                RejectEffect::Unknown
            }
        }
    }
}

/// What a reply to one signed action must look like.
///
/// `PostOutcome` carries one result per request, so [`HyperliquidWsCodec`] remembers the
/// shape per post `id` and refuses to summarize a reply whose `statuses` do not line up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestShape {
    kind: ActionKind,
    /// Orders, cancels, or modifies in the action; `response.data.statuses` must match it.
    items: usize,
}

impl RequestShape {
    const fn new(kind: ActionKind, items: usize) -> Self {
        Self { kind, items }
    }
}

/// Pre-signed L1 action payload ready for Hyperliquid WS `post` framing.
#[derive(Debug, Clone)]
pub struct HyperliquidSignedAction {
    payload: SignedActionPayload,
    client_id: Option<String>,
    shape: RequestShape,
}

impl HyperliquidSignedAction {
    pub fn nonce(&self) -> u64 {
        self.payload.nonce
    }

    pub fn signature(&self) -> &L1Signature {
        &self.payload.signature
    }

    pub fn action_json(&self) -> &str {
        self.payload.action.get()
    }

    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    /// Encode the official Hyperliquid WS `"post"` frame for connection-scoped numeric `id`.
    pub fn encode_post(&self, id: u64) -> Result<String> {
        ensure!(id > 0, "Hyperliquid WS post id must be >= 1");

        #[derive(Serialize)]
        struct Envelope<'a> {
            method: &'static str,
            id: u64,
            request: Request<'a>,
        }
        #[derive(Serialize)]
        struct Request<'a> {
            #[serde(rename = "type")]
            req_type: &'static str,
            payload: &'a SignedActionPayload,
        }

        serde_json::to_string(&Envelope {
            method: "post",
            id,
            request: Request {
                req_type: "action",
                payload: &self.payload,
            },
        })
        .context("Cannot encode Hyperliquid WS post envelope")
    }
}

/// Hyperliquid WebSocket execution operation routed through [`crate::transport::ws_exec::WsExecutionTransport`].
#[derive(Debug, Clone)]
pub enum HyperliquidWsOp {
    Order(HyperliquidSignedAction),
    Cancel(HyperliquidSignedAction),
    CancelByCloid(HyperliquidSignedAction),
    Modify(HyperliquidSignedAction),
    ScheduleCancel(HyperliquidSignedAction),
}

impl HyperliquidWsOp {
    pub fn sign_order(
        signer: &HyperliquidSigner,
        network: Network,
        action: &OrderAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_order_action(action)?;
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_order(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_order(
        action: &OrderAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_order_action(action)?;
        let client_id = if action.orders.len() == 1 {
            action.orders[0].c.clone()
        } else {
            None
        };
        Ok(Self::Order(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            client_id,
            RequestShape::new(ActionKind::Order, action.orders.len()),
        )?))
    }

    pub fn sign_cancel(
        signer: &HyperliquidSigner,
        network: Network,
        action: &CancelAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_cancel_action(action)?;
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_cancel(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_cancel(
        action: &CancelAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_cancel_action(action)?;
        Ok(Self::Cancel(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            None,
            RequestShape::new(ActionKind::Cancel, action.cancels.len()),
        )?))
    }

    pub fn sign_cancel_by_cloid(
        signer: &HyperliquidSigner,
        network: Network,
        action: &CancelByCloidAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_cancel_by_cloid_action(action)?;
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_cancel_by_cloid(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_cancel_by_cloid(
        action: &CancelByCloidAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_cancel_by_cloid_action(action)?;
        let client_id = if action.cancels.len() == 1 {
            Some(action.cancels[0].cloid.clone())
        } else {
            None
        };
        Ok(Self::CancelByCloid(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            client_id,
            RequestShape::new(ActionKind::Cancel, action.cancels.len()),
        )?))
    }

    pub fn sign_modify(
        signer: &HyperliquidSigner,
        network: Network,
        action: &ModifyAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        if let Some(cloid) = &action.order.c {
            validate_hex(cloid, 16)?;
        }
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_modify(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_modify(
        action: &ModifyAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        if let Some(cloid) = &action.order.c {
            validate_hex(cloid, 16)?;
        }
        Ok(Self::Modify(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            action.order.c.clone(),
            RequestShape::new(ActionKind::Modify, 1),
        )?))
    }

    pub fn sign_batch_modify(
        signer: &HyperliquidSigner,
        network: Network,
        action: &BatchModifyAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_batch_modify_action(action)?;
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_batch_modify(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_batch_modify(
        action: &BatchModifyAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        validate_batch_modify_action(action)?;
        let client_id = if action.modifies.len() == 1 {
            action.modifies[0].order.c.clone()
        } else {
            None
        };
        Ok(Self::Modify(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            client_id,
            RequestShape::new(ActionKind::BatchModify, action.modifies.len()),
        )?))
    }

    pub fn sign_schedule_cancel(
        signer: &HyperliquidSigner,
        network: Network,
        action: &ScheduleCancelAction,
        nonce: u64,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        let sig = sign_checked(signer, action, network, nonce, vault_address, expires_after)?;
        Self::from_signed_schedule_cancel(action, nonce, sig, vault_address, expires_after)
    }

    pub fn from_signed_schedule_cancel(
        action: &ScheduleCancelAction,
        nonce: u64,
        signature: L1Signature,
        vault_address: Option<&str>,
        expires_after: Option<u64>,
    ) -> Result<Self> {
        Ok(Self::ScheduleCancel(build_signed_action(
            action,
            nonce,
            signature,
            vault_address,
            expires_after,
            None,
            RequestShape::new(ActionKind::ScheduleCancel, 1),
        )?))
    }

    pub const fn lane(&self) -> PriorityLane {
        match self {
            Self::Cancel(_) | Self::CancelByCloid(_) | Self::ScheduleCancel(_) => {
                PriorityLane::Lane0High
            }
            Self::Order(_) | Self::Modify(_) => PriorityLane::Lane1Normal,
        }
    }

    pub fn inner(&self) -> &HyperliquidSignedAction {
        match self {
            Self::Order(a)
            | Self::Cancel(a)
            | Self::CancelByCloid(a)
            | Self::Modify(a)
            | Self::ScheduleCancel(a) => a,
        }
    }

    pub fn client_id(&self) -> Option<&str> {
        self.inner().client_id()
    }

    pub fn encode_post(&self, id: u64) -> Result<String> {
        self.inner().encode_post(id)
    }
}

fn validate_order_action(action: &OrderAction) -> Result<()> {
    ensure!(
        !action.orders.is_empty() && action.orders.len() <= 100,
        "Order batch must contain 1..=100 orders"
    );
    let mut seen_cloids = std::collections::HashSet::new();
    for order in &action.orders {
        if let Some(cloid) = &order.c {
            validate_hex(cloid, 16)?;
            ensure!(
                seen_cloids.insert(cloid.to_ascii_lowercase()),
                "Duplicate cloid in OrderAction"
            );
        }
    }
    Ok(())
}

fn validate_cancel_action(action: &CancelAction) -> Result<()> {
    ensure!(
        !action.cancels.is_empty() && action.cancels.len() <= 100,
        "Cancel batch must contain 1..=100 orders"
    );
    Ok(())
}

fn validate_cancel_by_cloid_action(action: &CancelByCloidAction) -> Result<()> {
    ensure!(
        !action.cancels.is_empty() && action.cancels.len() <= 100,
        "Cancel-by-cloid batch must contain 1..=100 orders"
    );
    for item in &action.cancels {
        validate_hex(&item.cloid, 16)?;
    }
    Ok(())
}

fn validate_batch_modify_action(action: &BatchModifyAction) -> Result<()> {
    ensure!(
        !action.modifies.is_empty() && action.modifies.len() <= 100,
        "Modify batch must contain 1..=100 orders"
    );
    validate_batch_modify_cloids(&action.modifies)
}

fn validate_envelope_params(
    vault_address: Option<&str>,
    nonce: u64,
    expires_after: Option<u64>,
) -> Result<()> {
    if let Some(address) = vault_address {
        validate_hex(address, 20)?;
    }
    if let Some(exp) = expires_after {
        ensure!(nonce < exp, "Nonce clock drift exceeds request lifetime");
    }
    Ok(())
}

fn validate_signature(sig: &L1Signature) -> Result<()> {
    for (label, val) in [("r", &sig.r), ("s", &sig.s)] {
        let hex_part = val
            .strip_prefix("0x")
            .ok_or_else(|| anyhow::anyhow!("Signature {label} must be 0x-prefixed"))?;
        ensure!(
            !hex_part.is_empty()
                && hex_part.len() <= 64
                && hex_part.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid signature {label} hex encoding"
        );
    }
    Ok(())
}

fn sign_checked<T: Serialize>(
    signer: &HyperliquidSigner,
    action: &T,
    network: Network,
    nonce: u64,
    vault_address: Option<&str>,
    expires_after: Option<u64>,
) -> Result<L1Signature> {
    validate_envelope_params(vault_address, nonce, expires_after)?;
    signer.sign_action(action, network, nonce, vault_address, expires_after)
}

fn build_signed_action<T: Serialize>(
    action: &T,
    nonce: u64,
    signature: L1Signature,
    vault_address: Option<&str>,
    expires_after: Option<u64>,
    client_id: Option<String>,
    shape: RequestShape,
) -> Result<HyperliquidSignedAction> {
    validate_envelope_params(vault_address, nonce, expires_after)?;
    validate_signature(&signature)?;
    let raw_action = to_raw_value(action).context("Cannot serialize Hyperliquid action JSON")?;
    Ok(HyperliquidSignedAction {
        payload: SignedActionPayload {
            action: raw_action,
            nonce,
            signature,
            vault_address: vault_address.map(|s| s.to_ascii_lowercase()),
            expires_after,
        },
        client_id,
        shape,
    })
}

/// Most `post` ids whose request shape [`HyperliquidWsCodec`] remembers. Hyperliquid allows
/// 100 inflight posts across all connections, so live ids stay far below this; the cap only
/// bounds ids orphaned by a disconnect.
const MAX_TRACKED_POST_SHAPES: usize = 1_024;

/// Classify a raw Hyperliquid WebSocket text frame without knowing the request it answers.
///
/// Without the request shape a multi-item `statuses` reply cannot be matched to the batch
/// size, and a refusal's [`RejectEffect`] stays `Unknown`. [`HyperliquidWsCodec`] records
/// each post's shape at encode time and classifies with it.
pub fn classify_ws_response(raw: &str) -> WsRpcReply {
    classify_frame(raw, |_| None)
}

/// Only `channel == "post"` frames answer a post (`data.id`, `data.response`). Subscription
/// pushes, `pong`, and any other channel are never RPC replies, even if they carry an `id`
/// or `status` field. A `channel == "error"` frame is surfaced as `Uncertain`, never as a
/// refusal, because the venue does not tie it to a request.
fn classify_frame(raw: &str, shape_of: impl FnOnce(u64) -> Option<RequestShape>) -> WsRpcReply {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return WsRpcReply::Outcome {
            id: None,
            outcome: PostOutcome::Uncertain {
                status: None,
                message: "malformed JSON WS frame".to_owned(),
            },
        };
    };
    let data = val.get("data");
    let id = data.and_then(|d| d.get("id")).and_then(|v| v.as_u64());

    match val.get("channel").and_then(|v| v.as_str()) {
        Some("post") => {}
        Some("error") => {
            let message = data
                .and_then(extract_message)
                .unwrap_or_else(|| "Hyperliquid WS error frame".to_owned());
            return WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Uncertain {
                    status: leading_http_status(&message),
                    message,
                },
            };
        }
        _ => return WsRpcReply::NonRpcFrame,
    }

    let shape = id.and_then(shape_of);
    let Some(response) = data.and_then(|d| d.get("response")) else {
        return WsRpcReply::Outcome {
            id,
            outcome: PostOutcome::Uncertain {
                status: None,
                message: "Hyperliquid post reply without data.response".to_owned(),
            },
        };
    };
    let payload = response.get("payload").unwrap_or(&serde_json::Value::Null);
    let outcome = match response.get("type").and_then(|v| v.as_str()) {
        Some("action") => classify_action_payload(payload, shape),
        Some("error") => classify_error_payload(payload),
        other => PostOutcome::Uncertain {
            status: None,
            message: format!("unexpected Hyperliquid post response type {other:?}"),
        },
    };
    WsRpcReply::Outcome { id, outcome }
}

/// `response.type == "action"`: the request reached the L1, which answers with
/// `{"status":"ok"|"err","response":...}`, like HTTP `/exchange`.
fn classify_action_payload(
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
        Some("ok") => classify_ok_payload(payload, shape),
        Some("err" | "error") => {
            let message = payload
                .get("response")
                .and_then(extract_message)
                .or_else(|| extract_message(payload))
                .unwrap_or_else(|| "Hyperliquid action error".to_owned());
            if is_rate_limit_message(&message) {
                return rate_limited(message);
            }
            // The L1 refused the whole signed action, batch or not; one result is exact.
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

/// `response.type == "error"`. Per the post-requests docs: "For errors, a `String` is
/// returned mirroring the HTTP status code and description that would have been returned if
/// the request were sent through HTTP." Only a definite 4xx proves the gateway refused the
/// request before the L1 saw it, so no order changed whatever the action (modify included).
/// `5xx`, `408`, `499`, timeouts ("Request timed out") and text without a leading status may
/// have been applied, so they stay `Uncertain` and the OMS reconciles.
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

/// 4xx except `408 Request Timeout` and `499 Client Closed Request`, which do not prove
/// the request went unprocessed.
fn is_definite_refusal(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 499
}

/// Parse the leading 3-digit HTTP status of an error string such as `"429 Too Many Requests"`.
pub(crate) fn leading_http_status(message: &str) -> Option<u16> {
    let bytes = message.trim_start().as_bytes();
    let digits = bytes.get(..3)?;
    if !digits.iter().all(u8::is_ascii_digit) || bytes.get(3).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let status = u16::from(digits[0] - b'0') * 100
        + u16::from(digits[1] - b'0') * 10
        + u16::from(digits[2] - b'0');
    (100..600).contains(&status).then_some(status)
}

fn rate_limited(message: String) -> PostOutcome {
    PostOutcome::RateLimited429 {
        reason: RateLimitReason::Ip,
        retry_after_ms: 1_000,
        message,
    }
}

/// One entry of `response.data.statuses`.
enum ItemStatus<'a> {
    Accepted {
        label: &'static str,
        oid: Option<u64>,
    },
    Error(&'a str),
    Unrecognized,
}

fn parse_item_status(item: &serde_json::Value) -> ItemStatus<'_> {
    if let Some(err) = item.get("error").and_then(|v| v.as_str()) {
        return ItemStatus::Error(err);
    }
    if item.as_str() == Some("success") {
        return ItemStatus::Accepted {
            label: "success",
            oid: None,
        };
    }
    for (key, label) in [("resting", "resting"), ("filled", "filled")] {
        if let Some(oid) = item
            .get(key)
            .and_then(|v| v.get("oid"))
            .and_then(|v| v.as_u64())
        {
            return ItemStatus::Accepted {
                label,
                oid: Some(oid),
            };
        }
    }
    ItemStatus::Unrecognized
}

/// `{"status":"ok"}` replies. The L1 accepted the action, but each item has its own status
/// and one [`PostOutcome`] can summarize them only when the action holds exactly one item,
/// or when every item of a batch succeeded.
fn classify_ok_payload(payload: &serde_json::Value, shape: Option<RequestShape>) -> PostOutcome {
    let Some(statuses) = payload
        .pointer("/response/data/statuses")
        .and_then(|v| v.as_array())
    else {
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

    let expected = shape.map_or(statuses.len(), |s| s.items);
    if statuses.is_empty() || statuses.len() != expected {
        return PostOutcome::Uncertain {
            status: Some(200),
            message: format!(
                "Hyperliquid statuses count {} does not match {expected} request items",
                statuses.len()
            ),
        };
    }
    if let [item] = statuses.as_slice() {
        return classify_single_status(item, shape.map(|s| s.kind));
    }
    classify_batch_statuses(statuses)
}

fn classify_single_status(item: &serde_json::Value, kind: Option<ActionKind>) -> PostOutcome {
    match parse_item_status(item) {
        ItemStatus::Accepted { label, oid } => PostOutcome::Confirmed200 {
            order_id: oid.map(|o| o.to_string()),
            client_id: None,
            status: label.to_owned(),
        },
        ItemStatus::Error(err) if is_rate_limit_message(err) => rate_limited(err.to_owned()),
        ItemStatus::Error(err) => PostOutcome::Rejected {
            status: Some(200),
            code: Some("ACTION_STATUS_ERROR".to_owned()),
            message: err.to_owned(),
            effect: kind.map_or(RejectEffect::Unknown, ActionKind::item_error_effect),
        },
        ItemStatus::Unrecognized => PostOutcome::Uncertain {
            status: Some(200),
            message: format!("unrecognized Hyperliquid status entry: {item}"),
        },
    }
}

/// A multi-item batch is `Confirmed200` only when every item succeeded, and then with
/// `order_id: None`: one id cannot stand for the batch, so callers attribute oids per cloid
/// from `orderUpdates` (or `openOrders`). Any refused or unrecognized item makes the whole
/// request `Uncertain` so the OMS keeps every reservation and reconciles item by item.
fn classify_batch_statuses(statuses: &[serde_json::Value]) -> PostOutcome {
    let mut accepted = 0usize;
    let mut refused = 0usize;
    let mut unrecognized = 0usize;
    let mut common_label: Option<&'static str> = None;
    let mut labels_differ = false;
    let mut first_error: Option<&str> = None;
    for item in statuses {
        match parse_item_status(item) {
            ItemStatus::Accepted { label, .. } => {
                accepted += 1;
                match common_label {
                    None => common_label = Some(label),
                    Some(prev) if prev != label => labels_differ = true,
                    Some(_) => {}
                }
            }
            ItemStatus::Error(err) => {
                refused += 1;
                first_error.get_or_insert(err);
            }
            ItemStatus::Unrecognized => unrecognized += 1,
        }
    }
    if accepted == statuses.len() {
        let status = if labels_differ {
            "ok"
        } else {
            common_label.unwrap_or("ok")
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
            "Hyperliquid batch of {}: {accepted} accepted, {refused} refused, {unrecognized} \
             unrecognized; reconcile each item (first error: {})",
            statuses.len(),
            first_error.unwrap_or("none")
        ),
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

/// `TransmissionFailed` tells the OMS the request is guaranteed unsent and may be resent, so
/// it requires an explicit structured marker. Hyperliquid documents no such marker; free
/// text that merely mentions "transmission" is classified like any other error.
fn has_structured_transmission_failure(val: &serde_json::Value) -> bool {
    val.get("errorType")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("Transmission"))
        || val.get("code").and_then(|v| v.as_str()) == Some("OrderTransmissionFailed")
}

/// Phrases that open a Hyperliquid rate-limit refusal. `"Too many requests"` is the
/// description of HTTP `429` (RFC 6585 §4), which post errors mirror: "For errors, a
/// `String` is returned mirroring the HTTP status code and description" (gitbook
/// `websocket/post-requests`). `"Too many cumulative requests"` opens the L1 address-based
/// limit refusal ("1 request per 1 USDC traded cumulatively", gitbook
/// `rate-limits-and-user-limits`); the gitbook does not print that refusal's text, so the
/// phrase is kept from the prior classifier rather than quoted from the docs.
const HL_RATE_LIMIT_PREFIXES: [&str; 2] = ["too many requests", "too many cumulative requests"];

/// A rate limit is recognised only by a leading HTTP `429` status or a message that opens
/// with one of [`HL_RATE_LIMIT_PREFIXES`]. Substrings are never trusted: an order refusal
/// naming `asset=110429` or a price `429.5` is not a rate limit.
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

/// Codec connecting [`HyperliquidWsOp`] to [`crate::transport::ws_exec::WsExecutionTransport`].
///
/// Remembers each encoded post's [`RequestShape`] by `id` so a reply is judged against the
/// request it answers. The transport restarts ids at `1` on every connection, so encoding
/// id `1` drops shapes orphaned by the previous connection; a stale shape can never be read
/// by a reply on the new socket because that reply follows the new encode of the same id.
#[derive(Debug, Default)]
pub struct HyperliquidWsCodec {
    shapes: Mutex<BTreeMap<u64, RequestShape>>,
}

impl HyperliquidWsCodec {
    pub fn new() -> Self {
        Self::default()
    }

    fn remember(&self, id: u64, shape: RequestShape) {
        let mut shapes = self.shapes.lock().unwrap_or_else(PoisonError::into_inner);
        if id == 1 {
            shapes.clear();
        }
        shapes.insert(id, shape);
        while shapes.len() > MAX_TRACKED_POST_SHAPES {
            shapes.pop_first();
        }
    }

    fn take_shape(&self, id: u64) -> Option<RequestShape> {
        self.shapes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
    }
}

impl WsPostCodec<HyperliquidWsOp> for HyperliquidWsCodec {
    fn encode_post(&self, id: u64, op: &HyperliquidWsOp) -> Result<String> {
        let encoded = op.encode_post(id)?;
        self.remember(id, op.inner().shape);
        Ok(encoded)
    }

    fn classify_response(&self, frame_text: &str) -> WsRpcReply {
        classify_frame(frame_text, |id| self.take_shape(id))
    }

    fn is_place_for(&self, op: &HyperliquidWsOp, client_id: &str) -> bool {
        match op {
            HyperliquidWsOp::Order(signed) => {
                signed.shape.items == 1 && signed.client_id.as_deref() == Some(client_id)
            }
            _ => false,
        }
    }

    fn is_cancel_for<'a>(&self, op: &'a HyperliquidWsOp) -> Option<&'a str> {
        match op {
            HyperliquidWsOp::CancelByCloid(signed) if signed.shape.items == 1 => {
                signed.client_id.as_deref()
            }
            _ => None,
        }
    }

    fn lane_of(&self, op: &HyperliquidWsOp) -> PriorityLane {
        op.lane()
    }

    fn client_id_of<'a>(&self, op: &'a HyperliquidWsOp) -> Option<&'a str> {
        op.client_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::model::{
        CancelByCloidWire, CancelWire, ModifyWire, PerpAsset, PerpOrder, TimeInForce,
    };
    use crate::transport::ws_exec::{WsExecEvent, WsExecutionConfig, WsExecutionTransport};
    use futures::{SinkExt, StreamExt};
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    // Synthetic SDK test vector key (never used for live funds).
    const SYNTH_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
    const CLOID_A: &str = "0x00000000000000000000000000000001";
    const CLOID_B: &str = "0x00000000000000000000000000000002";

    fn asset(name: &str, sz_decimals: u32) -> PerpAsset {
        PerpAsset {
            name: name.to_owned(),
            sz_decimals,
            max_leverage: 20,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        }
    }

    fn order_req(price: &str, size: &str, cloid: Option<&str>) -> PerpOrder {
        PerpOrder {
            is_buy: true,
            limit_price: Decimal::from_str(price).unwrap(),
            size: Decimal::from_str(size).unwrap(),
            reduce_only: false,
            time_in_force: TimeInForce::Alo,
            client_order_id: cloid.map(str::to_owned),
        }
    }

    #[test]
    fn network_ws_urls_match_official_endpoints() {
        assert_eq!(Network::Mainnet.ws_url(), "wss://api.hyperliquid.xyz/ws");
        assert_eq!(
            Network::Testnet.ws_url(),
            "wss://api.hyperliquid-testnet.xyz/ws"
        );
        assert_eq!(
            hyperliquid_ws_url(Network::Mainnet),
            "wss://api.hyperliquid.xyz/ws"
        );
        assert_eq!(
            hyperliquid_ws_url(Network::Testnet),
            "wss://api.hyperliquid-testnet.xyz/ws"
        );
    }

    #[test]
    fn eip712_signed_post_frames_cover_core_tradexyz_entropy_and_all_lanes() {
        let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();

        // 1. Core BTC (asset_id = 0)
        let btc_wire = OrderWire::new(
            0,
            &asset("BTC", 5),
            &order_req("95000", "0.01", Some(CLOID_A)),
        )
        .unwrap();
        let btc_action = OrderAction::new(vec![btc_wire]).unwrap();
        let op_order = HyperliquidWsOp::sign_order(
            &signer,
            Network::Mainnet,
            &btc_action,
            1_700_000_000_001,
            None,
            Some(1_700_000_005_001),
        )
        .unwrap();
        assert_eq!(op_order.lane(), PriorityLane::Lane1Normal);
        assert_eq!(op_order.client_id(), Some(CLOID_A));

        let frame: serde_json::Value =
            serde_json::from_str(&op_order.encode_post(1).unwrap()).unwrap();
        assert_eq!(frame["method"], "post");
        assert_eq!(frame["id"], 1);
        assert_eq!(frame["request"]["type"], "action");
        let payload = &frame["request"]["payload"];
        assert_eq!(payload["nonce"], 1_700_000_000_001_u64);
        assert_eq!(payload["expiresAfter"], 1_700_000_005_001_u64);
        assert_eq!(payload["action"]["type"], "order");
        assert_eq!(payload["action"]["orders"][0]["a"], 0);
        assert_eq!(payload["action"]["orders"][0]["c"], CLOID_A);
        let expected_sig = signer
            .sign_action(
                &btc_action,
                Network::Mainnet,
                1_700_000_000_001,
                None,
                Some(1_700_000_005_001),
            )
            .unwrap();
        assert_eq!(payload["signature"]["r"], expected_sig.r);
        assert_eq!(payload["signature"]["s"], expected_sig.s);
        assert_eq!(payload["signature"]["v"], expected_sig.v);

        // 2. TradeXYZ xyz:NVDA (HIP-3 offset e.g. 110_000) -> Modify (Lane 1)
        let nvda_wire = OrderWire::new(
            110_000,
            &asset("xyz:NVDA", 2),
            &order_req("130.5", "1.50", Some(CLOID_B)),
        )
        .unwrap();
        let batch_mod = BatchModifyAction::new(vec![ModifyWire {
            oid: 999_001,
            order: nvda_wire.clone(),
        }])
        .unwrap();
        let op_mod = HyperliquidWsOp::sign_batch_modify(
            &signer,
            Network::Mainnet,
            &batch_mod,
            1_700_000_000_002,
            None,
            None,
        )
        .unwrap();
        assert_eq!(op_mod.lane(), PriorityLane::Lane1Normal);
        assert_eq!(op_mod.client_id(), Some(CLOID_B));
        let mod_frame: serde_json::Value =
            serde_json::from_str(&op_mod.encode_post(2).unwrap()).unwrap();
        assert_eq!(
            mod_frame["request"]["payload"]["action"]["type"],
            "batchModify"
        );
        assert_eq!(
            mod_frame["request"]["payload"]["action"]["modifies"][0]["order"]["a"],
            110_000
        );

        let single_mod = ModifyAction::new(999_001, nvda_wire).unwrap();
        let op_single_mod = HyperliquidWsOp::sign_modify(
            &signer,
            Network::Mainnet,
            &single_mod,
            1_700_000_000_003,
            None,
            None,
        )
        .unwrap();
        assert_eq!(op_single_mod.lane(), PriorityLane::Lane1Normal);

        // 3. Entropy io:BTC (HIP-3 offset e.g. 120_000) -> Cancel & CancelByCloid (Lane 0)
        let cancel_action = CancelAction::new(vec![CancelWire {
            a: 120_000,
            o: 555_123,
        }])
        .unwrap();
        let op_cancel = HyperliquidWsOp::sign_cancel(
            &signer,
            Network::Mainnet,
            &cancel_action,
            1_700_000_000_004,
            None,
            None,
        )
        .unwrap();
        assert_eq!(op_cancel.lane(), PriorityLane::Lane0High);

        let cancel_cloid =
            CancelByCloidAction::new(vec![CancelByCloidWire::new(120_000, CLOID_A).unwrap()])
                .unwrap();
        let op_cancel_cloid = HyperliquidWsOp::sign_cancel_by_cloid(
            &signer,
            Network::Mainnet,
            &cancel_cloid,
            1_700_000_000_005,
            None,
            None,
        )
        .unwrap();
        assert_eq!(op_cancel_cloid.lane(), PriorityLane::Lane0High);
        assert_eq!(op_cancel_cloid.client_id(), Some(CLOID_A));
        let cc_frame: serde_json::Value =
            serde_json::from_str(&op_cancel_cloid.encode_post(3).unwrap()).unwrap();
        assert_eq!(
            cc_frame["request"]["payload"]["action"]["cancels"][0]["asset"],
            120_000
        );

        // 4. ScheduleCancel (Lane 0) wrapped from pre-signed L1Signature
        let sched = ScheduleCancelAction::new(Some(1_700_000_030_000));
        let sched_sig = signer
            .sign_action(&sched, Network::Mainnet, 1_700_000_000_006, None, None)
            .unwrap();
        let op_sched = HyperliquidWsOp::from_signed_schedule_cancel(
            &sched,
            1_700_000_000_006,
            sched_sig,
            None,
            None,
        )
        .unwrap();
        assert_eq!(op_sched.lane(), PriorityLane::Lane0High);
        assert!(op_order.encode_post(0).is_err());
    }

    #[test]
    fn response_classifier_separates_ok_rejected_429_transmission_and_uncertain() {
        let codec = HyperliquidWsCodec::new();

        // Non-RPC streaming frames
        assert_eq!(
            codec.classify_response(r#"{"channel":"pong"}"#),
            WsRpcReply::NonRpcFrame
        );
        assert_eq!(
            codec.classify_response(r#"{"channel":"orderUpdates","data":[]}"#),
            WsRpcReply::NonRpcFrame
        );

        // status: "ok" -> Confirmed200
        let ok_resting = json!({
            "channel": "post",
            "data": {
                "id": 1,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "ok",
                        "response": {
                            "type": "order",
                            "data": { "statuses": [{"resting": {"oid": 77738308}}] }
                        }
                    }
                }
            }
        })
        .to_string();
        assert_eq!(
            codec.classify_response(&ok_resting),
            WsRpcReply::Outcome {
                id: Some(1),
                outcome: PostOutcome::Confirmed200 {
                    order_id: Some("77738308".to_owned()),
                    client_id: None,
                    status: "resting".to_owned(),
                },
            }
        );

        // status: "ok" cancel success -> Confirmed200
        let ok_cancel = json!({
            "channel": "post",
            "data": {
                "id": 2,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "ok",
                        "response": {
                            "type": "cancel",
                            "data": { "statuses": ["success"] }
                        }
                    }
                }
            }
        })
        .to_string();
        assert!(matches!(
            codec.classify_response(&ok_cancel),
            WsRpcReply::Outcome {
                id: Some(2),
                outcome: PostOutcome::Confirmed200 { .. }
            }
        ));

        // status: "err" -> Rejected
        let err_rejected = json!({
            "channel": "post",
            "data": {
                "id": 3,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "err",
                        "response": "Invalid nonce"
                    }
                }
            }
        })
        .to_string();
        assert_eq!(
            codec.classify_response(&err_rejected),
            WsRpcReply::Outcome {
                id: Some(3),
                outcome: PostOutcome::Rejected {
                    status: None,
                    code: None,
                    message: "Invalid nonce".to_owned(),
                    effect: crate::transport::RejectEffect::Unknown,
                },
            }
        );

        // status: "err" with 429 / rate-limit -> RateLimited429
        let err_429 = json!({
            "channel": "post",
            "data": {
                "id": 4,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "err",
                        "response": "Too many cumulative requests sent (429 rate limit)"
                    }
                }
            }
        })
        .to_string();
        assert!(matches!(
            codec.classify_response(&err_429),
            WsRpcReply::Outcome {
                id: Some(4),
                outcome: PostOutcome::RateLimited429 { .. }
            }
        ));

        // Explicit transmission failure -> TransmissionFailed
        let err_tx = json!({
            "channel": "post",
            "data": {
                "id": 5,
                "response": {
                    "type": "error",
                    "payload": {
                        "errorType": "Transmission",
                        "message": "OrderTransmissionFailed before sequencer"
                    }
                }
            }
        })
        .to_string();
        assert!(matches!(
            codec.classify_response(&err_tx),
            WsRpcReply::Outcome {
                id: Some(5),
                outcome: PostOutcome::TransmissionFailed { .. }
            }
        ));

        // Unknown / malformed / 503 -> Uncertain
        let unknown = json!({
            "channel": "post",
            "data": {
                "id": 6,
                "response": {
                    "type": "action",
                    "payload": { "httpStatus": 503, "message": "upstream unavailable" }
                }
            }
        })
        .to_string();
        assert!(matches!(
            codec.classify_response(&unknown),
            WsRpcReply::Outcome {
                id: Some(6),
                outcome: PostOutcome::Uncertain {
                    status: Some(503),
                    ..
                }
            }
        ));
        assert!(matches!(
            codec.classify_response("not-json"),
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Uncertain { .. }
            }
        ));
    }

    fn signed_order(cloids: &[&str], nonce: u64) -> HyperliquidWsOp {
        let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();
        let wires = cloids
            .iter()
            .map(|c| OrderWire::new(0, &asset("BTC", 5), &order_req("90000", "0.01", Some(c))))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        HyperliquidWsOp::sign_order(
            &signer,
            Network::Testnet,
            &OrderAction::new(wires).unwrap(),
            nonce,
            None,
            None,
        )
        .unwrap()
    }

    fn signed_single_modify(nonce: u64) -> HyperliquidWsOp {
        let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();
        let wire = OrderWire::new(
            0,
            &asset("BTC", 5),
            &order_req("90000", "0.01", Some(CLOID_A)),
        )
        .unwrap();
        HyperliquidWsOp::sign_modify(
            &signer,
            Network::Testnet,
            &ModifyAction::new(42, wire).unwrap(),
            nonce,
            None,
            None,
        )
        .unwrap()
    }

    fn signed_cancel(nonce: u64) -> HyperliquidWsOp {
        let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();
        HyperliquidWsOp::sign_cancel(
            &signer,
            Network::Testnet,
            &CancelAction::new(vec![CancelWire { a: 0, o: 42 }]).unwrap(),
            nonce,
            None,
            None,
        )
        .unwrap()
    }

    /// Doc shape: `{"channel":"post","data":{"id":..,"response":{"type":"error","payload":"<String>"}}}`.
    fn string_error_frame(id: u64, text: &str) -> String {
        json!({
            "channel": "post",
            "data": { "id": id, "response": { "type": "error", "payload": text } }
        })
        .to_string()
    }

    fn ok_statuses_frame(id: u64, kind: &str, statuses: serde_json::Value) -> String {
        json!({
            "channel": "post",
            "data": {
                "id": id,
                "response": {
                    "type": "action",
                    "payload": {
                        "status": "ok",
                        "response": { "type": kind, "data": { "statuses": statuses } }
                    }
                }
            }
        })
        .to_string()
    }

    fn outcome_of(reply: WsRpcReply) -> PostOutcome {
        match reply {
            WsRpcReply::Outcome { outcome, .. } => outcome,
            WsRpcReply::NonRpcFrame => panic!("expected an RPC outcome"),
        }
    }

    /// Review repro: an item error naming `asset=110429` is an order refusal, not an IP
    /// rate limit; only a leading `429` or an opening rate-limit phrase counts.
    #[test]
    fn rate_limit_requires_leading_status_or_opening_phrase_not_a_429_substring() {
        let codec = HyperliquidWsCodec::new();
        let item_error =
            |id: u64, err: &str| ok_statuses_frame(id, "order", json!([{ "error": err }]));
        codec.encode_post(1, &signed_order(&[CLOID_A], 1)).unwrap();
        assert!(matches!(
            outcome_of(
                codec.classify_response(&item_error(1, "Order has invalid size. asset=110429"))
            ),
            PostOutcome::Rejected {
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));
        codec.encode_post(2, &signed_cancel(2)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&string_error_frame(
                2,
                "500 Internal Server Error: asset=110429"
            ))),
            PostOutcome::Uncertain {
                status: Some(500),
                ..
            }
        ));
        for text in [
            "429 Too Many Requests",
            "Too many requests",
            "Too many cumulative requests sent (10000 USDC traded)",
        ] {
            assert!(is_rate_limit_message(text), "{text}");
        }
        for text in [
            "Order has invalid price. px=429.5",
            "asset=110429 rate limit",
            "4290 Unknown",
            "Order rejected: too many requests are pending",
        ] {
            assert!(!is_rate_limit_message(text), "{text}");
        }
    }

    #[test]
    fn string_error_payloads_are_uncertain_unless_definite_4xx() {
        let codec = HyperliquidWsCodec::new();
        codec.encode_post(1, &signed_order(&[CLOID_A], 1)).unwrap();
        for (id, text) in [
            (1, "500 Internal Server Error"),
            (2, "502 Bad Gateway"),
            (3, "Request timed out"),
            (4, "408 Request Timeout"),
            (5, "gateway hiccup"),
        ] {
            if id > 1 {
                codec
                    .encode_post(id, &signed_order(&[CLOID_A], id))
                    .unwrap();
            }
            let outcome = outcome_of(codec.classify_response(&string_error_frame(id, text)));
            assert!(
                matches!(outcome, PostOutcome::Uncertain { .. }),
                "{text:?} must be Uncertain, got {outcome:?}"
            );
        }
        assert!(matches!(
            outcome_of(codec.classify_response(&string_error_frame(2, "502 Bad Gateway"))),
            PostOutcome::Uncertain {
                status: Some(502),
                ..
            }
        ));

        codec.encode_post(6, &signed_order(&[CLOID_A], 6)).unwrap();
        assert_eq!(
            outcome_of(codec.classify_response(&string_error_frame(6, "400 Bad Request"))),
            PostOutcome::Rejected {
                status: Some(400),
                code: None,
                message: "400 Bad Request".to_owned(),
                effect: RejectEffect::OriginalSurvives,
            }
        );
        // A 4xx is refused before the L1, so even a modify leaves the original untouched.
        codec.encode_post(7, &signed_single_modify(7)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&string_error_frame(7, "422 Unprocessable Entity"))),
            PostOutcome::Rejected {
                status: Some(422),
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));
        codec.encode_post(8, &signed_cancel(8)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&string_error_frame(8, "429 Too Many Requests"))),
            PostOutcome::RateLimited429 { .. }
        ));
        // Free text mentioning transmission is not proof the request stayed unsent.
        assert!(matches!(
            outcome_of(
                codec.classify_response(&string_error_frame(9, "500 transmission to node failed"))
            ),
            PostOutcome::Uncertain {
                status: Some(500),
                ..
            }
        ));
        assert_eq!(leading_http_status("  404 Not Found"), Some(404));
        assert_eq!(leading_http_status("4040 bytes"), None);
        assert_eq!(leading_http_status("12"), None);
    }

    #[test]
    fn mixed_or_mismatched_batch_statuses_are_uncertain_and_full_success_has_no_oid() {
        let codec = HyperliquidWsCodec::new();
        codec
            .encode_post(1, &signed_order(&[CLOID_A, CLOID_B], 1))
            .unwrap();
        let mixed = ok_statuses_frame(
            1,
            "order",
            json!([
                {"resting": {"oid": 77738308}},
                {"error": "Order must have minimum value of $10."}
            ]),
        );
        let outcome = outcome_of(codec.classify_response(&mixed));
        assert!(
            matches!(&outcome, PostOutcome::Uncertain { status: Some(200), message }
                if message.contains("1 accepted, 1 refused")),
            "{outcome:?}"
        );

        codec
            .encode_post(2, &signed_order(&[CLOID_A, CLOID_B], 2))
            .unwrap();
        let all_ok = ok_statuses_frame(
            2,
            "order",
            json!([
                {"resting": {"oid": 77738308}},
                {"filled": {"totalSz": "0.02", "avgPx": "1891.4", "oid": 77747314}}
            ]),
        );
        assert_eq!(
            outcome_of(codec.classify_response(&all_ok)),
            PostOutcome::Confirmed200 {
                order_id: None,
                client_id: None,
                status: "ok".to_owned(),
            }
        );

        // One status for a two-order request: never summarize it.
        codec
            .encode_post(3, &signed_order(&[CLOID_A, CLOID_B], 3))
            .unwrap();
        let short = ok_statuses_frame(3, "order", json!([{"resting": {"oid": 1}}]));
        assert!(matches!(
            outcome_of(codec.classify_response(&short)),
            PostOutcome::Uncertain {
                status: Some(200),
                ..
            }
        ));

        // A whole-action `err` is exact for any batch size; a refused place changed nothing.
        codec
            .encode_post(4, &signed_order(&[CLOID_A, CLOID_B], 4))
            .unwrap();
        let action_err = json!({
            "channel": "post",
            "data": { "id": 4, "response": { "type": "action", "payload": {
                "status": "err", "response": "Invalid nonce"
            }}}
        })
        .to_string();
        assert!(matches!(
            outcome_of(codec.classify_response(&action_err)),
            PostOutcome::Rejected {
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));

        // Single-order behavior: oid kept, refusal effect set per action kind.
        codec.encode_post(5, &signed_order(&[CLOID_A], 5)).unwrap();
        assert_eq!(
            outcome_of(codec.classify_response(&ok_statuses_frame(
                5,
                "order",
                json!([{"resting": {"oid": 77738308}}])
            ))),
            PostOutcome::Confirmed200 {
                order_id: Some("77738308".to_owned()),
                client_id: None,
                status: "resting".to_owned(),
            }
        );
        codec.encode_post(6, &signed_order(&[CLOID_A], 6)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&ok_statuses_frame(
                6,
                "order",
                json!([{"error": "Order must have minimum value of $10."}])
            ))),
            PostOutcome::Rejected {
                effect: RejectEffect::OriginalSurvives,
                ..
            }
        ));
        codec.encode_post(7, &signed_cancel(7)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&ok_statuses_frame(
                7,
                "cancel",
                json!([{"error": "Order was never placed, already canceled, or filled."}])
            ))),
            PostOutcome::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        // A single modify succeeds with `{"type":"default"}` and no statuses.
        codec.encode_post(8, &signed_single_modify(8)).unwrap();
        let modify_ok = json!({
            "channel": "post",
            "data": { "id": 8, "response": { "type": "action", "payload": {
                "status": "ok", "response": { "type": "default" }
            }}}
        })
        .to_string();
        assert!(matches!(
            outcome_of(codec.classify_response(&modify_ok)),
            PostOutcome::Confirmed200 { .. }
        ));
        // An order reply without statuses is not proof of a resting order.
        codec.encode_post(9, &signed_order(&[CLOID_A], 9)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&modify_ok.replace("\"id\":8", "\"id\":9"))),
            PostOutcome::Uncertain { .. }
        ));
    }

    #[test]
    fn only_post_channel_frames_are_rpc_replies_and_new_connection_drops_stale_shapes() {
        let codec = HyperliquidWsCodec::new();
        for frame in [
            r#"{"channel":"userEvents","data":{"id":1,"status":"ok"}}"#,
            r#"{"channel":"somethingNew","id":3,"status":200}"#,
            r#"{"id":4,"status":"ok"}"#,
            r#"{"channel":"pong"}"#,
        ] {
            assert_eq!(
                codec.classify_response(frame),
                WsRpcReply::NonRpcFrame,
                "{frame}"
            );
        }
        assert!(matches!(
            codec.classify_response(r#"{"channel":"error","data":"Invalid subscription"}"#),
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Uncertain { .. }
            }
        ));

        // Connection 1 encodes a two-order batch as id 2 and then drops before the reply.
        codec.encode_post(1, &signed_order(&[CLOID_A], 1)).unwrap();
        codec
            .encode_post(2, &signed_order(&[CLOID_A, CLOID_B], 2))
            .unwrap();
        // Connection 2 restarts ids at 1; id 2 is now a single order.
        codec.encode_post(1, &signed_cancel(3)).unwrap();
        codec.encode_post(2, &signed_order(&[CLOID_B], 4)).unwrap();
        assert!(matches!(
            outcome_of(codec.classify_response(&ok_statuses_frame(
                2,
                "order",
                json!([{"resting": {"oid": 5}}])
            ))),
            PostOutcome::Confirmed200 {
                order_id: Some(_),
                ..
            }
        ));
        assert!(codec.shapes.lock().unwrap().len() <= 1);
    }

    #[tokio::test]
    async fn lane0_cancel_preemption_and_coalescing_over_mock_ws_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_types = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let seen_srv = Arc::clone(&received_types);

        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg {
                    let v: serde_json::Value = serde_json::from_str(txt.as_str()).unwrap();
                    let id = v["id"].as_u64().unwrap();
                    let action_type = v["request"]["payload"]["action"]["type"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    seen_srv.lock().await.push((id, action_type.clone()));

                    let reply = if action_type == "cancel" {
                        json!({
                            "channel": "post",
                            "data": {
                                "id": id,
                                "response": {
                                    "type": "action",
                                    "payload": {
                                        "status": "ok",
                                        "response": { "type": "cancel", "data": { "statuses": ["success"] } }
                                    }
                                }
                            }
                        })
                    } else {
                        json!({
                            "channel": "post",
                            "data": {
                                "id": id,
                                "response": {
                                    "type": "action",
                                    "payload": {
                                        "status": "ok",
                                        "response": { "type": "order", "data": { "statuses": [{"resting": {"oid": 700 + id}}] } }
                                    }
                                }
                            }
                        })
                    };
                    ws.send(Message::Text(reply.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        });

        let mut cfg = WsExecutionConfig::new(format!("ws://{addr}"));
        cfg.auto_reconnect = false;
        let (transport, mut events) =
            WsExecutionTransport::spawn(cfg, HyperliquidWsCodec::new()).unwrap();

        // Wait for connected before submitting so Lane 1 + Lane 0 sit in the same command batch.
        match tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            WsExecEvent::Connected { .. } => {}
            other => panic!("unexpected first event: {other:?}"),
        }

        let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();
        // Submit:
        // 1) Order CLOID_A (Lane 1)
        // 2) CancelByCloid CLOID_A -> coalesces (evicts) Order CLOID_A locally!
        // 3) Order CLOID_B (Lane 1)
        // 4) Cancel oid=555 (Lane 0) -> MUST preempt Order CLOID_B on the wire!
        let op_order_a = HyperliquidWsOp::sign_order(
            &signer,
            Network::Testnet,
            &OrderAction::new(vec![
                OrderWire::new(
                    0,
                    &asset("BTC", 5),
                    &order_req("90000", "0.01", Some(CLOID_A)),
                )
                .unwrap(),
            ])
            .unwrap(),
            100,
            None,
            None,
        )
        .unwrap();
        let op_cancel_a = HyperliquidWsOp::sign_cancel_by_cloid(
            &signer,
            Network::Testnet,
            &CancelByCloidAction::new(vec![CancelByCloidWire::new(0, CLOID_A).unwrap()]).unwrap(),
            101,
            None,
            None,
        )
        .unwrap();
        let op_order_b = HyperliquidWsOp::sign_order(
            &signer,
            Network::Testnet,
            &OrderAction::new(vec![
                OrderWire::new(
                    110_000,
                    &asset("xyz:NVDA", 2),
                    &order_req("130", "1", Some(CLOID_B)),
                )
                .unwrap(),
            ])
            .unwrap(),
            102,
            None,
            None,
        )
        .unwrap();
        let op_cancel_oid = HyperliquidWsOp::sign_cancel(
            &signer,
            Network::Testnet,
            &CancelAction::new(vec![CancelWire { a: 120_000, o: 555 }]).unwrap(),
            103,
            None,
            None,
        )
        .unwrap();

        transport.try_submit(op_order_a, [0; 7]).unwrap();
        transport.try_submit(op_cancel_a, [0; 7]).unwrap();
        transport.try_submit(op_order_b, [0; 7]).unwrap();
        transport.try_submit(op_cancel_oid, [0; 7]).unwrap();

        let mut coalesced = false;
        let mut outcomes = 0usize;
        while outcomes < 2 {
            let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                WsExecEvent::CancelledLocally { client_id, .. } => {
                    assert_eq!(client_id, CLOID_A);
                    coalesced = true;
                }
                WsExecEvent::PostOutcome {
                    outcome: PostOutcome::Confirmed200 { .. },
                    ..
                } => {
                    outcomes += 1;
                }
                _ => {}
            }
        }
        assert!(coalesced, "expected local coalescing of CLOID_A");

        let sent = received_types.lock().await.clone();
        assert_eq!(
            sent,
            vec![(1, "cancel".to_owned()), (2, "order".to_owned())],
            "Lane-0 cancel must preempt Lane-1 order on the wire"
        );

        transport.shutdown().await;
        srv.abort();
    }
}
