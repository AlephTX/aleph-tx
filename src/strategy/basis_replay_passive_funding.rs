use super::*;
use std::ops::Bound::{Excluded, Included};

/// The local inventory ledger cannot yet price an ALO fill whose exchange and observation
/// times fall on opposite sides of a funding settlement. Keep those results out of scoring.
#[derive(Debug, Clone, Default)]
pub(super) struct PassiveFundingTiming {
    schedule: Vec<(u64, u64)>,
    funding_boundaries: BTreeSet<u64>,
    delayed_fills: Vec<(u64, u64)>,
}

impl PassiveFundingTiming {
    pub(super) fn observe_schedule(&mut self, now_ms: u64, next_ms: u64) {
        if self
            .schedule
            .last()
            .is_none_or(|&(_, next)| next != next_ms)
        {
            self.schedule.push((now_ms, next_ms));
            self.funding_boundaries.insert(next_ms);
        }
    }
}

impl FundingTimelineTracker {
    pub(in crate::strategy::basis_replay) fn observe_passive_fill(
        &mut self,
        venue_ms: u64,
        observed_ms: u64,
    ) {
        if venue_ms < observed_ms
            && let Some(passive) = &mut self.passive_funding
        {
            passive.delayed_fills.push((venue_ms, observed_ms));
        }
    }

    pub(super) fn unverified_count(&self) -> u64 {
        let Some(passive) = self
            .passive_funding
            .as_ref()
            .filter(|p| !p.delayed_fills.is_empty())
        else {
            return self.unverified_slot_estimates.len() as u64;
        };
        let mut slots: BTreeSet<_> = self.unverified_slot_estimates.keys().copied().collect();
        let mut missing_schedule = false;
        for &(venue_ms, observed_ms) in &passive.delayed_fills {
            let interval = (Excluded(venue_ms), Included(observed_ms));
            slots.extend(passive.funding_boundaries.range(interval).copied());
            slots.extend(self.seen_authoritative_primary_ms.range(interval).copied());
            let before = passive
                .schedule
                .partition_point(|&(seen, _)| seen <= venue_ms);
            let schedule_covers_interval =
                before > 0 && passive.schedule[before - 1].1 > observed_ms;
            missing_schedule |= !schedule_covers_interval;
        }
        (slots.len() as u64).max(u64::from(missing_schedule))
    }
}
