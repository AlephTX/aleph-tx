use super::*;

#[derive(Debug, Default)]
pub(super) struct LegSlots {
    held_positions: BTreeMap<u64, Decimal>,
    last_settled_ms: u64,
}

enum FundingEvent<'a> {
    Price(&'a FundingSettlement),
    Witness(&'a WitnessedSettlement),
}

impl FundingEvent<'_> {
    fn at_ms(&self) -> u64 {
        match self {
            Self::Price(event) => event.at_ms,
            Self::Witness(event) => event.at_ms,
        }
    }

    fn visible_and_valid(
        &self,
        schedule: FundingSchedule,
        guard: u64,
        prev: u64,
        now: u64,
    ) -> bool {
        match self {
            Self::Price(event) => event.at_ms > prev && event.at_ms <= now && event.valid(schedule),
            Self::Witness(event) => event.observable_at_ms() <= now && event.valid(schedule, guard),
        }
    }
}

impl Ledger {
    pub(super) fn book_funding(
        &mut self,
        frame: &Frame,
        prev: u64,
        terms: &[MarketTerms; 2],
        guard_ms: u64,
    ) -> Result<()> {
        for (i, leg) in frame.legs.iter().enumerate() {
            let schedule = terms[i].funding;
            let now = frame.now_ms;
            let slots = &mut self.funding_slots[i];
            let position = self.positions[i];
            if !position.is_zero() {
                // No fills occur between frames. At the current frame, funding is
                // observed before order execution. Retain the economic slot owner.
                let (first, count) = schedule
                    .window(prev, now)
                    .context("funding schedule overflow")?;
                ensure!(
                    count <= MAX_FUNDING_POINTS as u64,
                    "too many held funding slots"
                );
                for n in 0..count {
                    slots
                        .held_positions
                        .insert(first + n * schedule.interval_ms, position);
                }
            }
            ensure!(
                leg.settled.len() + leg.witnessed_settlements.len() <= MAX_FUNDING_POINTS
                    && leg.settled.windows(2).all(|w| w[0].at_ms < w[1].at_ms)
                    && leg
                        .witnessed_settlements
                        .windows(2)
                        .all(|w| w[0].at_ms < w[1].at_ms),
                "invalid funding event count or order"
            );
            let mut events: Vec<_> = leg
                .settled
                .iter()
                .map(FundingEvent::Price)
                .chain(leg.witnessed_settlements.iter().map(FundingEvent::Witness))
                .collect();
            events.sort_unstable_by_key(FundingEvent::at_ms);
            for event in events {
                let at = event.at_ms();
                ensure!(
                    at > slots.last_settled_ms
                        && event.visible_and_valid(schedule, guard_ms, prev, now),
                    "invalid realized funding event for {}",
                    terms[i].venue
                );
                slots.last_settled_ms = at;
                let Some(position) = slots.held_positions.remove(&at) else {
                    continue;
                };
                let (low, high) = match event {
                    FundingEvent::Price(event) => {
                        let cash = -position * event.oracle_price * event.rate;
                        (cash, cash)
                    }
                    FundingEvent::Witness(event) => {
                        self.witnessed_funding_payments += 1;
                        event.cash_bounds(position)
                    }
                };
                self.cash += low;
                self.funding += low;
                self.funding_upper += high;
            }
            if let Some((&at, _)) = slots.held_positions.first_key_value() {
                ensure!(
                    now < at.saturating_add(guard_ms),
                    "missing realized funding on {} at {at}",
                    terms[i].venue
                );
            }
        }
        Ok(())
    }

    pub(super) fn check_unobserved_funding_until(
        &self,
        prev: u64,
        cutoff: u64,
        terms: &[MarketTerms; 2],
    ) -> Result<()> {
        for (position, leg) in self.positions.iter().zip(terms) {
            if !position.is_zero() {
                let (at, count) = leg
                    .funding
                    .window(prev, cutoff)
                    .context("funding schedule overflow")?;
                ensure!(
                    count == 0,
                    "missing realized funding on {} at {at} before cutoff",
                    leg.venue
                );
            }
        }
        Ok(())
    }

    pub(super) fn has_pending_funding(&self) -> bool {
        self.funding_slots
            .iter()
            .any(|s| !s.held_positions.is_empty())
    }

