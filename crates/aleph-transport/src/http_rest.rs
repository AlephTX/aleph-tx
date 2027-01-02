//! Venue-agnostic HTTP/REST client builder and response classification helpers.

use anyhow::Result;
use reqwest::{Response, StatusCode, header::HeaderMap};
use std::time::Duration;

/// HTTP client configuration tuned for low-latency venue REST interactions.
#[derive(Debug, Clone)]
pub struct HttpRestConfig {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub tcp_nodelay: bool,
    pub user_agent: String,
}

impl Default for HttpRestConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
            tcp_nodelay: true,
            user_agent: "AlephTX/Transport".to_owned(),
        }
    }
}

/// Build a hardened `reqwest::Client` with `TCP_NODELAY`, strict timeouts, no redirects, and no implicit system/env proxies.
pub fn build_http_client(cfg: &HttpRestConfig) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(cfg.connect_timeout)
        .timeout(cfg.request_timeout)
        .tcp_nodelay(cfg.tcp_nodelay)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(&cfg.user_agent)
        .build()?)
}

/// Rate-limit reason reported by venues (notably Arcus 429 `RateLimitedError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitReason {
    Ip,
    AccountEmpty,
    AccountPartial,
    Unknown(String),
}

impl RateLimitReason {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim() {
            "ip" => Self::Ip,
            "account_empty" => Self::AccountEmpty,
            "account_partial" => Self::AccountPartial,
            "" => Self::Unknown("unknown".to_owned()),
            other => Self::Unknown(other.to_owned()),
        }
    }
}

/// Normalized classification of an HTTP execution or query response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestOutcome {
    Confirmed200 {
        body: String,
    },
    Accepted202 {
        body: String,
    },
    TransmissionFailed {
        message: String,
    },
    RateLimited429 {
        reason: RateLimitReason,
        retry_after_ms: u64,
        message: String,
    },
    Rejected {
        status: u16,
        message: String,
    },
    Uncertain {
        status: Option<u16>,
        message: String,
    },
}

impl RestOutcome {
    /// Responses recognized by the HTTP adapter. Local backend refusals (e.g. 501),
    /// failed transmissions and ambiguous timeouts provide no RPC acknowledgement.
    pub fn has_venue_ack(&self) -> bool {
        matches!(
            self,
            Self::Confirmed200 { .. }
                | Self::Accepted202 { .. }
                | Self::RateLimited429 { .. }
                | Self::Rejected {
                    status: 400..=499,
                    ..
                }
        )
    }
}

/// Error fields extracted leniently from a venue error body.
///
/// Parsed through [`serde_json::Value`] so escaped strings, numeric codes (`"code":429`),
/// float delays (`"retryAfterMs":325.0`), and a nested `"error":{...}` object do not make
/// the whole envelope fail, which used to drop the 429 `reason` and the IP cooldown latch.
#[derive(Debug, Default)]
struct ErrorFields {
    error: Option<String>,
    message: Option<String>,
    error_type: Option<String>,
    code: Option<String>,
    reason: Option<String>,
    retry_after_ms: Option<u64>,
}

