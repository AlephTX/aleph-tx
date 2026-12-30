use super::{
    EntropyLighterConfig, RuntimeEntropyMarketStatus, SequentialBasisEngine, SequentialLeg,
    SequentialOrderBudget, SequentialState,
};
use crate::order_budget::{BudgetPool, LighterTxType, OrderIntentClass};
use aleph_domain::VenueId;
use anyhow::{Result, bail};

impl EntropyLighterConfig {
    pub(super) fn primary_venue(&self) -> Result<(VenueId, &'static str)> {
        match self.hl_dex.as_str() {
            "io" => Ok((VenueId::ENTROPY, "entropy")),
            "xyz" => Ok((VenueId::TRADE_XYZ, "trade_xyz")),
            "arcus" => Ok((VenueId::ARCUS, "arcus")),
            dex => bail!("bad hl_dex '{dex}'"),
        }
    }
}

impl SequentialOrderBudget {
    /// Pure read-only check whether both enforced order-budget pools allow a new entry at `now_ms`.
    #[must_use]
    pub fn peek_entry_allowed(&self, now_ms: u64) -> bool {
        if self.entropy_enforced {
            let ord_ok = self.multi.pool(Self::ENTROPY_ORDERS_POOL).is_some_and(|p| {
                p.peek_admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                    .is_allowed()
            });
            let ip_ok = self.multi.pool(Self::ENTROPY_IP_POOL).is_some_and(|p| {
                p.peek_admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                    .is_allowed()
            });
            if !(ord_ok && ip_ok) {
                return false;
            }
        }
        if self.lighter_enforced {
            let lighter_ok = match self.multi.pool(Self::LIGHTER_STANDARD_POOL) {
                Some(BudgetPool::LighterStandard(l)) => l
                    .peek_admit_tx(
                        now_ms,
                        OrderIntentClass::RiskIncreasingEntry,
                        LighterTxType::CreateOrder,
                        1,
                    )
                    .is_allowed(),
                _ => false,
            };
            if !lighter_ok {
                return false;
            }
        }
        true
    }
}

impl SequentialBasisEngine {
    /// Pure read-only eligibility check for whether this engine is idle and permitted to open
    /// a risk-increasing entry at `now_ms` (state, venue policy, corporate action, and budgets).
    #[must_use]
    pub fn peek_competitor_entry_allowed(&self, now_ms: u64) -> bool {
        matches!(self.state, SequentialState::Idle)
            && matches!(self.entropy_policy, RuntimeEntropyMarketStatus::Normal)
            && self
                .corp_action
                .as_ref()
                .is_none_or(|g| !g.force_flat(now_ms as i64) && g.allows_open(now_ms as i64))
            && self.budget.peek_entry_allowed(now_ms)
    }

    pub(crate) fn venue_name_for(&self, leg: SequentialLeg) -> &str {
        let cfg = self.core.config();
        match leg {
            SequentialLeg::Entropy => &cfg.primary_venue_id,
            SequentialLeg::Lighter => &cfg.hedge_venue_id,
        }
    }

    /// Resolve an execution role to the venue of this configured market.
    pub fn venue_id_for(&self, leg: SequentialLeg) -> VenueId {
        match leg {
            SequentialLeg::Entropy => self.primary_venue_id,
            SequentialLeg::Lighter => VenueId::LIGHTER_CORE,
        }
    }
}

impl SequentialLeg {
    /// Venue on the original Entropy × Lighter route. Multi-route callers use
    /// [`SequentialBasisEngine::venue_id_for`] with their configured engine.
    pub const fn venue_id(self) -> VenueId {
        match self {
            Self::Entropy => VenueId::ENTROPY,
            Self::Lighter => VenueId::LIGHTER_CORE,
        }
    }
}
