//! An Arcus modify reuses the OID. A later REST response can look exactly like
//! a final result for the original submission. Keep contradictory evidence
//! across receipt polls, WS reconnects and ordinary FIFO eviction.

use super::{ArcusLivePort, VenueOrderResult, VenueOrderStatus};
use crate::exchanges::arcus::{Order, order_reason_consistent};
use rust_decimal::Decimal;
use std::collections::{HashMap, HashSet};

pub(super) use crate::runtime::venue_port::ARCUS_LINEAGE_CONFLICT as CONFLICT;
const MAX_CONFLICTS: usize = 512;
const MAX_CONFLICT_MARKETS: usize = 256;

#[derive(Default)]
pub(super) struct Conflicts {
    orders: HashSet<String>,
    clients: HashSet<String>,
    overflow: bool,
}

impl Conflicts {
    pub(super) fn record(&mut self, oid: &str, cid: Option<&str>) {
        // At capacity a duplicate is still an idempotent replay. Only a new,
        // unrepresentable conflict must stop the entire scope.
        self.overflow |= !Self::remember(&mut self.orders, oid);
        if let Some(id) = cid.filter(|id| !id.trim().is_empty()) {
            self.block_client(id);
        }
    }

    pub(super) fn block_client(&mut self, cid: &str) {
        self.overflow |= !Self::remember(&mut self.clients, cid);
    }

    fn remember(set: &mut HashSet<String>, id: &str) -> bool {
        let id = id.trim();
        !id.is_empty()
            && id.len() <= 256
            && (set.contains(id) || (set.len() < MAX_CONFLICTS && set.insert(id.to_owned())))
    }

    pub(super) fn blocks(&self, oid: Option<&str>, cid: Option<&str>) -> bool {
        self.overflow
            || oid.is_some_and(|id| self.orders.contains(id.trim()))
            || cid.is_some_and(|id| self.clients.contains(id.trim()))
    }
}

/// WS is shared by the entire subaccount. Exhaustion on one market must
/// fence that market only. Never evict a saturated scope to make room.
#[derive(Default)]
pub(super) struct MarketConflicts {
    by_market: HashMap<u16, Conflicts>,
    overflow: bool,
}

impl MarketConflicts {
    pub(super) fn record(&mut self, market: u16, oid: &str, cid: Option<&str>) {
        if self.by_market.len() >= MAX_CONFLICT_MARKETS && !self.by_market.contains_key(&market) {
            self.overflow = true;
            return;
        }
        self.by_market.entry(market).or_default().record(oid, cid);
    }

    pub(super) fn blocks(&self, market: u16, oid: Option<&str>, cid: Option<&str>) -> bool {
        self.overflow
            || self
                .by_market
                .get(&market)
                .is_some_and(|scope| scope.blocks(oid, cid))
    }
}

impl ArcusLivePort {
    pub(super) fn local_lineage_clear(&self, oid: Option<&str>, cid: Option<&str>) -> bool {
        self.conflicts.lock().is_ok_and(|v| !v.blocks(oid, cid))
    }

    pub(super) fn lineage_clear(&self, oid: Option<&str>, cid: Option<&str>) -> bool {
        self.local_lineage_clear(oid, cid)
            && self
                .passive_witness
                .as_ref()
                .is_none_or(|w| w.lineage_clear(self.market.market_id, oid, cid))
    }

    pub(super) fn observe_order(&self, order: &Order, cid: &str) -> bool {
        if !order_reason_consistent(&order.status, order.cancel_reason.as_deref()) {
            tracing::warn!(
                market_id = order.market_id,
                order_id = %order.order_id,
                client_id = %cid,
                status = %order.status,
                cancel_reason = ?order.cancel_reason,
                cause = "rest_order_reason_inconsistent",
                "arcus_lineage_conflict_recorded"
            );
            if let Ok(mut blocked) = self.conflicts.lock() {
                blocked.record(&order.order_id, Some(cid));
                if let Some(other) = order.client_id.as_deref().filter(|other| *other != cid) {
                    blocked.record(&order.order_id, Some(other));
                }
            }
            return false;
        }
        order.market_id == self.market.market_id
            && self
                .passive_witness
                .as_ref()
                .is_none_or(|w| w.observe_rest(order, cid))
            && self.local_lineage_clear(Some(&order.order_id), Some(cid))
    }

    /// Check the actual IDs at the point of publication, including after VWAP awaits.
    pub(super) fn confirm_result(&self, result: &VenueOrderResult) -> bool {
        self.passive_witness
            .as_ref()
            .is_none_or(|w| w.confirm_result(self.market.market_id, result))
            && self.local_lineage_clear(
                result.exchange_order_id.as_deref(),
                Some(&result.client_order_id),
            )
    }

    pub(super) fn verified_terminal(
        &self,
        candidate: Option<VenueOrderResult>,
    ) -> anyhow::Result<Option<VenueOrderResult>> {
        anyhow::ensure!(
            candidate.as_ref().is_none_or(|r| self.confirm_result(r)),
            CONFLICT
        );
        Ok(candidate)
    }

    pub(super) fn checked_receipt(&self, mut result: VenueOrderResult) -> VenueOrderResult {
        // Never mask a rate limit or another uncertain outcome.
        if result.status != VenueOrderStatus::UncertainTimeout && !self.confirm_result(&result) {
            result.status = VenueOrderStatus::UncertainTimeout;
            result.filled_qty = Decimal::ZERO;
            result.avg_fill_price = None;
            result.reason = Some(CONFLICT.to_owned());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicts_outlive_cache_pressure_or_block_instead_of_forgetting() {
        let mut seen = Conflicts::default();
        seen.record("first", Some("original"));
        assert!(seen.blocks(Some("first"), None));
        assert!(seen.blocks(None, Some("original")));
        assert!(!seen.blocks(Some("other"), Some("other")));
        for n in 1..MAX_CONFLICTS {
            seen.record(&n.to_string(), None);
        }
        assert!(seen.blocks(Some("first"), None));
        // Duplicate frames at the bound must not poison unrelated orders.
        seen.record("first", Some("original"));
        assert!(!seen.blocks(Some("other"), None));
        seen.record("new", None);
        assert!(seen.blocks(Some("other"), None));
        assert!(seen.orders.len() <= MAX_CONFLICTS);
    }
}
