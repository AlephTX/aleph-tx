//! Count attempted REST reads, including stale-connection retries, without
//! keeping addresses, request parameters or order identifiers.
use super::{Account, ArcusInfo, Order};
use crate::order_budget::{ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDERS_MAX, rest_load};
use anyhow::{Result, ensure};
use reqwest::{StatusCode, Url};

fn observe(path: &str) {
    rest_load::arcus(
        weight(path),
        matches!(path, "/v1/openOrders" | "/v1/orders" | "/v1/fills"),
    );
}

fn weight(path: &str) -> u32 {
    match path {
        "/v1/account" | "/v1/positions" | "/v1/rateLimit" => 2,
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
    fn order_url(&self, order_id: &str) -> Result<Url> {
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

    pub(super) async fn read_once(
        builder: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let (client, request) = builder.build_split();
        let request = request?;
        if request.url().scheme() == "https" {
            observe(request.url().path());
        }
        client.execute(request).await
    }

    async fn read_once_get(builder: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let (client, request) = builder.build_split();
        let request = request?;
        anyhow::ensure!(
            request.method() == reqwest::Method::GET,
            "send_read_only_get refuses non-GET method {}",
            request.method()
        );
        if request.url().scheme() == "https" {
            observe(request.url().path());
        }
        Ok(client.execute(request).await?)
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
