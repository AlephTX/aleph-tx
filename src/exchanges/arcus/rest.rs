use super::{
    Account, ArcusInfo, ArcusSigner, CancelLease, LimitOrder, Market, ModifyOrder, Network,
    ScheduledCancelReceipt, Side, SignedRequest,
};
use anyhow::{Context, Result, ensure};
use reqwest::{RequestBuilder, StatusCode, Url};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// A submission receipt. An HTTP 202 confirms receipt by the gateway.
/// Read the order and fills before changing inventory based on a submission.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderReceipt {
    #[serde(skip_deserializing)]
    pub http_status: u16,
    pub status: String,
    pub order_id: Option<String>,
    pub client_id: Option<String>,
    pub rejection_reason: Option<String>,
}

impl OrderReceipt {
    fn confirm_cancel(&self) -> Result<()> {
        ensure!(
            self.http_status == 200
                && self.rejection_reason.is_none()
                && matches!(
                    self.status.to_ascii_lowercase().as_str(),
                    "success" | "cancelled" | "canceled"
                ),
            "Arcus cancel-all lacks a confirmed success receipt"
        );
        Ok(())
    }
}

/// Parsed Arcus 429 `RateLimitedError` payload (`reason` and precise `retryAfterMs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitedError {
    #[serde(default = "default_rate_limit_reason")]
    pub reason: String,
    #[serde(default)]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_ids: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

fn default_rate_limit_reason() -> String {
    "unknown".to_owned()
}

/// Per-pool quota snapshot returned inside `/v1/rateLimit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitPool {
    pub used: u64,
    pub cap: u64,
    #[serde(default)]
    pub next_available_ms: Option<u64>,
}

impl RateLimitPool {
    /// Remaining points in this pool (`cap.saturating_sub(used)`).
    pub fn remaining(&self) -> u64 {
        self.cap.saturating_sub(self.used)
    }
}

/// Account rate-limit snapshot from `GET /v1/rateLimit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitSnapshot {
    pub address: String,
    pub account_index: u32,
    pub order: RateLimitPool,
    pub cancel: RateLimitPool,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("Arcus rejected {path} with HTTP {status}: {message}")]
    Rejected {
        path: &'static str,
        status: StatusCode,
        message: String,
    },
    #[error(
        "Arcus rate-limited {path} (reason={reason}, retry_after_ms={retry_after_ms:?}): {message}"
    )]
    RateLimited {
        path: &'static str,
        reason: String,
        retry_after_ms: Option<u64>,
        client_id: Option<String>,
        client_ids: Vec<String>,
        message: String,
    },
    #[error(
        "Arcus transmission failed for {path} (not delivered to engine, safe to retry): {message}"
    )]
    TransmissionFailed { path: &'static str, message: String },
    #[error("Unknown Arcus outcome for {path}: {message}. Reconcile the order before retrying")]
    Uncertain { path: &'static str, message: String },
}

pub struct PreparedLimit(SignedRequest);
pub struct PreparedModify(SignedRequest);

pub struct ArcusTrading {
    info: ArcusInfo,
    signer: ArcusSigner,
    last_timestamp: AtomicU64,
    #[cfg(test)]
    wall_clock_override: Option<Box<dyn Fn() -> u64 + Send + Sync>>,
}

// An async timeout/cancellation drops the future without returning an error
// through the normal path. Keep that outcome as unsafe as a transport error.
struct CancelLeaseAttempt<'a> {
    lease: &'a mut CancelLease,
    confirmed: bool,
}

impl Drop for CancelLeaseAttempt<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.lease.invalidate();
        }
    }
}

impl ArcusTrading {
    pub fn new(network: Network, signer: ArcusSigner) -> Result<Self> {
        Ok(Self {
            info: ArcusInfo::new(network)?,
            signer,
            last_timestamp: AtomicU64::new(0),
            #[cfg(test)]
            wall_clock_override: None,
        })
    }

    /// Warm the dedicated order-execution HTTP/TLS connection pool before first submission.
    pub async fn warm_http(&self) -> Result<()> {
        self.info.warm_http().await
    }

    pub async fn place_limit(
        &self,
        market: &Market,
        order: LimitOrder<'_>,
    ) -> Result<OrderReceipt> {
        self.submit_limit(self.prepare_limit(market, order)?).await
    }

