//! Tick price alignment and transient outage/429 backoff helpers for [`super::VenuePort`].

use rust_decimal::{Decimal, RoundingStrategy};

/// Conservatively align a limit price onto `tick` (`<= px` for buys, `>= px` for sells).
pub(crate) fn quantize_price_for_tick(px: Decimal, tick: Decimal, is_buy: bool) -> Decimal {
    if tick <= Decimal::ZERO {
        return px;
    }
    let strat = if is_buy {
        RoundingStrategy::ToNegativeInfinity
    } else {
        RoundingStrategy::ToPositiveInfinity
    };
    let units = (px / tick).round_dp_with_strategy(0, strat);
    (units * tick).normalize()
}

/// Detect HTTP 429 / exchange rate-limit / WAF throttle responses in error chains.
pub(crate) fn looks_like_rate_limit(msg: &str) -> bool {
    if crate::order_budget::looks_like_rate_limit_error(msg) || msg.contains("(429") {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("too many")
        || lower.contains("http 405")
        || lower.contains("status client error (405")
}

/// True when `lower` (already ASCII-lowercased) contains an explicit HTTP status label in `500..600`
/// (including Cloudflare 520–530 origin outage codes) or `408` Request Timeout.
fn mentions_transient_http_status(lower: &str) -> bool {
    for prefix in ["http ", "status server error (", "status client error ("] {
        for tail in lower.split(prefix).skip(1) {
            let digits = tail
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("");
            if digits.len() == 3
                && let Ok(code) = digits.parse::<u16>()
                && (code == 408 || (500..600).contains(&code))
            {
                return true;
            }
        }
    }
    false
}

/// Back off on transport failures and transient HTTP responses. Fail fast on auth/schema errors.
pub(crate) fn looks_like_transient_outage(msg: &str) -> bool {
    if looks_like_rate_limit(msg) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    if mentions_transient_http_status(&lower) {
        return true;
    }
    [
        "500 internal",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
        "timeout",
        "timed out",
        "connection failed",
        "connection reset",
        "connection error",
        "connection closed before message completed",
        "error reading a body from connection",
        "error sending request",
        "broken pipe",
        "unexpected eof",
        "temporarily unavailable",
        "goaway",
        "http2 error",
        "dns error",
        "network unreachable",
        "rest book fallback cooling down",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Shared exponential backoff (`2s -> 4s -> 8s -> 15s` on 429; `250ms -> 500ms -> 1s -> ... -> 15s`
/// on generic transient network/502 errors), independent of configured periodic reconcile intervals.
pub(crate) fn transient_error_backoff_ms(consecutive_errs: u32, rate_limited: bool) -> u64 {
    const MAX_BACKOFF_MS: u64 = 15_000;
    let shift = consecutive_errs.saturating_sub(1).min(6);
    let base = if rate_limited { 2_000_u64 } else { 250_u64 };
    base.saturating_mul(1_u64 << shift).min(MAX_BACKOFF_MS)
}

/// Non-regressive exponential backoff for venue-level 429 / HTTP 5xx / transport outages
/// (`2s -> 4s -> 8s -> 15s -> 30s`).
pub(crate) fn outage_backoff_ms(consecutive_errs: u32) -> u64 {
    match consecutive_errs {
        0 | 1 => 2_000,
        2 => 4_000,
        3 => 8_000,
        4 => 15_000,
        _ => 30_000,
    }
}
