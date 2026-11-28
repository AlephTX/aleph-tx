//! Venue-agnostic Layer 2 execution and private-stream transport primitives.
//!
//! Designed for event-driven Tokio execution on constrained multi-tenant hosts
//! (`t2d-standard-2`, 2 physical cores): zero busy-spin loops, `TCP_NODELAY` on
//! sockets, bounded `mpsc` channels for backpressure, and fixed `[u64; 7]`
//! stack-allocated latency trace timestamps.

pub mod dual_exec;
pub mod http_rest;
pub mod ws_exec;

#[cfg(test)]
pub mod mock_ws_server;

/// Fixed 7-stage nanosecond timestamp trace carried inline without heap allocation.
///
/// Stages:
/// - `0`: strategy signal observed (`source_ns` or `receipt_ns`)
/// - `1`: risk/OMS pre-enqueue timestamp
/// - `2`: transport command channel enqueue timestamp
/// - `3`: priority-lane dequeue timestamp
/// - `4`: request signed/encoded timestamp
/// - `5`: socket write completion timestamp
/// - `6`: venue ACK / event receipt timestamp
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct LatencyTrace(pub [u64; 7]);

impl LatencyTrace {
    pub const STAGE_SIGNAL: usize = 0;
    pub const STAGE_OMS: usize = 1;
    pub const STAGE_ENQUEUE: usize = 2;
    pub const STAGE_DEQUEUE: usize = 3;
    pub const STAGE_ENCODE: usize = 4;
    pub const STAGE_WRITE: usize = 5;
    pub const STAGE_ACK: usize = 6;

    #[inline]
    pub const fn new(raw: [u64; 7]) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn raw(self) -> [u64; 7] {
        self.0
    }

    #[inline]
    pub fn set_stage(&mut self, stage: usize, ns: u64) {
        if stage < 7 {
            self.0[stage] = ns;
        }
    }

    #[inline]
    pub const fn stage(self, stage: usize) -> u64 {
        if stage < 7 { self.0[stage] } else { 0 }
    }
}

/// Priority lane for outbound WS execution requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PriorityLane {
    /// Lane 0 strictly preempts Lane 1: cancels, cancel-all, DMS scheduleCancel, reduce-only exits.
    Lane0High = 0,
    /// Lane 1 normal quoting lane: place and modify orders.
    Lane1Normal = 1,
}

/// Default proactive connection rollover age (`23h`, safely below Arcus's `24h` auto-close).
pub use crate::exchanges::arcus::private_ws::DEFAULT_MAX_CONNECTION_AGE;

/// Default maximum concurrent unacknowledged `post` requests per Arcus WS connection.
pub const DEFAULT_MAX_IN_FLIGHT: usize = 50;

/// Capped exponential reconnect backoff with jitter, shared by every WS client.
///
/// Venues cap new connections per IP (Arcus 50/min, Hyperliquid 30/min, BULK 45/min) and the
/// budget is shared with other processes on the host, so a client that fails on every connect
/// must back off instead of retrying at a fixed short interval. Call [`Self::next_delay`] before
/// each reconnect and [`Self::reset`] once a connection has been healthy for
/// [`Self::stable_after`].
///
/// `base` is clamped to at least [`Self::MIN_BASE`] (a zero base would hot-loop reconnects) and
/// `max` to at most [`Self::MAX_CEILING`] (larger values add no value and `Duration::MAX` would
/// overflow the jitter multiplication). [`Clone`] reseeds the jitter so clones do not reconnect
/// in lockstep.
#[derive(Debug)]
pub struct ReconnectBackoff {
    base: std::time::Duration,
    max: std::time::Duration,
    stable_after: std::time::Duration,
    attempt: u32,
    jitter_state: u64,
}

impl Clone for ReconnectBackoff {
    /// Copies limits and attempt count but draws a fresh jitter seed, so a cloned backoff
    /// does not produce the same delay sequence as its source.
    fn clone(&self) -> Self {
        Self {
            base: self.base,
            max: self.max,
            stable_after: self.stable_after,
            attempt: self.attempt,
            jitter_state: fresh_jitter_seed(),
        }
    }
}

/// Per-instance jitter seed. `RandomState` is randomly keyed per process and per instance by std.
fn fresh_jitter_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now_unix_ns());
    h.finish() | 1
}

impl ReconnectBackoff {
    /// Smallest accepted base delay; a zero base would reconnect in a hot loop.
    pub const MIN_BASE: std::time::Duration = std::time::Duration::from_millis(1);
    /// Largest accepted delay cap (10 minutes).
    pub const MAX_CEILING: std::time::Duration = std::time::Duration::from_secs(600);

    /// Default: 1 s doubling to 30 s, reset after 60 s of healthy connection.
    pub fn new() -> Self {
        Self::with_limits(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(60),
        )
    }

