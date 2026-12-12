//! Hyperliquid exchange-side Dead Man's Switch (`scheduleCancel`) lease supervisor.
//!
//! Wraps [`aleph_exec::dms::CancelLeaseSupervisor`] with Hyperliquid's official contract:
//! - Minimum lead time `>= 5_000 ms` (`MIN_HL_SCHEDULE_CANCEL_LEAD_MS`)
//! - Maximum `10` automatic DMS fires per UTC day (`HL_MAX_FIRES_PER_UTC_DAY`, resetting at 00:00 UTC)
//! - Fail-closed on clock rollback, monotonic regression, renewal RPC failure, or daily fire exhaustion
//! - Strict clean-shutdown disarm invariant: `disarm_after_clean_shutdown(false)` REFUSES to call
//!   `schedule_cancel(None)`, leaving the exchange-side DMS armed until flat state is verified.

use super::HyperliquidTrading;
use aleph_domain::{CancelLeasePolicy, VenueId};
use aleph_exec::dms::{CancelLeaseSupervisor, DmsTrackStatus, TrackLeaseRegistration};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use std::time::Instant;

/// Official Hyperliquid minimum lead time for `scheduleCancel` (`time >= now + 5_000 ms`).
pub const MIN_HL_SCHEDULE_CANCEL_LEAD_MS: u64 = 5_000;
/// Official Hyperliquid maximum number of `scheduleCancel` fires per UTC day (00:00 UTC rollover).
pub const HL_MAX_FIRES_PER_UTC_DAY: u32 = 10;

/// Async client interface for Hyperliquid `scheduleCancel`.
#[async_trait]
pub trait HlScheduleCancelClient: Send + Sync {
    /// Arm/renew DMS at absolute Unix timestamp `Some(time_ms)` or disarm with `None`.
    async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()>;
}

#[async_trait]
impl HlScheduleCancelClient for HyperliquidTrading {
    async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()> {
        HyperliquidTrading::schedule_cancel(self, time_ms).await
    }
}

/// Configuration for [`HlCancelLeaseSupervisor`].
#[derive(Debug, Clone)]
pub struct HlCancelLeaseConfig {
    pub track_id: String,
    pub account_index: u8,
    pub policy: CancelLeasePolicy,
    pub max_daily_fires: u32,
}

impl HlCancelLeaseConfig {
    #[must_use]
    pub fn high_safety(track_id: impl Into<String>, account_index: u8) -> Self {
        Self {
            track_id: track_id.into(),
            account_index,
            policy: CancelLeasePolicy::high_safety(),
            max_daily_fires: HL_MAX_FIRES_PER_UTC_DAY,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.track_id.trim().is_empty(),
            "HL DMS track_id must be non-empty"
        );
        let lead_ms = u64::try_from(self.policy.lifetime.as_millis())
            .context("HL DMS policy lifetime overflow")?;
        validate_hl_lead_time_ms(lead_ms)?;
        self.policy.validate()?;
        ensure!(
            (1..=HL_MAX_FIRES_PER_UTC_DAY).contains(&self.max_daily_fires),
            "HL DMS max_daily_fires must be in 1..={HL_MAX_FIRES_PER_UTC_DAY}"
        );
        Ok(())
    }
}

/// Validate that a Hyperliquid `scheduleCancel` lead time satisfies the `>= 5_000 ms` floor.
pub fn validate_hl_lead_time_ms(lead_ms: u64) -> Result<u64> {
    ensure!(
        lead_ms >= MIN_HL_SCHEDULE_CANCEL_LEAD_MS,
        "Hyperliquid scheduleCancel lead time {lead_ms}ms is below minimum {MIN_HL_SCHEDULE_CANCEL_LEAD_MS}ms"
    );
    Ok(lead_ms)
}

/// Clamp a requested lead time up to Hyperliquid's `5_000 ms` floor.
#[must_use]
pub const fn clamp_hl_lead_time_ms(lead_ms: u64) -> u64 {
    if lead_ms < MIN_HL_SCHEDULE_CANCEL_LEAD_MS {
        MIN_HL_SCHEDULE_CANCEL_LEAD_MS
    } else {
        lead_ms
    }
}

/// Hyperliquid DMS supervisor backed by [`CancelLeaseSupervisor`].
#[derive(Debug)]
pub struct HlCancelLeaseSupervisor {
    track_id: String,
    policy: CancelLeasePolicy,
    inner: CancelLeaseSupervisor,
    last_wall_ms: Option<u64>,
    last_mono: Option<Instant>,
    last_deadline_ms: Option<u64>,
    /// Active exchange-side deadline that has neither been cleanly disarmed nor reconciled.
    armed_exchange_deadline_ms: Option<u64>,
    current_utc_day: i32,
}

