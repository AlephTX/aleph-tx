//! Shared bounded-lag reconciliation polling primitives (`ARCH-02`).
//!
//! Eliminates single-shot `ShutdownUnverified` false positives caused by
//! read-replica or websocket propagation lag (100–400 ms on Arcus, sec-level
//! on Hyperliquid) while preserving strict fail-closed terminal verification.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub(crate) type BoxedLagFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Context-passing variant of bounded-lag polling that lets async closures
/// mutably borrow `ctx` across retries while `is_settled` inspects both `&Ctx`
/// and the round observation `&T`, stopping early on `Err(err)`.
pub(crate) async fn poll_with_ctx_until_settled_result<Ctx, T, E, F, P>(
    ctx: &mut Ctx,
    max_attempts: usize,
    step: Duration,
    mut poll_fn: F,
    mut is_settled: P,
) -> Result<T, E>
where
    F: for<'a> FnMut(&'a mut Ctx, usize) -> BoxedLagFuture<'a, Result<T, E>>,
    P: FnMut(&Ctx, &T) -> bool,
{
    let attempts = max_attempts.max(1);
    let mut last: Option<T> = None;
    for attempt in 0..attempts {
        if attempt > 0 && !step.is_zero() {
            tokio::time::sleep(step).await;
        }
        let val = poll_fn(ctx, attempt).await?;
        let settled = is_settled(ctx, &val);
        last = Some(val);
        if settled {
            break;
        }
    }
    Ok(last.expect("attempts >= 1 guarantees at least one poll"))
}

/// Context-passing bounded-lag poller for outcomes where transient errors or
/// partial results are encoded directly in `T`.
pub(crate) async fn poll_with_ctx_until_settled<Ctx, T, F, P>(
    ctx: &mut Ctx,
    max_attempts: usize,
    step: Duration,
    mut poll_fn: F,
    mut is_settled: P,
) -> T
where
    F: for<'a> FnMut(&'a mut Ctx, usize) -> BoxedLagFuture<'a, T>,
    P: FnMut(&Ctx, &T) -> bool,
{
    let attempts = max_attempts.max(1);
    let mut last: Option<T> = None;
    for attempt in 0..attempts {
        if attempt > 0 && !step.is_zero() {
            tokio::time::sleep(step).await;
        }
        let val = poll_fn(ctx, attempt).await;
        let settled = is_settled(ctx, &val);
        last = Some(val);
        if settled {
            break;
        }
    }
    last.expect("attempts >= 1 guarantees at least one poll")
}

/// Polls `poll_fn` up to `max_attempts.max(1)` times (sleeping `step` before
/// retries when `!step.is_zero()`) until `is_settled(&value)` returns `true`,
/// stopping immediately on `Err(err)`.
#[allow(dead_code)]
pub(crate) async fn poll_until_settled_result<T, E, F, Fut, P>(
    max_attempts: usize,
    step: Duration,
    mut poll_fn: F,
    mut is_settled: P,
) -> Result<T, E>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    P: FnMut(&T) -> bool,
{
    let attempts = max_attempts.max(1);
    let mut last: Option<T> = None;
    for attempt in 0..attempts {
        if attempt > 0 && !step.is_zero() {
            tokio::time::sleep(step).await;
        }
        let val = poll_fn(attempt).await?;
        let settled = is_settled(&val);
        last = Some(val);
        if settled {
            break;
        }
    }
    Ok(last.expect("attempts >= 1 guarantees at least one poll"))
}

/// Polls `poll_fn` up to `max_attempts.max(1)` times (sleeping `step` before
/// retries when `!step.is_zero()`) until `is_settled(&value)` returns `true`,
/// allowing callers whose `T` encodes transient errors or partial outcomes to
/// retry both uniformly before returning the final observation.
pub(crate) async fn poll_until_settled<T, F, Fut, P>(
    max_attempts: usize,
    step: Duration,
    mut poll_fn: F,
    mut is_settled: P,
) -> T
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = T>,
    P: FnMut(&T) -> bool,
{
    let attempts = max_attempts.max(1);
    let mut last: Option<T> = None;
    for attempt in 0..attempts {
        if attempt > 0 && !step.is_zero() {
            tokio::time::sleep(step).await;
        }
        let val = poll_fn(attempt).await;
        let settled = is_settled(&val);
        last = Some(val);
        if settled {
            break;
        }
    }
    last.expect("attempts >= 1 guarantees at least one poll")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn poll_until_settled_stops_immediately_when_settled() {
        let calls = Cell::new(0_usize);
        let out = poll_until_settled(
            5,
            Duration::from_millis(50),
            |attempt| {
                calls.set(calls.get() + 1);
                async move { attempt + 10 }
            },
            |v| *v >= 10,
        )
        .await;
        assert_eq!(out, 10);
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn poll_until_settled_recovers_after_transient_lag_and_errors() {
        let calls = Cell::new(0_usize);
        let out: Result<usize, &'static str> = poll_until_settled(
            5,
            Duration::from_millis(1),
            |attempt| {
                calls.set(calls.get() + 1);
                async move {
                    match attempt {
                        0 => Err("transient"),
                        1 => Ok(2),
                        _ => Ok(0),
                    }
                }
            },
            |res| matches!(res, Ok(0)),
        )
        .await;
        assert_eq!(out, Ok(0));
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn poll_until_settled_returns_last_unsettled_after_max_attempts() {
        let calls = Cell::new(0_usize);
        let out = poll_until_settled(
            3,
            Duration::from_millis(1),
            |attempt| {
                calls.set(calls.get() + 1);
                async move { 100 + attempt }
            },
            |_| false,
        )
        .await;
        assert_eq!(out, 102);
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn poll_until_settled_result_bails_early_on_err() {
        let calls = Cell::new(0_usize);
        let res: Result<usize, &'static str> = poll_until_settled_result(
            4,
            Duration::from_millis(1),
            |attempt| {
                calls.set(calls.get() + 1);
                async move {
                    if attempt == 1 {
                        Err("hard_error")
                    } else {
                        Ok(attempt + 1)
                    }
                }
            },
            |_| false,
        )
        .await;
        assert_eq!(res, Err("hard_error"));
        assert_eq!(calls.get(), 2);
    }
}
