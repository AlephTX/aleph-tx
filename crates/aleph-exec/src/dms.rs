//! Subaccount-isolated DMS (`CancelLease`) supervisor.

use aleph_domain::{CancelLeasePolicy, VenueId};
use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Arcus hard platform limit of automatic DMS triggers per UTC day per subaccount.
pub const ARCUS_MAX_DAILY_DMS_FIRES_HARD: u32 = 10;
/// Conservative circuit-breaker default before hitting the hard venue limit.
pub const DEFAULT_MAX_DAILY_DMS_FIRES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelLeasePreset {
    HighSafety,
    BudgetSaver,
}

impl CancelLeasePreset {
    pub const fn policy(self) -> CancelLeasePolicy {
        match self {
            Self::HighSafety => CancelLeasePolicy::high_safety(),
            Self::BudgetSaver => CancelLeasePolicy::budget_saver(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TrackLeaseRegistration {
    pub track_id: String,
    pub venue_id: VenueId,
    pub account_index: u8,
    pub market_id: Option<u16>,
    pub policy: CancelLeasePolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmsTrackStatus {
    Unarmed,
    PendingRenewal,
    Armed,
    RequiresReconciliation,
    CleanlyDisarmed,
    DailyFireLimitReached,
}

#[derive(Debug, Clone)]
struct TrackLeaseEntry {
    venue_id: VenueId,
    account_index: u8,
    market_id: Option<u16>,
    policy: CancelLeasePolicy,
    pending_expires: Option<Instant>,
    pending_refresh_at: Option<Instant>,
    confirmed_observed_at: Option<Instant>,
    confirmed_expires: Option<Instant>,
    confirmed_refresh_at: Option<Instant>,
    last_deadline_us: Option<u64>,
    ever_armed: bool,
    disarmed_confirmed: bool,
    faulted: bool,
    utc_day: i32,
    daily_fires: u32,
}

/// Supervises DMS leases across strategy tracks with subaccount isolation, clean-shutdown
/// disarm verification, and UTC daily fire-cap enforcement.
#[derive(Debug)]
pub struct CancelLeaseSupervisor {
    max_daily_fires: u32,
    tracks: BTreeMap<String, TrackLeaseEntry>,
}

impl Default for CancelLeaseSupervisor {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_DAILY_DMS_FIRES).expect("valid default max_daily_fires")
    }
}

impl CancelLeaseSupervisor {
    pub fn new(max_daily_fires: u32) -> Result<Self> {
        ensure!(
            (1..=ARCUS_MAX_DAILY_DMS_FIRES_HARD).contains(&max_daily_fires),
            "max_daily_fires must be in 1..={ARCUS_MAX_DAILY_DMS_FIRES_HARD}"
        );
        Ok(Self {
            max_daily_fires,
            tracks: BTreeMap::new(),
        })
    }

    pub fn register_track(
        &mut self,
        reg: TrackLeaseRegistration,
        today_utc_day: i32,
    ) -> Result<()> {
        reg.policy.validate()?;
        ensure!(
            !reg.track_id.trim().is_empty(),
            "track_id must be non-empty"
        );
        ensure!(
            !self.tracks.contains_key(&reg.track_id),
            "track '{}' is already registered",
            reg.track_id
        );
        for (existing_track, entry) in &self.tracks {
            if entry.venue_id == reg.venue_id && entry.account_index == reg.account_index {
                bail!(
                    "subaccount collision: track '{}' and '{}' both use venue {:?} account_index {}; \
                     each track must bind an isolated subaccount",
                    existing_track,
                    reg.track_id,
                    reg.venue_id,
                    reg.account_index
                );
            }
        }
        self.tracks.insert(
            reg.track_id,
            TrackLeaseEntry {
                venue_id: reg.venue_id,
                account_index: reg.account_index,
                market_id: reg.market_id,
                policy: reg.policy,
                pending_expires: None,
                pending_refresh_at: None,
                confirmed_observed_at: None,
                confirmed_expires: None,
                confirmed_refresh_at: None,
                last_deadline_us: None,
                ever_armed: false,
                disarmed_confirmed: false,
                faulted: false,
                utc_day: today_utc_day,
                daily_fires: 0,
            },
        );
        Ok(())
    }

    fn entry_mut(&mut self, track_id: &str) -> Result<&mut TrackLeaseEntry> {
        self.tracks
            .get_mut(track_id)
            .ok_or_else(|| anyhow::anyhow!("unknown DMS track '{track_id}'"))
    }

    fn rollover_day(entry: &mut TrackLeaseEntry, today_utc_day: i32) -> Result<()> {
        ensure!(
            today_utc_day >= entry.utc_day,
            "UTC day moved backwards ({} < {})",
            today_utc_day,
            entry.utc_day
        );
        if today_utc_day > entry.utc_day {
            entry.utc_day = today_utc_day;
            entry.daily_fires = 0;
        }
        Ok(())
    }

    pub fn begin_renewal(
        &mut self,
        track_id: &str,
        wall_ns: u64,
        now: Instant,
        today_utc_day: i32,
    ) -> Result<u64> {
        let max_daily_fires = self.max_daily_fires;
        let entry = self.entry_mut(track_id)?;
        Self::rollover_day(entry, today_utc_day)?;
        ensure!(
            entry.daily_fires < max_daily_fires,
            "DMS daily fire limit reached ({}/{}) for track '{track_id}'",
            entry.daily_fires,
            max_daily_fires
        );
        ensure!(
            !entry.faulted
                && entry.confirmed_expires.is_none_or(|exp| now < exp)
                && entry.pending_expires.is_none_or(|exp| now < exp),
            "DMS track '{track_id}' requires reconciliation before renewal"
        );
        ensure!(
            entry.pending_expires.is_none(),
            "DMS renewal already pending for '{track_id}'"
        );
        ensure!(wall_ns > 0, "missing wall_ns for DMS renewal");
        let lifetime_us = u64::try_from(entry.policy.lifetime.as_micros())?;
        let deadline_us = (wall_ns / 1_000)
            .checked_add(lifetime_us)
            .ok_or_else(|| anyhow::anyhow!("DMS deadline overflow"))?;
        ensure!(
            entry.last_deadline_us.is_none_or(|last| deadline_us > last),
            "DMS deadline must advance monotonically"
        );
        entry.last_deadline_us = Some(deadline_us);
        entry.pending_expires = Some(now + entry.policy.lifetime);
        entry.pending_refresh_at = Some(now + entry.policy.refresh_after);
        entry.ever_armed = true;
        entry.disarmed_confirmed = false;
        Ok(deadline_us)
    }

    pub fn confirm_renewal(&mut self, track_id: &str, now: Instant) -> Result<()> {
        let entry = self.entry_mut(track_id)?;
        ensure!(!entry.faulted, "DMS track '{track_id}' is faulted");
        let expires = entry
            .pending_expires
            .take()
            .ok_or_else(|| anyhow::anyhow!("no pending DMS renewal for '{track_id}'"))?;
        let refresh_at = entry
            .pending_refresh_at
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing pending refresh_at for '{track_id}'"))?;
        if !expires
            .checked_duration_since(now)
            .is_some_and(|left| left > entry.policy.stop_before_expiry)
        {
            entry.faulted = true;
            entry.confirmed_expires = None;
            entry.confirmed_refresh_at = None;
            entry.confirmed_observed_at = None;
            bail!("DMS renewal confirmed inside stop_before_expiry safety margin");
        }
        entry.confirmed_observed_at = Some(now);
        entry.confirmed_expires = Some(expires);
        entry.confirmed_refresh_at = Some(refresh_at);
        entry.disarmed_confirmed = false;
        Ok(())
    }

    pub fn confirm_disarm(
        &mut self,
        track_id: &str,
        expected_market_id: Option<u16>,
        receipt_status: &str,
    ) -> Result<()> {
        let entry = self.entry_mut(track_id)?;
        ensure!(
            entry.market_id == expected_market_id,
            "DMS disarm market_id mismatch for '{track_id}'"
        );
        ensure!(
            receipt_status == "disarmed",
            "DMS disarm expected status 'disarmed', got '{receipt_status}'"
        );
        entry.pending_expires = None;
        entry.pending_refresh_at = None;
        entry.confirmed_expires = None;
        entry.confirmed_refresh_at = None;
        entry.confirmed_observed_at = None;
        entry.disarmed_confirmed = true;
        Ok(())
    }

    pub fn verify_clean_shutdown(&self) -> Result<()> {
        for (track_id, entry) in &self.tracks {
            if entry.ever_armed && !entry.disarmed_confirmed {
                bail!("DMS track '{track_id}' was armed and not cleanly disarmed before shutdown");
            }
        }
        Ok(())
    }

    pub fn record_dms_fire(&mut self, track_id: &str, today_utc_day: i32) -> Result<u32> {
        let entry = self.entry_mut(track_id)?;
        Self::rollover_day(entry, today_utc_day)?;
        entry.daily_fires = entry.daily_fires.saturating_add(1);
        entry.faulted = true;
        entry.confirmed_expires = None;
        entry.pending_expires = None;
        Ok(entry.daily_fires)
    }

    pub fn invalidate(&mut self, track_id: &str) -> Result<()> {
        let entry = self.entry_mut(track_id)?;
        entry.faulted = true;
        entry.confirmed_expires = None;
        entry.pending_expires = None;
        Ok(())
    }

    pub fn mark_reconciled(&mut self, track_id: &str) -> Result<()> {
        let entry = self.entry_mut(track_id)?;
        entry.faulted = false;
        entry.confirmed_expires = None;
        entry.confirmed_refresh_at = None;
        entry.confirmed_observed_at = None;
        entry.pending_expires = None;
        entry.pending_refresh_at = None;
        Ok(())
    }

    pub fn allows_new_exposure(&self, track_id: &str, now: Instant, today_utc_day: i32) -> bool {
        let Some(entry) = self.tracks.get(track_id) else {
            return false;
        };
        if entry.faulted || entry.disarmed_confirmed {
            return false;
        }
        let fires_today = if today_utc_day > entry.utc_day {
            0
        } else if today_utc_day < entry.utc_day {
            return false;
        } else {
            entry.daily_fires
        };
        if fires_today >= self.max_daily_fires {
            return false;
        }
        if entry.pending_expires.is_some() {
            return false;
        }
        matches!(
            (entry.confirmed_observed_at, entry.confirmed_expires),
            (Some(obs), Some(exp))
                if now >= obs
                    && exp
                        .checked_duration_since(now)
                        .is_some_and(|left| left > entry.policy.stop_before_expiry)
        )
    }

    pub fn status(
        &self,
        track_id: &str,
        now: Instant,
        today_utc_day: i32,
    ) -> Option<DmsTrackStatus> {
        let entry = self.tracks.get(track_id)?;
        if today_utc_day < entry.utc_day {
            return Some(DmsTrackStatus::RequiresReconciliation);
        }
        let fires_today = if today_utc_day > entry.utc_day {
            0
        } else {
            entry.daily_fires
        };
        if fires_today >= self.max_daily_fires {
            return Some(DmsTrackStatus::DailyFireLimitReached);
        }
        if entry.faulted
            || entry.confirmed_expires.is_some_and(|e| now >= e)
            || entry.pending_expires.is_some_and(|e| now >= e)
        {
            return Some(DmsTrackStatus::RequiresReconciliation);
        }
        if entry.disarmed_confirmed {
            return Some(DmsTrackStatus::CleanlyDisarmed);
        }
        if entry.pending_expires.is_some() {
            return Some(DmsTrackStatus::PendingRenewal);
        }
        if entry.confirmed_expires.is_some() {
            return Some(DmsTrackStatus::Armed);
        }
        Some(DmsTrackStatus::Unarmed)
    }

    pub fn needs_renewal(&self, track_id: &str, now: Instant) -> bool {
        let Some(entry) = self.tracks.get(track_id) else {
            return false;
        };
        if entry.faulted || entry.disarmed_confirmed || entry.pending_expires.is_some() {
            return false;
        }
        entry
            .confirmed_refresh_at
            .is_none_or(|refresh_at| now >= refresh_at)
    }

    pub fn remaining_daily_fires(&self, track_id: &str, today_utc_day: i32) -> Option<u32> {
        let entry = self.tracks.get(track_id)?;
        let fires_today = if today_utc_day > entry.utc_day {
            0
        } else {
            entry.daily_fires
        };
        Some(self.max_daily_fires.saturating_sub(fires_today))
    }

    pub fn policy_for(&self, track_id: &str) -> Option<(Duration, Duration, Duration)> {
        self.tracks.get(track_id).map(|e| {
            (
                e.policy.lifetime,
                e.policy.refresh_after,
                e.policy.stop_before_expiry,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subaccount_per_track_collision_is_rejected_and_presets_match_spec() {
        let mut sup = CancelLeaseSupervisor::default();
        sup.register_track(
            TrackLeaseRegistration {
                track_id: "turnover".into(),
                venue_id: VenueId::ARCUS,
                account_index: 0,
                market_id: None,
                policy: CancelLeasePreset::HighSafety.policy(),
            },
            739_900,
        )
        .unwrap();
        assert_eq!(
            sup.policy_for("turnover"),
            Some((
                Duration::from_secs(30),
                Duration::from_secs(10),
                Duration::from_secs(8)
            ))
        );

        assert!(
            sup.register_track(
                TrackLeaseRegistration {
                    track_id: "basis".into(),
                    venue_id: VenueId::ARCUS,
                    account_index: 0,
                    market_id: None,
                    policy: CancelLeasePreset::BudgetSaver.policy(),
                },
                739_900,
            )
            .is_err()
        );

        sup.register_track(
            TrackLeaseRegistration {
                track_id: "basis".into(),
                venue_id: VenueId::ARCUS,
                account_index: 1,
                market_id: None,
                policy: CancelLeasePreset::BudgetSaver.policy(),
            },
            739_900,
        )
        .unwrap();
        assert_eq!(
            sup.policy_for("basis"),
            Some((
                Duration::from_secs(60),
                Duration::from_secs(25),
                Duration::from_secs(15)
            ))
        );
    }

    #[test]
    fn clean_shutdown_disarm_and_utc_daily_fire_limit_are_enforced() {
        let mut sup = CancelLeaseSupervisor::new(3).unwrap();
        let today = 739_900;
        sup.register_track(
            TrackLeaseRegistration {
                track_id: "turnover".into(),
                venue_id: VenueId::ARCUS,
                account_index: 2,
                market_id: Some(15),
                policy: CancelLeasePolicy::high_safety(),
            },
            today,
        )
        .unwrap();

        let t0 = Instant::now();
        sup.begin_renewal("turnover", 1_800_000_000_000_000_000, t0, today)
            .unwrap();
        assert!(sup.verify_clean_shutdown().is_err());

        sup.confirm_renewal("turnover", t0).unwrap();
        assert!(sup.allows_new_exposure("turnover", t0, today));
        assert!(sup.verify_clean_shutdown().is_err());

        sup.confirm_disarm("turnover", Some(15), "disarmed")
            .unwrap();
        assert!(!sup.allows_new_exposure("turnover", t0, today));
        assert!(sup.verify_clean_shutdown().is_ok());

        for _ in 0..3 {
            sup.record_dms_fire("turnover", today).unwrap();
            sup.mark_reconciled("turnover").unwrap();
        }
        assert_eq!(sup.remaining_daily_fires("turnover", today), Some(0));
        assert_eq!(
            sup.status("turnover", t0, today),
            Some(DmsTrackStatus::DailyFireLimitReached)
        );
        assert!(
            sup.begin_renewal("turnover", 1_800_000_100_000_000_000, t0, today)
                .is_err()
        );

        assert_eq!(sup.remaining_daily_fires("turnover", today + 1), Some(3));
        assert!(
            sup.begin_renewal("turnover", 1_800_086_400_000_000_000, t0, today + 1)
                .is_ok()
        );
    }

    #[test]
    fn utc_day_rollback_requires_reconciliation_and_blocks_exposure() {
        let mut sup = CancelLeaseSupervisor::new(3).unwrap();
        let today = 739_900;
        sup.register_track(
            TrackLeaseRegistration {
                track_id: "turnover".into(),
                venue_id: VenueId::ARCUS,
                account_index: 3,
                market_id: Some(15),
                policy: CancelLeasePolicy::high_safety(),
            },
            today,
        )
        .unwrap();

        let t0 = Instant::now();
        sup.begin_renewal("turnover", 1_800_000_000_000_000_000, t0, today)
            .unwrap();
        sup.confirm_renewal("turnover", t0).unwrap();
        assert!(sup.allows_new_exposure("turnover", t0, today));
        assert_eq!(
            sup.status("turnover", t0, today),
            Some(DmsTrackStatus::Armed)
        );

        assert!(!sup.allows_new_exposure("turnover", t0, today - 1));
        assert_eq!(
            sup.status("turnover", t0, today - 1),
            Some(DmsTrackStatus::RequiresReconciliation)
        );
    }

    #[test]
    fn late_confirm_renewal_inside_stop_margin_faults_track_for_reconciliation() {
        let mut sup = CancelLeaseSupervisor::new(3).unwrap();
        let today = 739_900;
        let policy = CancelLeasePolicy::high_safety();
        sup.register_track(
            TrackLeaseRegistration {
                track_id: "arcus".into(),
                venue_id: VenueId::ARCUS,
                account_index: 0,
                market_id: Some(15),
                policy,
            },
            today,
        )
        .unwrap();

        let t0 = Instant::now();
        // Arm cleanly first so confirmed_expires is valid, then start a second renewal whose
        // confirmation arrives inside stop_before_expiry: track MUST fault, not remain Armed!
        sup.begin_renewal("arcus", 1_800_000_000_000_000_000, t0, today)
            .unwrap();
        sup.confirm_renewal("arcus", t0).unwrap();
        assert_eq!(sup.status("arcus", t0, today), Some(DmsTrackStatus::Armed));

        let t1 = t0 + Duration::from_secs(1);
        sup.begin_renewal("arcus", 1_800_000_001_000_000_000, t1, today)
            .unwrap();
        let inside_margin = t1 + policy.lifetime - policy.stop_before_expiry;
        assert!(sup.confirm_renewal("arcus", inside_margin).is_err());
        assert_eq!(
            sup.status("arcus", inside_margin, today),
            Some(DmsTrackStatus::RequiresReconciliation)
        );
        assert!(!sup.allows_new_exposure("arcus", inside_margin, today));
        assert!(
            sup.begin_renewal("arcus", 1_800_000_100_000_000_000, inside_margin, today)
                .is_err()
        );
    }
}
