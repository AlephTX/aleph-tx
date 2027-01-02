//! Shared Hyperliquid private WebSocket (`orderUpdates` & `userFills`) event cache.

use crate::exchanges::hyperliquid::{
    HlOrderStatusKind, LocatedOrder, Network as HlNetwork, UserFill, classify_hl_order_status_kind,
    private_ws::{HyperliquidPrivateWs, HyperliquidPrivateWsConfig, HyperliquidPrivateWsEvent},
};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::panic_guard::{SupervisedTask, spawn_supervised};
use anyhow::Result;
use parking_lot::Mutex as SyncMutex;
#[cfg(feature = "legacy-routes")]
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
#[cfg(any(test, feature = "legacy-routes"))]
use tokio::sync::Notify;
use tokio::sync::mpsc;

const MAX_HL_SEEN_TIDS: usize = 8_192;
const MAX_HL_CACHED_ORDERS: usize = 4_096;

struct BoundedCache<K, V> {
    map: HashMap<K, V>,
    fifo: VecDeque<K>,
}

impl<K, V> Default for BoundedCache<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            fifo: VecDeque::new(),
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> BoundedCache<K, V> {
    fn reserve_key(&mut self, max_len: usize, key: &K) {
        if !self.map.contains_key(key) {
            while self.map.len() >= max_len {
                let Some(oldest) = self.fifo.pop_front() else {
                    break;
                };
                self.map.remove(&oldest);
            }
            self.fifo.push_back(key.clone());
        }
    }

    fn insert(&mut self, max_len: usize, key: K, val: V) {
        self.reserve_key(max_len, &key);
        self.map.insert(key, val);
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> BoundedCache<K, Vec<V>> {
    fn push(&mut self, max_len: usize, key: K, val: V) {
        self.reserve_key(max_len, &key);
        self.map.entry(key).or_default().push(val);
    }
}

mod fill_cache;

pub(crate) fn should_replace_hl_order(existing: &LocatedOrder, incoming: &LocatedOrder) -> bool {
    let cur_open = classify_hl_order_status_kind(&existing.status) == HlOrderStatusKind::Open;
    let new_open = classify_hl_order_status_kind(&incoming.status) == HlOrderStatusKind::Open;
    if !cur_open && new_open {
        return false;
    }
    if cur_open && new_open && incoming.status_timestamp == existing.status_timestamp {
        let cur = existing.order.sz.parse::<rust_decimal::Decimal>();
        let inc = incoming.order.sz.parse::<rust_decimal::Decimal>();
        return !matches!((cur, inc), (Ok(c), Ok(i)) if i > c);
    }
    (cur_open && !new_open) || incoming.status_timestamp >= existing.status_timestamp
}

#[derive(Default)]
struct HlWsCache {
    ready: bool,
    connection_epoch: u64,
    stream_lost_count: u64,
    // None marks a reused client id. Keep the conflict until eviction so
    // a late open or a replayed terminal cannot resolve it by arrival order.
    orders_by_cloid: BoundedCache<String, Option<LocatedOrder>>,
    orders_by_oid: BoundedCache<u64, LocatedOrder>,
    // Vector index of the first order-scoped observation.
    seen_tids: HashMap<(u64, u64), usize>,
    disputed_orders: BoundedCache<u64, ()>,
    seen_tid_order: VecDeque<(u64, u64)>,
    fills_by_cloid: BoundedCache<String, Vec<UserFill>>,
    fills_by_oid: BoundedCache<u64, Vec<UserFill>>,
}

struct HlWsTaskGuard {
    _client: Option<HyperliquidPrivateWs>,
    #[cfg(feature = "legacy-routes")]
    task: SupervisedTask,
    #[cfg(not(feature = "legacy-routes"))]
    _task: SupervisedTask,
}

/// Shared, cheaply cloneable cache of Hyperliquid private `orderUpdates` & `userFills`
/// events filtered to the configured perp coin.
#[derive(Clone)]
pub(crate) struct SharedHlPrivateWs {
    cache: Arc<SyncMutex<HlWsCache>>,
    #[cfg(any(test, feature = "legacy-routes"))]
    notify: Arc<Notify>,
    _guard: Arc<HlWsTaskGuard>,
}

impl SharedHlPrivateWs {
    pub(crate) fn spawn(
        network: HlNetwork,
        user: &str,
        hl_dex: &str,
        target_coin: &str,
    ) -> Result<Self> {
        let mut ws_cfg = HyperliquidPrivateWsConfig::for_network(network, user)?;
        if hl_dex.trim().is_empty() {
            ws_cfg = ws_cfg.with_core_only();
        } else {
            ws_cfg = ws_cfg.with_coin_prefix(format!("{}:", hl_dex.trim()))?;
        }
        let (client, rx) = HyperliquidPrivateWs::spawn(ws_cfg)?;
        Ok(Self::from_parts(Some(client), rx, target_coin))
    }

    #[cfg(test)]
    pub(crate) fn from_rx_for_test(
        rx: mpsc::Receiver<HyperliquidPrivateWsEvent>,
        target_coin: &str,
    ) -> Self {
        Self::from_parts(None, rx, target_coin)
    }

    fn from_parts(
        client: Option<HyperliquidPrivateWs>,
        mut rx: mpsc::Receiver<HyperliquidPrivateWsEvent>,
        target_coin: &str,
    ) -> Self {
        let cache = Arc::new(SyncMutex::new(HlWsCache::default()));
        #[cfg(any(test, feature = "legacy-routes"))]
        let notify = Arc::new(Notify::new());
        let cache_bg = Arc::clone(&cache);
        #[cfg(any(test, feature = "legacy-routes"))]
        let notify_bg = Arc::clone(&notify);
        let coin = target_coin.to_owned();
        let task = spawn_supervised("hl_private_ws", ShutdownLatch::new(), async move {
            while let Some(ev) = rx.recv().await {
                let mut g = cache_bg.lock();
                match ev {
                    HyperliquidPrivateWsEvent::Ready { connection_epoch }
                    | HyperliquidPrivateWsEvent::Reconnected { connection_epoch } => {
                        g.ready = true;
                        g.connection_epoch = connection_epoch;
                    }
                    HyperliquidPrivateWsEvent::StreamLost {
                        connection_epoch,
                        reason,
                    } => {
                        g.ready = false;
                        g.connection_epoch = connection_epoch;
                        g.stream_lost_count += 1;
                        tracing::warn!(
                            connection_epoch,
                            %reason,
                            "HL private WS stream lost; resting order monitor falling back to REST"
                        );
                    }
                    HyperliquidPrivateWsEvent::OrderUpdate { orders, .. } => {
                        let all_coins = coin.is_empty() || coin == "*";
                        for loc in orders {
                            if !all_coins && !loc.order.coin.eq_ignore_ascii_case(&coin) {
                                continue;
                            }
                            g.cache_order(loc);
                        }
                    }
                    HyperliquidPrivateWsEvent::FillConflicts { order_ids } => {
                        g.invalidate_fill_orders(&order_ids)
                    }
                    HyperliquidPrivateWsEvent::UserFills { fills, .. } => {
                        let all_coins = coin.is_empty() || coin == "*";
                        for f in fills {
                            if all_coins || f.coin.eq_ignore_ascii_case(&coin) {
                                g.cache_fill(f);
                            }
                        }
                    }
                }
                drop(g);
                #[cfg(any(test, feature = "legacy-routes"))]
                notify_bg.notify_waiters();
            }
        });
        Self {
            cache,
            #[cfg(any(test, feature = "legacy-routes"))]
            notify,
            _guard: Arc::new(HlWsTaskGuard {
                _client: client,
                #[cfg(feature = "legacy-routes")]
                task,
                #[cfg(not(feature = "legacy-routes"))]
                _task: task,
            }),
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.cache.lock().ready
    }

    #[cfg(any(test, feature = "legacy-routes"))]
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub(crate) fn lookup_order(&self, cloid: &str, oid: u64) -> Option<LocatedOrder> {
        let g = self.cache.lock();
        if !g.matches_identity(cloid, oid) {
            return None;
        }
        let by_cloid = g
            .orders_by_cloid
            .map
            .get(&cloid.to_ascii_lowercase())
            .and_then(Option::as_ref);
        let by_oid = (oid != 0).then(|| g.orders_by_oid.map.get(&oid)).flatten();
        match (by_cloid, by_oid) {
            (Some(a), Some(b)) => Some(if should_replace_hl_order(a, b) { b } else { a }.clone()),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        }
    }

    /// A whole-order markout uses the last constituent fill of the confirmed total.
    #[cfg(feature = "legacy-routes")]
    pub(crate) fn latest_fill_time_ms(
        &self,
        cloid: &str,
        oid: Option<u64>,
        is_buy: bool,
        size: Decimal,
    ) -> Option<u64> {
        self.cache
            .try_lock()?
            .complete_fill_time_ms(cloid, oid, is_buy, size)
    }

    #[cfg(feature = "legacy-routes")]
    pub(crate) fn fills_for(&self, cloid: &str, oid: u64) -> Vec<UserFill> {
        let g = self.cache.lock();
        let named = g.fills_by_cloid.map.get(&cloid.to_ascii_lowercase());
        let Some(oid) = (oid != 0)
            .then_some(oid)
            .or_else(|| named?.first().map(|f| f.oid))
        else {
            return Vec::new();
        };
        if !g.matches_identity(cloid, oid)
            || g.disputed_orders.map.contains_key(&oid)
            || named.is_some_and(|rows| rows.iter().any(|f| f.oid != oid))
        {
            return Vec::new();
        }
        let rows = g.fills_by_oid.map.get(&oid).or(named);
        if rows.is_some_and(|rows| {
            rows.iter().any(|f| {
                f.cloid
                    .as_ref()
                    .is_some_and(|id| !id.eq_ignore_ascii_case(cloid))
            })
        }) {
            return Vec::new();
        }
        rows.cloned().unwrap_or_default()
    }

    #[cfg(test)]
    #[cfg(feature = "legacy-routes")]
    pub(crate) fn cache_counts(&self) -> (usize, usize, usize, usize) {
        let g = self.cache.lock();
        (
            g.orders_by_cloid.map.len(),
            g.orders_by_oid.map.len(),
            g.fills_by_cloid.map.len(),
            g.fills_by_oid.map.len(),
        )
    }

    #[cfg(feature = "legacy-routes")]
    pub(crate) fn stream_lost_count(&self) -> u64 {
        self.cache.lock().stream_lost_count
    }

    #[cfg(feature = "legacy-routes")]
    pub(crate) fn attach_shutdown_latch(&self, latch: ShutdownLatch) {
        self._guard.task.attach_latch(latch);
    }

    #[cfg(feature = "legacy-routes")]
    pub(crate) fn task_panic(&self) -> Option<String> {
        self._guard.task.panic_reason()
    }
}