impl HlCancelLeaseSupervisor {
    pub fn new(config: HlCancelLeaseConfig, today_utc_day: i32) -> Result<Self> {
        config.validate()?;
        let mut inner = CancelLeaseSupervisor::new(config.max_daily_fires)?;
        inner.register_track(
            TrackLeaseRegistration {
                track_id: config.track_id.clone(),
                venue_id: VenueId::HYPERLIQUID,
                account_index: config.account_index,
                market_id: None,
                policy: config.policy,
            },
            today_utc_day,
        )?;
        Ok(Self {
            track_id: config.track_id,
            policy: config.policy,
            inner,
            last_wall_ms: None,
            last_mono: None,
            last_deadline_ms: None,
            armed_exchange_deadline_ms: None,
            current_utc_day: today_utc_day,
        })
    }

    /// Arm or renew Hyperliquid's exchange-side `scheduleCancel` lease using the configured
    /// policy lifetime. Fails closed on clock rollback, insufficient lead time, post-RTT margin
    /// breach, in-flight prior-lease expiry race, daily fire-cap exhaustion, or RPC errors.
    pub async fn arm_or_renew(
        &mut self,
        client: &impl HlScheduleCancelClient,
        now_wall_ms: u64,
        now_mono: Instant,
        today_utc_day: i32,
    ) -> Result<u64> {
        let rpc_start = Instant::now();
        self.arm_or_renew_with_clock(client, now_wall_ms, now_mono, today_utc_day, || {
            let elapsed = rpc_start.elapsed();
            let elapsed_ms =
                u64::try_from(elapsed.as_millis()).context("HL DMS RTT millisecond overflow")?;
            let confirm_wall_ms = now_wall_ms
                .checked_add(elapsed_ms)
                .context("HL DMS confirm_wall_ms overflow")?;
            let confirm_mono = now_mono
                .checked_add(elapsed)
                .context("HL DMS monotonic confirmation overflow")?;
            Ok((confirm_wall_ms, confirm_mono))
        })
        .await
    }

    /// Arm or renew while causally sampling post-RPC `(confirm_wall_ms, confirm_mono)` via
    /// `sample_post_rpc_clock` AFTER `client.schedule_cancel(...).await` returns.
    ///
    /// Enforces wall-vs-monotonic step bounds, post-RTT `stop_before_expiry` safety margin,
    /// and prior-lease in-flight expiry race detection using one consistent `confirm_mono`.
    pub async fn arm_or_renew_with_clock<F>(
        &mut self,
        client: &impl HlScheduleCancelClient,
        sent_wall_ms: u64,
        sent_mono: Instant,
        today_utc_day: i32,
        sample_post_rpc_clock: F,
    ) -> Result<u64>
    where
        F: FnOnce() -> Result<(u64, Instant)>,
    {
        if let Err(err) = self.check_clock_progress(sent_wall_ms, sent_mono, today_utc_day) {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err);
        }

