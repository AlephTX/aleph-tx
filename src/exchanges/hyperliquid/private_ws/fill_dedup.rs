use super::UserFill;
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};

fn exact_amount(s: &str) -> Option<Decimal> {
    let s = s.trim();
    if let Some((coefficient, _)) = s.split_once(['e', 'E']) {
        Decimal::from_str_exact(coefficient).ok()?;
        Decimal::from_scientific(s).ok()
    } else {
        Decimal::from_str_exact(s).ok()
    }
}

fn same_amount(a: &str, b: &str) -> bool {
    a == b
        || exact_amount(a)
            .zip(exact_amount(b))
            .is_some_and(|(a, b)| a == b)
}

impl UserFill {
    pub(crate) fn agrees_with(&self, other: &Self) -> bool {
        self.oid == other.oid
            && self.tid == other.tid
            && self.coin.eq_ignore_ascii_case(&other.coin)
            && self.time == other.time
            && self.side == other.side
            && self.crossed == other.crossed
            && self.fee_token == other.fee_token
            && self
                .cloid
                .as_ref()
                .zip(other.cloid.as_ref())
                .is_none_or(|(a, b)| a == b)
            && self
                .closed_pnl
                .as_ref()
                .zip(other.closed_pnl.as_ref())
                .is_none_or(|(a, b)| same_amount(a, b))
            && same_amount(&self.sz, &other.sz)
            && same_amount(&self.px, &other.px)
            && same_amount(&self.fee, &other.fee)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FillObservation {
    New,
    Duplicate,
    Conflict,
}

/// FIFO across reconnects. A self-match has two OIDs for the same trade. A disputed
/// identity stays quarantined until eviction and is never forwarded as another fill.
#[derive(Debug)]
pub(super) struct FillDedup {
    capacity: usize,
    seen: HashMap<(u64, u64), Option<UserFill>>,
    order: VecDeque<(u64, u64)>,
}

impl FillDedup {
    pub(super) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        // Double initial map capacity so FIFO evict-then-insert keeps `len <= buckets / 2`
        // and lets hashbrown clear tombstones via zero-alloc `rehash_in_place`.
        Self {
            capacity,
            seen: HashMap::with_capacity(capacity.saturating_mul(2)),
            order: VecDeque::with_capacity(capacity),
        }
    }

    pub(super) fn remembers(&self, fill: &UserFill) -> bool {
        self.seen.contains_key(&(fill.tid, fill.oid))
    }

    pub(super) fn insert(&mut self, fill: &UserFill) -> FillObservation {
        let key = (fill.tid, fill.oid);
        if let Some(slot) = self.seen.get_mut(&key) {
            let Some(first) = slot.as_mut() else {
                return FillObservation::Duplicate;
            };
            if !first.agrees_with(fill) {
                *slot = None;
                return FillObservation::Conflict;
            }
            if first.cloid.is_none() {
                first.cloid.clone_from(&fill.cloid)
            }
            if first.closed_pnl.is_none() {
                first.closed_pnl.clone_from(&fill.closed_pnl)
            }
            return FillObservation::Duplicate;
        }
        if self.order.len() == self.capacity
            && let Some(old) = self.order.pop_front()
        {
            self.seen.remove(&old);
        }
        self.order.push_back(key);
        self.seen.insert(key, Some(fill.clone()));
        FillObservation::New
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.seen.len()
    }
}
