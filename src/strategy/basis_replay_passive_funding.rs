use super::*;
use std::ops::Bound::{Excluded, Included};

/// Correct the primary settlement inventory without changing the locally visible inventory path.
#[derive(Debug, Clone, Default)]
pub(super) struct PassiveFundingTiming {
    schedule: Vec<(u64, u64)>,
    funding_boundaries: BTreeSet<u64>,
    delayed_fills: Vec<DelayedFill>,
    slots: BTreeMap<u64, PrimarySlot>,
}

#[derive(Debug, Clone, Copy)]
struct DelayedFill {
    venue_ms: u64,
    observed_ms: u64,
    signed_qty: Decimal,
}

#[derive(Debug, Clone)]
struct PrimarySlot {
    inventory: Decimal,
    evidence: PrimaryEvidence,
}

#[derive(Debug, Clone)]
enum PrimaryEvidence {
    Forecast { cash_per_base: f64 },
    Settled(LegSettledFunding),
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

    fn schedule_covers(&self, fill: &DelayedFill) -> bool {
        let before = self
            .schedule
            .partition_point(|&(seen, _)| seen <= fill.venue_ms);
        if before == 0 {
            return false;
        }
        let mut covered_until = self.schedule[before - 1].1;
        for &(seen, next) in &self.schedule[before..] {
            if seen > fill.observed_ms {
                break;
            }
            if seen > covered_until {
                return false;
            }
            covered_until = next;
        }
        covered_until >= fill.observed_ms
    }
}

impl FundingTimelineTracker {
    pub(in crate::strategy::basis_replay) fn observe_passive_fill(
        &mut self,
        venue_ms: u64,
        observed_ms: u64,
        signed_qty: Decimal,
    ) {
        let Some(passive) = self
            .passive_funding
            .as_mut()
            .filter(|_| venue_ms < observed_ms)
        else {
            return;
        };
        passive.delayed_fills.push(DelayedFill {
            venue_ms,
            observed_ms,
            signed_qty,
        });
        // Pre-action inventory omits a fill observed on the settlement frame itself.
        let mut booked_changes = Vec::new();
        for (&at_ms, slot) in passive
            .slots
            .range_mut((Excluded(venue_ms), Included(observed_ms)))
        {
            let previous = slot.inventory;
            slot.inventory += signed_qty;
            match &slot.evidence {
                PrimaryEvidence::Settled(settlement) => {
                    booked_changes.push((previous, slot.inventory, settlement.clone()));
                }
                PrimaryEvidence::Forecast { cash_per_base } => {
                    let estimates = self.unverified_slot_estimates.entry(at_ms).or_default();
                    estimates.0 = (!slot.inventory.is_zero()).then(|| {
                        slot.inventory.to_f64().expect("decimal fits in f64") * cash_per_base
                    });
                    if estimates.0.is_none() && estimates.1.is_none() {
                        self.unverified_slot_estimates.remove(&at_ms);
                    }
                }
            }
        }
        for (previous, inventory, settlement) in booked_changes {
            self.apply_settlement_change(true, previous, inventory, &settlement);
        }
    }

    pub(super) fn delayed_primary_delta_at(&self, at_ms: u64) -> Decimal {
        self.passive_funding
            .as_ref()
            .map_or(Decimal::ZERO, |passive| {
                passive
                    .delayed_fills
                    .iter()
                    .rev()
                    .take_while(|fill| fill.observed_ms >= at_ms)
                    .filter(|fill| fill.venue_ms < at_ms)
                    .map(|fill| fill.signed_qty)
                    .sum()
            })
    }

    pub(super) fn remember_primary_forecast(
        &mut self,
        at_ms: u64,
        inventory: Decimal,
        cash_per_base: f64,
    ) {
        if let Some(passive) = &mut self.passive_funding {
            passive.slots.entry(at_ms).or_insert(PrimarySlot {
                inventory,
                evidence: PrimaryEvidence::Forecast { cash_per_base },
            });
        }
    }