    pub fn prepare_limit(&self, market: &Market, order: LimitOrder<'_>) -> Result<PreparedLimit> {
        Ok(PreparedLimit(self.signer.place_limit(
            market,
            order,
            self.timestamp()?,
        )?))
    }

    pub async fn submit_limit(&self, order: PreparedLimit) -> Result<OrderReceipt> {
        self.submit(order.0).await
    }

    pub async fn modify_limit(
        &self,
        market: &Market,
        order: ModifyOrder<'_>,
    ) -> Result<OrderReceipt> {
        self.submit_modify_limit(self.prepare_modify_limit(market, order)?)
            .await
    }

    pub fn prepare_modify_limit(
        &self,
        market: &Market,
        order: ModifyOrder<'_>,
    ) -> Result<PreparedModify> {
        Ok(PreparedModify(self.signer.modify_limit(
            market,
            order,
            self.timestamp()?,
        )?))
    }

    pub async fn submit_modify_limit(&self, order: PreparedModify) -> Result<OrderReceipt> {
        self.submit(order.0).await
    }

    pub async fn cancel_by_order_id(&self, market_id: u16, order_id: &str) -> Result<OrderReceipt> {
        let request = self
            .signer
            .cancel_by_order_id(market_id, order_id, self.timestamp()?)?;
        self.submit(request).await
    }

    pub async fn cancel_by_client_id(
        &self,
        market_id: u16,
        client_id: &str,
    ) -> Result<OrderReceipt> {
        let request = self
            .signer
            .cancel_by_client_id(market_id, client_id, self.timestamp()?)?;
        self.submit(request).await
    }

    pub async fn cancel_all(&self, market_id: Option<u16>) -> Result<OrderReceipt> {
        let request = self.signer.cancel_all(market_id, self.timestamp()?)?;
        self.submit(request).await
    }

    pub async fn cancel_all_confirmed(&self, market_id: Option<u16>) -> Result<()> {
        let receipt = self.cancel_all(market_id).await?;
        receipt.confirm_cancel()
    }

