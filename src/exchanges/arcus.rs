//! Arcus perpetual-market data, order signing, and REST execution.
mod cancel_lease;
pub(crate) mod history;
pub mod private_ws;
mod private_ws_io;
mod read;
mod rest;
mod rest_error;
mod scheduled_cancel;
mod ticks;
pub mod ws_codec;
use anyhow::{Context, Result, ensure};
pub use cancel_lease::{CancelLease, CancelLeasePolicy, CancelRenewal};
use ed25519_dalek::{Signer, SigningKey};

pub use rest::{
    AccountSummary, ArcusTrading, ExecutionError, Fill, HistoryWindow, Order, OrderReceipt,
    Position, PreparedLimit, PreparedModify, RateLimitPool, RateLimitSnapshot, RateLimitedError,
};
use rust_decimal::{Decimal, prelude::ToPrimitive};
pub use scheduled_cancel::ScheduledCancelReceipt;
use serde::{Deserialize, Serialize};
pub use ticks::{
    effective_tick_size_at, quantize_price_for_ticks, validate_price_tick, validate_tick_rules,
};

/// A modify first emits CANCELED, then reuses the very same OID. Neither the
/// pre-modify quantity nor a future unknown qualifier proves a terminal outcome.
///
/// Unified intent-aware classifier for Arcus `cancelReason` / `rejectionReason`
/// across both REST `/v1/order` and strictly-passive Private WS frames.
pub(crate) fn arcus_terminal_reason_matches_intent(
    status: &str,
    reason: Option<&str>,
    is_ioc: Option<bool>,
    is_post_only: Option<bool>,
    reduce_only: Option<bool>,
) -> bool {
    let Some(raw) = reason else {
        return true;
    };
    let is_canceled = status.eq_ignore_ascii_case("CANCELED");
    let is_rejected = status.eq_ignore_ascii_case("REJECTED");
    let is_tpsl_canceled = status.eq_ignore_ascii_case("TPSL_CANCELED");
    if !(is_canceled || is_rejected || is_tpsl_canceled) {
        return false;
    }
    match raw {
        "MARKET_HALTED" => true,
        // Routine user/DMS cancels apply only to CANCELED non-IOC (resting) orders.
        "USER_CANCELED" | "SCHEDULED_CANCEL" => is_canceled && is_ioc != Some(true),
        // Official Arcus OpenAPI CancelReason values for IOC cancellations.
        "IOC_UNFILLED" | "IOC_PARTIALLY_FILLED" => is_canceled && is_ioc != Some(false),
        // Intent-bound terminal outcomes that can appear on either CANCELED or REJECTED.
        "IOC_CANCELED" => (is_canceled || is_rejected) && is_ioc != Some(false),
        "POST_ONLY_WOULD_CROSS" => (is_canceled || is_rejected) && is_post_only != Some(false),
        "REDUCE_ONLY_WOULD_INCREASE" => (is_canceled || is_rejected) && reduce_only != Some(false),
        // Canonical Arcus OpenAPI placement RejectionReason values + legacy aliases (never modify reuse).
        "SELF_TRADE"
        | "SELF_TRADE_PREVENTION"
        | "UNDERCOLLATERALIZED"
        | "INSUFFICIENT_MARGIN"
        | "COULD_NOT_FILL"
        | "INSUFFICIENT_LIQUIDITY"
        | "FOK_FAILED"
        | "MIN_NOTIONAL"
        | "MAX_POSITION_EXCEEDED"
        | "POSITION_SIZE_CAP_EXCEEDED"
        | "OPEN_INTEREST_CAP_EXCEEDED"
        | "OPEN_ORDER_CAP_EXCEEDED"
        | "TOO_MANY_CLIENT_IDS"
        | "PRICE_BAND"
        | "FILL_WILL_EXCEED_TRADING_BOUND"
        | "PRICE_WILL_EXCEED_MAXIMUM_OUTSIDE_RTH_TRADING_BOUND"
        | "ORDER_WILL_TAKE_LIQUIDITY_DURING_MARKET_HALT"
        | "MARKET_POST_ONLY"
        | "EXPIRED" => is_canceled || is_rejected,
        // Reject MODIFY_CANCELED, MODIFY_*, AMEND_*, DUPLICATE_CLIENT_ID, ORDER_NOT_FOUND*,
        // TPSL placement errors, empty strings, and unknown future qualifiers fail-closed.
        _ => false,
    }
}

