use super::{HlWsCache, MAX_HL_CACHED_ORDERS, MAX_HL_SEEN_TIDS, UserFill};
use rust_decimal::Decimal;
use std::collections::HashMap;

impl HlWsCache {
    pub(super) fn complete_fill_time_ms(
        &self,
        cloid: &str,
        oid: Option<u64>,
        is_buy: bool,
        size: Decimal,
    ) -> Option<u64> {
        let named = self.fills_by_cloid.map.get(cloid);
        let oid = oid.or_else(|| named?.first().map(|fill| fill.oid))?;
        if cloid.trim().is_empty()
            || oid == 0
            || size <= Decimal::ZERO
            || self.disputed_orders.map.contains_key(&oid)
            || named.is_some_and(|rows| {
                rows.len() > MAX_HL_SEEN_TIDS || rows.iter().any(|f| f.oid != oid)
            })
        {
            return None;
        }
        let mut total = Decimal::ZERO;
        let mut last = 0;
        let rows = self.fills_by_oid.map.get(&oid)?;
        if rows.len() > MAX_HL_SEEN_TIDS {
            return None;
        }
        let mut seen = HashMap::with_capacity(rows.len());
        let expected_side = if is_buy { "B" } else { "A" };
        for f in rows {
            if f.tid == 0
                || f.cloid.as_ref().is_some_and(|id| id != cloid)
                || f.side != expected_side
                || !(1_000_000_000_000..10_000_000_000_000).contains(&f.time)
            {
                return None;
            }
            if let Some(prior) = seen.insert(f.tid, f) {
                if !f.agrees_with(prior) {
                    return None;
                }
                continue;
            }
            let price: Decimal = f.px.trim().parse().ok()?;
            let qty: Decimal = f.sz.trim().parse().ok()?;
            if qty <= Decimal::ZERO || price <= Decimal::ZERO {
                return None;
            }
            total = total.checked_add(qty)?;
            last = last.max(f.time);
        }
        (total == size).then_some(last)
    }

    pub(super) fn invalidate_fill_orders(&mut self, order_ids: &[u64]) {
        // A single frame can dispute many orders. Sweep the shared indexes only once.
        let disputed: std::collections::HashSet<_> = order_ids.iter().copied().collect();
        for oid in &disputed {
            self.disputed_orders.insert(MAX_HL_CACHED_ORDERS, *oid, ());
            self.fills_by_oid.map.remove(oid);
        }
        self.fills_by_oid.fifo.retain(|oid| !disputed.contains(oid));
        self.fills_by_cloid.map.retain(|_, rows| {
            rows.retain(|f| !disputed.contains(&f.oid));
            !rows.is_empty()
        });
        self.fills_by_cloid
            .fifo
            .retain(|k| self.fills_by_cloid.map.contains_key(k));
    }

    pub(super) fn cache_fill(&mut self, f: UserFill) {
        if self.disputed_orders.map.contains_key(&f.oid) {
            return;
        }

        let key = (f.oid, f.tid);
        let index = self.fills_by_oid.map.get(&f.oid).map_or(0, Vec::len);
        if let Some(first_index) = self.seen_tids.get(&key).copied()
            && let Some(first) = self
                .fills_by_oid
                .map
                .get(&f.oid)
                .and_then(|rows| rows.get(first_index))
                .filter(|row| row.tid == f.tid)
        {
            if !first.agrees_with(&f) {
                self.invalidate_fill_orders(&[f.oid]);
            }
            return;
        } else {
            if !self.seen_tids.contains_key(&key) {
                if self.seen_tid_order.len() == MAX_HL_SEEN_TIDS
                    && let Some(old) = self.seen_tid_order.pop_front()
                {
                    self.seen_tids.remove(&old);
                }
                self.seen_tid_order.push_back(key);
            }
            self.seen_tids.insert(key, index);
        }
        if let Some(ref cloid) = f.cloid {
            self.fills_by_cloid
                .push(MAX_HL_CACHED_ORDERS, cloid.clone(), f.clone());
        }
        let f_oid = f.oid;
        self.fills_by_oid.push(MAX_HL_CACHED_ORDERS, f_oid, f);
    }
}
