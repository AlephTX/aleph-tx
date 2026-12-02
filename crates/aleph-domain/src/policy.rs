//! Shared execution policy & rejection semantics across execution core and venue adapters.

use anyhow::{Result, ensure};
use std::time::Duration;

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

/// Explicit caller policy for dead-man's switch (`CancelLease`) protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelLeasePolicy {
    pub lifetime: Duration,
    pub refresh_after: Duration,
    pub stop_before_expiry: Duration,
    /// Maximum change in wall-minus-monotonic time during a request.
    pub max_clock_step: Duration,
}

impl CancelLeasePolicy {
    /// Default maximum wall-clock step tolerated during a single renewal RTT.
    pub const DEFAULT_MAX_CLOCK_STEP: Duration = Duration::from_millis(250);

    /// High-safety preset (`30s` lifetime, `10s` refresh, `8s` stop-before-expiry).
    pub const fn high_safety() -> Self {
        Self::from_secs(30, 10, 8)
    }

    /// Budget-saver preset (`60s` lifetime, `25s` refresh, `15s` stop-before-expiry).
    pub const fn budget_saver() -> Self {
        Self::from_secs(60, 25, 15)
    }

    /// Construct a custom policy in whole seconds using [`Self::DEFAULT_MAX_CLOCK_STEP`].
    pub const fn from_secs(
        lifetime_secs: u64,
        refresh_after_secs: u64,
        stop_before_expiry_secs: u64,
    ) -> Self {
        Self {
            lifetime: Duration::from_secs(lifetime_secs),
            refresh_after: Duration::from_secs(refresh_after_secs),
            stop_before_expiry: Duration::from_secs(stop_before_expiry_secs),
            max_clock_step: Self::DEFAULT_MAX_CLOCK_STEP,
        }
    }

    /// Override `max_clock_step` on a policy preset.
    pub const fn with_max_clock_step(mut self, max_clock_step: Duration) -> Self {
        self.max_clock_step = max_clock_step;
        self
    }

    /// Validate policy bounds against Arcus DMS limits (`(5s, 300s]`, microsecond precision).
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.lifetime > Duration::from_secs(5)
                && self.lifetime <= Duration::from_secs(300)
                && self.lifetime.subsec_nanos().is_multiple_of(1_000)
                && !self.refresh_after.is_zero()
                && !self.stop_before_expiry.is_zero()
                && self
                    .refresh_after
                    .checked_add(self.stop_before_expiry)
                    .is_some_and(|total| total < self.lifetime)
                && self.max_clock_step <= self.stop_before_expiry,
            "Invalid Arcus cancel lease policy"
        );
        Ok(())
    }
}
