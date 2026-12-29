//! Count attempted REST reads, including stale-connection retries, without
//! keeping addresses, request parameters or order identifiers.
use super::{Account, ArcusInfo, Order, RateLimitSnapshot};
use crate::order_budget::{
    ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDERS_MAX, ARCUS_IP_WEIGHT_RATE_LIMIT,
    rest_load,
};
use anyhow::{Result, ensure};
use reqwest::{StatusCode, Url};

fn weight(path: &str) -> u32 {
    match path {
        "/v1/account" | "/v1/positions" => 2,
        "/v1/rateLimit" => ARCUS_IP_WEIGHT_RATE_LIMIT,
        "/v1/openOrders" => ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX,
        "/v1/orders" | "/v1/fills" => ARCUS_IP_WEIGHT_ORDERS_MAX,
        "/v1/markets" => 20,
        _ if path.starts_with("/v1/order/") || path.starts_with("/v1/bbo/") => 2,
        _ => ARCUS_IP_WEIGHT_ORDERS_MAX,
    }
}

fn is_retryable_error_source(e: &(dyn std::error::Error + 'static)) -> bool {
    if e.downcast_ref::<std::io::Error>().is_some_and(|io| {
        matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        )
    }) {
        return true;
    }
    let lower = e.to_string().to_ascii_lowercase();
    lower.starts_with("connection error received: not a result of an error")
        || lower.contains("connection closed before message completed")
        || lower.contains("without sending tls close_notify")
        || lower.starts_with("connection reset")
        || lower.starts_with("broken pipe")
        || lower.starts_with("unexpected eof")
        || lower.starts_with("unexpected end of file")
}

/// Only retry pre-response transport failures. An HTTP/2 error also covers
/// protocol violations and throttling, so require the specific NO_ERROR cause.
fn is_retryable_stale_connection_error(err: &reqwest::Error) -> bool {
    if err.status().is_some() || err.is_timeout() || err.is_connect() || err.is_decode() {
        return false;
    }
    if !err.is_request() {
        return false;
    }
    let mut cur = std::error::Error::source(err);
    while let Some(e) = cur {
        if is_retryable_error_source(e) {
            return true;
        }
        cur = e.source();
    }
    false
}

impl ArcusInfo {
    /// Query both account pools with the usual stale-connection retry policy.
    pub async fn rate_limit(&self, address: &str, account_index: u32) -> Result<RateLimitSnapshot> {
        self.fetch_rate_limit(address, account_index, true).await
    }

    /// Each shutdown pool probe reserves one physical GET. Only a fresh, separately
    /// budgeted probe may confirm that a previously exhausted pool has recovered.
    pub(crate) async fn rate_limit_once(
        &self,
        address: &str,
        account_index: u32,
    ) -> Result<RateLimitSnapshot> {
        self.fetch_rate_limit(address, account_index, false).await
    }

    async fn fetch_rate_limit(
        &self,
        address: &str,
        account_index: u32,
        retry_stale_connection: bool,
    ) -> Result<RateLimitSnapshot> {
        super::super::hyperliquid::validate_hex(address, 20)?;
        let normalized_address = address.to_ascii_lowercase();
        let url = format!("{}/v1/rateLimit", self.base_url);
        let build = || {
            self.client
                .get(&url)
                .query(&[("address", normalized_address.as_str())])
                .query(&[("accountIndex", account_index)])
        };
        let response = if retry_stale_connection {
            self.send_read_only_get(build).await?
        } else {
            Self::read_once_get(build()).await?
        }
        .error_for_status()?;
        ensure!(
            response.status() == StatusCode::OK,
            "unexpected Arcus /v1/rateLimit status"
        );
        let snapshot: RateLimitSnapshot = response.json().await?;
        ensure!(
            snapshot.account_index == account_index,
            "Arcus /v1/rateLimit accountIndex mismatch"
        );
        ensure!(
            snapshot.address.eq_ignore_ascii_case(&normalized_address),
            "Arcus /v1/rateLimit address mismatch"
        );
        ensure!(
            snapshot.order.consistent() && snapshot.cancel.consistent(),
            "Arcus /v1/rateLimit contradictory usage or out-of-range timer"
        );
        Ok(snapshot)
    }

    pub(super) fn order_url(&self, order_id: &str) -> Result<Url> {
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
        Ok(url)
    }

    pub async fn order(&self, account: &Account, order_id: &str) -> Result<Option<Order>> {
        let url = self.order_url(order_id)?;
        let response = self
            .send_read_only_get(|| self.account_query(self.client.get(url.clone()), account))
            .await?;
        Self::decode_order(response).await
    }

    /// The bounded IOC receipt loop already owns the retry schedule. A
    /// recycled connection must consume one of its physical attempts.
    pub(crate) async fn order_once(
        &self,
        account: &Account,
        order_id: &str,
    ) -> Result<Option<Order>> {
        let url = self.order_url(order_id)?;
        let response =
            Self::read_once_get(self.account_query(self.client.get(url), account)).await?;
        Self::decode_order(response).await
    }

