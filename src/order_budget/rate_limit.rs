/// Accept a leading HTTP code or an explicitly labelled status inside an error chain.
/// Other numeric fields (prices, order IDs, retry delays) carry no status information.
pub(crate) fn mentions_http_status(message: &str, code: &str) -> bool {
    let mut status_expected = true;
    for word in message.split_ascii_whitespace() {
        let token = word
            .trim_start_matches('(')
            .trim_end_matches([':', ',', ';', ')']);
        if status_expected && token == code {
            return true;
        }
        if let Some((label, value)) = token.split_once('=')
            && label.eq_ignore_ascii_case("status")
            && value == code
        {
            return true;
        }
        status_expected = ["http", "http/1.1", "http/2", "status"]
            .iter()
            .any(|label| token.eq_ignore_ascii_case(label));
    }
    false
}

/// Accept an explicit `<label>=<code>` or `<label> <code>` pair inside an error message.
pub(crate) fn mentions_labeled_code(message: &str, label: &str, code: &str) -> bool {
    let mut code_expected = false;
    for word in message.split_ascii_whitespace() {
        let token = word
            .trim_start_matches('(')
            .trim_end_matches([':', ',', ';', ')']);
        if code_expected && token == code {
            return true;
        }
        if let Some((lhs, rhs)) = token.split_once('=')
            && lhs.eq_ignore_ascii_case(label)
            && rhs == code
        {
            return true;
        }
        code_expected = token.eq_ignore_ascii_case(label);
    }
    false
}

pub fn looks_like_rate_limit_error(msg: &str) -> bool {
    const PATTERNS: &[&[u8]] = &[
        b"rate limit",
        b"rate-limit",
        b"rate_limit",
        b"too many requests",
        b"too many cumulative requests",
        b"throttl",
    ];
    mentions_http_status(msg, "429")
        || PATTERNS.iter().any(|needle| {
            msg.as_bytes()
                .windows(needle.len())
                .any(|word| word.eq_ignore_ascii_case(needle))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_evidence_of_a_status_or_quota_message_triggers_backoff() {
        for text in [
            "429",
            "HTTP/1.1 429",
            "submit: HTTP 429: refused",
            "Arcus rate limited (HTTP 429)",
            "bad status=429",
            "Too many cumulative requests sent",
            "Arcus rate-limited /orders",
        ] {
            assert!(looks_like_rate_limit_error(text), "{text}");
        }
        for text in [
            "asset=110429",
            "429.50 below tick",
            "invalid price: 429",
            "HTTP 4290",
            "status=429.5",
            "HTTP 400: order 429 rejected",
        ] {
            assert!(!looks_like_rate_limit_error(text), "{text}");
        }
    }
}
