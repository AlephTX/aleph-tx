//! Deterministic and wall/monotonic clock abstractions for production and DST replay.

use crate::ids::MonotonicNs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Unified time source for live execution (`SystemClock`) and deterministic simulation (`VirtualClock`).
pub trait Clock: Send + Sync + Clone {
    /// Non-decreasing monotonic nanoseconds (non-zero when active).
    fn now_monotonic_ns(&self) -> MonotonicNs;

    /// Project a host socket event into this clock's monotonic epoch, when the epochs correspond.
    fn monotonic_at(&self, _instant: Instant) -> Option<MonotonicNs> {
        None
    }

    /// Unix wall-clock nanoseconds.
    fn now_unix_ns(&self) -> u64;

    /// Unix wall-clock milliseconds.
    #[inline]
    fn now_unix_ms(&self) -> u64 {
        self.now_unix_ns() / 1_000_000
    }
}

static PROCESS_MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();

fn origin_at(lock: &OnceLock<Instant>, candidate: Instant) -> Instant {
    *lock.get_or_init(|| candidate.min(Instant::now()))
}

fn process_monotonic_origin() -> Instant {
    origin_at(&PROCESS_MONOTONIC_ORIGIN, Instant::now())
}

fn monotonic_at_from_origin(lock: &OnceLock<Instant>, instant: Instant) -> Option<MonotonicNs> {
    instant
        .checked_duration_since(origin_at(lock, instant))
        .map(process_elapsed_ns)
}

/// Production system clock backed by `std::time::Instant` and `std::time::SystemTime`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

fn process_elapsed_ns(elapsed: Duration) -> MonotonicNs {
    let ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    MonotonicNs(ns.saturating_add(1))
}

impl Clock for SystemClock {
    #[inline]
    fn now_monotonic_ns(&self) -> MonotonicNs {
        let elapsed = Instant::now().saturating_duration_since(process_monotonic_origin());
        process_elapsed_ns(elapsed)
    }

    fn monotonic_at(&self, instant: Instant) -> Option<MonotonicNs> {
        monotonic_at_from_origin(&PROCESS_MONOTONIC_ORIGIN, instant)
    }

    #[inline]
    fn now_unix_ns(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
    }
}

#[derive(Debug)]
struct VirtualClockInner {
    monotonic_ns: AtomicU64,
    unix_ns: AtomicU64,
}

/// Thread-safe deterministic virtual clock for replay and simulation testing.
#[derive(Debug, Clone)]
pub struct VirtualClock {
    inner: Arc<VirtualClockInner>,
}

impl VirtualClock {
    /// Create a virtual clock initialized to `initial_unix_ms` (and 1ms monotonic origin).
    pub fn new(initial_unix_ms: u64) -> Self {
        Self::from_ns(1_000_000, initial_unix_ms.saturating_mul(1_000_000))
    }

    /// Create a virtual clock with explicit monotonic and Unix nanosecond values.
    pub fn from_ns(monotonic_ns: u64, unix_ns: u64) -> Self {
        Self {
            inner: Arc::new(VirtualClockInner {
                monotonic_ns: AtomicU64::new(monotonic_ns.max(1)),
                unix_ns: AtomicU64::new(unix_ns),
            }),
        }
    }

    /// Advance both monotonic and Unix clocks by `delta_ns`.
    pub fn advance_ns(&self, delta_ns: u64) -> MonotonicNs {
        let prev = self
            .inner
            .monotonic_ns
            .fetch_add(delta_ns, Ordering::AcqRel);
        self.inner.unix_ns.fetch_add(delta_ns, Ordering::AcqRel);
        MonotonicNs(prev.saturating_add(delta_ns))
    }

    /// Advance both monotonic and Unix clocks by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: u64) -> MonotonicNs {
        self.advance_ns(delta_ms.saturating_mul(1_000_000))
    }

    /// Advance both clocks by `duration`.
    pub fn advance_duration(&self, duration: Duration) -> MonotonicNs {
        let ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.advance_ns(ns)
    }

    /// Set the Unix wall clock to `unix_ms` (keeping `monotonic_ns` non-decreasing).
    pub fn set_ms(&self, unix_ms: u64) {
        let target_unix_ns = unix_ms.saturating_mul(1_000_000);
        let prev_unix = self.inner.unix_ns.swap(target_unix_ns, Ordering::AcqRel);
        if target_unix_ns > prev_unix {
            let delta = target_unix_ns - prev_unix;
            self.inner.monotonic_ns.fetch_add(delta, Ordering::AcqRel);
        }
    }

    /// Explicitly set the monotonic nanosecond counter.
    pub fn set_monotonic_ns(&self, monotonic_ns: u64) {
        self.inner
            .monotonic_ns
            .store(monotonic_ns.max(1), Ordering::Release);
    }
}

impl Clock for VirtualClock {
    #[inline]
    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(self.inner.monotonic_ns.load(Ordering::Acquire))
    }

    #[inline]
    fn now_unix_ns(&self) -> u64 {
        self.inner.unix_ns.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_at_before_first_clock_read_succeeds() {
        let cold = OnceLock::new();
        let captured_earlier = Instant::now() - Duration::from_millis(5);
        let projected =
            monotonic_at_from_origin(&cold, captured_earlier).expect("cold-start instant");
        assert_eq!(projected, MonotonicNs(1));
        assert_eq!(
            monotonic_at_from_origin(&cold, captured_earlier + Duration::from_nanos(99)),
            Some(MonotonicNs(100))
        );
    }

    #[test]
    fn socket_timestamps_require_a_matching_clock_epoch() {
        let origin = process_monotonic_origin();
        let event = origin + Duration::from_nanos(742);
        assert_eq!(SystemClock.monotonic_at(event), Some(MonotonicNs(743)));
        assert_eq!(
            SystemClock.monotonic_at(origin - Duration::from_nanos(1)),
            None
        );
        assert_eq!(
            VirtualClock::new(1_700_000_000_000).monotonic_at(event),
            None
        );
    }

    #[test]
    fn system_clock_is_monotonic_and_nonzero() {
        let clk = SystemClock;
        let t1 = clk.now_monotonic_ns();
        let t2 = clk.now_monotonic_ns();
        assert!(t1.0 >= 1);
        assert!(t2 >= t1);
        assert!(clk.now_unix_ms() > 0);
    }

    #[test]
    fn virtual_clock_advances_and_shares_across_clones() {
        let clk = VirtualClock::new(1_700_000_000_000);
        let clone = clk.clone();
        assert_eq!(clk.now_unix_ms(), 1_700_000_000_000);
        let m0 = clk.now_monotonic_ns();

        clone.advance_ms(250);
        assert_eq!(clk.now_unix_ms(), 1_700_000_000_250);
        assert_eq!(clk.now_monotonic_ns().0, m0.0 + 250_000_000);

        clk.set_ms(1_700_000_005_000);
        assert_eq!(clone.now_unix_ms(), 1_700_000_005_000);
        assert!(clone.now_monotonic_ns() > m0);
    }
}
