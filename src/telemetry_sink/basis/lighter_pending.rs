use rust_decimal::Decimal;
use std::collections::VecDeque;

const CAPACITY: usize = 256;
const RETENTION_MS: u64 = 300_000;
const RETRY_INTERVAL_MS: u64 = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledLighterFill {
    pub(crate) client_id: String,
    pub(crate) coi: i64,
    pub(crate) is_buy: bool,
    pub(crate) filled_qty: Decimal,
}

struct PendingOrder {
    order: SettledLighterFill,
    since_ms: u64,
    disputed: bool,
}

#[derive(Default)]
pub(crate) struct PendingLighterFills {
    orders: VecDeque<PendingOrder>,
    last_retry_ms: Option<u64>,
    expired: u64,
    overflow: u64,
    conflicts: u64,
}

impl PendingLighterFills {
    pub(crate) fn accepts(&mut self, order: &SettledLighterFill) -> bool {
        let Some(existing) = self.orders.iter_mut().find(|p| p.order.coi == order.coi) else {
            return true;
        };
        if !existing.disputed && existing.order != *order {
            self.conflicts = self.conflicts.saturating_add(1);
            existing.disputed = true;
        }
        !existing.disputed
    }

    pub(crate) fn enqueue(&mut self, order: SettledLighterFill, now_ms: u64) {
        if !self.accepts(&order) || self.orders.iter().any(|p| p.order.coi == order.coi) {
            return;
        }
        if self.orders.len() >= CAPACITY {
            let before = self.orders.len();
            self.orders
                .retain(|p| now_ms.saturating_sub(p.since_ms) <= RETENTION_MS);
            self.expired = self
                .expired
                .saturating_add((before - self.orders.len()) as u64);
        }
        if self.orders.len() >= CAPACITY {
            self.overflow = self.overflow.saturating_add(1);
            return;
        }
        self.orders.push_back(PendingOrder {
            order,
            since_ms: now_ms,
            disputed: false,
        });
    }

    pub(crate) fn remove(&mut self, order: &SettledLighterFill) {
        self.orders.retain(|p| p.order != *order);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.orders.len()
    }

    pub(crate) fn retryable_len(&self) -> usize {
        self.orders.iter().filter(|p| !p.disputed).count()
    }

    pub(crate) fn next(&mut self, now_ms: u64, shutdown: bool) -> Option<SettledLighterFill> {
        if !shutdown
            && self
                .last_retry_ms
                .is_some_and(|last| now_ms >= last && now_ms - last < RETRY_INTERVAL_MS)
        {
            return None;
        }
        if self.orders.is_empty() {
            return None;
        }
        self.last_retry_ms = Some(now_ms);
        for _ in 0..self.orders.len() {
            let pending = self.orders.pop_front()?;
            if now_ms.saturating_sub(pending.since_ms) > RETENTION_MS {
                self.expired = self.expired.saturating_add(1);
                continue;
            }
            let candidate = (!pending.disputed).then(|| pending.order.clone());
            self.orders.push_back(pending);
            if candidate.is_some() {
                return candidate;
            }
        }
        None
    }

    pub(super) fn stopped_record(&self) -> serde_json::Value {
        serde_json::json!({"lighter_fill_gaps":{
            "pending_orders":self.orders.len(),"expired_orders":self.expired,
            "queue_overflow_attempts":self.overflow,"conflicting_orders":self.conflicts
        }})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_retries_rotate_and_report_conflicts_expiry_and_overflow() {
        let order = |coi: i64| SettledLighterFill {
            client_id: format!("test-{coi}"),
            coi,
            is_buy: true,
            filled_qty: Decimal::ONE,
        };
        let mut q = PendingLighterFills::default();
        for i in 1..=CAPACITY as i64 + 1 {
            q.enqueue(order(i), 10_000);
        }
        q.enqueue(order(2), 10_100);
        assert_eq!(q.len(), CAPACITY);
        let mut conflict = order(1);
        conflict.is_buy = false;
        q.enqueue(conflict, 10_100);
        assert_eq!(q.len(), CAPACITY);
        assert_eq!(q.retryable_len(), CAPACITY - 1);
        assert_eq!(q.next(10_100, false).unwrap().coi, 2);
        assert!(q.next(10_101, false).is_none());
        assert_eq!(q.next(10_350, false).unwrap().coi, 3);
        assert!(q.next(310_001, true).is_none());
        let stats = q.stopped_record();
        assert_eq!(stats["lighter_fill_gaps"]["expired_orders"], CAPACITY);
        assert_eq!(stats["lighter_fill_gaps"]["queue_overflow_attempts"], 1);
        assert_eq!(stats["lighter_fill_gaps"]["conflicting_orders"], 1);
    }
}