    pub(super) fn settle_primary(&mut self, inventory: Decimal, settlement: &LegSettledFunding) {
        if let Some(passive) = &mut self.passive_funding
            && !self.settled_primary_ms.contains(&settlement.at_ms)
        {
            passive.slots.insert(
                settlement.at_ms,
                PrimarySlot {
                    inventory,
                    evidence: PrimaryEvidence::Settled(settlement.clone()),
                },
            );
        }
        self.settle_leg_for_side(true, inventory, settlement);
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
        for fill in &passive.delayed_fills {
            let interval = (Excluded(fill.venue_ms), Included(fill.observed_ms));
            for &at_ms in passive.funding_boundaries.range(interval) {
                if !self.seen_authoritative_primary_ms.contains(&at_ms)
                    && !slots.contains(&at_ms)
                    && !self
                        .inv_at_settlement(at_ms, Decimal::ZERO, Decimal::ZERO)
                        .0
                        .is_zero()
                {
                    slots.insert(at_ms);
                }
            }
            missing_schedule |= !passive.schedule_covers(fill);
        }
        (slots.len() as u64).max(u64::from(missing_schedule))
    }

    #[cfg(feature = "research-replay")]
    pub(super) fn has_passive_clock_gap(&self) -> bool {
        self.passive_funding.as_ref().is_some_and(|passive| {
            passive
                .delayed_fills
                .iter()
                .any(|fill| !passive.schedule_covers(fill))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::relative_value::WitnessedSettlement;

    const SLOT: u64 = 1_000;

    fn tracker() -> FundingTimelineTracker {
        FundingTimelineTracker::new(Some(Track02ExtensionsConfig {
            leg1_passive_wait_ms: 500,
            ..Default::default()
        }))
    }

    fn clock(next_settlement_ms: u64, rate_bps: f64) -> FundingClockSample {
        FundingClockSample {
            next_settlement_ms,
            primary_funding_bps_per_period: rate_bps,
            hedge_funding_bps_per_period: rate_bps,
            ..Default::default()
        }
    }

    fn witness() -> LegSettledFunding {
        let rate = Decimal::new(1, 4);
        LegSettledFunding {
            at_ms: SLOT,
            rate,
            oracle_price: Decimal::from(100),
            settlement_currency: "USDC".into(),
            pricing_basis: "public_ledger".into(),
            witness: Some(WitnessedSettlement {
                at_ms: SLOT,
                exchange_time_ms: SLOT,
                available_at_ms: None,
                rate,
                long_cash_low_per_base: Decimal::new(-3, 2),
                long_cash_high_per_base: Decimal::new(-1, 2),
            }),
        }
    }

    #[test]
    fn revalues_full_bounds_on_sign_flip_and_removes_flat_slot_event() {
        let mut trk = tracker();
        let one = Decimal::ONE;
        let zero = Decimal::ZERO;
        trk.on_frame_pre_action(
            900,
            Some(clock(SLOT, 1.0)),
            &Default::default(),
            zero,
            zero,
            100.0,
            100.0,
        );
        trk.on_frame_post_action(950, one, zero);
        let evidence = [vec![witness()], vec![]];
        trk.on_frame_pre_action(
            SLOT,
            Some(clock(2_000, 1.0)),
            &evidence,
            one,
            zero,
            100.0,
            100.0,
        );
        assert!((trk.realized_funding_net_usd() + 0.03).abs() < 1e-12);
        // A fill observed during this frame is excluded from the local pre-action snapshot.
        trk.observe_passive_fill(990, SLOT, -Decimal::TWO);
        trk.on_frame_post_action(SLOT, -one, zero);
        let short = trk.finalize(0.0).unwrap();
        assert_eq!(short.primary_settlement_events, 1);
        assert_eq!(short.unverified_settlement_slots, 0);
        assert!((short.realized_funding_net_usd - 0.01).abs() < 1e-12);
        assert!((short.realized_funding_net_upper_usd.unwrap() - 0.03).abs() < 1e-12);
        // The venue fill at the boundary has no effect on strictly pre-action settlement.
        trk.observe_passive_fill(SLOT, 1_010, one);
        assert!((trk.realized_funding_net_usd() - 0.01).abs() < 1e-12);
        trk.on_frame_post_action(1_010, zero, zero);
        trk.observe_passive_fill(995, 1_020, one);
        trk.on_frame_post_action(1_020, one, zero);
        trk.on_frame_pre_action(
            1_030,
            Some(clock(2_000, 1.0)),
            &evidence,
            one,
            zero,
            100.0,
            100.0,
        );
        assert_eq!(trk.primary_settlement_events, 0);
        assert_eq!(trk.settlement_events, 0);
        assert_eq!(trk.primary_settlement_currency, "UNKNOWN");
        assert!(trk.primary_pricing_basis.is_empty());
        assert!(trk.funding_range_width_usd.abs() < 1e-12);
        assert!(trk.realized_funding_net_usd().abs() < 1e-12);
        assert!(trk.evidence_complete());
    }

    #[test]
    fn late_fill_reuses_boundary_forecast_and_leaves_hedge_estimate_intact() {
        let mut trk = tracker();
        let one = Decimal::ONE;
        let zero = Decimal::ZERO;
        let no_witness = [vec![], vec![]];
        trk.on_frame_pre_action(
            900,
            Some(clock(SLOT, 1.0)),
            &no_witness,
            zero,
            zero,
            100.0,
            100.0,
        );
        trk.on_frame_post_action(950, zero, -one);
        trk.on_frame_pre_action(
            SLOT,
            Some(clock(2_000, 9.0)),
            &no_witness,
            zero,
            -one,
            100.0,
            200.0,
        );
        trk.observe_passive_fill(980, 1_010, one);
        let with_late_fill = trk.finalize(0.0).unwrap();
        assert_eq!(with_late_fill.unverified_settlement_slots, 1);
        assert!((with_late_fill.unverified_forecast_funding_estimate_usd - 0.01).abs() < 1e-12);
        assert_eq!(with_late_fill.realized_funding_net_usd, 0.0);
        trk.observe_passive_fill(990, 1_020, -one);
        let hedge_only = trk.finalize(0.0).unwrap();
        assert_eq!(hedge_only.unverified_settlement_slots, 1);
        assert!((hedge_only.unverified_forecast_funding_estimate_usd - 0.02).abs() < 1e-12);
        assert!(!trk.evidence_complete());
    }

    #[test]
    fn witness_prices_a_hidden_position_but_does_not_prove_a_clock_gap() {
        for (next_clock_seen, complete) in [(SLOT, true), (SLOT + 1, false)] {
            let mut trk = tracker();
            let zero = Decimal::ZERO;
            trk.on_frame_pre_action(
                900,
                Some(clock(SLOT, 1.0)),
                &Default::default(),
                zero,
                zero,
                100.0,
                100.0,
            );
            trk.on_frame_pre_action(
                SLOT,
                (next_clock_seen == SLOT).then(|| clock(2_000, 1.0)),
                &[vec![witness()], vec![]],
                zero,
                zero,
                100.0,
                100.0,
            );
            if next_clock_seen > SLOT {
                trk.on_frame_pre_action(
                    next_clock_seen,
                    Some(clock(2_000, 1.0)),
                    &Default::default(),
                    zero,
                    zero,
                    100.0,
                    100.0,
                );
            }
            trk.observe_passive_fill(990, 1_100, Decimal::ONE);
            trk.on_frame_post_action(1_100, Decimal::ONE, zero);
            assert!((trk.realized_funding_net_usd() + 0.03).abs() < 1e-12);
            assert_eq!(trk.evidence_complete(), complete);
        }
    }
}
