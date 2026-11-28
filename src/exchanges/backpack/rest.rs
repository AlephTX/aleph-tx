//! Complete Backpack Exchange HTTP REST adapter (public market data + private execution).
//!
//! Uses [`crate::transport::http_rest::build_http_client`] with [`HttpRestConfig::default`] and
//! [`crate::transport::http_rest::read_and_classify_response`] (`RestOutcome`).

use super::signing::{
    BackpackAuthHeaders, BackpackSigner, DEFAULT_WINDOW_MS, json_map_to_sorted_params,
    validate_signed_query_param, validate_window_ms,
};
use crate::transport::http_rest::{
    HttpRestConfig, RateLimitReason, RestOutcome, build_http_client, classify_http_payload,
    read_and_classify_response,
};
use anyhow::{Context, Result, ensure};
use reqwest::{
    Method,
    header::{CONTENT_TYPE, HeaderMap, HeaderValue},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub const BACKPACK_MAINNET_REST_URL: &str = "https://api.backpack.exchange";

/// Errors from [`BackpackRestClient`].
///
/// Retry safety for state-changing requests (`POST`/`DELETE`): only
/// [`BackpackRestError::Transport`], [`BackpackRestError::InvalidRequest`] and
/// [`BackpackRestError::MissingSigner`] guarantee the request never reached the venue.
/// [`BackpackRestError::Rejected`] always carries a venue HTTP status. [`BackpackRestError::Uncertain`] means it may have been
/// executed; never resubmit an order on `Uncertain`, reconcile by order/client ID first
/// (same barrier as [`crate::transport::dual_exec`]).
#[derive(Debug, thiserror::Error)]
pub enum BackpackRestError {
    #[error("Backpack signer is required for private endpoint {path}")]
    MissingSigner { path: &'static str },
    /// Failure before any byte of the request was sent (local signing/clock error, or a
    /// TCP/TLS connect failure). For read endpoints, also any send failure.
    #[error("Backpack transport error on {path}: {message}")]
    Transport { path: &'static str, message: String },
    /// Refused locally before sending (invalid symbol, filter, window, body, header value,
    /// or signing input). Never sent, so not executed; distinct from a venue rejection.
    #[error("Backpack request refused locally on {path}: {message}")]
    InvalidRequest { path: &'static str, message: String },
    #[error("Backpack rejected {path} with HTTP {status}: {message}")]
    Rejected {
        path: &'static str,
        status: u16,
        message: String,
    },
    #[error(
        "Backpack rate-limited {path} (reason={reason:?}, retry_after_ms={retry_after_ms}): {message}"
    )]
    RateLimited {
        path: &'static str,
        reason: RateLimitReason,
        retry_after_ms: u64,
        message: String,
    },
    #[error("Backpack transmission failed on {path}: {message}")]
    TransmissionFailed { path: &'static str, message: String },
    #[error("Backpack uncertain outcome on {path} (status={status:?}): {message}")]
    Uncertain {
        path: &'static str,
        status: Option<u16>,
        message: String,
    },
    #[error("Backpack invalid response payload on {path}: {message}")]
    InvalidPayload { path: &'static str, message: String },
}

fn validate_symbol(symbol: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&symbol.len())
            && symbol
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
        "Invalid Backpack symbol: {symbol:?}"
    );
    Ok(())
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

fn deserialize_u64_flexible<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Uint(u64),
        Str(String),
    }
    match NumOrStr::deserialize(deserializer)? {
        NumOrStr::Uint(u) => Ok(u),
        NumOrStr::Str(s) => s.trim().parse::<u64>().map_err(serde::de::Error::custom),
    }
}

fn deserialize_opt_u64_flexible<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptNumOrStr {
        Null,
        Uint(u64),
        Str(String),
    }
    match Option::<OptNumOrStr>::deserialize(deserializer)? {
        None | Some(OptNumOrStr::Null) => Ok(None),
        Some(OptNumOrStr::Uint(u)) => Ok(Some(u)),
        Some(OptNumOrStr::Str(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed
                    .parse::<u64>()
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
    }
}

fn deserialize_opt_string_or_u64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptStrOrNum {
        Null,
        Str(String),
        Uint(u64),
        Int(i64),
    }
    match Option::<OptStrOrNum>::deserialize(deserializer)? {
        None | Some(OptStrOrNum::Null) => Ok(None),
        Some(OptStrOrNum::Str(s)) => Ok(Some(s)),
        Some(OptStrOrNum::Uint(u)) => Ok(Some(u.to_string())),
        Some(OptStrOrNum::Int(i)) => Ok(Some(i.to_string())),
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackpackSide {
    Bid,
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackpackOrderType {
    Limit,
    Market,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackpackTimeInForce {
    GTC,
    IOC,
    FOK,
}

/// Client order ID as RETURNED by the venue. Requests send `clientId` as the documented
/// `integer <uint32>` (`u32` on [`BackpackOrderRequest`] and [`BackpackCancelOrderRequest`]);
/// this permissive form exists only so responses that echo it as text still decode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BackpackClientId {
    Numeric(u32),
    Text(String),
}

/// Market metadata entry from `GET /api/v1/markets`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackMarket {
    pub symbol: String,
    pub base_symbol: String,
    pub quote_symbol: String,
    pub market_type: String,
    #[serde(default)]
    pub order_book_state: Option<String>,
    #[serde(default)]
    pub filters: Option<BackpackMarketFilters>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackMarketFilters {
    #[serde(default)]
    pub price: Option<BackpackPriceFilter>,
    #[serde(default)]
    pub quantity: Option<BackpackQuantityFilter>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackPriceFilter {
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub tick_size: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub min_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub max_price: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackQuantityFilter {
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub step_size: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub min_quantity: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub max_quantity: Option<Decimal>,
}

/// Validated REST L2 depth snapshot from `GET /api/v1/depth?symbol=...`.
///
/// Levels are normalized best-first: `bids` descending, `asks` ascending. The venue sends
/// both sides lowest price first, so the raw first bid is the WORST bid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackpackDepthSnapshot {
    /// Align WS `depth` deltas with `U <= last_update_id + 1 <= u`.
    pub last_update_id: u64,
    /// Venue system time in unix-epoch microseconds.
    pub timestamp_us: u64,
    pub bids: Vec<(Decimal, Decimal)>,
    pub asks: Vec<(Decimal, Decimal)>,
}

impl BackpackDepthSnapshot {
    pub fn best_bid(&self) -> Option<(Decimal, Decimal)> {
        self.bids.first().copied()
    }

    pub fn best_ask(&self) -> Option<(Decimal, Decimal)> {
        self.asks.first().copied()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDepthSnapshot {
    #[serde(deserialize_with = "deserialize_u64_flexible")]
    last_update_id: u64,
    #[serde(rename = "timestamp")]
    timestamp_us: u64,
    bids: Vec<[Decimal; 2]>,
    asks: Vec<[Decimal; 2]>,
}

/// Result of a state-changing request that the venue may acknowledge before executing.
///
/// Backpack documents `202 Request accepted but not yet executed` for `DELETE /api/v1/order`
/// and `DELETE /api/v1/orders`. A 202 is not a terminal result: keep the reservation and
/// confirm the final state through the order stream or a REST query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackpackWriteOutcome<T> {
    /// HTTP 200 with the decoded venue result.
    Executed(T),
    /// HTTP 202: accepted, outcome not yet known.
    AcceptedPending,
}

impl<T> BackpackWriteOutcome<T> {
    pub fn executed(self) -> Option<T> {
        match self {
            Self::Executed(v) => Some(v),
            Self::AcceptedPending => None,
        }
    }
}

/// One fill from `GET /wapi/v1/history/fills` (`fillHistoryQueryAll`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackFill {
    #[serde(default, deserialize_with = "deserialize_opt_string_or_u64")]
    pub client_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub fee: Option<Decimal>,
    #[serde(default)]
    pub fee_symbol: Option<String>,
    #[serde(default)]
    pub is_maker: Option<bool>,
    #[serde(deserialize_with = "deserialize_string_or_u64")]
    pub order_id: String,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub quantity: Decimal,
    pub side: String,
    pub symbol: String,
    #[serde(default)]
    pub system_order_type: Option<String>,
    /// Venue fill time as sent (the spec types it as a string without a stated format).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_u64")]
    pub timestamp: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_u64")]
    pub trade_id: Option<String>,
}

/// Filters for [`BackpackRestClient::fill_history`]. Times are epoch milliseconds
/// (`from` inclusive, `to` exclusive); `limit` defaults to 100 and is capped at 1000.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackpackFillHistoryQuery {
    pub order_id: Option<String>,
    pub symbol: Option<String>,
    pub from_ms: Option<u64>,
    pub to_ms: Option<u64>,
    pub limit: Option<u32>,
    pub offset: Option<u64>,
    /// `sortDirection`: `Some(true)` = `Asc`, `Some(false)` = `Desc`, `None` = venue default.
    pub sort_ascending: Option<bool>,
}

/// Maximum requests one [`BackpackRestClient::backfill_fills`] call may send (of the 60 per
/// 2 minutes per IP shared by order, fill and trade history).
pub const MAX_BACKFILL_PAGES: u32 = 10;

/// Result of [`BackpackRestClient::backfill_fills`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackpackFillBackfill {
    pub fills: Vec<BackpackFill>,
    /// `false` when the page cap was reached with a full page: more fills may exist.
    pub complete: bool,
    /// History requests sent (each counts against the shared history budget).
    pub requests: u64,
}

/// Order submission payload for `POST /api/v1/order` (`orderExecute`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackOrderRequest {
    pub symbol: String,
    pub side: BackpackSide,
    pub order_type: BackpackOrderType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_quantity: Option<String>,
    /// Venue `clientId`, `integer <uint32>` per the `orderExecute` schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<BackpackTimeInForce>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_trade_prevention: Option<String>,
}

/// Cancel payload for `DELETE /api/v1/order` (`orderCancel`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackCancelOrderRequest {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Venue `clientId`, `integer <uint32>` per the `orderCancel` schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<u32>,
}

/// Cancel-all payload for `DELETE /api/v1/orders` (`orderCancelAll`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackCancelAllRequest {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<String>,
}