pub(crate) fn order_reason_consistent(status: &str, reason: Option<&str>) -> bool {
    arcus_terminal_reason_matches_intent(status, reason, None, None, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub fn base_url(self) -> &'static str {
        match self {
            Self::Mainnet => "https://api.arcus.xyz",
            Self::Testnet => "https://api.testnet.arcus.xyz",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub market_id: u16,
    pub market_display_name: String,
    pub status: String,
    #[serde(rename = "type")]
    pub contract_type: String,
    pub base_asset: String,
    pub quote_asset: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub tick_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub step_size: Decimal,
    #[serde(default)]
    pub tick_tiers: Vec<TickTier>,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_order_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_order_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_order_notional: Decimal,
    #[serde(default)]
    pub oracle_price: Option<String>,
    #[serde(default)]
    pub index_price: Option<String>,
    #[serde(default)]
    pub mark_price: Option<String>,
    #[serde(default)]
    pub funding_rate: Option<String>,
    #[serde(default)]
    pub next_funding_rate: Option<String>,
    #[serde(default)]
    pub next_funding_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TickTier {
    #[serde(with = "rust_decimal::serde::str")]
    pub tick: Decimal,
    #[serde(default, with = "rust_decimal::serde::str_option")]
    pub up_to_price: Option<Decimal>,
}

#[derive(Clone)]
pub struct ArcusInfo {
    client: reqwest::Client,
    base_url: String,
}

impl ArcusInfo {
    pub fn new(network: Network) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(10))
                .pool_idle_timeout(std::time::Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .user_agent("AlephTX/Arcus")
                .build()?,
            base_url: network.base_url().to_owned(),
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn bbo(&self, market: &str) -> Result<Book> {
        ensure!(
            !market.is_empty()
                && market
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "Invalid Arcus market name"
        );
        let url = format!("{}/v1/bbo/{market}", self.base_url);
        let book: Book = self
            .send_read_only_get(|| self.client.get(&url))
            .await?
            .error_for_status()?
            .json()
            .await?;
        book.validate()?;
        Ok(book)
    }

    pub async fn markets(&self) -> Result<Vec<Market>> {
        #[derive(Deserialize)]
        struct Response {
            markets: Vec<Market>,
        }
        let url = format!("{}/v1/markets", self.base_url);
        Ok(self
            .send_read_only_get(|| self.client.get(&url))
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?
            .markets)
    }

    /// Lightweight read to keep the HTTP/TLS connection pool warm before the first live order.
    pub async fn warm_http(&self) -> Result<()> {
        let _ = self.markets().await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Book {
    pub best_bid: Option<BookLevel>,
    pub best_ask: Option<BookLevel>,
    pub last_sequence_id: u64,
    pub global_sequence_id: u64,
    /// Exchange snapshot time in Unix microseconds.
    pub timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookLevel {
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
}

impl Book {
    fn validate(&self) -> Result<()> {
        ensure!(self.timestamp > 0, "Missing Arcus source timestamp");
        for level in [&self.best_bid, &self.best_ask].into_iter().flatten() {
            ensure!(
                level.price > Decimal::ZERO && level.size > Decimal::ZERO,
                "Invalid Arcus book level"
            );
        }
        if let (Some(bid), Some(ask)) = (&self.best_bid, &self.best_ask) {
            ensure!(bid.price < ask.price, "Crossed Arcus book");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Buy = 0,
    Sell = 1,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[repr(u8)]
#[serde(rename_all = "UPPERCASE")]
pub enum TimeInForce {
    Gtt = 0,
    Fok = 1,
    Ioc = 2,
    Alo = 3,
}

pub struct LimitOrder<'a> {
    pub side: Side,
    pub quantity: Decimal,
    pub price: Decimal,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    pub client_id: &'a str,
}

/// Target identifier for an Arcus `/v1/modifyOrder` request (`orderId` XOR `clientId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyTarget<'a> {
    OrderId(&'a str),
    ClientId(&'a str),
}

/// Parameters for modifying an existing resting Arcus limit order (`op = 3`).
///
/// `quantity` is the new **total** order quantity (inclusive of any already-filled size).
#[derive(Debug, Clone)]
pub struct ModifyOrder<'a> {
    pub target: ModifyTarget<'a>,
    pub side: Side,
    pub quantity: Decimal,
    pub price: Decimal,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    /// Echoed placement expiry in Unix microseconds; callers must pass the resting order's expiry.
    pub good_til_time_us: Option<u64>,
}

/// Timestamp and signature headers must accompany this exact body.
pub struct SignedRequest {
    pub path: &'static str,
    pub api_key: String,
    pub timestamp_ns: u64,
    pub signature: String,
    pub body: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct Account {
    address: String,
    index: u8,
}

impl Account {
    pub fn new(address: &str, index: u8) -> Result<Self> {
        super::hyperliquid::validate_hex(address, 20)?;
        ensure!(index < 10, "Arcus account index must be 0 through 9");
        Ok(Self {
            address: address.to_ascii_lowercase(),
            index,
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub const fn index(&self) -> u8 {
        self.index
    }
}

pub struct ArcusSigner {
    key: SigningKey,
    account: Account,
}

impl ArcusSigner {
    pub fn new(key: SigningKey, address: &str, account_index: u8) -> Result<Self> {
        Ok(Self {
            key,
            account: Account::new(address, account_index)?,
        })
    }

    pub fn place_limit(
        &self,
        market: &Market,
        order: LimitOrder<'_>,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        ensure!(
            market.status == "ONLINE" && market.contract_type == "PERPETUAL",
            "Arcus market is not an online perpetual"
        );
        validate_client_id(order.client_id)?;
        let p = validate_price_tick(order.price, market.tick_size, &market.tick_tiers)?;
        let q = units(order.quantity, market.step_size)?;
        ensure!(
            order.quantity <= market.max_order_size
                && (order.reduce_only
                    || (order.quantity >= market.min_order_size
                        && order
                            .quantity
                            .checked_mul(order.price)
                            .context("Arcus notional overflow")?
                            >= market.min_order_notional)),
            "Arcus size/notional outside market limits"
        );
        // Arcus requires this field even on IOC and FOK. Use the documented
        // 40-day offset, with the signed value in ns and body value in µs.
        const FORTY_DAYS_US: u64 = 40 * 86_400 * 1_000_000;
        let expiry_us = (timestamp_ns / 1_000)
            .checked_add(FORTY_DAYS_US)
            .context("Arcus expiry overflow")?;
        let expiry_ns = expiry_us
            .checked_mul(1_000)
            .context("Arcus expiry overflow")?;
        // A struct fixes field order even when serde_json's preserve_order feature is enabled.
        #[derive(Serialize)]
        struct Payload<'a> {
            ad: &'a str,
            ai: u8,
            c: &'a str,
            ct: u64,
            g: u64,
            m: u16,
            op: u8,
            p: u64,
            q: u64,
            r: u8,
            s: u8,
            t: u8,
            v: u8,
        }
        let payload = Payload {
            ad: &self.account.address,
            ai: self.account.index,
            c: order.client_id,
            ct: timestamp_ns,
            g: expiry_ns,
            m: market.market_id,
            op: 1,
            p,
            q,
            r: u8::from(order.reduce_only),
            s: order.side as u8,
            t: order.time_in_force as u8,
            v: 1,
        };
        self.sign("/v1/placeOrder", timestamp_ns, &payload, serde_json::json!({
            "address": self.account.address, "accountIndex": self.account.index, "clientId": order.client_id,
            "marketId": market.market_id, "orderSide": order.side, "orderType": "LIMIT",
            "price": order.price.normalize().to_string(), "quantity": order.quantity.normalize().to_string(),
            "timeInForce": order.time_in_force, "reduceOnly": order.reduce_only,
            "goodTilTime": expiry_us.to_string(), "timestamp": timestamp_ns,
        }))
    }

    /// Sign an Arcus `modifyOrder` (`op = 3`) payload using the resting order's explicit `goodTilTime`.
    pub fn modify_limit(
        &self,
        market: &Market,
        order: ModifyOrder<'_>,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        let expiry_us = order
            .good_til_time_us
            .context("Arcus modify requires the resting order's goodTilTime from placement")?;
        self.modify_limit_with_expiry(market, order, expiry_us, timestamp_ns)
    }

    /// Sign an Arcus `modifyOrder` (`op = 3`) payload with an explicit `goodTilTime` in Unix µs.
    pub fn modify_limit_with_expiry(
        &self,
        market: &Market,
        order: ModifyOrder<'_>,
        good_til_time_us: u64,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        ensure!(
            order
                .good_til_time_us
                .is_none_or(|echoed| echoed == good_til_time_us),
            "Arcus modify explicit expiry conflicts with the resting order's goodTilTime"
        );
        ensure!(
            market.status == "ONLINE" && market.contract_type == "PERPETUAL",
            "Arcus market is not an online perpetual"
        );
        let (order_id, client_id, target_field) = match order.target {
            ModifyTarget::OrderId(oid) => {
                validate_id(oid)?;
                (Some(oid), None, "orderId")
            }
            ModifyTarget::ClientId(cid) => {
                validate_client_id(cid)?;
                (None, Some(cid), "clientId")
            }
        };
        let p = validate_price_tick(order.price, market.tick_size, &market.tick_tiers)?;
        let q = units(order.quantity, market.step_size)?;
        ensure!(
            order.quantity <= market.max_order_size
                && (order.reduce_only
                    || (order.quantity >= market.min_order_size
                        && order
                            .quantity
                            .checked_mul(order.price)
                            .context("Arcus notional overflow")?
                            >= market.min_order_notional)),
            "Arcus size/notional outside market limits"
        );
        ensure!(
            good_til_time_us > timestamp_ns / 1_000,
            "Arcus modify goodTilTime must be after clientTime"
        );
        let expiry_ns = good_til_time_us
            .checked_mul(1_000)
            .context("Arcus modify expiry overflow")?;
        // Canonical op=3 payload with strict lexical field ordering.
        #[derive(Serialize)]
        struct Payload<'a> {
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
        let payload = Payload {
            ad: &self.account.address,
            ai: self.account.index,
            c: client_id,
            ct: timestamp_ns,
            g: expiry_ns,
            id: order_id,
            m: market.market_id,
            op: 3,
            p,
            q,
            r: u8::from(order.reduce_only),
            s: order.side as u8,
            t: order.time_in_force as u8,
            v: 1,
        };
        // Exact modifyOrder body schema (additionalProperties: false):
        // uses `side` (NOT `orderSide`), omits `orderType`, uses `clientTime` ns string.
        let body = serde_json::json!({
            "address": self.account.address,
            "accountIndex": self.account.index,
            "marketId": market.market_id,
            (target_field): order_id.or(client_id),
            "quantity": order.quantity.normalize().to_string(),
            "price": order.price.normalize().to_string(),
            "side": order.side,
            "timeInForce": order.time_in_force,
            "reduceOnly": order.reduce_only,
            "goodTilTime": good_til_time_us.to_string(),
            "clientTime": timestamp_ns.to_string(),
        });
        self.sign("/v1/modifyOrder", timestamp_ns, &payload, body)
    }

    pub fn cancel_by_order_id(
        &self,
        market_id: u16,
        order_id: &str,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        validate_id(order_id)?;
        self.cancel(market_id, Some(order_id), None, timestamp_ns)
    }

    pub fn cancel_by_client_id(
        &self,
        market_id: u16,
        client_id: &str,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        validate_client_id(client_id)?;
        self.cancel(market_id, None, Some(client_id), timestamp_ns)
    }

    fn cancel(
        &self,
        market_id: u16,
        order_id: Option<&str>,
        client_id: Option<&str>,
        timestamp_ns: u64,
    ) -> Result<SignedRequest> {
        #[derive(Serialize)]
        struct Payload<'a> {
            ad: &'a str,
            ai: u8,
            #[serde(skip_serializing_if = "Option::is_none")]
            c: Option<&'a str>,
            ct: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<&'a str>,
            m: u16,
            op: u8,
            v: u8,
        }
        let payload = Payload {
            ad: &self.account.address,
            ai: self.account.index,
            c: client_id,
            ct: timestamp_ns,
            id: order_id,
            m: market_id,
            op: 2,
            v: 1,
        };
        let mut body = serde_json::json!({
            "address": self.account.address, "accountIndex": self.account.index, "marketId": market_id,
            "timestamp": timestamp_ns,
        });
        let (kind, id) = match (order_id, client_id) {
            (Some(id), None) => ("orderId", id),
            (None, Some(id)) => ("clientId", id),
            _ => anyhow::bail!("Arcus cancel requires one order ID or client ID"),
        };
        body["kind"] = kind.into();
        body[kind] = id.into();
        self.sign("/v1/cancelOrder", timestamp_ns, &payload, body)
    }

    pub fn cancel_all(&self, market_id: Option<u16>, timestamp_ns: u64) -> Result<SignedRequest> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Body<'a> {
            account_index: u8,
            address: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            market_id: Option<u16>,
        }
        let body = Body {
            account_index: self.account.index,
            address: &self.account.address,
            market_id,
        };
        let mut message = format!("{timestamp_ns}cancelAllOrders").into_bytes();
        serde_json::to_writer(&mut message, &body)?;
        self.sign_bytes(
            "/v1/cancelAllOrders",
            timestamp_ns,
            &message,
            serde_json::to_value(body)?,
        )
    }

    fn sign(
        &self,
        path: &'static str,
        timestamp_ns: u64,
        payload: &impl Serialize,
        body: serde_json::Value,
    ) -> Result<SignedRequest> {
        self.sign_bytes(path, timestamp_ns, &serde_json::to_vec(payload)?, body)
    }

    fn sign_bytes(
        &self,
        path: &'static str,
        timestamp_ns: u64,
        payload: &[u8],
        body: serde_json::Value,
    ) -> Result<SignedRequest> {
        ensure!(timestamp_ns > 0, "Arcus timestamp must be positive");
        Ok(SignedRequest {
            path,
            timestamp_ns,
            body,
            api_key: hex::encode(self.key.verifying_key().to_bytes()),
            signature: hex::encode(self.key.sign(payload).to_bytes()),
        })
    }
}

fn validate_client_id(id: &str) -> Result<()> {
    ensure!(
        (1..=36).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "Arcus client ID must contain 1–36 ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.trim().is_empty() && !id.chars().any(char::is_control),
        "Invalid Arcus order ID"
    );
    Ok(())
}

pub(super) fn units(value: Decimal, step: Decimal) -> Result<u64> {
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

#[cfg(test)]
#[path = "arcus/core_tests.rs"]
mod tests;
#[cfg(test)]
mod ws_fmea_tests;
