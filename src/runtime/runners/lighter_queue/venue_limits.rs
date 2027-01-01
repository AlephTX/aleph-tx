//! Share Lighter limit detection across cancellation, placement and shutdown.
use super::PlaceOutcome;
use anyhow::{Result, ensure};

pub(crate) fn looks_like_rate_limit(msg: &str) -> Option<u64> {
    if crate::order_budget::looks_like_rate_limit_error(msg)
        || crate::order_budget::mentions_labeled_code(msg, "code", "429")
        || crate::order_budget::mentions_labeled_code(msg, "code", "23000")
        || msg.to_ascii_lowercase().contains("quota")
    {
        Some(1_500)
    } else {
        None
    }
}

// Inspect causes separately so wrapping a leading status does not hide it.
pub(crate) fn limit_delay(err: &anyhow::Error) -> Option<u64> {
    err.chain()
        .find_map(|cause| looks_like_rate_limit(&cause.to_string()))
}

pub(crate) fn stop_if_limited(err: &anyhow::Error) -> Result<()> {
    ensure!(
        limit_delay(err).is_none(),
        "Lighter shutdown request rate limited"
    );
    Ok(())
}

pub(crate) fn drained(count: Result<usize>) -> Result<bool> {
    match count {
        Ok(n) => Ok(n == 0),
        Err(err) => {
            stop_if_limited(&err)?;
            Ok(false)
        }
    }
}

pub(crate) fn ioc_limited(outcome: &PlaceOutcome) -> bool {
    match outcome {
        PlaceOutcome::RateLimited { .. } => true,
        // An ambiguous HTTP 429 must retain its signed intent, even while
        // the same response blocks all further shutdown requests.
        PlaceOutcome::Uncertain { message, .. } | PlaceOutcome::Rejected { message, .. } => {
            looks_like_rate_limit(message).is_some()
        }
        PlaceOutcome::Accepted { .. } => false,
    }
}