/// Order representation returned by `POST/DELETE /api/v1/order`, `DELETE/GET /api/v1/orders`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackOrder {
    #[serde(deserialize_with = "deserialize_string_or_u64")]
    pub id: String,
    #[serde(default)]
    pub client_id: Option<BackpackClientId>,
    pub symbol: String,
    pub side: String,
    #[serde(default)]
    pub order_type: Option<String>,
    pub status: String,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub quantity: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub executed_quantity: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub executed_quote_quantity: Option<Decimal>,
    #[serde(default)]
    pub time_in_force: Option<String>,
    #[serde(default)]
    pub post_only: Option<bool>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_u64_flexible")]
    pub created_at: Option<u64>,
}

/// Position representation returned by `GET /api/v1/position` (`positionQuery`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackpackPosition {
    pub symbol: String,
    #[serde(alias = "quantity", deserialize_with = "deserialize_decimal_flexible")]
    pub net_quantity: Decimal,
    #[serde(
        default,
        alias = "averageEntryPrice",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub entry_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub mark_price: Option<Decimal>,
    #[serde(
        default,
        alias = "unrealizedPnl",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub pnl_unrealized: Option<Decimal>,
    #[serde(
        default,
        alias = "realizedPnl",
        deserialize_with = "deserialize_opt_decimal_flexible"
    )]
    pub pnl_realized: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub est_liquidation_price: Option<Decimal>,
    #[serde(default)]
    pub position_id: Option<String>,
}

/// Backpack Exchange REST client built on [`build_http_client`] and [`read_and_classify_response`].
#[derive(Debug, Clone)]
pub struct BackpackRestClient {
    client: reqwest::Client,
    base_url: String,
    signer: Option<BackpackSigner>,
    window_ms: u64,
    last_timestamp_ms: std::sync::Arc<AtomicU64>,
}

impl BackpackRestClient {
    pub fn new(signer: Option<BackpackSigner>) -> Result<Self> {
        Self::with_base_url(BACKPACK_MAINNET_REST_URL, signer)
    }

