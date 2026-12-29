//! Two-tier bounded cooperative backoff for cross-process seqlock readers.
//!
//! Fast path (`spins <= FAST_SPINS`): pure CPU `spin_loop()` with zero syscalls and zero clock
//! reads so uncontended and normal ~100ns torn reads incur no latency overhead.
//!
//! Slow path (outside `miri` and `loom`, when `max_spins > FAST_SPINS`): yields the thread and
//! performs short bounded micro-sleeps up to `MAX_COOPERATIVE_WAIT_US` so transient writer
//! preemptions or Go GC stop-the-world pauses (`0.1–2 ms`) recover cleanly without false
//! `Seqlock stuck` frame drops, while a genuinely dead writer still fails closed deterministically.

#[cfg(not(any(miri, all(loom, test))))]
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_MAX_SPINS: u32 = 10_000;
#[cfg(not(any(miri, all(loom, test))))]
pub(crate) const FAST_SPINS: u32 = 1_024;
#[cfg(not(any(miri, all(loom, test))))]
const YIELD_SPINS: u32 = 32;
#[cfg(not(any(miri, all(loom, test))))]
pub(crate) const MAX_COOPERATIVE_WAIT_US: u64 = 2_000;
#[cfg(not(any(miri, all(loom, test))))]
const SLEEP_STEP_US: u64 = 50;

#[inline(always)]
fn cpu_spin() {
    #[cfg(all(loom, test))]
    loom::hint::spin_loop();
    #[cfg(not(all(loom, test)))]
    std::hint::spin_loop();
}

pub(crate) struct SeqlockWait {
    spins: u32,
    max_spins: u32,
    #[cfg(not(any(miri, all(loom, test))))]
    max_wait: Duration,
    #[cfg(not(any(miri, all(loom, test))))]
    slow_start: Option<Instant>,
    #[cfg(all(test, not(any(miri, loom))))]
    test_elapsed: Option<Duration>,
}

impl SeqlockWait {
    #[inline(always)]
    pub(crate) fn new(max_spins: u32) -> Self {
        Self {
            spins: 0,
            max_spins,
            #[cfg(not(any(miri, all(loom, test))))]
            max_wait: if max_spins > FAST_SPINS {
                Duration::from_micros(MAX_COOPERATIVE_WAIT_US)
            } else {
                Duration::ZERO
            },
            #[cfg(not(any(miri, all(loom, test))))]
            slow_start: None,
            #[cfg(all(test, not(any(miri, loom))))]
            test_elapsed: None,
        }
    }

    /// Scripted slot reads advance on load count, independently of host scheduling.
    #[cfg(all(test, not(any(miri, loom))))]
    pub(crate) fn with_test_elapsed(mut self, elapsed: Duration) -> Self {
        self.test_elapsed = Some(elapsed);
        self
    }

    #[inline(always)]
    pub(crate) fn spins(&self) -> u32 {
        self.spins
    }

    /// Advance one retry step. Returns `true` if the caller should retry the seqlock read,
    /// or `false` once the spin count or cooperative wall-clock budget is exhausted.
    #[inline(always)]
    pub(crate) fn step(&mut self) -> bool {
        self.spins = self.spins.saturating_add(1);
        if self.spins > self.max_spins {
            return false;
        }
        #[cfg(any(miri, all(loom, test)))]
        {
            cpu_spin();
            true
        }
        #[cfg(not(any(miri, all(loom, test))))]
        {
            if self.spins <= FAST_SPINS || self.max_wait.is_zero() {
                cpu_spin();
                return true;
            }
            self.step_cooperative()
        }
    }

    #[cfg(not(any(miri, all(loom, test))))]
    #[cold]
    #[inline(never)]
    fn step_cooperative(&mut self) -> bool {
        let start = *self.slow_start.get_or_insert_with(Instant::now);
        let elapsed = start.elapsed();
        #[cfg(test)]
        let elapsed = self.test_elapsed.unwrap_or(elapsed);
        if elapsed >= self.max_wait {
            return false;
        }
        if self.spins <= FAST_SPINS + YIELD_SPINS {
            std::thread::yield_now();
        } else {
            let remaining = self.max_wait.saturating_sub(elapsed);
            let step = Duration::from_micros(SLEEP_STEP_US).min(remaining);
            if !step.is_zero() {
                std::thread::sleep(step);
            }
        }
        true
    }
}

#[cfg(all(test, not(any(miri, loom))))]
#[test]
fn cooperative_budget_expires_at_the_deadline() {
    let deadline = Duration::from_micros(MAX_COOPERATIVE_WAIT_US);
    let mut wait =
        SeqlockWait::new(DEFAULT_MAX_SPINS).with_test_elapsed(deadline - Duration::from_nanos(1));
    for _ in 0..FAST_SPINS {
        assert!(wait.step());
    }
    assert!(wait.slow_start.is_none());
    assert!(wait.step());
    assert!(wait.slow_start.is_some());
    wait = wait.with_test_elapsed(deadline);
    assert!(!wait.step());
    assert_eq!(wait.spins(), FAST_SPINS + 2);
}
