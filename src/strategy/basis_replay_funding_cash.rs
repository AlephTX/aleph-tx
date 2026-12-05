use super::*;

impl LegSettledFunding {
    fn lower_and_width(&self, inventory: Decimal) -> (f64, f64) {
        let (low, high) = if let Some(witness) = self.witness {
            witness.cash_bounds(inventory)
        } else {
            let exact = -inventory * self.oracle_price * self.rate;
            (exact, exact)
        };
        let cash = low.to_f64().expect("decimal fits in f64");
        (cash, high.to_f64().expect("decimal fits in f64") - cash)
    }
}

impl FundingTimelineTracker {
    pub(super) fn settle_leg_for_side(
        &mut self,
        is_primary: bool,
        inventory: Decimal,
        settlement: &LegSettledFunding,
    ) {
        let seen = if is_primary {
            &mut self.settled_primary_ms
        } else {
            &mut self.settled_hedge_ms
        };
        if seen.insert(settlement.at_ms) && !inventory.is_zero() {
            self.apply_settlement_change(is_primary, Decimal::ZERO, inventory, settlement);
        }
    }

    pub(super) fn apply_settlement_change(
        &mut self,
        is_primary: bool,
        previous: Decimal,
        inventory: Decimal,
        settlement: &LegSettledFunding,
    ) {
        let (old_cash, old_width) = settlement.lower_and_width(previous);
        let (cash, width) = settlement.lower_and_width(inventory);
        if let Some(by_slot) = &mut self.episode_cash_by_slot {
            by_slot.insert((settlement.at_ms, is_primary), cash);
        }
        self.funding_range_width_usd += width - old_width;
        let (realized, leg_events, currency, basis) = if is_primary {
            (
                &mut self.primary_leg_realized_funding_usd,
                &mut self.primary_settlement_events,
                &mut self.primary_settlement_currency,
                &mut self.primary_pricing_basis,
            )
        } else {
            (
                &mut self.hedge_leg_realized_funding_usd,
                &mut self.hedge_settlement_events,
                &mut self.hedge_settlement_currency,
                &mut self.hedge_pricing_basis,
            )
        };
        *realized += cash - old_cash;
        *leg_events += u64::from(!inventory.is_zero());
        *leg_events -= u64::from(!previous.is_zero());
        if *leg_events == 0 {
            *currency = "UNKNOWN".to_owned();
            basis.clear();
        } else if previous.is_zero() && !inventory.is_zero() {
            if !settlement.settlement_currency.is_empty()
                && !settlement
                    .settlement_currency
                    .eq_ignore_ascii_case("UNKNOWN")
            {
                *currency = settlement.settlement_currency.clone();
            }
            if !settlement.pricing_basis.is_empty() {
                *basis = settlement.pricing_basis.clone();
            }
        }
        self.settlement_events = self.primary_settlement_events + self.hedge_settlement_events;
    }
}