    /// One explicit renewal attempt. This starts no background task and never
    /// submits/disarms orders. Failure invalidates local protection; the caller
    /// must also supervise unresolved exposure and its durable recovery barrier.
    pub async fn renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
        let mut attempt = CancelLeaseAttempt {
            lease,
            confirmed: false,
        };
        ensure!(
            attempt.lease.matches_account(&self.signer.account),
            "Arcus lease account mismatch"
        );
        let sent_mono = Instant::now();
        let request = attempt
            .lease
            .begin_renewal(self.wall_clock_ns()?, sent_mono)?;
        let (receipt, received_wall, received_mono) = self
            .schedule_cancel_observed(request.market_id(), Some(request.deadline_us()))
            .await?;
        attempt
            .lease
            .confirm_renewal(&receipt, received_wall, received_mono)?;
        attempt.confirmed = true;
        Ok(())
    }

    /// Arm/refresh/disarm exactly one cancellation scope. No retry or automatic
    /// disarm: uncertainty must stop new risk until protection is re-established.
    /// Callers still reconcile orders and fills before releasing exposure.
    pub async fn schedule_cancel(
        &self,
        market_id: Option<u16>,
        deadline_us: Option<u64>,
    ) -> Result<ScheduledCancelReceipt> {
        let (receipt, _, _) = self
            .schedule_cancel_observed(market_id, deadline_us)
            .await?;
        Ok(receipt)
    }

    async fn schedule_cancel_observed(
        &self,
        market_id: Option<u16>,
        deadline_us: Option<u64>,
    ) -> Result<(ScheduledCancelReceipt, u64, Instant)> {
        let request = self
            .signer
            .schedule_cancel(market_id, deadline_us, self.timestamp()?)?;
        let path = request.path;
        let uncertain = |message| ExecutionError::Uncertain { path, message };
        let response = self
            .info
            .client
            .post(format!("{}{path}", self.info.base_url))
            .query(&[("address", &self.signer.account.address)])
            .header("X-API-Key", request.api_key)
            .header("X-Timestamp", request.timestamp_ns.to_string())
            .header("X-Signature", request.signature)
            .json(&request.body)
            .send()
            .await
            .map_err(|_| uncertain("schedule transport failed".into()))?;
        let status = response.status();
        if status == StatusCode::OK {
            let receipt: ScheduledCancelReceipt = response
                .json()
                .await
                .map_err(|_| uncertain("invalid schedule response".into()))?;
            let received_mono = Instant::now();
            let received_ns = self
                .wall_clock_ns()
                .map_err(|_| uncertain("local clock unavailable".into()))?;
            receipt
                .validate(&self.signer.account, market_id, deadline_us, received_ns)
                .map_err(|_| uncertain("uncorrelated or expired schedule receipt".into()))?;
            return Ok((receipt, received_ns, received_mono));
        }
        // DMS 429 is a documented quota/switch-cap rejection. It is not a
        // successful renewal, and never cancels or extends an earlier lease.
        if matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::TOO_MANY_REQUESTS
        ) {
            return Err(ExecutionError::Rejected {
                path,
                status,
                message: "cancel schedule rejected".into(),
            }
            .into());
        }
        // In particular, an order-style 202 is not a confirmed DMS schedule.
        Err(uncertain(format!("HTTP {status}")).into())
    }

    fn wall_clock_ns(&self) -> Result<u64> {
        #[cfg(test)]
        if let Some(clock) = &self.wall_clock_override {
            return Ok(clock());
        }
        Ok(u64::try_from(
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
        )?)
    }

    fn timestamp(&self) -> Result<u64> {
        // Signing timestamps must advance even when the wall clock moves.
        // Lease validation compares the raw clock with monotonic elapsed time.
        let now = self.wall_clock_ns()?;
        let next = |last: u64| last.checked_add(1).map(|value| value.max(now));
        let previous = self
            .last_timestamp
            .try_update(Ordering::Relaxed, Ordering::Relaxed, next)
            .map_err(|_| anyhow::anyhow!("Arcus timestamp exhausted"))?;
        next(previous).context("Arcus timestamp exhausted")
    }

    async fn submit(&self, request: SignedRequest) -> Result<OrderReceipt> {
        let path = request.path;
        let uncertain = |message| ExecutionError::Uncertain { path, message };
        let response = self
            .info
            .client
            .post(format!("{}{path}", self.info.base_url))
            .query(&[("address", &self.signer.account.address)])
            .header("X-API-Key", request.api_key)
            .header("X-Timestamp", request.timestamp_ns.to_string())
            .header("X-Signature", request.signature)
            .json(&request.body)
            .send()
            .await
            .map_err(|error| uncertain(error.to_string()))?;
        let status = response.status();
        let retry_after_header_ms = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|secs| secs.saturating_mul(1_000));
        if matches!(status, StatusCode::OK | StatusCode::ACCEPTED) {
            let mut receipt: OrderReceipt = response
                .json()
                .await
                .map_err(|error| uncertain(error.to_string()))?;
            receipt.http_status = status.as_u16();
            let matches_id = |field: &str, observed: Option<&str>| {
                request.body[field]
                    .as_str()
                    .is_none_or(|expected| observed == Some(expected))
            };
            if receipt.status.is_empty()
                || !matches_id("clientId", receipt.client_id.as_deref())
                || !matches_id("orderId", receipt.order_id.as_deref())
                || (path == "/v1/placeOrder"
                    && receipt.order_id.as_deref().is_none_or(str::is_empty))
            {
                return Err(uncertain("invalid or uncorrelated receipt".into()).into());
            }
            return Ok(receipt);
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ErrorResponse {
            #[serde(default)]
            error: Option<String>,
            #[serde(default)]
            message: Option<String>,
            #[serde(default)]
            error_type: Option<String>,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            retry_after_ms: Option<u64>,
            #[serde(default)]
            client_id: Option<String>,
            #[serde(default)]
            client_ids: Option<Vec<String>>,
        }

        let body_bytes = response.bytes().await.ok();
        let parsed = body_bytes
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<ErrorResponse>(bytes).ok());

        if status == StatusCode::TOO_MANY_REQUESTS {
            let (reason, retry_after_ms, client_id, client_ids, message) = match parsed {
                Some(body) => {
                    let msg = body
                        .error
                        .or(body.message)
                        .unwrap_or_else(|| "rate limited".to_owned());
                    (
                        body.reason.unwrap_or_else(|| "unknown".to_owned()),
                        body.retry_after_ms.or(retry_after_header_ms),
                        body.client_id,
                        body.client_ids.unwrap_or_default(),
                        msg.chars().take(240).collect(),
                    )
                }
                None => (
                    "unknown".to_owned(),
                    retry_after_header_ms,
                    None,
                    Vec::new(),
                    "HTTP 429 Too Many Requests".to_owned(),
                ),
            };
            return Err(ExecutionError::RateLimited {
                path,
                reason,
                retry_after_ms,
                client_id,
                client_ids,
                message,
            }
            .into());
        }

        if let Some(ref body) = parsed
            && body.error_type.as_deref() == Some("Transmission")
        {
            let message = body
                .error
                .as_deref()
                .or(body.message.as_deref())
                .unwrap_or("OrderTransmissionFailed")
                .chars()
                .take(240)
                .collect();
            return Err(ExecutionError::TransmissionFailed { path, message }.into());
        }

        // Only documented gateway validation/auth failures prove this request
        // was rejected. A duplicate ID still requires reconciling the original.
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            let message = parsed
                .and_then(|body| body.error.or(body.message))
                .map(|m| m.chars().take(240).collect())
                .unwrap_or_else(|| "no exchange error detail".into());
            return Err(ExecutionError::Rejected {
                path,
                status,
                message,
            }
            .into());
        }
        Err(uncertain(format!("HTTP {status}")).into())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub order_id: String,
    pub client_id: Option<String>,
    pub market_id: u16,
    pub side: Side,
    pub status: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub original_size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub remaining_size: Decimal,
    pub created_at: Option<u64>,
    pub updated_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    pub trade_id: String,
    pub order_id: String,
    pub client_id: Option<String>,
    pub market_id: u16,
    pub side: Side,
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fee: Decimal,
    pub role: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    pub account_index: u8,
    pub address: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_quote_balance: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub equity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub free_collateral: Decimal,
    pub sequence_number: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    pub market_id: u16,
    pub market_display_name: String,
    pub side: String,
    /// Arcus reports a signed size, positive for long and negative for short.
    #[serde(with = "rust_decimal::serde::str")]
    pub size: Decimal,
}