fn value_text(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Non-negative millisecond delay from an integer, float, or numeric string (rounded up).
fn value_ms(v: &serde_json::Value) -> Option<u64> {
    if let Some(ms) = v.as_u64() {
        return Some(ms);
    }
    let f = match v {
        serde_json::Value::Number(n) => n.as_f64()?,
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    // Saturating float-to-int cast; never shortens the venue's requested delay.
    Some(f.ceil() as u64)
}

fn parse_error_fields(body: &str) -> Option<ErrorFields> {
    let root: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = root.as_object()?;
    let nested = obj.get("error").and_then(serde_json::Value::as_object);
    let get = |key: &str| {
        obj.get(key)
            .filter(|v| !v.is_object())
            .or_else(|| nested.and_then(|n| n.get(key)))
    };
    Some(ErrorFields {
        error: obj.get("error").and_then(value_text),
        message: get("message").and_then(value_text),
        error_type: get("errorType").and_then(value_text),
        code: get("code").and_then(value_text),
        reason: get("reason").and_then(value_text),
        retry_after_ms: get("retryAfterMs").and_then(value_ms),
    })
}

/// Maximum length of a venue token copied into an error summary.
const MAX_SUMMARY_TOKEN: usize = 64;

/// `Some(token)` only for short identifier-like values (`RateLimitedError`, `account_partial`,
/// `429`). Free text is dropped: authenticated error bodies can echo account, order, or
/// signature data, and error strings end up in logs (see AGENTS.md sensitive-data rule).
fn summary_token(raw: Option<&str>) -> Option<&str> {
    let t = raw?.trim();
    (!t.is_empty()
        && t.len() <= MAX_SUMMARY_TOKEN
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')))
    .then_some(t)
}

/// Short non-sensitive error summary: HTTP status plus identifier-like `code`, `errorType`,
/// `reason`, and `error`. Never contains free text or a body excerpt.
fn error_summary(status: StatusCode, fields: Option<&ErrorFields>) -> String {
    let mut out = format!("HTTP {}", status.as_u16());
    let Some(f) = fields else {
        out.push_str(" (non-JSON body)");
        return out;
    };
    let code = summary_token(f.code.as_deref())
        .or_else(|| summary_token(f.error.as_deref()))
        .or_else(|| summary_token(f.message.as_deref()));
    for (key, val) in [
        ("code", code),
        ("errorType", summary_token(f.error_type.as_deref())),
        ("reason", summary_token(f.reason.as_deref())),
    ] {
        if let Some(v) = val {
            out.push(' ');
            out.push_str(key);
            out.push('=');
            out.push_str(v);
        }
    }
    out
}

/// Extract millisecond backoff from JSON `retryAfterMs` first, falling back to `Retry-After` header.
///
/// Accepts integer, float, and numeric-string `retryAfterMs` values.
pub fn extract_retry_after_ms(headers: Option<&HeaderMap>, body: &str) -> Option<u64> {
    if let Some(ms) = parse_error_fields(body).and_then(|f| f.retry_after_ms) {
        return Some(ms);
    }
    let headers = headers?;
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    raw.parse::<u64>()
        .ok()
        .map(|secs| secs.saturating_mul(1_000))
}

/// Classify a raw HTTP status, headers, and response body into a [`RestOutcome`].
///
/// Non-2xx `message` fields hold only `error_summary` output, never body text.
pub fn classify_http_payload(
    status: StatusCode,
    headers: Option<&HeaderMap>,
    body: String,
) -> RestOutcome {
    if status == StatusCode::OK {
        return RestOutcome::Confirmed200 { body };
    }
    if status == StatusCode::ACCEPTED {
        return RestOutcome::Accepted202 { body };
    }

    let parsed = parse_error_fields(&body);
    let msg = error_summary(status, parsed.as_ref());

    if let Some(env) = &parsed
        && (env.error_type.as_deref() == Some("Transmission")
            || env.code.as_deref() == Some("OrderTransmissionFailed")
            || env.error.as_deref() == Some("OrderTransmissionFailed"))
    {
        return RestOutcome::TransmissionFailed { message: msg };
    }

    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after_ms = extract_retry_after_ms(headers, &body).unwrap_or(1_000);
        let reason = RateLimitReason::parse(summary_token(
            parsed.as_ref().and_then(|e| e.reason.as_deref()),
        ));
        return RestOutcome::RateLimited429 {
            reason,
            retry_after_ms,
            message: msg,
        };
    }

    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return RestOutcome::Rejected {
            status: status.as_u16(),
            message: msg,
        };
    }

    RestOutcome::Uncertain {
        status: Some(status.as_u16()),
        message: msg,
    }
}

/// Read and classify an async `reqwest::Response` without losing transport/body errors.
pub async fn read_and_classify_response(resp: Response) -> RestOutcome {
    let status = resp.status();
    let headers = resp.headers().clone();
    match resp.text().await {
        Ok(body) => classify_http_payload(status, Some(&headers), body),
        Err(err) => RestOutcome::Uncertain {
            status: Some(status.as_u16()),
            // `without_url`: request URLs can carry signed query parameters.
            message: format!("response body read failed: {}", err.without_url()),
        },
    }
}

/// Venue-agnostic REST transport wrapper built on [`reqwest::Client`].
#[derive(Debug, Clone)]
pub struct HttpRestTransport {
    client: reqwest::Client,
}

impl HttpRestTransport {
    pub fn new(cfg: &HttpRestConfig) -> Result<Self> {
        Ok(Self {
            client: build_http_client(cfg)?,
        })
    }

    #[inline]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

/// Detect HTTP 405 or AWS WAF CAPTCHA markers in status codes or response bodies/errors.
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

/// Truncate a response body excerpt on a valid UTF-8 boundary for safe diagnostics.
pub fn truncate_body_excerpt(body: &str, max_bytes: usize) -> String {
    if body.len() <= max_bytes {
        return body.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated {}B)", &body[..end], body.len())
}

/// Decode a public JSON response with AWS WAF / HTTP 405 detection and a streaming body-size cap.
pub async fn check_bounded_response_waf_and_json<T: serde::de::DeserializeOwned>(
    mut resp: Response,
    url: &str,
    max_bytes: usize,
) -> Result<T> {
    let status = resp.status();
    let has_waf_header = resp.headers().contains_key("x-amzn-waf-action");
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(
            chunk.len() <= max_bytes.saturating_sub(bytes.len()),
            "response exceeds {max_bytes} bytes"
        );
        bytes.extend_from_slice(&chunk);
    }
    let body = std::str::from_utf8(&bytes)?;
    if !status.is_success() || has_waf_header {
        let excerpt = truncate_body_excerpt(body, 256);
        if has_waf_header {
            anyhow::bail!(
                "awswaf challenge (x-amzn-waf-action) HTTP {} from {url}: {excerpt}",
                status.as_u16()
            );
        }
        anyhow::bail!("HTTP {} from {url}: {excerpt}", status.as_u16());
    }
    serde_json::from_str::<T>(body).map_err(|parse_err| {
        let ctx = if is_waf_or_405(None, body) {
            format!("awswaf challenge / invalid JSON from {url}")
        } else {
            format!("invalid JSON from {url}")
        };
        anyhow::Error::new(parse_err).context(ctx)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn retry_after_ms_in_json_takes_precedence_over_header_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("5"));
        let body = r#"{"error":"RateLimitedError","reason":"account_partial","retryAfterMs":325}"#;
        let outcome =
            classify_http_payload(StatusCode::TOO_MANY_REQUESTS, Some(&headers), body.into());
        assert_eq!(
            outcome,
            RestOutcome::RateLimited429 {
                reason: RateLimitReason::AccountPartial,
                retry_after_ms: 325,
                message: "HTTP 429 code=RateLimitedError reason=account_partial".into(),
            }
        );
    }

    #[test]
    fn transmission_failed_is_distinguished_from_uncertain() {
        let body = r#"{"errorType":"Transmission","error":"OrderTransmissionFailed"}"#;
        let outcome = classify_http_payload(StatusCode::BAD_GATEWAY, None, body.into());
        assert_eq!(
            outcome,
            RestOutcome::TransmissionFailed {
                message: "HTTP 502 code=OrderTransmissionFailed errorType=Transmission".into()
            }
        );

        let uncertain = classify_http_payload(
            StatusCode::BAD_GATEWAY,
            None,
            r#"{"error":"gateway timeout"}"#.into(),
        );
        assert!(matches!(
            uncertain,
            RestOutcome::Uncertain {
                status: Some(502),
                ..
            }
        ));
    }

    #[test]
    fn rate_limit_429_with_escaped_strings_and_numeric_fields_keeps_reason_and_delay() {
        // Old borrowed `&str` envelope failed on the escape or the numeric `code`, losing
        // `reason=ip` (no IP cooldown latch) and the 325 ms delay.
        let body =
            r#"{"error":"Rate \"limited\" for key","code":429,"reason":"ip","retryAfterMs":325.0}"#;
        let outcome = classify_http_payload(StatusCode::TOO_MANY_REQUESTS, None, body.into());
        assert_eq!(
            outcome,
            RestOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms: 325,
                message: "HTTP 429 code=429 reason=ip".into(),
            }
        );

        // Fractional and string delays round up; nested error objects are read too.
        let nested = r#"{"error":{"code":"RateLimitedError","reason":"ip","retryAfterMs":"12.2"}}"#;
        assert!(matches!(
            classify_http_payload(StatusCode::TOO_MANY_REQUESTS, None, nested.into()),
            RestOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms: 13,
                ..
            }
        ));
        assert_eq!(
            extract_retry_after_ms(None, r#"{"retryAfterMs":-5}"#),
            None,
            "negative delays are ignored"
        );
    }

    #[test]
    fn error_messages_never_copy_authenticated_body_text() {
        let body = r#"{"message":"order 0xdeadbeef for account 1234 signature abc rejected","code":"INVALID_SIGNATURE","account":"secret-acct"}"#;
        let outcome = classify_http_payload(StatusCode::UNAUTHORIZED, None, body.into());
        let RestOutcome::Rejected { status, message } = outcome else {
            panic!("expected Rejected");
        };
        assert_eq!(status, 401);
        assert_eq!(message, "HTTP 401 code=INVALID_SIGNATURE");
        assert!(!message.contains("account"));

        let raw = classify_http_payload(
            StatusCode::BAD_GATEWAY,
            None,
            "upstream body with secret-acct".into(),
        );
        assert_eq!(
            raw,
            RestOutcome::Uncertain {
                status: Some(502),
                message: "HTTP 502 (non-JSON body)".into(),
            }
        );
    }
}