    pub fn with_limits(
        base: std::time::Duration,
        max: std::time::Duration,
        stable_after: std::time::Duration,
    ) -> Self {
        let base = base.clamp(Self::MIN_BASE, Self::MAX_CEILING);
        let max = max.clamp(base, Self::MAX_CEILING);
        Self {
            base,
            max,
            stable_after,
            attempt: 0,
            // Seed jitter per instance so clients on one host do not reconnect in lockstep.
            jitter_state: fresh_jitter_seed(),
        }
    }

    /// Delay before the next reconnect: `min(max, base * 2^attempt)` scaled by a uniform
    /// factor in `[0.5, 1.0]` ("equal jitter"), so the delay never collapses to zero.
    pub fn next_delay(&mut self) -> std::time::Duration {
        let exp = self.base.saturating_mul(1_u32 << self.attempt.min(16));
        let capped = exp.min(self.max);
        self.attempt = self.attempt.saturating_add(1);
        // xorshift64: dependency-free jitter, not used for anything security relevant.
        let mut x = self.jitter_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.jitter_state = x;
        let frac = 0.5 + (x % 1_000) as f64 / 2_000.0;
        capped.mul_f64(frac)
    }

    /// Forget past failures after a stable connection.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Connection uptime after which [`Self::reset`] should be called.
    pub fn stable_after(&self) -> std::time::Duration {
        self.stable_after
    }

    /// Number of consecutive failed attempts recorded since the last reset.
    pub fn attempts(&self) -> u32 {
        self.attempt
    }
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new()
    }
}

/// What a rejected order or modify request did to the original order.
///
/// Venues differ: a synchronous HTTP `400` leaves the original untouched, while an
/// asynchronous matching-engine reject of a modify removes the original (Arcus
/// `modifyOrder`). The OMS must keep the reservation unless removal is certain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectEffect {
    /// The request was refused before it could change any order; the original survives.
    OriginalSurvives,
    /// The venue removed the original order as part of the rejection.
    OriginalRemoved,
    /// The response does not say; treat as surviving and reconcile.
    Unknown,
}

/// Monotonic nanosecond helper from `SystemTime::UNIX_EPOCH` for trace stamping.
#[inline]
pub fn now_unix_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reconnect_backoff_grows_caps_jitters_and_resets() {
        let mut b = ReconnectBackoff::with_limits(
            Duration::from_secs(1),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        let mut prev_cap = Duration::ZERO;
        for attempt in 0..10_u32 {
            let cap = Duration::from_secs(1)
                .saturating_mul(1 << attempt)
                .min(Duration::from_secs(30));
            let d = b.next_delay();
            assert!(
                d >= cap / 2 && d <= cap,
                "attempt {attempt}: {d:?} outside [{:?}, {cap:?}]",
                cap / 2
            );
            assert!(cap >= prev_cap);
            prev_cap = cap;
        }
        assert_eq!(b.attempts(), 10);
        // A failing client stays under 4 connects/minute once capped.
        let per_minute: f64 = (0..20)
            .map(|_| 60.0 / b.next_delay().as_secs_f64())
            .sum::<f64>()
            / 20.0;
        assert!(per_minute <= 4.0, "{per_minute}");
        b.reset();
        assert!(b.next_delay() <= Duration::from_secs(1));
        assert_eq!(b.stable_after(), Duration::from_secs(60));
    }

    #[test]
    fn reconnect_backoff_clone_reseeds_jitter() {
        let mut a = ReconnectBackoff::with_limits(
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(60),
        );
        let mut b = a.clone();
        assert_eq!(b.attempts(), a.attempts());
        let seq_a: Vec<Duration> = (0..16).map(|_| a.next_delay()).collect();
        let seq_b: Vec<Duration> = (0..16).map(|_| b.next_delay()).collect();
        assert_ne!(seq_a, seq_b, "clone must not share the jitter sequence");
    }

    #[test]
    fn reconnect_backoff_zero_base_is_clamped() {
        let mut b = ReconnectBackoff::with_limits(Duration::ZERO, Duration::ZERO, Duration::ZERO);
        for _ in 0..4 {
            let d = b.next_delay();
            assert!(d >= ReconnectBackoff::MIN_BASE / 2, "{d:?}");
            assert!(d > Duration::ZERO);
        }
    }

    #[test]
    fn reconnect_backoff_huge_max_is_clamped_and_does_not_panic() {
        let mut b =
            ReconnectBackoff::with_limits(Duration::MAX, Duration::MAX, Duration::from_secs(60));
        for _ in 0..40 {
            let d = b.next_delay();
            assert!(d <= ReconnectBackoff::MAX_CEILING, "{d:?}");
            assert!(d >= ReconnectBackoff::MAX_CEILING / 2, "{d:?}");
        }
        let mut b = ReconnectBackoff::with_limits(
            Duration::from_secs(1),
            Duration::MAX,
            Duration::from_secs(60),
        );
        for _ in 0..40 {
            assert!(b.next_delay() <= ReconnectBackoff::MAX_CEILING);
        }
    }
}