        let Some(wall_ns) = sent_wall_ms.checked_mul(1_000_000) else {
            let _ = self.inner.invalidate(&self.track_id);
            bail!("HL DMS wall_ms overflow");
        };
        let deadline_us =
            match self
                .inner
                .begin_renewal(&self.track_id, wall_ns, sent_mono, today_utc_day)
            {
                Ok(us) => us,
                Err(err) => {
                    let _ = self.inner.invalidate(&self.track_id);
                    return Err(err);
                }
            };
        let deadline_ms = deadline_us / 1_000;
        let lead_ms = deadline_ms.saturating_sub(sent_wall_ms);
        if let Err(err) = validate_hl_lead_time_ms(lead_ms) {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err);
        }
        if self
            .last_deadline_ms
            .is_some_and(|prev| deadline_ms <= prev)
        {
            let _ = self.inner.invalidate(&self.track_id);
            bail!(
                "HL DMS deadline did not advance monotonically ({deadline_ms} <= {:?})",
                self.last_deadline_ms
            );
        }

        if let Err(err) = client.schedule_cancel(Some(deadline_ms)).await {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err.context("Hyperliquid scheduleCancel renewal failed"));
        }

        let (confirm_wall_ms, confirm_mono) = match sample_post_rpc_clock() {
            Ok(pair) => pair,
            Err(err) => {
                let _ = self.inner.invalidate(&self.track_id);
                return Err(err);
            }
        };
        if confirm_mono < sent_mono || confirm_wall_ms < sent_wall_ms {
            let _ = self.inner.invalidate(&self.track_id);
            bail!("HL DMS clock rolled back during scheduleCancel RTT");
        }
        let rtt = confirm_mono.duration_since(sent_mono);
        let rtt_ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX);
        let wall_delta_ms = confirm_wall_ms.saturating_sub(sent_wall_ms);
        let max_step_ms = u64::try_from(self.policy.max_clock_step.as_millis()).unwrap_or(u64::MAX);
        if wall_delta_ms.abs_diff(rtt_ms) > max_step_ms {
            let _ = self.inner.invalidate(&self.track_id);
            bail!(
                "HL DMS wall/monotonic clock step {}ms exceeded max_clock_step {}ms",
                wall_delta_ms.abs_diff(rtt_ms),
                max_step_ms
            );
        }
        if !self
            .policy
            .lifetime
            .checked_sub(rtt)
            .is_some_and(|left| left > self.policy.stop_before_expiry)
        {
            let _ = self.inner.invalidate(&self.track_id);
            bail!("HL DMS renewal confirmed inside stop_before_expiry margin (rtt={rtt:?})");
        }
        if let Some(prev_deadline_ms) = self.armed_exchange_deadline_ms
            && confirm_wall_ms >= prev_deadline_ms
        {
            let _ = self.inner.invalidate(&self.track_id);
            bail!(
                "HL DMS prior lease ({prev_deadline_ms}ms) may have fired during renewal RTT \
                 (confirm_wall_ms={confirm_wall_ms}ms)"
            );
        }
        if let Err(err) = self.inner.confirm_renewal(&self.track_id, confirm_mono) {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err);
        }

        self.last_wall_ms = Some(confirm_wall_ms);
        self.last_mono = Some(confirm_mono);
        self.last_deadline_ms = Some(deadline_ms);
        self.armed_exchange_deadline_ms = Some(deadline_ms);
        self.current_utc_day = today_utc_day;
        Ok(deadline_ms)
    }

    /// Disarm Hyperliquid's `scheduleCancel` ONLY AFTER clean flat state has been verified.
    ///
    /// When `clean_flat_verified == false`, this method REFUSES to invoke
    /// `client.schedule_cancel(None)` and returns an explicit `Err`, leaving exchange-side
    /// DMS protection armed. Any RPC error during disarm fails closed via `invalidate()`.
    pub async fn disarm_after_clean_shutdown(
        &mut self,
        client: &impl HlScheduleCancelClient,
        clean_flat_verified: bool,
    ) -> Result<()> {
        if !clean_flat_verified {
            bail!(
                "refusing to disarm Hyperliquid scheduleCancel for track '{}': \
                 clean_flat_verified=false; leaving exchange-side DMS armed",
                self.track_id
            );
        }
        if let Err(err) = client.schedule_cancel(None).await {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err.context("Hyperliquid scheduleCancel(None) disarm RPC failed"));
        }
        if let Err(err) = self.inner.confirm_disarm(&self.track_id, None, "disarmed") {
            let _ = self.inner.invalidate(&self.track_id);
            return Err(err);
        }
        self.armed_exchange_deadline_ms = None;
        self.inner.verify_clean_shutdown()?;
        Ok(())
    }

    /// Record an observed exchange-side DMS fire (faults the track until reconciled).
    pub fn record_dms_fire(&mut self, today_utc_day: i32) -> Result<u32> {
        if today_utc_day < self.current_utc_day {
            let _ = self.inner.invalidate(&self.track_id);
            bail!(
                "HL DMS UTC day rolled backwards ({today_utc_day} < {})",
                self.current_utc_day
            );
        }
        self.armed_exchange_deadline_ms = None;
        self.current_utc_day = today_utc_day;
        self.inner.record_dms_fire(&self.track_id, today_utc_day)
    }

    /// Clear fault status after full open-order & position reconciliation completes.
    pub fn mark_reconciled(&mut self) -> Result<()> {
        self.armed_exchange_deadline_ms = None;
        self.inner.mark_reconciled(&self.track_id)
    }

    pub fn invalidate(&mut self) -> Result<()> {
        self.inner.invalidate(&self.track_id)
    }

    #[must_use]
    pub fn allows_new_exposure(&self, now_mono: Instant, today_utc_day: i32) -> bool {
        if self.last_mono.is_some_and(|prev| now_mono < prev) {
            return false;
        }
        self.inner
            .allows_new_exposure(&self.track_id, now_mono, today_utc_day)
    }

    #[must_use]
    pub fn needs_renewal(&self, now_mono: Instant) -> bool {
        self.inner.needs_renewal(&self.track_id, now_mono)
    }

    #[must_use]
    pub fn status(&self, now_mono: Instant, today_utc_day: i32) -> DmsTrackStatus {
        self.inner
            .status(&self.track_id, now_mono, today_utc_day)
            .unwrap_or(DmsTrackStatus::RequiresReconciliation)
    }

    #[must_use]
    pub fn remaining_daily_fires(&self, today_utc_day: i32) -> u32 {
        self.inner
            .remaining_daily_fires(&self.track_id, today_utc_day)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn last_deadline_ms(&self) -> Option<u64> {
        self.last_deadline_ms
    }

    fn check_clock_progress(
        &self,
        now_wall_ms: u64,
        now_mono: Instant,
        today_utc_day: i32,
    ) -> Result<()> {
        ensure!(now_wall_ms > 0, "HL DMS wall_ms must be non-zero");
        ensure!(
            today_utc_day >= self.current_utc_day,
            "HL DMS UTC day rolled backwards ({today_utc_day} < {})",
            self.current_utc_day
        );
        ensure!(
            self.last_wall_ms.is_none_or(|prev| now_wall_ms >= prev),
            "HL DMS wall clock rolled backwards ({now_wall_ms} < {:?})",
            self.last_wall_ms
        );
        ensure!(
            self.last_mono.is_none_or(|prev| now_mono >= prev),
            "HL DMS monotonic clock rolled backwards"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "dms_tests.rs"]
mod tests;