    async fn decode_order(response: reqwest::Response) -> Result<Option<Order>> {
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }

    async fn execute_read(
        client: reqwest::Client,
        request: reqwest::Request,
    ) -> reqwest::Result<reqwest::Response> {
        let path = request.url().path();
        let attempt = rest_load::ArcusHttp::read(
            &request,
            weight(path),
            matches!(path, "/v1/openOrders" | "/v1/orders" | "/v1/fills"),
        );
        let response = client.execute(request).await?;
        let _ = attempt.received(&response);
        Ok(response)
    }

    /// Raw response for recovery_page, which applies its own strict 200
    /// and pagination checks to distinguish incomplete history from errors.
    pub(super) async fn read_once(builder: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let (client, request) = builder.build_split();
        let request = request?;
        anyhow::ensure!(
            request.method() == reqwest::Method::GET,
            "send_read_only_get refuses non-GET method {}",
            request.method()
        );
        Ok(Self::execute_read(client, request).await?)
    }

    async fn read_once_get(builder: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = Self::read_once(builder).await?;
        let status = response.status();
        if status.is_client_error() || status.is_server_error() {
            // The endpoint decoder owns 404 absence and typed HTTP errors.
            // In particular, never mask or retry a 429.
            return Ok(response);
        }
        // error_for_status alone accepts redirects and partial success.
        // A syntactically valid entity cannot prove order or account state
        // if it is only a fragment. Explicit history pages stay pageable.
        let history = matches!(response.url().path(), "/v1/orders" | "/v1/fills");
        ensure!(
            status == StatusCode::OK
                && !response
                    .headers()
                    .contains_key(reqwest::header::CONTENT_RANGE)
                && (history || !response.headers().contains_key(reqwest::header::LINK)),
            "unexpected or incomplete Arcus GET status {}",
            status.as_u16()
        );
        Ok(response)
    }

    /// Execute a strictly read-only GET request, retrying AT MOST ONCE if an already-pooled
    /// connection was gracefully recycled (e.g. HTTP/2 `GOAWAY(NO_ERROR)`) before a response.
    pub(in crate::exchanges) async fn send_read_only_get(
        &self,
        mut build: impl FnMut() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        match Self::read_once_get(build()).await {
            Ok(resp) => Ok(resp),
            Err(err)
                if err
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(is_retryable_stale_connection_error) =>
            {
                Self::read_once_get(build()).await
            }
            Err(err) => Err(err),
        }
    }
}

#[test]
fn arcus_read_weights_charge_bounded_list_pages() {
    for (path, cost) in [
        ("/v1/order/1", 2),
        ("/v1/bbo/X", 2),
        ("/v1/account", 2),
        ("/v1/rateLimit", 2),
        ("/v1/openOrders", 40),
        ("/v1/orders", 70),
        ("/v1/fills", 70),
        ("/v1/markets", 20),
    ] {
        assert_eq!(weight(path), cost);
    }
}

#[tokio::test]
async fn send_read_only_get_refuses_non_get_method() {
    let client = reqwest::Client::new();
    let err = ArcusInfo::read_once_get(client.post("http://127.0.0.1:9/v1/order"))
        .await
        .expect_err("POST must be refused by read_once_get");
    assert!(format!("{err:#}").contains("refuses non-GET method POST"));
    let err2 = ArcusInfo::read_once(client.post("http://127.0.0.1:9/v1/orders"))
        .await
        .expect_err("POST must also be refused by read_once");
    assert!(format!("{err2:#}").contains("refuses non-GET method POST"));
}

#[test]
fn retryable_error_source_matches_unexpected_eof_and_rustls_close_notify() {
    use std::io::{Error, ErrorKind};

    for kind in [
        ErrorKind::ConnectionReset,
        ErrorKind::BrokenPipe,
        ErrorKind::UnexpectedEof,
    ] {
        assert!(is_retryable_error_source(&Error::new(kind, "raw io")));
    }
    assert!(is_retryable_error_source(&Error::other(
        "peer closed connection without sending TLS close_notify: https://docs.rs/rustls/latest/rustls/manual/_03_howto/index.html#unexpected-eof"
    )));
    assert!(is_retryable_error_source(&Error::other(
        "connection error received: not a result of an error"
    )));
    assert!(is_retryable_error_source(&Error::other(
        "connection closed before message completed"
    )));
    for non_retryable in [
        Error::new(ErrorKind::TimedOut, "timed out"),
        Error::new(ErrorKind::ConnectionRefused, "connection refused"),
        Error::other("http2 error: connection error received: enhance your calm"),
    ] {
        assert!(!is_retryable_error_source(&non_retryable));
    }
}