    pub(super) fn require_resolved_funding(&self, terms: &[MarketTerms; 2]) -> Result<()> {
        for (slots, leg) in self.funding_slots.iter().zip(terms) {
            if let Some((&at, _)) = slots.held_positions.first_key_value() {
                anyhow::bail!(
                    "missing realized funding on {} at {at} at end of replay",
                    leg.venue
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario() -> PaperScenario {
        serde_json::from_str(include_str!(
            "../../../../examples/crypto_funding_paper.json"
        ))
        .unwrap()
    }

    fn funding_frames(scenario: &PaperScenario) -> (Frame, Frame) {
        let mut slot = scenario.frames[7].clone();
        let payment = slot.legs[1].settled.pop().unwrap();
        let mut evidence = slot.clone();
        evidence.legs[0].settled.clear();
        evidence.now_ms = payment.at_ms + 28;
        evidence.legs[1]
            .witnessed_settlements
            .push(WitnessedSettlement {
                at_ms: payment.at_ms,
                exchange_time_ms: evidence.now_ms,
                available_at_ms: None,
                rate: payment.rate,
                long_cash_low_per_base: Decimal::from(-3),
                long_cash_high_per_base: Decimal::from(-2),
            });
        (slot, evidence)
    }

    #[test]
    fn late_witness_books_only_the_position_held_at_the_nominal_slot_once() {
        let scenario = scenario();
        let terms = &scenario.pair.legs;
        let (slot, evidence) = funding_frames(&scenario);
        for quantity in [-2, 0, 2] {
            let mut ledger = Ledger::default();
            ledger.positions[1] = Decimal::from(quantity);
            ledger
                .book_funding(&slot, slot.now_ms - 1, terms, 100)
                .unwrap();
            assert_eq!(ledger.cash, Decimal::ZERO);
            assert_eq!(ledger.witnessed_funding_payments, 0);
            assert_eq!(
                ledger.require_resolved_funding(terms).is_err(),
                quantity != 0
            );
            ledger.positions[1] = Decimal::from(7);
            ledger
                .book_funding(&evidence, slot.now_ms, terms, 100)
                .unwrap();
            let a = Decimal::from(-3 * quantity);
            let b = Decimal::from(-2 * quantity);
            assert_eq!(
                (ledger.cash, ledger.funding, ledger.funding_upper),
                (a.min(b), a.min(b), a.max(b))
            );
            assert_eq!(
                ledger.witnessed_funding_payments,
                usize::from(quantity != 0)
            );
            assert!(ledger.require_resolved_funding(terms).is_ok());
            let mut duplicate = evidence.clone();
            duplicate.now_ms += 1;
            assert!(
                ledger
                    .book_funding(&duplicate, evidence.now_ms, terms, 100)
                    .is_err()
            );
        }
    }

    #[test]
    fn terminal_boundary_can_settle_cash_without_filling_an_order_after_cutoff() {
        let mut scenario = scenario();
        let (slot, evidence) = funding_frames(&scenario);
        scenario.frames.truncate(7);
        scenario.frames.push(slot.clone());
        scenario.frames.push(evidence.clone());
        scenario.trade_until_ms = Some(slot.now_ms - 100);
        scenario.drain_until_ms = Some(evidence.now_ms);
        scenario.funding_guard_ms = 100;
        let result = run_paper(&scenario, &VenueRegistry::default()).unwrap();
        assert_eq!(result.witnessed_funding_payments, 1);
        let drain = result.terminal_drain.unwrap();
        assert_eq!(drain.last_execution_frame_ms, Some(slot.now_ms));
        assert!(!drain.complete);
        scenario.drain_until_ms = Some(evidence.now_ms - 1);
        assert!(
            run_paper(&scenario, &VenueRegistry::default())
                .unwrap_err()
                .to_string()
                .contains("missing realized funding")
        );
    }

    #[test]
    fn post_deadline_marker_does_not_waive_held_slots_in_the_last_frame_gap() {
        let mut scenario = scenario();
        let (slot, evidence) = funding_frames(&scenario);
        scenario.frames.truncate(7);
        scenario.frames.push(evidence);
        scenario.trade_until_ms = Some(slot.now_ms - 100);
        scenario.drain_until_ms = Some(slot.now_ms + 1);
        let error = run_paper(&scenario, &VenueRegistry::default()).unwrap_err();
        assert!(error.to_string().contains("missing realized funding"));
    }

    #[test]
    fn held_slot_rejects_future_cash_and_expires_at_the_inclusive_guard() {
        let scenario = scenario();
        let terms = &scenario.pair.legs;
        let (slot, mut evidence) = funding_frames(&scenario);
        let prev = slot.now_ms - 1;
        let mut before_publication = slot.clone();
        before_publication.legs[1].witnessed_settlements =
            evidence.legs[1].witnessed_settlements.clone();
        assert!(
            Ledger::default()
                .book_funding(&before_publication, prev, terms, 100)
                .is_err()
        );

        let mut pending = Ledger::default();
        pending.positions[1] = Decimal::ONE;
        pending.book_funding(&slot, prev, terms, 100).unwrap();
        evidence.legs[1].witnessed_settlements.clear();
        evidence.now_ms = slot.now_ms + 100;
        assert!(
            pending
                .book_funding(&evidence, slot.now_ms, terms, 100)
                .is_err()
        );
    }
}