/// Inclusive Unix-microsecond bounds for one page. An empty page is only a
/// snapshot; it does not prove that a recent submission failed.
#[derive(Debug, Default, Clone, Serialize)]
pub struct HistoryWindow {
    #[serde(rename = "from", skip_serializing_if = "Option::is_none")]
    pub from_us: Option<u64>,
    #[serde(rename = "to", skip_serializing_if = "Option::is_none")]
    pub to_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

/// Apply the documented single-market `market` filter (display name or numeric id) of
/// `/v1/openOrders`, `/v1/orders`, and `/v1/fills`, and the `/v1/orders` `status` filter as a
/// comma-separated list (documented as equivalent to repeated params). Without `market`, rows
/// from every market of the account count toward `limit`.
fn apply_list_scope(
    mut request: RequestBuilder,
    market_id: Option<u16>,
    statuses: &[&str],
) -> RequestBuilder {
    if let Some(market_id) = market_id {
        request = request.query(&[("market", market_id)]);
    }
    if !statuses.is_empty() {
        request = request.query(&[("status", statuses.join(","))]);
    }
    request
}

impl ArcusInfo {
    pub async fn order(&self, account: &Account, order_id: &str) -> Result<Option<Order>> {
        super::validate_id(order_id)?;
        ensure!(
            order_id != "." && order_id != "..",
            "Invalid Arcus order ID"
        );
        let mut url = Url::parse(&format!("{}/v1/order/", self.base_url))?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Arcus base URL"))?
            .pop_if_empty()
            .push(order_id);
        let response = self
            .account_query(self.client.get(url), account)
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }

    pub async fn open_orders(
        &self,
        account: &Account,
        window: &HistoryWindow,
    ) -> Result<Vec<Order>> {
        self.orders("/v1/openOrders", account, window).await
    }

    pub async fn order_history(
        &self,
        account: &Account,
        window: &HistoryWindow,
    ) -> Result<Vec<Order>> {
        self.orders("/v1/orders", account, window).await
    }

    /// `GET /v1/openOrders` restricted to one market (documented `market` filter).
    pub async fn open_orders_scoped(
        &self,
        account: &Account,
        window: &HistoryWindow,
        market_id: Option<u16>,
    ) -> Result<Vec<Order>> {
        self.orders_scoped("/v1/openOrders", account, window, market_id, &[])
            .await
    }