    pub fn with_base_url(base_url: &str, signer: Option<BackpackSigner>) -> Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        ensure!(
            trimmed.starts_with("https://") || trimmed.starts_with("http://"),
            "Invalid Backpack REST base URL: {base_url:?}"
        );
        let client = build_http_client(&HttpRestConfig::default())?;
        Ok(Self {
            client,
            base_url: trimmed.to_owned(),
            signer,
            window_ms: DEFAULT_WINDOW_MS,
            last_timestamp_ms: std::sync::Arc::new(AtomicU64::new(0)),
        })
    }

    /// Set the signature window. Accepts `1..=`[`super::signing::MAX_WINDOW_MS`] (60 s),
    /// stricter than the venue maximum of 600000 ms; see that constant for why.
    pub fn with_window_ms(mut self, window_ms: u64) -> Result<Self> {
        validate_window_ms(window_ms)?;
        self.window_ms = window_ms;
        Ok(self)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn next_timestamp_ms(&self) -> Result<u64> {
        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("system clock before UNIX epoch")?
                .as_millis(),
        )?;
        let prev = self
            .last_timestamp_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                Some(last.saturating_add(1).max(now_ms))
            })
            .unwrap_or(now_ms);
        Ok(prev.saturating_add(1).max(now_ms))
    }

    /// `GET /api/v1/markets`
    pub async fn markets(&self) -> Result<Vec<BackpackMarket>, BackpackRestError> {
        const PATH: &str = "/api/v1/markets";
        let outcome = self.send_public_get(PATH, &[]).await?;
        decode_read(PATH, outcome)
    }

    /// `GET /api/v1/depth?symbol=...`
    pub async fn depth(&self, symbol: &str) -> Result<BackpackDepthSnapshot, BackpackRestError> {
        const PATH: &str = "/api/v1/depth";
        validate_symbol(symbol).map_err(|e| invalid_request(PATH, e))?;
        let outcome = self.send_public_get(PATH, &[("symbol", symbol)]).await?;
        let raw: RawDepthSnapshot = decode_read(PATH, outcome)?;
        if raw.last_update_id == 0 || raw.timestamp_us == 0 {
            return Err(BackpackRestError::InvalidPayload {
                path: PATH,
                message: "depth snapshot missing positive lastUpdateId or timestamp".to_owned(),
            });
        }
        let mut bids = Vec::with_capacity(raw.bids.len());
        for [px, sz] in raw.bids {
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                return Err(BackpackRestError::InvalidPayload {
                    path: PATH,
                    message: format!("invalid bid level px={px} sz={sz}"),
                });
            }
            bids.push((px, sz));
        }
        let mut asks = Vec::with_capacity(raw.asks.len());
        for [px, sz] in raw.asks {
            if px <= Decimal::ZERO || sz <= Decimal::ZERO {
                return Err(BackpackRestError::InvalidPayload {
                    path: PATH,
                    message: format!("invalid ask level px={px} sz={sz}"),
                });
            }
            asks.push((px, sz));
        }
        // Docs: both sides are sorted lowest price first. Do not rely on wire order: sort
        // best-first explicitly so the crossed check compares max(bid) with min(ask).
        bids.sort_unstable_by_key(|&(px, _)| std::cmp::Reverse(px));
        asks.sort_unstable_by_key(|&(px, _)| px);
        if let (Some((best_bid, _)), Some((best_ask, _))) = (bids.first(), asks.first())
            && best_bid >= best_ask
        {
            return Err(BackpackRestError::InvalidPayload {
                path: PATH,
                message: format!("crossed depth snapshot: {best_bid} >= {best_ask}"),
            });
        }
        Ok(BackpackDepthSnapshot {
            last_update_id: raw.last_update_id,
            timestamp_us: raw.timestamp_us,
            bids,
            asks,
        })
    }

    /// `POST /api/v1/order` (`instruction=orderExecute`)
    ///
    /// Never retry on [`BackpackRestError::Uncertain`]: the order may be live. Reserve the
    /// worst-case exposure before calling and keep it until reconciled.
    pub async fn execute_order(
        &self,
        order: &BackpackOrderRequest,
    ) -> Result<BackpackWriteOutcome<BackpackOrder>, BackpackRestError> {
        const PATH: &str = "/api/v1/order";
        validate_symbol(&order.symbol).map_err(|e| invalid_request(PATH, e))?;
        let body = serialize_object(PATH, order)?;
        let outcome = self
            .send_signed_json(Method::POST, PATH, "orderExecute", body)
            .await?;
        decode_write(PATH, outcome)
    }

    /// `DELETE /api/v1/order` (`instruction=orderCancel`)
    ///
    /// Exactly one of `order_id` / `client_id` is required: the docs say that when both are
    /// given "orderId takes precedence and signed requests fail signature verification", so
    /// both is refused locally.
    pub async fn cancel_order(
        &self,
        req: &BackpackCancelOrderRequest,
    ) -> Result<BackpackWriteOutcome<BackpackOrder>, BackpackRestError> {
        const PATH: &str = "/api/v1/order";
        validate_symbol(&req.symbol).map_err(|e| invalid_request(PATH, e))?;
        if req.order_id.is_some() == req.client_id.is_some() {
            return Err(BackpackRestError::InvalidRequest {
                path: PATH,
                message: "orderCancel requires exactly one of orderId or clientId".to_owned(),
            });
        }
        let body = serialize_object(PATH, req)?;
        let outcome = self
            .send_signed_json(Method::DELETE, PATH, "orderCancel", body)
            .await?;
        decode_write(PATH, outcome)
    }

    /// `DELETE /api/v1/orders` (`instruction=orderCancelAll`)
    pub async fn cancel_all_orders(
        &self,
        req: &BackpackCancelAllRequest,
    ) -> Result<BackpackWriteOutcome<Vec<BackpackOrder>>, BackpackRestError> {
        const PATH: &str = "/api/v1/orders";
        validate_symbol(&req.symbol).map_err(|e| invalid_request(PATH, e))?;
        let body = serialize_object(PATH, req)?;
        let outcome = self
            .send_signed_json(Method::DELETE, PATH, "orderCancelAll", body)
            .await?;
        decode_write(PATH, outcome)
    }

    /// `GET /api/v1/orders` (`instruction=orderQueryAll`)
    pub async fn open_orders(
        &self,
        symbol: Option<&str>,
    ) -> Result<Vec<BackpackOrder>, BackpackRestError> {
        const PATH: &str = "/api/v1/orders";
        let mut params = BTreeMap::new();
        if let Some(sym) = symbol {
            validate_symbol(sym).map_err(|e| invalid_request(PATH, e))?;
            params.insert("symbol".to_owned(), sym.to_owned());
        }
        let outcome = self.send_signed_get(PATH, "orderQueryAll", &params).await?;
        decode_read(PATH, outcome)
    }

    /// `GET /api/v1/position` (`instruction=positionQuery`)
    ///
    /// The endpoint documents `404 Position not found` with an `ApiErrorResponse` body
    /// (<https://docs.backpack.exchange>, "Get open positions"). A 404 whose JSON `code` is
    /// `RESOURCE_NOT_FOUND` is the venue's authoritative "no open position" answer and
    /// returns an empty `Vec`. Any other 404 (for example a gateway page without that code)
    /// stays [`BackpackRestError::Uncertain`], so a flat position is never inferred from an
    /// unidentified response.
    pub async fn positions(
        &self,
        symbol: Option<&str>,
    ) -> Result<Vec<BackpackPosition>, BackpackRestError> {
        const PATH: &str = "/api/v1/position";
        let mut params = BTreeMap::new();
        if let Some(sym) = symbol {
            validate_symbol(sym).map_err(|e| invalid_request(PATH, e))?;
            params.insert("symbol".to_owned(), sym.to_owned());
        }
        let resp = self
            .send_signed_get_response(PATH, "positionQuery", &params)
            .await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = match resp.text().await {
            Ok(body) => body,
            Err(err) => {
                return Err(BackpackRestError::Uncertain {
                    path: PATH,
                    status: Some(status.as_u16()),
                    message: format!("response body read failed: {}", err.without_url()),
                });
            }
        };
        if status == reqwest::StatusCode::NOT_FOUND && is_documented_position_not_found(&body) {
            return Ok(Vec::new());
        }
        decode_read(PATH, classify_http_payload(status, Some(&headers), body))
    }

    /// `GET /wapi/v1/history/fills` (`instruction=fillHistoryQueryAll`).
    ///
    /// Every call counts against the IP-wide history budget shared by order, fill and trade
    /// history: 60 requests per 2 minutes (<https://docs.backpack.exchange>, "Rate limits").
    /// Do not query per order. To recover fills after [`super::BackpackWsEvent::StreamLost`],
    /// use [`Self::backfill_fills`], which covers the outage with one time-range query.
    pub async fn fill_history(
        &self,
        query: &BackpackFillHistoryQuery,
    ) -> Result<Vec<BackpackFill>, BackpackRestError> {
        const PATH: &str = "/wapi/v1/history/fills";
        let reject = |message: String| BackpackRestError::InvalidRequest {
            path: PATH,
            message,
        };
        let mut params = BTreeMap::new();
        if let Some(order_id) = &query.order_id {
            if order_id.is_empty()
                || order_id.len() > 64
                || !order_id.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(reject("invalid Backpack orderId filter".to_owned()));
            }
            params.insert("orderId".to_owned(), order_id.clone());
        }
        if let Some(sym) = &query.symbol {
            validate_symbol(sym).map_err(|e| reject(e.to_string()))?;
            params.insert("symbol".to_owned(), sym.clone());
        }
        if let (Some(from), Some(to)) = (query.from_ms, query.to_ms)
            && from >= to
        {
            return Err(reject("fill history requires from < to".to_owned()));
        }
        if let Some(from) = query.from_ms {
            params.insert("from".to_owned(), from.to_string());
        }
        if let Some(to) = query.to_ms {
            params.insert("to".to_owned(), to.to_string());
        }
        if let Some(limit) = query.limit {
            if !(1..=1_000).contains(&limit) {
                return Err(reject("fill history limit must be 1..=1000".to_owned()));
            }
            params.insert("limit".to_owned(), limit.to_string());
        }
        if let Some(offset) = query.offset {
            params.insert("offset".to_owned(), offset.to_string());
        }
        if let Some(ascending) = query.sort_ascending {
            params.insert(
                "sortDirection".to_owned(),
                if ascending { "Asc" } else { "Desc" }.to_owned(),
            );
        }
        let outcome = self
            .send_signed_get(PATH, "fillHistoryQueryAll", &params)
            .await?;
        decode_read(PATH, outcome)
    }

    /// Recover fills for `[from_ms, to_ms)` after a stream loss with time-range queries.
    ///
    /// `fillHistoryQueryAll` filters by `from` (inclusive) and `to` (exclusive) in epoch
    /// milliseconds, with `limit` up to 1000 and `offset` paging (<https://docs.backpack.exchange>,
    /// "Get fill history"). Pages are requested oldest first (`sortDirection=Asc`) so offsets
    /// stay stable while new fills arrive after `to_ms`. Pick `from_ms` at or before the last
    /// fill seen on the stream and dedupe by `trade_id`.
    ///
    /// At most `max_pages` (`1..=10`) requests are sent, keeping one backfill well inside the
    /// 60 requests per 2 minutes history budget. When the last allowed page is full,
    /// `complete` is `false`: fills may remain and the reservation must be kept until a later
    /// backfill completes.
    pub async fn backfill_fills(
        &self,
        symbol: Option<&str>,
        from_ms: u64,
        to_ms: u64,
        page_limit: u32,
        max_pages: u32,
    ) -> Result<BackpackFillBackfill, BackpackRestError> {
        const PATH: &str = "/wapi/v1/history/fills";
        if !(1..=MAX_BACKFILL_PAGES).contains(&max_pages) {
            return Err(BackpackRestError::InvalidRequest {
                path: PATH,
                message: format!("backfill max_pages must be 1..={MAX_BACKFILL_PAGES}"),
            });
        }
        let mut fills = Vec::new();
        for page in 0..u64::from(max_pages) {
            let batch = self
                .fill_history(&BackpackFillHistoryQuery {
                    symbol: symbol.map(str::to_owned),
                    from_ms: Some(from_ms),
                    to_ms: Some(to_ms),
                    limit: Some(page_limit),
                    offset: Some(page * u64::from(page_limit)),
                    sort_ascending: Some(true),
                    ..Default::default()
                })
                .await?;
            let full = batch.len() >= page_limit as usize;
            fills.extend(batch);
            if !full {
                return Ok(BackpackFillBackfill {
                    fills,
                    complete: true,
                    requests: page + 1,
                });
            }
        }
        Ok(BackpackFillBackfill {
            fills,
            complete: false,
            requests: u64::from(max_pages),
        })
    }

    /// Expose raw classified `RestOutcome` for an arbitrary signed `GET` query.
    pub async fn signed_get_outcome(
        &self,
        path: &'static str,
        instruction: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<RestOutcome, BackpackRestError> {
        self.send_signed_get(path, instruction, params).await
    }

    async fn send_public_get(
        &self,
        path: &'static str,
        query: &[(&str, &str)],
    ) -> Result<RestOutcome, BackpackRestError> {
        let resp = self
            .client
            .get(format!("{}{path}", self.base_url))
            .query(query)
            .send()
            .await
            // `without_url`: keep query parameters out of error and log text.
            .map_err(|err| BackpackRestError::Transport {
                path,
                message: err.without_url().to_string(),
            })?;
        Ok(read_and_classify_response(resp).await)
    }

    async fn send_signed_get(
        &self,
        path: &'static str,
        instruction: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<RestOutcome, BackpackRestError> {
        let resp = self
            .send_signed_get_response(path, instruction, params)
            .await?;
        Ok(read_and_classify_response(resp).await)
    }

    /// Sign and send a read. Every query parameter must pass
    /// [`validate_signed_query_param`], so the signed `key=value` text is byte-identical to
    /// the URL-encoded query `reqwest` sends.
    async fn send_signed_get_response(
        &self,
        path: &'static str,
        instruction: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<reqwest::Response, BackpackRestError> {
        let signer = self
            .signer
            .as_ref()
            .ok_or(BackpackRestError::MissingSigner { path })?;
        for (k, v) in params {
            validate_signed_query_param(k, v).map_err(|e| invalid_request(path, e))?;
        }
        let ts = self
            .next_timestamp_ms()
            .map_err(|err| BackpackRestError::Transport {
                path,
                message: err.to_string(),
            })?;
        let auth = signer
            .sign_rest(instruction, params, ts, self.window_ms)
            .map_err(|err| invalid_request(path, err))?;
        let headers = build_auth_headers(path, &auth, false)?;
        let query_pairs: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        self.client
            .get(format!("{}{path}", self.base_url))
            .headers(headers)
            .query(&query_pairs)
            .send()
            .await
            // `without_url`: the URL carries orderId, symbol and time filters.
            .map_err(|err| BackpackRestError::Transport {
                path,
                message: err.without_url().to_string(),
            })
    }

    async fn send_signed_json(
        &self,
        method: Method,
        path: &'static str,
        instruction: &str,
        body: serde_json::Map<String, Value>,
    ) -> Result<RestOutcome, BackpackRestError> {
        let signer = self
            .signer
            .as_ref()
            .ok_or(BackpackRestError::MissingSigner { path })?;
        let ts = self
            .next_timestamp_ms()
            .map_err(|err| BackpackRestError::Transport {
                path,
                message: err.to_string(),
            })?;
        let sorted = json_map_to_sorted_params(&body).map_err(|err| invalid_request(path, err))?;
        let auth = signer
            .sign_rest(instruction, &sorted, ts, self.window_ms)
            .map_err(|err| invalid_request(path, err))?;
        let headers = build_auth_headers(path, &auth, true)?;
        let resp = self
            .client
            .request(method, format!("{}{path}", self.base_url))
            .headers(headers)
            .json(&body)
            .send()
            .await;
        Ok(match resp {
            Ok(resp) => read_and_classify_response(resp).await,
            Err(err) => classify_write_send_error(path, err)?,
        })
    }
}

/// Classify a failed state-changing send.
///
/// Only a failure to build the request or to establish the connection proves that no byte
/// reached the venue, so only those are [`BackpackRestError::Transport`] ("not sent").
/// Timeouts after connect, resets, and mid-body errors may follow venue execution and are
/// [`RestOutcome::Uncertain`], matching the non-replay barrier in
/// [`crate::transport::dual_exec`].
fn classify_write_send_error(
    path: &'static str,
    err: reqwest::Error,
) -> Result<RestOutcome, BackpackRestError> {
    let err = err.without_url();
    if err.is_builder() || err.is_connect() {
        return Err(BackpackRestError::Transport {
            path,
            message: format!("request not sent: {err}"),
        });
    }
    Ok(RestOutcome::Uncertain {
        status: err.status().map(|s| s.as_u16()),
        message: format!("send outcome unknown: {err}"),
    })
}

fn invalid_request(path: &'static str, err: impl std::fmt::Display) -> BackpackRestError {
    BackpackRestError::InvalidRequest {
        path,
        message: err.to_string(),
    }
}

/// `true` for the documented `404 Position not found` body: an `ApiErrorResponse` whose
/// `code` is `RESOURCE_NOT_FOUND` (the `ApiErrorCode` value for a missing resource).
fn is_documented_position_not_found(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|code| code == "RESOURCE_NOT_FOUND")
}

fn serialize_object<T: Serialize>(
    path: &'static str,
    val: &T,
) -> Result<serde_json::Map<String, Value>, BackpackRestError> {
    match serde_json::to_value(val) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(BackpackRestError::InvalidRequest {
            path,
            message: "expected JSON object body".to_owned(),
        }),
        Err(err) => Err(invalid_request(path, err)),
    }
}

