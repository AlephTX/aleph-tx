use super::{
    HlWsCache, LocatedOrder, MAX_HL_CACHED_ORDERS, MAX_HL_SEEN_TIDS, UserFill,
    should_replace_hl_order,
};
#[cfg(feature = "legacy-routes")]
use rust_decimal::Decimal;
#[cfg(feature = "legacy-routes")]
use std::collections::HashMap;

impl HlWsCache {
    pub(super) fn cache_order(&mut self, mut loc: LocatedOrder) {
        let oid = loc.order.oid;
        let prior_cloid = self
            .orders_by_oid
            .map
            .get(&oid)
            .and_then(|cur| cur.order.cloid.clone());
        let mut oid_cloid_conflict = false;
        match (&prior_cloid, &loc.order.cloid) {
            // A follow-up status update omitting cloid must never erase an
            // existing oid -> cloid identity binding.
            (Some(prior), None) => loc.order.cloid = Some(prior.clone()),
            (Some(prior), Some(incoming)) if !prior.eq_ignore_ascii_case(incoming) => {
                oid_cloid_conflict = true;
                self.orders_by_cloid
                    .insert(MAX_HL_CACHED_ORDERS, prior.to_ascii_lowercase(), None);
                self.orders_by_cloid.insert(
                    MAX_HL_CACHED_ORDERS,
                    incoming.to_ascii_lowercase(),
                    None,
                );
                // Keep the original binding so any unrelated third cloid is also rejected.
                loc.order.cloid = Some(prior.clone());
            }
            _ => {}
        }
        let effective = if let Some(cur) = self.orders_by_oid.map.get_mut(&oid) {
            if should_replace_hl_order(cur, &loc) {
                *cur = loc;
            } else if cur.order.cloid.is_none() && loc.order.cloid.is_some() {
                // Late/out-of-order status with cloid backfills identity on an
                // already-cached terminal order that arrived without cloid.
                cur.order.cloid = loc.order.cloid;
            }
            cur.clone()
        } else {
            self.orders_by_oid
                .insert(MAX_HL_CACHED_ORDERS, oid, loc.clone());
            loc
        };
        if !oid_cloid_conflict && let Some(cloid) = &effective.order.cloid {
            let key = cloid.to_ascii_lowercase();
            let named = &mut self.orders_by_cloid;
            match named.map.get_mut(&key) {
                None => named.insert(MAX_HL_CACHED_ORDERS, key, Some(effective)),
                Some(Some(cur))
                    if cur.order.oid == effective.order.oid
                        && cur.order.coin == effective.order.coin =>
                {
                    if should_replace_hl_order(cur, &effective) {
                        *cur = effective;
                    }
                }
                Some(value) => *value = None,
            }
        }
    }

    pub(super) fn matches_identity(&self, cloid: &str, oid: u64) -> bool {
        let oid = match self.orders_by_cloid.map.get(&cloid.to_ascii_lowercase()) {
            Some(None) => return false,
            Some(Some(loc)) if oid != 0 && loc.order.oid != oid => return false,
            Some(Some(loc)) => loc.order.oid,
            None => oid,
        };
        oid == 0
            || self
                .orders_by_oid
                .map
                .get(&oid)
                .and_then(|loc| loc.order.cloid.as_ref())
                .is_none_or(|known| known.eq_ignore_ascii_case(cloid))
    }

    #[cfg(feature = "legacy-routes")]
    pub(super) fn complete_fill_time_ms(
        &self,
        cloid: &str,
        oid: Option<u64>,
        is_buy: bool,
        size: Decimal,
    ) -> Option<u64> {
        let named = self.fills_by_cloid.map.get(&cloid.to_ascii_lowercase());
        let oid = oid.or_else(|| named?.first().map(|fill| fill.oid))?;
        if cloid.trim().is_empty()
            || oid == 0
            || !self.matches_identity(cloid, oid)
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
                || f.cloid
                    .as_ref()
                    .is_some_and(|id| !id.eq_ignore_ascii_case(cloid))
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
                .push(MAX_HL_CACHED_ORDERS, cloid.to_ascii_lowercase(), f.clone());
        }
        let f_oid = f.oid;
        self.fills_by_oid.push(MAX_HL_CACHED_ORDERS, f_oid, f);
    }
}
