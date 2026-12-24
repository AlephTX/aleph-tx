//! Lighter REST WAF/405 circuit breaker and static market precision config
//! for WS-first startup without probing WAF-gated REST metadata endpoints.

use anyhow::{Result, bail, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Static market precision configuration allowing WS-only startup when REST
/// `orderBookDetails` is unavailable or WAF-gated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LighterMarketPrecision {
    pub symbol: String,
    pub size_decimals: u8,
    pub price_decimals: u8,
}

impl LighterMarketPrecision {
    /// Validate symbol identity and non-zero bounded decimals `(1..=8)`.
    pub fn validate(&self, expected_symbol: Option<&str>) -> Result<()> {
        let sym = self.symbol.trim();
        ensure!(
            !sym.is_empty(),
            "lighter_static_precision.symbol must not be empty"
        );
        if let Some(exp) = expected_symbol.map(str::trim).filter(|s| !s.is_empty()) {
            ensure!(
                sym.eq_ignore_ascii_case(exp),
                "lighter_static_precision.symbol ({sym}) does not match expected symbol ({exp})"
            );
        }
        ensure!(
            (1..=8).contains(&self.size_decimals),
            "lighter_static_precision.size_decimals ({}) must be in 1..=8",
            self.size_decimals
        );
        ensure!(
            (1..=8).contains(&self.price_decimals),
            "lighter_static_precision.price_decimals ({}) must be in 1..=8",
            self.price_decimals
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WafBreakerTrip {
    pub reason: String,
    pub tripped_at_ms: u64,
}

/// Sticky REST HTTP 405 / AWS WAF circuit breaker (zero bypass / zero retry).
#[derive(Debug, Default)]
pub struct RestWafCircuitBreaker {
    tripped: AtomicBool,
    detail: Mutex<Option<WafBreakerTrip>>,
}

impl RestWafCircuitBreaker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Detect HTTP 405 or AWS WAF CAPTCHA markers in status codes or bodies/errors.
    pub fn is_waf_or_405(status: Option<u16>, body_or_err: &str) -> bool {
        if status == Some(405) {
            return true;
        }
        let low = body_or_err.to_ascii_lowercase();
        low.contains("awswafintegration")
            || low.contains("captcha.awswaf.com")
            || low.contains("x-amzn-waf-action")
            || low.contains("awswaf")
            || low.contains("http 405")
            || low.contains("405 method not allowed")
            || low.contains("status: 405")
    }

    /// Latch the breaker ON once. Returns `true` if this call transitioned from off -> on.
    pub fn trip(&self, reason: impl Into<String>, now_ms: u64) -> bool {
        let reason = reason.into();
        if !self.tripped.swap(true, Ordering::AcqRel) {
            *self.detail.lock() = Some(WafBreakerTrip {
                reason: reason.clone(),
                tripped_at_ms: now_ms,
            });
            tracing::error!(
                event = "lighter_rest_waf_breaker_tripped",
                reason = %reason,
                tripped_at_ms = now_ms,
                "Lighter REST WAF/405 circuit breaker tripped; disabling REST fallback with zero retries"
            );
            true
        } else {
            false
        }
    }

    /// Inspect an error chain; trip immediately if WAF/405 signatures appear.
    pub fn observe_error(&self, err: &anyhow::Error, now_ms: u64) -> bool {
        let msg = format!("{err:#}");
        if Self::is_waf_or_405(None, &msg) {
            self.trip(msg, now_ms);
            true
        } else {
            false
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Acquire)
    }

    pub fn trip_detail(&self) -> Option<WafBreakerTrip> {
        self.detail.lock().clone()
    }

    /// Fail closed immediately with zero HTTP call once tripped.
    pub fn ensure_rest_allowed(&self) -> Result<()> {
        if self.is_tripped() {
            let reason = self.trip_detail().map_or_else(
                || "WAF/405 circuit breaker tripped".to_owned(),
                |d| d.reason,
            );
            bail!("Lighter REST fallback disabled by WAF/405 circuit breaker: {reason}");
        }
        Ok(())
    }
}

/// Inspect a raw `reqwest::Response` for HTTP/2 WAF status/headers/HTML challenges
/// BEFORE JSON deserialization, tripping `waf_breaker` with zero retries.
pub async fn check_response_waf_and_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    url: &str,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<T> {
    let status = resp.status();
    let has_waf_header = resp.headers().contains_key("x-amzn-waf-action");
    let body = resp.text().await.unwrap_or_default();
    parse_waf_checked_json(status, has_waf_header, &body, url, waf_breaker, now_ms)
}

/// Decode a public JSON feed with the same WAF checks and a streaming body-size limit.
pub(crate) async fn check_bounded_response_waf_and_json<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
    url: &str,
    max_bytes: usize,
) -> Result<T> {
    let status = resp.status();
    let has_waf_header = resp.headers().contains_key("x-amzn-waf-action");
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        ensure!(
            chunk.len() <= max_bytes.saturating_sub(bytes.len()),
            "response exceeds {max_bytes} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    // No stateful breaker or timestamp is needed for a public data-only feed.
    parse_waf_checked_json(
        status,
        has_waf_header,
        std::str::from_utf8(&bytes)?,
        url,
        None,
        0,
    )
}

fn truncate_body_excerpt(body: &str, max_bytes: usize) -> String {
    if body.len() <= max_bytes {
        return body.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated {}B)", &body[..end], body.len())
}

fn parse_waf_checked_json<T: serde::de::DeserializeOwned>(
    status: reqwest::StatusCode,
    has_waf_header: bool,
    body: &str,
    url: &str,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<T> {
    if !status.is_success() || has_waf_header {
        let waf_detected =
            has_waf_header || RestWafCircuitBreaker::is_waf_or_405(Some(status.as_u16()), body);
        if let Some(breaker) = waf_breaker
            && waf_detected
        {
            breaker.trip(format!("HTTP {} at {url}", status.as_u16()), now_ms);
        }
        let excerpt = truncate_body_excerpt(body, 256);
        if has_waf_header {
            bail!(
                "awswaf challenge (x-amzn-waf-action) HTTP {} from {url}: {excerpt}",
                status.as_u16()
            );
        }
        bail!("HTTP {} from {url}: {excerpt}", status.as_u16());
    }
    serde_json::from_str::<T>(body).map_err(|parse_err| {
        let is_waf_body = RestWafCircuitBreaker::is_waf_or_405(None, body);
        if let Some(breaker) = waf_breaker
            && is_waf_body
        {
            breaker.trip(
                format!("HTTP {} WAF body at {url}", status.as_u16()),
                now_ms,
            );
        }
        let ctx = if is_waf_body {
            format!("awswaf challenge / invalid JSON from {url}")
        } else {
            format!("invalid JSON from {url}")
        };
        anyhow::Error::new(parse_err).context(ctx)
    })
}

/// Deterministic vs ambiguous classification of a Lighter REST `sendTx`/`sendTxBatch` response.
/// Mirrors `ws_codec.rs`: only known `21xxx`/`23000` codes or HTTP `400/401/403/422` prove
/// deterministic rejection; HTTP 408/5xx, JSON 408/429/5xx, and unclassified HTTP 2xx/429 codes
/// fail closed as `Uncertain` so `OrderTracker` never drops worst-case exposure reservations.
pub(super) fn classify_submission_response(
    status: reqwest::StatusCode,
    body: &str,
) -> std::result::Result<(), super::trading::SubmissionFailure> {
    use super::error::{LighterErrorCode, LighterErrorResponse};
    use super::trading::{LighterRejectedSubmission, SubmissionFailure};

    if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
        return Err(SubmissionFailure::Uncertain(format!("HTTP {status}")));
    }
    let response: LighterErrorResponse = serde_json::from_str(body)
        .map_err(|e| SubmissionFailure::Uncertain(format!("HTTP {status}: {e}")))?;
    if response.code == 200 && status.is_success() {
        return Ok(());
    }
    if response.code == 200 {
        return Err(SubmissionFailure::Uncertain(format!(
            "Conflicting HTTP {status}"
        )));
    }
    if matches!(response.code, 408 | 429 | 500..=599) {
        return Err(SubmissionFailure::Uncertain(format!(
            "Ambiguous Lighter code={} (HTTP {status})",
            response.code
        )));
    }
    let error_code = response.error_code();
    if error_code.is_margin_error() {
        return Err(SubmissionFailure::Margin);
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        && error_code != LighterErrorCode::RateLimited
    {
        return Err(SubmissionFailure::Uncertain(format!(
            "Unclassified HTTP 429 code={}",
            response.code
        )));
    }
    let deterministic = error_code != LighterErrorCode::Unknown
        || (21_000..=21_999).contains(&response.code)
        || matches!(
            status,
            reqwest::StatusCode::BAD_REQUEST
                | reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::UNPROCESSABLE_ENTITY
        );
    if !deterministic {
        return Err(SubmissionFailure::Uncertain(format!(
            "Unclassified Lighter code={} (HTTP {status})",
            response.code
        )));
    }
    Err(SubmissionFailure::Rejected(LighterRejectedSubmission {
        code: response.code,
        error_code,
        message: response.message,
    }))
}

/// Fail-closed WAF/405 error for Lighter order/batch submission endpoints so
/// `RestWafCircuitBreaker::observe_error` always trips on `x-amzn-waf-action` or 405/WAF HTML.
pub(crate) fn submission_waf_error(
    status: reqwest::StatusCode,
    has_waf_header: bool,
    body: &str,
    url: &str,
) -> Option<anyhow::Error> {
    if !has_waf_header && !RestWafCircuitBreaker::is_waf_or_405(Some(status.as_u16()), body) {
        return None;
    }
    let excerpt = truncate_body_excerpt(body, 256);
    let msg = if has_waf_header {
        format!(
            "awswaf challenge (x-amzn-waf-action) HTTP {} from {url}: {excerpt}",
            status.as_u16()
        )
    } else {
        format!("awswaf / HTTP {} from {url}: {excerpt}", status.as_u16())
    };
    Some(crate::error::TradingError::SubmissionUncertain(msg).into())
}

/// Convenience wrapper stamping `SystemClock.now_unix_ms()` when no stateful breaker is passed.
pub async fn check_response_waf_and_json_now<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    url: &str,
) -> Result<T> {
    use aleph_domain::{Clock, SystemClock};
    check_response_waf_and_json(resp, url, None, SystemClock.now_unix_ms()).await
}

/// Perform one HTTP GET JSON request through the shared HTTP/2 WAF-aware guard.
pub async fn get_json_waf_aware<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    extra_headers: &[(&str, &str)],
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<T> {
    if let Some(breaker) = waf_breaker {
        breaker.ensure_rest_allowed()?;
    }
    let mut req = client.get(url);
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            let err: anyhow::Error = err.into();
            if let Some(breaker) = waf_breaker {
                let _ = breaker.observe_error(&err, now_ms);
            }
            return Err(err);
        }
    };
    check_response_waf_and_json(resp, url, waf_breaker, now_ms).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve_once(
        status_line: &str,
        headers: &str,
        body: &str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let status_line = status_line.to_owned();
        let headers = headers.to_owned();
        let body = body.to_owned();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, AtomicOrdering::AcqRel);
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let raw = format!(
                    "HTTP/1.1 {status_line}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(raw.as_bytes()).await;
            }
        });
        (format!("http://{addr}/test"), hits)
    }

    #[tokio::test]
    async fn waf_guard_trips_on_405_header_or_200_challenge_and_blocks_retries() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status_line, headers, body) in [
            ("405 ", "", "{}"),
            ("202 Accepted", "x-amzn-waf-action: captcha\r\n", "{}"),
            (
                "200 OK",
                "",
                "<html><script src=\"https://captcha.awswaf.com/awswafintegration.js\"></script></html>",
            ),
        ] {
            let (url, hits) = serve_once(status_line, headers, body).await;
            let breaker = RestWafCircuitBreaker::new();
            let first = get_json_waf_aware::<serde_json::Value>(
                &client,
                &url,
                &[("cache-control", "no-cache")],
                Some(&breaker),
                1_000,
            )
            .await;
            assert!(first.is_err(), "expected WAF error for {status_line}");
            assert!(
                breaker.is_tripped(),
                "expected breaker trip for {status_line}"
            );
            assert_eq!(hits.load(AtomicOrdering::Acquire), 1);

            let second =
                get_json_waf_aware::<serde_json::Value>(&client, &url, &[], Some(&breaker), 2_000)
                    .await;
            assert!(second.is_err());
            assert_eq!(hits.load(AtomicOrdering::Acquire), 1);
        }
    }

    #[tokio::test]
    async fn check_response_without_inline_breaker_preserves_waf_markers_for_observe_error() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status_line, headers, body) in [
            ("202 Accepted", "x-amzn-waf-action: captcha\r\n", "{}"),
            (
                "200 OK",
                "",
                "<html><script src=\"https://captcha.awswaf.com/awswafintegration.js\"></script></html>",
            ),
        ] {
            let (url, _) = serve_once(status_line, headers, body).await;
            let resp = client.get(&url).send().await.unwrap();
            let err = check_response_waf_and_json::<serde_json::Value>(resp, &url, None, 1_000)
                .await
                .unwrap_err();
            let outer_breaker = RestWafCircuitBreaker::new();
            assert!(
                outer_breaker.observe_error(&err, 2_000),
                "expected outer observe_error to trip on {status_line}: {err:#}"
            );
            assert!(outer_breaker.is_tripped());
        }
    }

    #[tokio::test]
    async fn check_bounded_response_rejects_oversize_and_invalid_utf8_and_truncates_errors() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (oversize_url, _) = serve_once("200 OK", "", "0123456789abcdef").await;
        let err = check_bounded_response_waf_and_json::<serde_json::Value>(
            client.get(&oversize_url).send().await.unwrap(),
            &oversize_url,
            8,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exceeds 8 bytes"), "{err:#}");

        let (utf8_url, _) = serve_once_bytes("200 OK", "", &[0xff, 0xfe, 0x00]).await;
        let err = check_bounded_response_waf_and_json::<serde_json::Value>(
            client.get(&utf8_url).send().await.unwrap(),
            &utf8_url,
            64,
        )
        .await
        .unwrap_err();
        assert!(!err.to_string().is_empty());

        let long_err = "e".repeat(600);
        let (err_url, _) = serve_once("502 Bad Gateway", "", &long_err).await;
        let err = check_bounded_response_waf_and_json::<serde_json::Value>(
            client.get(&err_url).send().await.unwrap(),
            &err_url,
            1024,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("truncated 600B"), "{err:#}");
    }

    async fn serve_once_bytes(
        status_line: &'static str,
        extra_headers: &'static str,
        body: &'static [u8],
    ) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            hits_bg.fetch_add(1, AtomicOrdering::Release);
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let header = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, header.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, body).await;
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;
        });
        (format!("http://{addr}/public"), hits)
    }

    #[test]
    fn classify_submission_response_fails_closed_on_408_429_5xx_and_unknown_codes() {
        use super::super::trading::SubmissionFailure;
        // HTTP 408 / 5xx -> Uncertain regardless of body.
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(
                matches!(
                    classify_submission_response(status, r#"{"code":21104,"message":"ignored"}"#),
                    Err(SubmissionFailure::Uncertain(_))
                ),
                "status {status} must be Uncertain"
            );
        }
        // JSON 408 / 429 / 5xx inside HTTP 200 -> Uncertain.
        for code in [408, 429, 500, 502, 503] {
            let body = format!(r#"{{"code":{code},"message":"upstream fault"}}"#);
            assert!(
                matches!(
                    classify_submission_response(reqwest::StatusCode::OK, &body),
                    Err(SubmissionFailure::Uncertain(_))
                ),
                "json code {code} must be Uncertain"
            );
        }
        // HTTP 429 + Lighter rate-limit code 23000 -> Rejected (unconsumed nonce).
        match classify_submission_response(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"code":23000,"message":"too many requests"}"#,
        ) {
            Err(SubmissionFailure::Rejected(err)) => assert!(err.to_string().contains("23000")),
            _ => panic!("expected Rejected rate limit"),
        }
        // HTTP 429 without code 23000 -> Uncertain (fail closed).
        assert!(matches!(
            classify_submission_response(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                r#"{"code":99999,"message":"edge throttle"}"#
            ),
            Err(SubmissionFailure::Uncertain(_))
        ));
        // HTTP 200 with unclassified code outside 21000..=21999 -> Uncertain.
        assert!(matches!(
            classify_submission_response(
                reqwest::StatusCode::OK,
                r#"{"code":99999,"message":"mystery"}"#
            ),
            Err(SubmissionFailure::Uncertain(_))
        ));
        // HTTP 400 with deterministic client code -> Rejected.
        assert!(matches!(
            classify_submission_response(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"code":21104,"message":"invalid nonce"}"#
            ),
            Err(SubmissionFailure::Rejected(_))
        ));
        // WAF header and HTTP 405 helper both produce a trip-inducing error.
        let waf_err = submission_waf_error(reqwest::StatusCode::OK, true, "ok", "/sendTx")
            .unwrap()
            .to_string();
        assert!(waf_err.to_ascii_lowercase().contains("waf"), "{waf_err}");
        let err_405 = submission_waf_error(
            reqwest::StatusCode::METHOD_NOT_ALLOWED,
            false,
            "blocked",
            "/sendTx",
        )
        .unwrap()
        .to_string();
        assert!(err_405.contains("405"), "{err_405}");
    }
}
