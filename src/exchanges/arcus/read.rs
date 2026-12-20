//! Count attempted REST reads, including stale-connection retries, without
//! keeping addresses, request parameters or order identifiers.
use super::ArcusInfo;
use crate::order_budget::{ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDERS_MAX, rest_load};
use anyhow::Result;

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
        let lower = e.to_string().to_ascii_lowercase();
        if lower.starts_with("connection error received: not a result of an error")
            || lower.contains("connection closed before message completed")
            || lower.starts_with("connection reset")
            || lower.starts_with("broken pipe")
            || lower.starts_with("unexpected eof")
        {
            return true;
        }
        cur = e.source();
    }
    false
}

impl ArcusInfo {
    pub(super) async fn read_once(
        builder: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let (client, request) = builder.build_split();
        let request = request?;
        if request.url().scheme() == "https" {
            rest_load::arcus(weight(request.url().path()));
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
            rest_load::arcus(weight(request.url().path()));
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
