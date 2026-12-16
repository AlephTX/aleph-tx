use super::{BasisCoreConfig, BasisCoreEngine, NormalizedLegBook};
use rust_decimal::Decimal;

impl BasisCoreConfig {
    /// Validate hedge-leg price/size/receipt/source freshness using the exact predicates from
    /// [`BasisCoreConfig::book_problem`] so open-position valuation rejects stale/invalid books
    /// independently of primary-leg or cross-stablecoin FX outages.
    pub fn hedge_book_problem(
        &self,
        now_ms: u64,
        hedge: &NormalizedLegBook,
    ) -> Option<&'static str> {
        if now_ms == 0 {
            return Some("invalid_eval_time");
        }
        if hedge.bid_px <= Decimal::ZERO
            || hedge.ask_px <= hedge.bid_px
            || hedge.bid_sz <= Decimal::ZERO
            || hedge.ask_sz <= Decimal::ZERO
        {
            return Some("invalid_hedge_book");
        }
        if hedge.receipt_ms == 0 || hedge.receipt_ms > now_ms {
            return Some("invalid_hedge_receipt_time");
        }
        if now_ms.saturating_sub(hedge.receipt_ms) > self.max_hedge_book_age_ms {
            return Some("stale_hedge_book");
        }
        let skew = self.max_venue_clock_skew_ms;
        if hedge.source_ms == 0 || hedge.source_ms > now_ms.saturating_add(skew) {
            return Some("invalid_hedge_source_time");
        }
        if now_ms.saturating_sub(hedge.source_ms) > self.max_hedge_book_age_ms.saturating_add(skew)
        {
            return Some("stale_hedge_source_book");
        }
        None
    }
}

impl BasisCoreEngine {
    pub(super) fn check_entry_persistence(
        &mut self,
        now_ms: u64,
        direction: i8,
        persist_ms: u64,
        block_reason: Option<&'static str>,
    ) -> Result<(), &'static str> {
        if let Some(reason) = block_reason {
            return Err(reason);
        }
        if persist_ms == 0 {
            return Ok(());
        }
        if self.armed_dir != Some(direction) {
            if self.armed_dir.is_some() {
                self.counters.persist_reset_count += 1;
            }
            self.armed_dir = Some(direction);
            self.armed_since_ms = now_ms;
            return Err("persistence_arming");
        }
        if now_ms.saturating_sub(self.armed_since_ms) < persist_ms {
            return Err("persistence_waiting");
        }
        Ok(())
    }
}
