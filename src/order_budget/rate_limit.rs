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
#[cfg(feature = "legacy-routes")]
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

impl super::SlidingWindowCounter {
    pub(super) fn weight_at(&self, now: u64, window_ms: u64) -> u32 {
        self.events
            .iter()
            .filter(|&&(ts, _)| ts.saturating_add(window_ms) > now)
            .fold(0u32, |acc, &(_, w)| acc.saturating_add(w))
    }
}

impl super::VenueOrderBudget {
    /// Pure read-only admission check at `now_ms` without mutating clock or window state.
    pub fn peek_admit(
        &self,
        now_ms: u64,
        class: super::OrderIntentClass,
        weight: u32,
    ) -> super::BudgetDecision {
        if class.is_exempt() {
            return super::BudgetDecision::Allowed;
        }
        let now = self.last_now_ms.max(now_ms);
        let baseline = self.window.weight_at(now, self.config.window_ms);
        self.check_entry_at(now, baseline, weight)
    }
}

impl super::IpReadBucketGuard {
    /// Pure read-only admission check at `now_ms` without mutating token-bucket state.
    pub fn peek_admit(
        &self,
        now_ms: u64,
        class: super::OrderIntentClass,
        weight: u32,
    ) -> super::BudgetDecision {
        if class.is_exempt() {
            return super::BudgetDecision::Allowed;
        }
        let now = self.last_now_ms.max(now_ms);
        if self.halted {
            return super::BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return super::BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let elapsed_ms = now.saturating_sub(self.last_now_ms);
        let max_milli = i64::from(self.capacity) * 1_000;
        let added_milli = elapsed_ms
            .saturating_mul(u64::from(self.refill_per_sec))
            .min(i64::MAX as u64) as i64;
        let tokens_milli = self.tokens_milli.saturating_add(added_milli).min(max_milli);
        let cost_milli = i64::from(weight) * 1_000;
        if tokens_milli < cost_milli {
            let available = (tokens_milli.max(0) / 1_000).min(i64::from(self.capacity)) as u32;
            return super::BudgetDecision::BlockedHardCap {
                used_weight: self.capacity.saturating_sub(available),
                max_weight: self.capacity,
            };
        }
        super::BudgetDecision::Allowed
    }
}

impl super::LighterStandardBudget {
    /// Pure read-only REST admission check at `now_ms` without mutating clock or windows.
    pub fn peek_admit(
        &self,
        now_ms: u64,
        class: super::OrderIntentClass,
        weight: u32,
    ) -> super::BudgetDecision {
        if class.is_exempt() {
            return super::BudgetDecision::Allowed;
        }
        let now = self.last_now_ms.max(now_ms);
        let baseline = self.rest_window.weight_at(now, self.window_ms);
        self.check_rest_entry(now, baseline, weight)
    }

    /// Pure read-only REST + per-`LighterTxType` admission check at `now_ms`.
    pub fn peek_admit_tx(
        &self,
        now_ms: u64,
        class: super::OrderIntentClass,
        tx_type: super::LighterTxType,
        tx_count: u32,
    ) -> super::BudgetDecision {
        if class.is_exempt() {
            return super::BudgetDecision::Allowed;
        }
        let now = self.last_now_ms.max(now_ms);
        let rest_cost = u32::from(tx_count > 0);
        let rest_dec = self.check_rest_entry(
            now,
            self.rest_window.weight_at(now, self.window_ms),
            rest_cost,
        );
        let tx_dec = self.check_tx_entry(
            now,
            self.tx_windows[tx_type.index()].weight_at(now, self.window_ms),
            tx_count,
        );
        super::more_severe_block(rest_dec, tx_dec)
    }
}

impl super::BudgetPool {
    /// Pure read-only admission check against this pool without mutating state.
    pub fn peek_admit(
        &self,
        now_ms: u64,
        class: super::OrderIntentClass,
        weight: u32,
    ) -> super::BudgetDecision {
        match self {
            Self::SlidingWindow(budget) => budget.peek_admit(now_ms, class, weight),
            Self::TokenBucket(bucket) => bucket.peek_admit(now_ms, class, weight),
            Self::LighterStandard(lighter) => lighter.peek_admit(now_ms, class, weight),
        }
    }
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