fn build_auth_headers(
    path: &'static str,
    auth: &BackpackAuthHeaders,
    json_content_type: bool,
) -> Result<HeaderMap, BackpackRestError> {
    let mut headers = HeaderMap::new();
    let header_err = |err: reqwest::header::InvalidHeaderValue| BackpackRestError::InvalidRequest {
        path,
        message: format!("invalid auth header value: {err}"),
    };
    headers.insert(
        "X-API-Key",
        HeaderValue::from_str(&auth.api_key).map_err(header_err)?,
    );
    headers.insert(
        "X-Timestamp",
        HeaderValue::from_str(&auth.timestamp).map_err(header_err)?,
    );
    headers.insert(
        "X-Window",
        HeaderValue::from_str(&auth.window).map_err(header_err)?,
    );
    headers.insert(
        "X-Signature",
        HeaderValue::from_str(&auth.signature).map_err(header_err)?,
    );
    if json_content_type {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    }
    Ok(headers)
}

fn decode_read<T: for<'de> Deserialize<'de>>(
    path: &'static str,
    outcome: RestOutcome,
) -> Result<T, BackpackRestError> {
    match outcome {
        RestOutcome::Confirmed200 { body } => {
            serde_json::from_str(&body).map_err(|err| BackpackRestError::InvalidPayload {
                path,
                message: err.to_string(),
            })
        }
        RestOutcome::Accepted202 { .. } => Err(BackpackRestError::Uncertain {
            path,
            status: Some(202),
            message: "unexpected 202 Accepted on read endpoint".to_owned(),
        }),
        other => Err(non_success_error(path, other)),
    }
}