    /// `GET /v1/orders` (newest-first by `updatedAt`, inclusive `from`/`to` on `updatedAt`)
    /// restricted by the documented `market` and `status` filters.
    pub async fn order_history_scoped(
        &self,
        account: &Account,
        window: &HistoryWindow,
        market_id: Option<u16>,
        statuses: &[&str],
    ) -> Result<Vec<Order>> {
        self.orders_scoped("/v1/orders", account, window, market_id, statuses)
            .await
    }

    async fn orders(
        &self,
        path: &str,
        account: &Account,
        window: &HistoryWindow,
    ) -> Result<Vec<Order>> {
        self.orders_scoped(path, account, window, None, &[]).await
    }

    async fn orders_scoped(
        &self,
        path: &str,
        account: &Account,
        window: &HistoryWindow,
        market_id: Option<u16>,
        statuses: &[&str],
    ) -> Result<Vec<Order>> {
        #[derive(Deserialize)]
        struct Response {
            orders: Vec<Order>,
        }
        Ok(apply_list_scope(
            self.account_get(path, account).query(window),
            market_id,
            statuses,
        )
        .send()
        .await?
        .error_for_status()?
        .json::<Response>()
        .await?
        .orders)
    }

    pub async fn fills(&self, account: &Account, window: &HistoryWindow) -> Result<Vec<Fill>> {
        self.fills_scoped(account, window, None).await
    }

    /// `GET /v1/fills` restricted to one market (documented `market` filter).
    pub async fn fills_scoped(
        &self,
        account: &Account,
        window: &HistoryWindow,
        market_id: Option<u16>,
    ) -> Result<Vec<Fill>> {
        #[derive(Deserialize)]
        struct Response {
            fills: Vec<Fill>,
        }
        Ok(apply_list_scope(
            self.account_get("/v1/fills", account).query(window),
            market_id,
            &[],
        )
        .send()
        .await?
        .error_for_status()?
        .json::<Response>()
        .await?
        .fills)
    }

    pub async fn account(&self, account: &Account) -> Result<AccountSummary> {
        let summary: AccountSummary = self
            .account_get("/v1/account", account)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            summary.account_index == account.index
                && summary.address.eq_ignore_ascii_case(&account.address),
            "Arcus account summary identity mismatch"
        );
        Ok(summary)
    }

    pub async fn positions(&self, account: &Account) -> Result<BTreeMap<u16, Position>> {
        #[derive(Deserialize)]
        struct Response {
            positions: BTreeMap<u16, Position>,
        }
        Ok(self
            .account_get("/v1/positions", account)
            .send()
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?
            .positions)
    }

    /// Query `GET /v1/rateLimit?address=<0x...>&accountIndex=<n>` and assert that the
    /// echoed `accountIndex` matches the requested index (guards silent fallback to `0`).
    pub async fn rate_limit(&self, address: &str, account_index: u32) -> Result<RateLimitSnapshot> {
        super::super::hyperliquid::validate_hex(address, 20)?;
        let normalized_address = address.to_ascii_lowercase();
        let snapshot: RateLimitSnapshot = self
            .client
            .get(format!("{}/v1/rateLimit", self.base_url))
            .query(&[("address", normalized_address.as_str())])
            .query(&[("accountIndex", account_index)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            snapshot.account_index == account_index,
            "Arcus /v1/rateLimit accountIndex mismatch: expected {account_index}, got {}",
            snapshot.account_index
        );
        ensure!(
            snapshot.address.eq_ignore_ascii_case(&normalized_address),
            "Arcus /v1/rateLimit address mismatch"
        );
        Ok(snapshot)
    }

    fn account_get(&self, path: &str, account: &Account) -> RequestBuilder {
        self.account_query(self.client.get(format!("{}{path}", self.base_url)), account)
    }

    fn account_query(&self, request: RequestBuilder, account: &Account) -> RequestBuilder {
        request
            .query(&[("address", account.address.as_str())])
            .query(&[("accountIndex", account.index)])
    }
}

#[cfg(test)]
mod tests {
    mod cancel_lease_tests;
    mod scheduled_cancel_tests;
    use super::*;
    use crate::exchanges::arcus::TimeInForce;
    use ed25519_dalek::{Signature, SigningKey, Verifier};
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    const ADDRESS: &str = "0x11111111111111111111111111111111111111ab";
    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn cancel_receipt_must_confirm_business_success() {
        for (http, status, reason, ok) in [
            (200, "canceled", None, true),
            (200, "rejected", None, false),
            (200, "success", Some("denied"), false),
            (202, "accepted", None, false),
            (200, "unrecognized", None, false),
        ] {
            let receipt = OrderReceipt {
                http_status: http,
                status: status.into(),
                order_id: None,
                client_id: None,
                rejection_reason: reason.map(str::to_owned),
            };
            let confirmed = receipt.confirm_cancel().is_ok();
            assert_eq!(confirmed, ok);
            use crate::strategy::arcus_xyz_basis::{ShutdownDisposition, classify_shutdown};
            assert_eq!(
                matches!(
                    classify_shutdown(confirmed, Ok((0, 0)), Ok((Decimal::ZERO, Decimal::ZERO))),
                    ShutdownDisposition::Clean
                ),
                ok
            );
        }
    }

