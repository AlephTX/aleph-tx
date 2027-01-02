use super::{
    Account, ArcusInfo, ArcusSigner, CancelLease, LimitOrder, Market, ModifyOrder, Network,
    ScheduledCancelReceipt, Side, SignedRequest,
};
use crate::order_budget::rest_load::ArcusHttp;
use anyhow::{Context, Result, ensure};
use reqwest::{RequestBuilder, StatusCode};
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
            "Arcus cancel-all lacks a confirmed success receipt (http_status={}, status={:?}, rejection_reason={:?})",
            self.http_status,
            self.status,
            self.rejection_reason
        );
        Ok(())
    }

    /// Accepts HTTP 200 or 202 gateway acknowledgements for cancel-all without
    /// error markers; callers must verify empty open orders separately.
    pub fn confirm_cancel_ack(&self) -> Result<()> {
        ensure!(
            matches!(self.http_status, 200 | 202)
                && self.rejection_reason.is_none()
                && matches!(
                    self.status.trim().to_ascii_lowercase().as_str(),
                    "success"
                        | "cancelled"
                        | "canceled"
                        | "ack"
                        | "accepted"
                        | "cancel_all_acknowledged"
                        | "cancel_pending"
                        | "queued"
                ),
            "Arcus cancel-all lacks an accepted receipt (http_status={}, status={:?}, rejection_reason={:?})",
            self.http_status,
            self.status,
            self.rejection_reason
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
    /// The venue reports negative usage for bonus credits. Keep it for diagnostics.
    pub used: i64,
    pub cap: u64,
    /// Relative delay in milliseconds, not an exchange wall-clock timestamp.
    #[serde(default)]
    pub next_available_ms: Option<u64>,
}

impl RateLimitPool {
    /// Wire values are signed int64. If usage is below capacity, the venue
    /// cannot simultaneously report a pending drip timer, even with credits.
    pub(crate) fn consistent(&self) -> bool {
        let delay = self.next_available_ms.unwrap_or(0);
        i64::try_from(self.cap)
            .is_ok_and(|cap| i64::try_from(delay).is_ok() && (delay == 0 || self.used >= cap))
    }

    /// Never budget bonus credits, or wrap a negative wire value into a large debit.
    pub(crate) fn charged_usage(&self) -> u64 {
        self.used.max(0) as u64
    }

    pub fn remaining(&self) -> u64 {
        self.cap.saturating_sub(self.charged_usage())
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

    /// Access the underlying read-only [`ArcusInfo`] HTTP client.
    pub fn info(&self) -> &ArcusInfo {
        &self.info
    }

    /// Trading account bound to this signer.
    pub fn account(&self) -> &Account {
        &self.signer.account
    }

    /// Warm the dedicated order-execution HTTP/TLS connection pool before first submission.
    pub async fn warm_http(&self) -> Result<()> {
        self.info.warm_http().await
    }

    /// Sign a limit order into a WebSocket `"post"` payload for [`super::ws_codec::ArcusWsCodec`].
    pub fn prepare_limit_ws_post(
        &self,
        market: &Market,
        order: LimitOrder<'_>,
    ) -> Result<super::ws_codec::ArcusWsSignedPost> {
        let signed = self.signer.place_limit(market, order, self.timestamp()?)?;
        super::ws_codec::ArcusWsSignedPost::from_signed_request(signed)
    }

    /// Sign a single-order cancel into a WebSocket `"post"` payload.
    pub fn prepare_cancel_ws_post(
        &self,
        market_id: u16,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<super::ws_codec::ArcusWsSignedPost> {
        let signed = if let Some(oid) = order_id {
            self.signer
                .cancel_by_order_id(market_id, oid, self.timestamp()?)?
        } else {
            self.signer
                .cancel_by_client_id(market_id, client_id, self.timestamp()?)?
        };
        super::ws_codec::ArcusWsSignedPost::from_signed_request(signed)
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

    #[cfg(test)]
    pub(crate) fn with_test_url(mut self, base_url: String) -> Self {
        self.info = self.info.with_test_url(base_url);
        self
    }

    pub async fn submit_limit(&self, order: PreparedLimit) -> Result<OrderReceipt> {
        self.submit(order.0).await
    }

    #[cfg(any(test, feature = "legacy-routes"))]
    pub(crate) async fn submit_limit_traced(
        &self,
        order: PreparedLimit,
        trace: &mut aleph_domain::LatencyTrace,
    ) -> Result<OrderReceipt> {
        use aleph_domain::{Clock, SystemClock};
        let receipt = self.submit_limit(order).await?;
        // The REST API verifies receipt identity. reqwest exposes no socket write event.
        trace.set_venue_ack(SystemClock.now_monotonic_ns());
        Ok(receipt)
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

    pub async fn cancel_all_acknowledged(&self, market_id: Option<u16>) -> Result<()> {
        let receipt = self.cancel_all(market_id).await?;
        receipt.confirm_cancel_ack()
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
        let mut attempt = ArcusHttp::post(self.info.base_url.starts_with("https://"), path);
        let builder = self
            .info
            .client
            .post(format!("{}{path}", self.info.base_url))
            .query(&[("address", &self.signer.account.address)])
            .header("X-API-Key", request.api_key)
            .header("X-Timestamp", request.timestamp_ns.to_string())
            .header("X-Signature", request.signature)
            .json(&request.body);
        let response = attempt
            .send(builder, || false)
            .await
            .map_err(|_| uncertain("schedule transport failed".into()))?;
        let _ = attempt.received(&response);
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
        let mut attempt = ArcusHttp::post(self.info.base_url.starts_with("https://"), path);
        let builder = self
            .info
            .client
            .post(format!("{}{path}", self.info.base_url))
            .query(&[("address", &self.signer.account.address)])
            .header("X-API-Key", request.api_key)
            .header("X-Timestamp", request.timestamp_ns.to_string())
            .header("X-Signature", request.signature)
            .json(&request.body);
        let response = attempt
            .send(builder, || {
                request.body["reduceOnly"] == true && request.body["timeInForce"] == "IOC"
            })
            .await
            .map_err(|error| uncertain(error.to_string()))?;
        let placement = attempt.received(&response);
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
            // Use the lookup's exact path encoding: a literal "%2F" in an
            // identifier must never attest a different order containing "/".
            if let (Some(placement), Some(oid)) = (placement, receipt.order_id.as_deref())
                && let Ok(url) = self.info.order_url(oid)
                && let Some(segment) = url.path_segments().and_then(|mut parts| parts.next_back())
            {
                let account = &self.signer.account;
                placement.confirm(&account.address, account.index, segment);
            }
            return Ok(receipt);
        }

        let body_bytes = response.bytes().await.ok();
        Err(super::rest_error::classify_submit_error(
            path,
            status,
            body_bytes.as_deref(),
            retry_after_header_ms,
        )
        .into())
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub order_id: String,
    pub client_id: Option<String>,
    pub market_id: u16,
    pub side: Side,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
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

#[derive(Deserialize)]
struct PositionsResponse {
    #[serde(deserialize_with = "deserialize_positions")]
    positions: BTreeMap<u16, Position>,
}

fn deserialize_positions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<u16, Position>, D::Error> {
    struct Positions;
    impl<'de> serde::de::Visitor<'de> for Positions {
        type Value = BTreeMap<u16, Position>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("Arcus positions keyed by unique market ID")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut positions = BTreeMap::new();
            while let Some((key, row)) = map.next_entry::<u16, Position>()? {
                if key != row.market_id {
                    return Err(serde::de::Error::custom(
                        "Arcus position market ID mismatch",
                    ));
                }
                if positions.insert(key, row).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate Arcus position market ID",
                    ));
                }
            }
            Ok(positions)
        }
    }
    deserializer.deserialize_map(Positions)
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
    #[cfg(test)]
    pub(crate) fn with_test_url(mut self, base_url: String) -> Self {
        self.client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("test arcus no_proxy client");
        self.base_url = base_url;
        self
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

    /// All current orders on a market, for callers that must prove an order is absent.
    pub(crate) async fn complete_market_open_orders(
        &self,
        account: &Account,
        market_id: u16,
        limit: u16,
    ) -> Result<Vec<Order>> {
        ensure!(
            (1..=1000).contains(&limit),
            "Arcus open-order limit outside venue range"
        );
        let window = HistoryWindow {
            limit: Some(limit),
            ..HistoryWindow::default()
        };
        let orders = self
            .open_orders_scoped(account, &window, Some(market_id))
            .await?;
        ensure!(
            orders.iter().all(|o| o.market_id == market_id),
            "Arcus open orders response contains a foreign market"
        );
        ensure!(
            orders.len() < usize::from(limit),
            "Arcus open orders page reached its limit; order absence is unverified"
        );
        Ok(orders)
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

    pub(super) fn scoped_orders_request(
        &self,
        path: &str,
        account: &Account,
        window: &HistoryWindow,
        market_id: Option<u16>,
        statuses: &[&str],
    ) -> RequestBuilder {
        apply_list_scope(
            self.account_get(path, account).query(window),
            market_id,
            statuses,
        )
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
            total: Option<usize>,
        }
        let page = self
            .send_read_only_get(|| {
                self.scoped_orders_request(path, account, window, market_id, statuses)
            })
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?;
        if path == "/v1/openOrders"
            && let Some(total) = page.total
        {
            // A short page supplies absence evidence for *every* market
            // omitted from it. Never trust that evidence against its count.
            // Full pages can still be read by bounded pagination callers.
            let len = page.orders.len();
            let full = len > 0 && window.limit.map(usize::from) == Some(len);
            ensure!(
                total == len || (full && total > len),
                "Arcus open-order count mismatch"
            );
        }
        Ok(page.orders)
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
        Ok(self
            .send_read_only_get(|| {
                apply_list_scope(
                    self.account_get("/v1/fills", account).query(window),
                    market_id,
                    &[],
                )
            })
            .await?
            .error_for_status()?
            .json::<Response>()
            .await?
            .fills)
    }

    pub async fn account(&self, account: &Account) -> Result<AccountSummary> {
        let summary: AccountSummary = self
            .send_read_only_get(|| self.account_get("/v1/account", account))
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
        Ok(self
            .send_read_only_get(|| self.account_get("/v1/positions", account))
            .await?
            .error_for_status()?
            .json::<PositionsResponse>()
            .await?
            .positions)
    }

    fn account_get(&self, path: &str, account: &Account) -> RequestBuilder {
        self.account_query(self.client.get(format!("{}{path}", self.base_url)), account)
    }

    pub(super) fn account_query(
        &self,
        request: RequestBuilder,
        account: &Account,
    ) -> RequestBuilder {
        request
            .query(&[("address", account.address.as_str())])
            .query(&[("accountIndex", account.index)])
    }
}

#[cfg(test)]
mod tests {
    mod cancel_all_tests;
    mod cancel_lease_tests;
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    mod e4_http_tests;
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    mod e4_witness_tests;
    mod open_orders_tests;
    mod place_receipt_tests;
    mod position_tests;
    mod rate_limit_tests;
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
        respond_raw(&mut socket, status, &json.to_string()).await;
    }

    async fn respond_raw(socket: &mut TcpStream, status: &str, body: &str) {
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    }

    fn local_client(listener: &TcpListener) -> ArcusTrading {
        let signer = ArcusSigner::new(SigningKey::from_bytes(&KEY), ADDRESS, 2).unwrap();
        ArcusTrading::new(Network::Testnet, signer)
            .unwrap()
            .with_test_url(format!("http://{}", listener.local_addr().unwrap()))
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

        let future_gtt_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64
            + 86_400 * 1_000_000;
        let modify = ModifyOrder {
            target: ModifyTarget::ClientId("a-0001-000000000001"),
            side: Side::Buy,
            quantity: Decimal::new(2, 3),
            price: Decimal::new(600005, 1),
            time_in_force: TimeInForce::Alo,
            reduce_only: false,
            good_til_time_us: Some(future_gtt_us),
        };
        let err = trading
            .prepare_modify_limit(
                &market,
                ModifyOrder {
                    good_til_time_us: None,
                    ..modify.clone()
                },
            )
            .err()
            .expect("modify without goodTilTime must fail closed");
        assert!(err.to_string().contains("from placement"), "{err}");

        let receipt = trading.modify_limit(&market, modify).await.unwrap();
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