/// Decode a state-changing response. 200 is executed; 202 is accepted-but-pending and never
/// merged with 200. A 200 whose body cannot be decoded is `Uncertain`, because the venue
/// executed something whose identity and state we cannot read.
fn decode_write<T: for<'de> Deserialize<'de>>(
    path: &'static str,
    outcome: RestOutcome,
) -> Result<BackpackWriteOutcome<T>, BackpackRestError> {
    match outcome {
        RestOutcome::Confirmed200 { body } => serde_json::from_str(&body)
            .map(BackpackWriteOutcome::Executed)
            .map_err(|err| BackpackRestError::Uncertain {
                path,
                status: Some(200),
                message: format!("undecodable 200 body: {err}"),
            }),
        RestOutcome::Accepted202 { .. } => Ok(BackpackWriteOutcome::AcceptedPending),
        other => Err(non_success_error(path, other)),
    }
}

fn non_success_error(path: &'static str, outcome: RestOutcome) -> BackpackRestError {
    match outcome {
        RestOutcome::Confirmed200 { .. } | RestOutcome::Accepted202 { .. } => {
            BackpackRestError::Uncertain {
                path,
                status: None,
                message: "success outcome routed to error mapping".to_owned(),
            }
        }
        RestOutcome::RateLimited429 {
            reason,
            retry_after_ms,
            message,
        } => BackpackRestError::RateLimited {
            path,
            reason,
            retry_after_ms,
            message,
        },
        RestOutcome::TransmissionFailed { message } => {
            BackpackRestError::TransmissionFailed { path, message }
        }
        RestOutcome::Rejected { status, message } => BackpackRestError::Rejected {
            path,
            status,
            message,
        },
        RestOutcome::Uncertain { status, message } => BackpackRestError::Uncertain {
            path,
            status,
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use ed25519_dalek::{Signature, SigningKey, Verifier};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Mutex,
    };

    #[derive(Debug)]
    struct RecordedHttpRequest {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: String,
    }

    /// Canned mock reply: HTTP status, extra headers, body.
    type MockResponse = (u16, Vec<(&'static str, &'static str)>, String);

    async fn spawn_mock_http_server(
        responses: Vec<MockResponse>,
    ) -> (
        String,
        Arc<Mutex<Vec<RecordedHttpRequest>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);

        let handle = tokio::spawn(async move {
            for (status, extra_headers, resp_body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;

                loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }

                let end = header_end.unwrap();
                let head = String::from_utf8_lossy(&buf[..end - 4]);
                let mut lines = head.lines();
                let req_line = lines.next().unwrap();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap().to_owned();
                let target = parts.next().unwrap().to_owned();
                let mut headers = BTreeMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
                let body = String::from_utf8_lossy(&buf[end..end + content_len]).into_owned();
                rec_clone.lock().await.push(RecordedHttpRequest {
                    method,
                    target,
                    headers,
                    body,
                });

                let reason = match status {
                    200 => "OK",
                    202 => "Accepted",
                    400 => "Bad Request",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    _ => "Status",
                };
                let mut raw_resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_headers {
                    raw_resp.push_str(&format!("{k}: {v}\r\n"));
                }
                raw_resp.push_str("\r\n");
                raw_resp.push_str(&resp_body);
                stream.write_all(raw_resp.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            }
        });

        (format!("http://{addr}"), recorded, handle)
    }

    #[tokio::test]
    async fn rest_client_covers_public_and_signed_endpoints_and_429_classification() {
        let key = SigningKey::from_bytes(&[31_u8; 32]);
        let verifying = key.verifying_key();
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();

        let (base_url, recorded, srv) = spawn_mock_http_server(vec![
            (
                200,
                vec![],
                json!([{
                    "symbol": "SOL_USDC_PERP",
                    "baseSymbol": "SOL",
                    "quoteSymbol": "USDC",
                    "marketType": "PERP",
                    "orderBookState": "Open",
                    "filters": {
                        "price": {"tickSize": "0.01"},
                        "quantity": {"stepSize": "0.1", "minQuantity": "0.1"}
                    }
                }])
                .to_string(),
            ),
            (
                200,
                vec![],
                // Doc ordering: both sides lowest price first.
                json!({
                    "lastUpdateId": "9001",
                    "timestamp": 1794325133000000_u64,
                    "bids": [["139.90", "1.0"], ["140.10", "5.0"]],
                    "asks": [["140.20", "4.0"], ["140.40", "2.0"]]
                })
                .to_string(),
            ),
            (
                200,
                vec![],
                json!({
                    "id": "bp-ord-1",
                    "clientId": 77,
                    "symbol": "SOL_USDC_PERP",
                    "side": "Bid",
                    "orderType": "Limit",
                    "status": "New",
                    "price": "140.10",
                    "quantity": "1.5"
                })
                .to_string(),
            ),
            (
                200,
                vec![],
                json!([{
                    "id": "bp-ord-1",
                    "clientId": 77,
                    "symbol": "SOL_USDC_PERP",
                    "side": "Bid",
                    "status": "New",
                    "price": "140.10",
                    "quantity": "1.5"
                }])
                .to_string(),
            ),
            (
                200,
                vec![],
                json!({
                    "id": "bp-ord-1",
                    "symbol": "SOL_USDC_PERP",
                    "side": "Bid",
                    "status": "Cancelled"
                })
                .to_string(),
            ),
            (
                200,
                vec![],
                json!([{
                    "id": "bp-ord-2",
                    "symbol": "SOL_USDC_PERP",
                    "side": "Ask",
                    "status": "Cancelled"
                }])
                .to_string(),
            ),
            (
                200,
                vec![],
                json!([{
                    "symbol": "SOL_USDC_PERP",
                    "netQuantity": "1.5",
                    "entryPrice": "140.10",
                    "pnlUnrealized": "0.30"
                }])
                .to_string(),
            ),
            (
                429,
                vec![("Retry-After", "3")],
                json!({"code": "TOO_MANY_REQUESTS", "message": "rate limit exceeded"}).to_string(),
            ),
        ])
        .await;

        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();

        let mkts = client.markets().await.unwrap();
        assert_eq!(mkts.len(), 1);
        assert_eq!(mkts[0].symbol, "SOL_USDC_PERP");

        let depth = client.depth("SOL_USDC_PERP").await.unwrap();
        assert_eq!(depth.last_update_id, 9001);
        assert_eq!(depth.timestamp_us, 1_794_325_133_000_000);
        assert_eq!(
            depth.best_bid().unwrap().0,
            "140.10".parse::<Decimal>().unwrap()
        );
        assert_eq!(
            depth.best_ask().unwrap().0,
            "140.20".parse::<Decimal>().unwrap()
        );

        let placed = client
            .execute_order(&BackpackOrderRequest {
                symbol: "SOL_USDC_PERP".into(),
                side: BackpackSide::Bid,
                order_type: BackpackOrderType::Limit,
                price: Some("140.10".into()),
                quantity: Some("1.5".into()),
                quote_quantity: None,
                client_id: Some(77),
                post_only: Some(true),
                reduce_only: None,
                time_in_force: Some(BackpackTimeInForce::GTC),
                self_trade_prevention: None,
            })
            .await
            .unwrap()
            .executed()
            .unwrap();
        assert_eq!(placed.id, "bp-ord-1");

        let open = client.open_orders(Some("SOL_USDC_PERP")).await.unwrap();
        assert_eq!(open.len(), 1);

        let canceled = client
            .cancel_order(&BackpackCancelOrderRequest {
                symbol: "SOL_USDC_PERP".into(),
                order_id: Some("bp-ord-1".into()),
                client_id: None,
            })
            .await
            .unwrap()
            .executed()
            .unwrap();
        assert_eq!(canceled.status, "Cancelled");

        let canceled_all = client
            .cancel_all_orders(&BackpackCancelAllRequest {
                symbol: "SOL_USDC_PERP".into(),
                order_type: None,
            })
            .await
            .unwrap()
            .executed()
            .unwrap();
        assert_eq!(canceled_all.len(), 1);

        let positions = client.positions(None).await.unwrap();
        assert_eq!(positions[0].net_quantity, "1.5".parse::<Decimal>().unwrap());

        let err = client.positions(None).await.unwrap_err();
        assert!(matches!(
            err,
            BackpackRestError::RateLimited {
                retry_after_ms: 3000,
                ..
            }
        ));

        srv.await.unwrap();
        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 8);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].target, "/api/v1/markets");
        assert_eq!(reqs[1].target, "/api/v1/depth?symbol=SOL_USDC_PERP");

        // Verify signature on POST /api/v1/order (`orderExecute`).
        let post_req = &reqs[2];
        assert_eq!(post_req.method, "POST");
        assert_eq!(post_req.target, "/api/v1/order");
        let ts = &post_req.headers["x-timestamp"];
        let win = &post_req.headers["x-window"];
        let sig_b64 = &post_req.headers["x-signature"];
        let body_map: serde_json::Map<String, Value> =
            serde_json::from_str(&post_req.body).unwrap();
        let sorted = json_map_to_sorted_params(&body_map).unwrap();
        let payload = super::super::signing::build_canonical_signing_payload(
            "orderExecute",
            &sorted,
            ts.parse().unwrap(),
            win.parse().unwrap(),
        )
        .unwrap();
        let sig = Signature::from_slice(&BASE64.decode(sig_b64).unwrap()).unwrap();
        verifying.verify(payload.as_bytes(), &sig).unwrap();

        // Verify DELETE /api/v1/order and DELETE /api/v1/orders paths + GET /api/v1/orders?symbol=...
        assert_eq!(reqs[3].method, "GET");
        assert_eq!(reqs[3].target, "/api/v1/orders?symbol=SOL_USDC_PERP");
        assert_eq!(reqs[4].method, "DELETE");
        assert_eq!(reqs[4].target, "/api/v1/order");
        assert_eq!(reqs[5].method, "DELETE");
        assert_eq!(reqs[5].target, "/api/v1/orders");
        assert_eq!(reqs[6].method, "GET");
        assert_eq!(reqs[6].target, "/api/v1/position");
    }

    #[tokio::test]
    async fn private_endpoints_fail_closed_without_signer() {
        let client = BackpackRestClient::with_base_url("http://127.0.0.1:1", None).unwrap();
        let err = client.positions(None).await.unwrap_err();
        assert!(matches!(
            err,
            BackpackRestError::MissingSigner {
                path: "/api/v1/position"
            }
        ));
    }

    fn sol_limit_order() -> BackpackOrderRequest {
        BackpackOrderRequest {
            symbol: "SOL_USDC_PERP".into(),
            side: BackpackSide::Bid,
            order_type: BackpackOrderType::Limit,
            price: Some("140.10".into()),
            quantity: Some("1.5".into()),
            quote_quantity: None,
            client_id: Some(77),
            post_only: Some(true),
            reduce_only: None,
            time_in_force: None,
            self_trade_prevention: None,
        }
    }

    #[tokio::test]
    async fn depth_uses_max_bid_and_min_ask_and_rejects_crossed_snapshot() {
        let (base_url, _rec, srv) = spawn_mock_http_server(vec![
            (
                200,
                vec![],
                // Lowest-first sides where raw first bid (100) < first ask (101) but the real
                // best bid (102) >= best ask (101): crossed.
                json!({"lastUpdateId": "5", "timestamp": 1684026955123456_u64,
                       "bids": [["100", "1"], ["102", "1"]],
                       "asks": [["101", "1"], ["103", "1"]]})
                .to_string(),
            ),
            (
                200,
                vec![],
                json!({"asks": [["21.9", "500.123"], ["22.1", "2321.11"]],
                       "bids": [["20.12", "255.123"], ["20.5", "499.555"]],
                       "lastUpdateId": "1684026955123", "timestamp": 1684026955123456_u64})
                .to_string(),
            ),
        ])
        .await;
        let client = BackpackRestClient::with_base_url(&base_url, None).unwrap();
        let err = client.depth("SOL_USDC").await.unwrap_err();
        assert!(
            matches!(&err, BackpackRestError::InvalidPayload { message, .. } if message.contains("crossed")),
            "{err:?}"
        );
        // Official sample response.
        let depth = client.depth("SOL_USDC").await.unwrap();
        assert_eq!(
            depth.best_bid().unwrap().0,
            "20.5".parse::<Decimal>().unwrap()
        );
        assert_eq!(
            depth.best_ask().unwrap().0,
            "21.9".parse::<Decimal>().unwrap()
        );
        assert_eq!(depth.last_update_id, 1_684_026_955_123);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn cancel_202_is_accepted_pending_and_both_ids_are_refused_locally() {
        let key = SigningKey::from_bytes(&[32_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let (base_url, recorded, srv) = spawn_mock_http_server(vec![
            (202, vec![], String::new()),
            (202, vec![], String::new()),
        ])
        .await;
        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();

        let both = client
            .cancel_order(&BackpackCancelOrderRequest {
                symbol: "SOL_USDC_PERP".into(),
                order_id: Some("28".into()),
                client_id: Some(7),
            })
            .await
            .unwrap_err();
        assert!(matches!(both, BackpackRestError::InvalidRequest { .. }));

        let pending = client
            .cancel_order(&BackpackCancelOrderRequest {
                symbol: "SOL_USDC_PERP".into(),
                order_id: Some("28".into()),
                client_id: None,
            })
            .await
            .unwrap();
        assert_eq!(pending, BackpackWriteOutcome::AcceptedPending);
        let pending_all = client
            .cancel_all_orders(&BackpackCancelAllRequest {
                symbol: "SOL_USDC_PERP".into(),
                order_type: None,
            })
            .await
            .unwrap();
        assert_eq!(pending_all, BackpackWriteOutcome::AcceptedPending);
        srv.await.unwrap();
        // The refused both-ID cancel never reached the wire.
        assert_eq!(recorded.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn order_send_failure_after_connect_is_uncertain_and_connect_failure_is_not_sent() {
        let key = SigningKey::from_bytes(&[33_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();

        // Server accepts and reads the request, then drops the socket with no response.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut tmp = [0_u8; 4096];
            let _ = stream.read(&mut tmp).await;
            drop(stream);
        });
        let client =
            BackpackRestClient::with_base_url(&format!("http://{addr}"), Some(signer.clone()))
                .unwrap();
        let err = client.execute_order(&sol_limit_order()).await.unwrap_err();
        assert!(
            matches!(err, BackpackRestError::Uncertain { .. }),
            "{err:?}"
        );
        srv.await.unwrap();

        // Connection refused: provably not sent.
        let closed = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let client =
            BackpackRestClient::with_base_url(&format!("http://{closed}"), Some(signer)).unwrap();
        let err = client.execute_order(&sol_limit_order()).await.unwrap_err();
        assert!(
            matches!(err, BackpackRestError::Transport { .. }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn undecodable_200_on_order_is_uncertain_not_invalid_payload() {
        let key = SigningKey::from_bytes(&[34_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let (base_url, _rec, srv) =
            spawn_mock_http_server(vec![(200, vec![], "not json".to_owned())]).await;
        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();
        let err = client.execute_order(&sol_limit_order()).await.unwrap_err();
        assert!(
            matches!(
                err,
                BackpackRestError::Uncertain {
                    status: Some(200),
                    ..
                }
            ),
            "{err:?}"
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn fill_history_signs_fill_history_query_all_with_filters() {
        let key = SigningKey::from_bytes(&[35_u8; 32]);
        let verifying = key.verifying_key();
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let (base_url, recorded, srv) = spawn_mock_http_server(vec![(
            200,
            vec![],
            json!([{"clientId": "77", "fee": "0.01", "feeSymbol": "USDC", "isMaker": true,
                    "orderId": "111", "price": "140.15", "quantity": "0.5", "side": "Bid",
                    "symbol": "SOL_USDC_PERP", "systemOrderType": null,
                    "timestamp": "2026-11-28T00:00:00", "tradeId": 555}])
            .to_string(),
        )])
        .await;
        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();
        let fills = client
            .fill_history(&BackpackFillHistoryQuery {
                order_id: Some("111".into()),
                symbol: Some("SOL_USDC_PERP".into()),
                from_ms: Some(1_794_325_133_000),
                limit: Some(100),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].trade_id.as_deref(), Some("555"));
        assert_eq!(fills[0].is_maker, Some(true));
        srv.await.unwrap();

        let reqs = recorded.lock().await;
        let req = &reqs[0];
        assert_eq!(req.method, "GET");
        assert!(req.target.starts_with("/wapi/v1/history/fills?"));
        let ts = &req.headers["x-timestamp"];
        let payload = format!(
            "instruction=fillHistoryQueryAll&from=1794325133000&limit=100&orderId=111&symbol=SOL_USDC_PERP&timestamp={ts}&window=5000"
        );
        let sig =
            Signature::from_slice(&BASE64.decode(&req.headers["x-signature"]).unwrap()).unwrap();
        verifying.verify(payload.as_bytes(), &sig).unwrap();

        let bad = client
            .fill_history(&BackpackFillHistoryQuery {
                limit: Some(5_000),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(bad, BackpackRestError::InvalidRequest { .. }));
    }

    #[tokio::test]
    async fn positions_404_with_documented_code_is_flat_and_other_404_is_uncertain() {
        let key = SigningKey::from_bytes(&[36_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let (base_url, recorded, srv) = spawn_mock_http_server(vec![
            (
                404,
                vec![],
                json!({"code": "RESOURCE_NOT_FOUND", "message": "Position not found"}).to_string(),
            ),
            (404, vec![], "<html>gateway</html>".to_owned()),
            (
                404,
                vec![],
                json!({"code": "INVALID_MARKET", "message": "x"}).to_string(),
            ),
        ])
        .await;
        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();
        assert_eq!(
            client.positions(Some("SOL_USDC_PERP")).await.unwrap(),
            Vec::<BackpackPosition>::new()
        );
        for _ in 0..2 {
            let err = client.positions(None).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    BackpackRestError::Uncertain {
                        status: Some(404),
                        ..
                    }
                ),
                "{err:?}"
            );
        }
        srv.await.unwrap();
        assert_eq!(
            recorded.lock().await[0].target,
            "/api/v1/position?symbol=SOL_USDC_PERP"
        );
    }

    #[tokio::test]
    async fn local_refusals_are_invalid_request_and_never_reach_the_wire() {
        let key = SigningKey::from_bytes(&[37_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        // Closed port: any send would surface as Transport, not InvalidRequest.
        let closed = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let client =
            BackpackRestClient::with_base_url(&format!("http://{closed}"), Some(signer)).unwrap();
        let mut order = sol_limit_order();
        order.symbol = "SOL USDC".into();
        assert!(matches!(
            client.execute_order(&order).await.unwrap_err(),
            BackpackRestError::InvalidRequest { .. }
        ));
        assert!(matches!(
            client.depth("bad/sym").await.unwrap_err(),
            BackpackRestError::InvalidRequest { .. }
        ));
        // Empty and non-URL-safe signed query values are refused before signing.
        let empty = BTreeMap::from([("symbol".to_owned(), String::new())]);
        let spaced = BTreeMap::from([("symbol".to_owned(), "a b".to_owned())]);
        for params in [empty, spaced] {
            assert!(matches!(
                client
                    .signed_get_outcome("/api/v1/orders", "orderQueryAll", &params)
                    .await
                    .unwrap_err(),
                BackpackRestError::InvalidRequest { .. }
            ));
        }
        // Window bounds: 1..=60_000 configurable, never above the venue maximum.
        let base = BackpackRestClient::with_base_url("http://127.0.0.1:1", None).unwrap();
        assert!(base.clone().with_window_ms(0).is_err());
        assert!(base.clone().with_window_ms(60_000).is_ok());
        assert!(base.clone().with_window_ms(60_001).is_err());
        assert!(base.with_window_ms(600_001).is_err());
    }

    #[tokio::test]
    async fn signed_get_transport_error_omits_private_query_from_message() {
        let key = SigningKey::from_bytes(&[38_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let closed = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap()
        };
        let client =
            BackpackRestClient::with_base_url(&format!("http://{closed}"), Some(signer)).unwrap();
        let err = client
            .fill_history(&BackpackFillHistoryQuery {
                order_id: Some("SynthOrder4242".into()),
                symbol: Some("SOL_USDC_PERP".into()),
                from_ms: Some(1_794_325_133_000),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, BackpackRestError::Transport { .. }),
            "{err:?}"
        );
        let text = format!("{err} {err:?}");
        for leaked in [
            "SynthOrder4242",
            "1794325133000",
            "SOL_USDC_PERP",
            "orderId=",
        ] {
            assert!(!text.contains(leaked), "{leaked} leaked in {text}");
        }
    }

    #[tokio::test]
    async fn backfill_uses_time_range_pages_and_reports_incomplete_at_page_cap() {
        let key = SigningKey::from_bytes(&[39_u8; 32]);
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();
        let fill = |trade: u64| {
            json!({"orderId": "111", "price": "140.15", "quantity": "0.5", "side": "Bid",
                   "symbol": "SOL_USDC_PERP", "tradeId": trade})
        };
        let (base_url, recorded, srv) = spawn_mock_http_server(vec![
            (200, vec![], json!([fill(1), fill(2)]).to_string()),
            (200, vec![], json!([fill(3)]).to_string()),
            (200, vec![], json!([fill(4), fill(5)]).to_string()),
        ])
        .await;
        let client = BackpackRestClient::with_base_url(&base_url, Some(signer)).unwrap();
        let done = client
            .backfill_fills(
                Some("SOL_USDC_PERP"),
                1_794_325_133_000,
                1_794_325_193_000,
                2,
                5,
            )
            .await
            .unwrap();
        assert!(done.complete);
        assert_eq!(done.requests, 2);
        assert_eq!(done.fills.len(), 3);
        // Page cap reached with a full page: more fills may exist.
        let capped = client
            .backfill_fills(None, 1_794_325_133_000, 1_794_325_193_000, 2, 1)
            .await
            .unwrap();
        assert!(!capped.complete);
        assert_eq!(capped.requests, 1);
        assert!(matches!(
            client.backfill_fills(None, 1, 2, 2, 0).await.unwrap_err(),
            BackpackRestError::InvalidRequest { .. }
        ));
        assert!(matches!(
            client
                .backfill_fills(None, 1, 2, 2, MAX_BACKFILL_PAGES + 1)
                .await
                .unwrap_err(),
            BackpackRestError::InvalidRequest { .. }
        ));
        srv.await.unwrap();
        let reqs = recorded.lock().await;
        assert_eq!(reqs.len(), 3);
        // Time-range query, oldest first, offset paging; no per-order filter.
        assert_eq!(
            reqs[0].target,
            "/wapi/v1/history/fills?from=1794325133000&limit=2&offset=0&sortDirection=Asc&symbol=SOL_USDC_PERP&to=1794325193000"
        );
        assert!(reqs[1].target.contains("offset=2"));
        assert!(reqs.iter().all(|r| !r.target.contains("orderId")));
    }
}