    async fn read_request(
        socket: TcpStream,
    ) -> (TcpStream, String, BTreeMap<String, String>, Vec<u8>) {
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let mut headers = BTreeMap::new();
        loop {
            let mut header = String::new();
            assert!(reader.read_line(&mut header).await.unwrap() > 0);
            if header == "\r\n" {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut body = vec![
            0;
            headers
                .get("content-length")
                .map(|n| n.parse().unwrap())
                .unwrap_or(0)
        ];
        reader.read_exact(&mut body).await.unwrap();
        (reader.into_inner(), line, headers, body)
    }

    async fn respond(mut socket: TcpStream, status: &str, json: Value) {
        let body = json.to_string();
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    }

    fn local_client(listener: &TcpListener) -> ArcusTrading {
        let signer = ArcusSigner::new(SigningKey::from_bytes(&KEY), ADDRESS, 2).unwrap();
        let mut client = ArcusTrading::new(Network::Testnet, signer).unwrap();
        client.info.base_url = format!("http://{}", listener.local_addr().unwrap());
        client
    }

    #[tokio::test]
    async fn place_ack_is_correlated_and_order_is_read_separately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, headers, body) = read_request(socket).await;
            assert_eq!(
                line,
                format!("POST /v1/placeOrder?address={ADDRESS} HTTP/1.1\r\n")
            );
            let body: Value = serde_json::from_slice(&body).unwrap();
            let timestamp: u64 = headers["x-timestamp"].parse().unwrap();
            assert_eq!(body["timestamp"], timestamp);
            assert_eq!(body["accountIndex"], 2);
            assert_eq!(body["clientId"], "Mixed-Case");
            assert_eq!(body["quantity"], "0.002");
            assert_eq!(body["price"], "60000.5");
            let expiry = body["goodTilTime"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                * 1_000;
            let payload = format!(
                r#"{{"ad":"{ADDRESS}","ai":2,"c":"Mixed-Case","ct":{timestamp},"g":{expiry},"m":1,"op":1,"p":600005,"q":2,"r":0,"s":0,"t":3,"v":1}}"#,
            );
            let public = SigningKey::from_bytes(&KEY).verifying_key();
            assert_eq!(headers["x-api-key"], hex::encode(public.to_bytes()));
            let signature =
                Signature::from_slice(&hex::decode(&headers["x-signature"]).unwrap()).unwrap();
            public.verify(payload.as_bytes(), &signature).unwrap();
            respond(
                socket,
                "202 Accepted",
                json!({"orderId":"ab12","clientId":"Mixed-Case","status":"ACK"}),
            )
            .await;

            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, headers, _) = read_request(socket).await;
            assert_eq!(
                line,
                format!("GET /v1/order/ab12?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
            );
            assert!(!headers.contains_key("x-signature"));
            respond(
                socket,
                "200 OK",
                json!({"orderId":"ab12","clientId":"Mixed-Case","marketId":1,
                "side":"BUY","status":"FILLED","price":"60000.5","originalSize":"0.002",
                "remainingSize":"0","updatedAt":1800000000000000_u64}),
            )
            .await;
        });
        let market = serde_json::from_value(json!({"marketId":1,"marketDisplayName":"BTC-USD","status":"ONLINE",
            "type":"PERPETUAL","baseAsset":"BTC","quoteAsset":"USD","tickSize":"0.1","stepSize":"0.001",
            "minOrderSize":"0.001","maxOrderSize":"10","minOrderNotional":"5"})).unwrap();
        let receipt = trading
            .place_limit(
                &market,
                LimitOrder {
                    side: Side::Buy,
                    quantity: Decimal::new(2, 3),
                    price: Decimal::new(600005, 1),
                    time_in_force: TimeInForce::Alo,
                    reduce_only: false,
                    client_id: "Mixed-Case",
                },
            )
            .await
            .unwrap();
        assert_eq!(receipt.http_status, 202);
        assert_eq!(receipt.status, "ACK");
        let order = trading
            .info
            .order(
                &trading.signer.account,
                receipt.order_id.as_deref().unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(order.status, "FILLED");
        assert_eq!(order.remaining_size, Decimal::ZERO);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn gateway_failure_is_uncertain_but_invalid_signature_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            respond(
                read_request(socket).await.0,
                "502 Bad Gateway",
                json!({"error":"unknown transmission state"}),
            )
            .await;
            let (socket, _) = listener.accept().await.unwrap();
            respond(
                read_request(socket).await.0,
                "401 Unauthorized",
                json!({"error":"invalid signature"}),
            )
            .await;
        });
        let error = trading.cancel_by_client_id(1, "first").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Uncertain { .. })
        ));
        let error = trading.cancel_by_client_id(1, "second").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Rejected {
                status: StatusCode::UNAUTHORIZED,
                ..
            })
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn account_summary_parses_balances_and_rejects_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert_eq!(
                line,
                format!("GET /v1/account?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
            );
            respond(
                socket,
                "200 OK",
                json!({
                    "accountIndex": 2,
                    "address": ADDRESS,
                    "netQuoteBalance": "125.50",
                    "equity": "126.10",
                    "freeCollateral": "100.25",
                    "sequenceNumber": 42
                }),
            )
            .await;

            let (socket, _) = listener.accept().await.unwrap();
            let (socket, _, _, _) = read_request(socket).await;
            respond(
                socket,
                "200 OK",
                json!({
                    "accountIndex": 0,
                    "address": ADDRESS,
                    "netQuoteBalance": "125.50",
                    "equity": "126.10",
                    "freeCollateral": "100.25",
                    "sequenceNumber": 42
                }),
            )
            .await;
        });

        let summary = trading.info.account(&trading.signer.account).await.unwrap();
        assert_eq!(summary.account_index, 2);
        assert_eq!(summary.equity, Decimal::new(12610, 2));
        assert_eq!(summary.free_collateral, Decimal::new(10025, 2));
        assert_eq!(summary.net_quote_balance, Decimal::new(12550, 2));
        assert_eq!(summary.sequence_number, 42);

        assert!(trading.info.account(&trading.signer.account).await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn scoped_list_reads_send_documented_market_and_status_filters() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            let expected = [
                format!(
                    "GET /v1/fills?address={ADDRESS}&accountIndex=2&from=100000000000000&limit=1000&market=7 HTTP/1.1\r\n"
                ),
                format!(
                    "GET /v1/openOrders?address={ADDRESS}&accountIndex=2&market=7 HTTP/1.1\r\n"
                ),
                format!(
                    "GET /v1/orders?address={ADDRESS}&accountIndex=2&from=100000000000000&market=7&status=FILLED%2CCANCELED HTTP/1.1\r\n"
                ),
            ];
            for (i, want) in expected.iter().enumerate() {
                let (socket, _) = listener.accept().await.unwrap();
                let (socket, line, _, _) = read_request(socket).await;
                assert_eq!(&line, want);
                let body = if i == 0 {
                    json!({ "fills": [] })
                } else {
                    json!({ "orders": [] })
                };
                respond(socket, "200 OK", body).await;
            }
        });
        let account = Account::new(ADDRESS, 2).unwrap();
        let fills_win = HistoryWindow {
            from_us: Some(100_000_000_000_000),
            to_us: None,
            limit: Some(1_000),
        };
        assert!(
            trading
                .info
                .fills_scoped(&account, &fills_win, Some(7))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            trading
                .info
                .open_orders_scoped(&account, &HistoryWindow::default(), Some(7))
                .await
                .unwrap()
                .is_empty()
        );
        let hist_win = HistoryWindow {
            from_us: Some(100_000_000_000_000),
            ..HistoryWindow::default()
        };
        assert!(
            trading
                .info
                .order_history_scoped(&account, &hist_win, Some(7), &["FILLED", "CANCELED"])
                .await
                .unwrap()
                .is_empty()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rate_limit_validates_account_index_and_parses_pools() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert_eq!(
                line,
                format!("GET /v1/rateLimit?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
            );
            respond(
                socket,
                "200 OK",
                json!({
                    "address": ADDRESS,
                    "accountIndex": 2,
                    "order": { "used": 120, "cap": 20000, "nextAvailableMs": 0 },
                    "cancel": { "used": 45, "cap": 40000, "nextAvailableMs": null }
                }),
            )
            .await;

            // Silent fallback to accountIndex 0 must be rejected!
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, _, _, _) = read_request(socket).await;
            respond(
                socket,
                "200 OK",
                json!({
                    "address": ADDRESS,
                    "accountIndex": 0,
                    "order": { "used": 0, "cap": 20000, "nextAvailableMs": 0 },
                    "cancel": { "used": 0, "cap": 40000, "nextAvailableMs": 0 }
                }),
            )
            .await;
        });

        let snap = trading.info.rate_limit(ADDRESS, 2).await.unwrap();
        assert_eq!(snap.account_index, 2);
        assert_eq!(snap.order.used, 120);
        assert_eq!(snap.order.cap, 20000);
        assert_eq!(snap.order.remaining(), 19880);
        assert_eq!(snap.cancel.used, 45);
        assert_eq!(snap.cancel.next_available_ms, None);

        assert!(trading.info.rate_limit(ADDRESS, 2).await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn modify_order_and_429_or_transmission_errors_parse_precisely() {
        use crate::exchanges::arcus::{ModifyOrder, ModifyTarget, TimeInForce};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trading = local_client(&listener);
        let server = tokio::spawn(async move {
            // 1. Successful modifyOrder 202
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, body) = read_request(socket).await;
            assert_eq!(
                line,
                format!("POST /v1/modifyOrder?address={ADDRESS} HTTP/1.1\r\n")
            );
            let val: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(val["side"], "BUY");
            assert!(val.get("orderSide").is_none());
            assert!(val.get("orderType").is_none());
            assert_eq!(val["clientId"], "a-0001-000000000001");
            respond(
                socket,
                "202 Accepted",
                json!({"orderId":"oid-1","clientId":"a-0001-000000000001","status":"ACK"}),
            )
            .await;

            // 2. 429 RateLimitedError
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, _, _, _) = read_request(socket).await;
            respond(
                socket,
                "429 Too Many Requests",
                json!({
                    "reason": "account_empty",
                    "retryAfterMs": 2350,
                    "clientId": "a-0001-000000000002",
                    "error": "order pool exhausted"
                }),
            )
            .await;

            // 3. OrderTransmissionFailed (errorType == "Transmission")
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, _, _, _) = read_request(socket).await;
            respond(
                socket,
                "503 Service Unavailable",
                json!({
                    "errorType": "Transmission",
                    "error": "gateway could not deliver order to matching engine"
                }),
            )
            .await;
        });

        let market = serde_json::from_value(json!({
            "marketId": 1, "marketDisplayName": "BTC-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "BTC", "quoteAsset": "USD",
            "tickSize": "0.1", "stepSize": "0.001", "minOrderSize": "0.001",
            "maxOrderSize": "10", "minOrderNotional": "5"
        }))
        .unwrap();

        let receipt = trading
            .modify_limit(
                &market,
                ModifyOrder {
                    target: ModifyTarget::ClientId("a-0001-000000000001"),
                    side: Side::Buy,
                    quantity: Decimal::new(2, 3),
                    price: Decimal::new(600005, 1),
                    time_in_force: TimeInForce::Alo,
                    reduce_only: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(receipt.http_status, 202);
        assert_eq!(receipt.order_id.as_deref(), Some("oid-1"));

        let err_429 = trading
            .cancel_by_client_id(1, "a-0001-000000000002")
            .await
            .unwrap_err();
        match err_429.downcast_ref::<ExecutionError>().unwrap() {
            ExecutionError::RateLimited {
                reason,
                retry_after_ms,
                client_id,
                ..
            } => {
                assert_eq!(reason, "account_empty");
                assert_eq!(*retry_after_ms, Some(2350));
                assert_eq!(client_id.as_deref(), Some("a-0001-000000000002"));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }

        let err_tx = trading
            .cancel_by_client_id(1, "a-0001-000000000003")
            .await
            .unwrap_err();
        assert!(matches!(
            err_tx.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::TransmissionFailed { .. })
        ));
        server.await.unwrap();
    }
}
