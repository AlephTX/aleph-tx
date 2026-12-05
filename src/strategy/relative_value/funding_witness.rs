use super::{FundingSchedule, WitnessedSettlement, bounded};
use rust_decimal::Decimal;

impl WitnessedSettlement {
    pub(crate) fn observable_at_ms(&self) -> u64 {
        self.available_at_ms.unwrap_or(self.exchange_time_ms)
    }

    pub(crate) fn valid(&self, schedule: FundingSchedule, guard_ms: u64) -> bool {
        guard_ms > 0
            && self.at_ms > 0
            && schedule.matches(self.at_ms)
            && (self.at_ms..=self.at_ms.saturating_add(guard_ms)).contains(&self.exchange_time_ms)
            && self.observable_at_ms() >= self.exchange_time_ms
            && self.valid_cash_bounds()
    }

    pub(crate) fn valid_cash_bounds(&self) -> bool {
        let (low, high) = (self.long_cash_low_per_base, self.long_cash_high_per_base);
        self.rate.abs() <= Decimal::ONE
            && low <= high
            && bounded(low.abs())
            && bounded(high.abs())
            && match self.rate.cmp(&Decimal::ZERO) {
                std::cmp::Ordering::Greater => high <= Decimal::ZERO && low < Decimal::ZERO,
                std::cmp::Ordering::Less => low >= Decimal::ZERO && high > Decimal::ZERO,
                std::cmp::Ordering::Equal => low.is_zero() && high.is_zero(),
            }
    }

    pub(crate) fn cash_bounds(&self, position: Decimal) -> (Decimal, Decimal) {
        let a = position * self.long_cash_low_per_base;
        let b = position * self.long_cash_high_per_base;
        (a.min(b), a.max(b))
    }
}
