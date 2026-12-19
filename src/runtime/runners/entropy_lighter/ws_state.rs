//! Shared WebSocket-first state and WAF-guarded REST fallback helpers for the
//! `entropy_lighter_basis` runner.

use super::reconcile_watermark::{
    LighterTerminalConfirmation, reconcile_lighter_order_with_budget,
    verify_lighter_order_terminal_detail,
};
use crate::exchange::{
    BatchAction, OrderParams as LighterOrderParams, OrderResult as LighterOrderResult,
};
use crate::exchanges::hyperliquid::{
    HlOrderStatusKind, HyperliquidInfo, HyperliquidWsExecSession, LocatedOrder,
    Network as HlNetwork, OrderLookup, UserFill, classify_hl_order_status_kind,
    private_ws::{HyperliquidPrivateWs, HyperliquidPrivateWsConfig, HyperliquidPrivateWsEvent},
};
use crate::exchanges::lighter::position::position_ws_or_rest;
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::exchanges::lighter::trading::pre_send::{PlaceOrderPreSendError, SignedOrderIdentity};
use crate::exchanges::lighter::trading::{LighterDomain, LighterTrading, PositionEvidence};
use crate::exchanges::lighter::ws_session::LighterWsSession;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::panic_guard::{SupervisedTask, spawn_supervised};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use aleph_domain::{Clock, LatencyTrace, SystemClock};
use anyhow::Result;
use parking_lot::Mutex as SyncMutex;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};

const MAX_HL_SEEN_TIDS: usize = 8_192;
const MAX_HL_CACHED_ORDERS: usize = 4_096;
const POST_CANCEL_WS_WAIT: Duration = Duration::from_millis(1_500);
const IOC_WS_PROBE_BUDGET: Duration = Duration::from_millis(3_500);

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

#[path = "hl_fill_cache.rs"]
mod hl_fill_cache;

pub(crate) fn should_replace_hl_order(existing: &LocatedOrder, incoming: &LocatedOrder) -> bool {
    let cur_open = classify_hl_order_status_kind(&existing.status) == HlOrderStatusKind::Open;
    let new_open = classify_hl_order_status_kind(&incoming.status) == HlOrderStatusKind::Open;
    if !cur_open && new_open {
        return false;
    }
    (cur_open && !new_open) || incoming.status_timestamp >= existing.status_timestamp
}

#[derive(Default)]
struct HlWsCache {
    ready: bool,
    connection_epoch: u64,
    stream_lost_count: u64,
    orders_by_cloid: BoundedCache<String, LocatedOrder>,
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
    task: SupervisedTask,
}

/// Shared, cheaply cloneable cache of Hyperliquid private `orderUpdates` & `userFills`
/// events filtered to the configured perp coin.
#[derive(Clone)]
pub(crate) struct SharedHlPrivateWs {
    cache: Arc<SyncMutex<HlWsCache>>,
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
        let notify = Arc::new(Notify::new());
        let cache_bg = Arc::clone(&cache);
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
                            if let Some(ref cloid) = loc.order.cloid {
                                let key = cloid.to_ascii_lowercase();
                                if g.orders_by_cloid
                                    .map
                                    .get(&key)
                                    .is_none_or(|cur| should_replace_hl_order(cur, &loc))
                                {
                                    g.orders_by_cloid.insert(
                                        MAX_HL_CACHED_ORDERS,
                                        key,
                                        loc.clone(),
                                    );
                                }
                            }
                            let oid_key = loc.order.oid;
                            if g.orders_by_oid
                                .map
                                .get(&oid_key)
                                .is_none_or(|cur| should_replace_hl_order(cur, &loc))
                            {
                                g.orders_by_oid.insert(MAX_HL_CACHED_ORDERS, oid_key, loc);
                            }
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
                notify_bg.notify_waiters();
            }
        });
        Self {
            cache,
            notify,
            _guard: Arc::new(HlWsTaskGuard {
                _client: client,
                task,
            }),
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.cache.lock().ready
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub(crate) fn lookup_order(&self, cloid: &str, oid: u64) -> Option<LocatedOrder> {
        let g = self.cache.lock();
        let by_cloid = g.orders_by_cloid.map.get(&cloid.to_ascii_lowercase());
        let by_oid = (oid != 0).then(|| g.orders_by_oid.map.get(&oid)).flatten();
        match (by_cloid, by_oid) {
            (Some(a), Some(b)) => Some(if should_replace_hl_order(a, b) { b } else { a }.clone()),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        }
    }

    /// A whole-order markout uses the last constituent fill of the confirmed total.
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

    pub(crate) fn fills_for(&self, cloid: &str, oid: u64) -> Vec<UserFill> {
        let g = self.cache.lock();
        if g.disputed_orders.map.contains_key(&oid) {
            return Vec::new();
        }
        let by_oid = g.fills_by_oid.map.get(&oid);
        by_oid
            .into_iter()
            .flatten()
            .chain(
                g.fills_by_cloid
                    .map
                    .get(cloid)
                    .into_iter()
                    .flatten()
                    .filter(|fill| by_oid.is_none() || fill.oid != oid),
            )
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn cache_counts(&self) -> (usize, usize, usize, usize) {
        let g = self.cache.lock();
        (
            g.orders_by_cloid.map.len(),
            g.orders_by_oid.map.len(),
            g.fills_by_cloid.map.len(),
            g.fills_by_oid.map.len(),
        )
    }

    pub(crate) fn stream_lost_count(&self) -> u64 {
        self.cache.lock().stream_lost_count
    }

    pub(crate) fn attach_shutdown_latch(&self, latch: ShutdownLatch) {
        self._guard.task.attach_latch(latch);
    }

    pub(crate) fn task_panic(&self) -> Option<String> {
        self._guard.task.panic_reason()
    }
}

/// Combined Hyperliquid + Lighter WS bundle & shared REST WAF circuit breaker.
pub(in crate::runtime::runners) struct EntropyLighterWsBundle {
    pub(in crate::runtime::runners) waf_breaker: Arc<RestWafCircuitBreaker>,
    pub(in crate::runtime::runners) hl_ws: Option<SharedHlPrivateWs>,
    pub(in crate::runtime::runners) hl_exec_ws: Option<Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    pub(in crate::runtime::runners) lighter_ws: Option<Arc<AsyncMutex<LighterWsSession>>>,
}

impl EntropyLighterWsBundle {
    pub(in crate::runtime::runners) fn attach_shutdown_latch(&self, latch: ShutdownLatch) {
        if let Some(ref ws) = self.hl_ws {
            ws.attach_shutdown_latch(latch);
        }
    }

    pub(in crate::runtime::runners) fn background_panic(&self) -> Option<String> {
        self.hl_ws.as_ref().and_then(SharedHlPrivateWs::task_panic)
    }

    /// Resolve the best available exchange fill timestamp for post-fill markout anchoring
    /// without network I/O. Lighter requires a per-trade timestamp for the signed order.
    pub(in crate::runtime::runners) fn resolve_venue_fill_ms(
        &self,
        leg: crate::strategy::sequential_basis::SequentialLeg,
        cloid: &str,
        oid: Option<&str>,
        is_buy: bool,
        filled_qty: Decimal,
    ) -> Option<(u64, &'static str)> {
        match leg {
            crate::strategy::sequential_basis::SequentialLeg::Entropy => {
                let parsed_oid = oid.map(str::parse::<u64>).transpose().ok()?;
                self.hl_ws
                    .as_ref()?
                    .latest_fill_time_ms(cloid, parsed_oid, is_buy, filled_qty)
                    .map(|ts| (ts, "hl_ws_user_fill"))
            }
            crate::strategy::sequential_basis::SequentialLeg::Lighter => {
                let ws_arc = self.lighter_ws.as_ref()?;
                let ws = ws_arc.try_lock().ok()?;
                ws.last_fill_time_for_signed_order(oid?, is_buy, filled_qty)
                    .map(|ts| (ts, "lighter_ws_transaction_time"))
            }
        }
    }
}

impl EntropyLighterWsBundle {
    #[cfg(test)]
    pub(crate) fn disabled() -> Self {
        Self::disabled_with_breaker(RestWafCircuitBreaker::new())
    }

    pub(in crate::runtime::runners) fn disabled_with_breaker(
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> Self {
        Self {
            waf_breaker,
            hl_ws: None,
            hl_exec_ws: None,
            lighter_ws: None,
        }
    }

    pub(crate) fn spawn_live(
        cfg: &EntropyLighterConfig,
        hl_net: HlNetwork,
        hl_account: &str,
        lighter_domain: LighterDomain,
        account_index: i64,
        lighter_trading: &LighterTrading,
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> Result<Self> {
        if !cfg.ws_first_execution {
            return Ok(Self::disabled_with_breaker(waf_breaker));
        }
        let hl_ws = SharedHlPrivateWs::spawn(hl_net, hl_account, &cfg.hl_dex, &cfg.hl_coin)?;
        let hl_exec_ws = HyperliquidWsExecSession::spawn(hl_net)?;
        let lighter_ws = LighterWsSession::spawn(
            lighter_domain,
            None,
            account_index,
            cfg.lighter_market_id,
            lighter_trading.ws_auth_provider(),
            Arc::clone(&waf_breaker),
        )?;
        Ok(Self {
            waf_breaker,
            hl_ws: Some(hl_ws),
            hl_exec_ws: Some(Arc::new(AsyncMutex::new(hl_exec_ws))),
            lighter_ws: Some(Arc::new(AsyncMutex::new(lighter_ws))),
        })
    }

    /// Drain pending Lighter WS frames and return `true` when new entries must be blocked.
    /// Healthy WS continues trading even if REST fallback is WAF-latched; entries fail closed
    /// when WS is unready or absent with a tripped REST WAF breaker.
    pub(in crate::runtime::runners) async fn drain_and_gate_entry(&self, now_ms: u64) -> bool {
        match self.lighter_ws {
            Some(ref ws_arc) => {
                let mut ws = ws_arc.lock().await;
                ws.drain_events(now_ms).entry_blocked
            }
            None => self.waf_breaker.is_tripped(),
        }
    }

    /// Query Lighter position from WS cache when ready, falling back to WAF-gated REST.
    pub(in crate::runtime::runners) async fn lighter_position_ws_or_rest(
        &self,
        lt: &LighterTrading,
        now_ms: u64,
    ) -> Result<PositionEvidence> {
        position_ws_or_rest(self.lighter_ws.as_deref(), &self.waf_breaker, lt, now_ms).await
    }

    /// Submit one Lighter order via WS `jsonapi/sendtx` when ready, or HTTP mock/fallback,
    /// returning the dispatch result paired with exact transport label (`lighter_ws`,
    /// `rest_fallback`, or `rest`).
    pub(in crate::runtime::runners) async fn place_lighter_leg_ws_preferred<F>(
        &self,
        lt: &LighterTrading,
        params: LighterOrderParams,
        now_ms: u64,
        clock: &SystemClock,
        trace: &mut LatencyTrace,
        on_signed: F,
    ) -> (
        std::result::Result<LighterOrderResult, PlaceOrderPreSendError>,
        &'static str,
    )
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        if let Some(ref ws_arc) = self.lighter_ws {
            let mut ws = ws_arc.lock().await;
            let transport = if ws.can_submit_via_ws() && (ws.is_ws_ready() || params.reduce_only) {
                "lighter_ws"
            } else {
                "rest_fallback"
            };
            let res = lt
                .place_order_ws_preferred_traced(
                    params,
                    Some(&mut *ws),
                    now_ms,
                    on_signed,
                    Some(trace),
                )
                .await;
            if let Err(PlaceOrderPreSendError::PostSign { ref err, .. })
            | Err(PlaceOrderPreSendError::PreSubmit(ref err)) = res
            {
                self.waf_breaker.observe_error(err, clock.now_unix_ms());
            }
            if let Ok(receipt) = &res {
                ws.remember_signed_order(receipt.tx_hash.clone(), receipt.client_order_index);
            }
            return (res, transport);
        }
        let res = lt
            .place_order_with_trace(params, on_signed, Some(trace))
            .await;
        (res, "rest")
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_ws_terminal_confirmation(
        ws_arc: &Arc<AsyncMutex<LighterWsSession>>,
        client_order_index: i64,
        is_buy: bool,
        before_pos: Decimal,
        order_qty: Decimal,
        budget: Duration,
        clock: &SystemClock,
    ) -> Result<(Option<LighterTerminalConfirmation>, Option<i64>)> {
        let wait_started = Instant::now();
        let mut pending_oid: Option<i64> = None;

        loop {
            let now_ms = clock.now_unix_ms();
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                let active = ws.active_orders_detail();
                if let Some(ord) = active
                    .iter()
                    .find(|o| o.client_order_index == client_order_index)
                {
                    pending_oid = Some(ord.order_index);
                } else {
                    pending_oid = None;
                    if let Some(ev) = ws.position_evidence() {
                        let hist: Vec<_> = ws
                            .terminal_historical_order(client_order_index)
                            .into_iter()
                            .collect();
                        if let Some(mut confirmed) = verify_lighter_order_terminal_detail(
                            client_order_index,
                            is_buy,
                            before_pos,
                            order_qty,
                            &active,
                            &hist,
                            &ev,
                        )? {
                            if confirmed.filled_qty > Decimal::ZERO {
                                confirmed.fills = ws.fills_for_coi(client_order_index);
                            }
                            return Ok((Some(confirmed), None));
                        }
                    }
                }
            }
            drop(ws);

            let elapsed = wait_started.elapsed();
            if elapsed >= budget {
                return Ok((None, pending_oid));
            }
            let step = (budget - elapsed).min(Duration::from_millis(25));
            tokio::time::sleep(step).await;
        }
    }

    /// Reconcile a submitted Lighter order via WS state first, falling back to
    /// WAF-guarded REST only when WS is unready or misses terminal fill/position.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::runners) async fn reconcile_lighter_order_ws_or_rest(
        &self,
        lt: &LighterTrading,
        client_id: &str,
        client_order_index: i64,
        is_buy: bool,
        before_pos: Decimal,
        order_qty: Decimal,
        passive_budget: Option<Duration>,
        clock: &SystemClock,
    ) -> Result<LighterTerminalConfirmation> {
        if let Some(ref ws_arc) = self.lighter_ws {
            let ws_probe_budget = passive_budget.unwrap_or(IOC_WS_PROBE_BUDGET);
            let (confirmed, pending_oid) = Self::poll_ws_terminal_confirmation(
                ws_arc,
                client_order_index,
                is_buy,
                before_pos,
                order_qty,
                ws_probe_budget,
                clock,
            )
            .await?;
            if let Some(conf) = confirmed {
                return Ok(conf);
            }

            if passive_budget.is_some()
                && let Some(oid) = pending_oid
            {
                {
                    let mut ws = ws_arc.lock().await;
                    if let Err(err) = lt
                        .cancel_order_ws_preferred(oid, Some(&mut *ws), clock.now_unix_ms())
                        .await
                    {
                        self.waf_breaker.observe_error(&err, clock.now_unix_ms());
                        tracing::warn!(
                            error = %err,
                            client_id,
                            client_order_index,
                            order_index = oid,
                            "WS passive cancel returned error; proceeding to terminal verification"
                        );
                    }
                }
                let (post_cancel_conf, _) = Self::poll_ws_terminal_confirmation(
                    ws_arc,
                    client_order_index,
                    is_buy,
                    before_pos,
                    order_qty,
                    POST_CANCEL_WS_WAIT,
                    clock,
                )
                .await?;
                if let Some(conf) = post_cancel_conf {
                    return Ok(conf);
                }
            }

            self.waf_breaker.ensure_rest_allowed()?;
            // Preserve passive cancel duty on REST fallback without sleeping another
            // full passive budget (`Some(Duration::ZERO)` cancels any resting order).
            return match reconcile_lighter_order_with_budget(
                lt,
                client_id,
                client_order_index,
                is_buy,
                before_pos,
                order_qty,
                passive_budget.map(|_| Duration::ZERO),
            )
            .await
            {
                Ok(mut conf) => {
                    if conf.filled_qty > Decimal::ZERO && conf.fills.is_empty() {
                        let mut ws = ws_arc.lock().await;
                        let _ = ws.drain_events(clock.now_unix_ms());
                        conf.fills = ws.fills_for_coi(client_order_index);
                    }
                    Ok(conf)
                }
                Err(err) => {
                    self.waf_breaker.observe_error(&err, clock.now_unix_ms());
                    Err(err)
                }
            };
        }

        reconcile_lighter_order_with_budget(
            lt,
            client_id,
            client_order_index,
            is_buy,
            before_pos,
            order_qty,
            passive_budget,
        )
        .await
    }

    pub(crate) async fn wait_for_lighter_ws_ready(
        &self,
        timeout: Duration,
        clock: &SystemClock,
    ) -> bool {
        let Some(ref ws_arc) = self.lighter_ws else {
            return false;
        };
        let start = Instant::now();
        loop {
            {
                let mut ws = ws_arc.lock().await;
                let _ = ws.drain_events(clock.now_unix_ms());
                if ws.is_ws_ready() {
                    return true;
                }
            }
            if start.elapsed() >= timeout {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn wait_for_initial_ws_ready(
        &self,
        timeout: Duration,
        clock: &SystemClock,
    ) -> (bool, bool) {
        let hl_fut = async {
            match self.hl_exec_ws {
                Some(ref ws_arc) => ws_arc.lock().await.wait_connected(timeout).await,
                None => false,
            }
        };
        tokio::join!(self.wait_for_lighter_ws_ready(timeout, clock), hl_fut)
    }

    pub(in crate::runtime::runners) async fn lighter_open_orders_ws_or_rest(
        &self,
        lt: &LighterTrading,
        now_ms: u64,
    ) -> Result<Vec<crate::exchanges::lighter::trading::OrderDetail>> {
        if let Some(ref ws_arc) = self.lighter_ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                return Ok(ws.active_orders_detail());
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        lt.get_active_orders().await.inspect_err(|err| {
            let _ = self.waf_breaker.observe_error(err, now_ms);
        })
    }

    pub(in crate::runtime::runners) async fn lighter_historical_orders_ws_or_rest(
        &self,
        lt: &LighterTrading,
        cois: &[i64],
        now_ms: u64,
    ) -> Result<Vec<crate::exchanges::lighter::trading::recovery::HistoricalOrder>> {
        if cois.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(ref ws_arc) = self.lighter_ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                return Ok(cois
                    .iter()
                    .filter_map(|&coi| ws.terminal_historical_order(coi))
                    .collect());
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        lt.account_orders_by_client_ids(cois)
            .await
            .inspect_err(|err| {
                let _ = self.waf_breaker.observe_error(err, now_ms);
            })
    }

    pub(in crate::runtime::runners) async fn cancel_lighter_orders_ws_or_rest(
        &self,
        lt: &LighterTrading,
        open: &[crate::exchanges::lighter::trading::OrderDetail],
        now_ms: u64,
    ) -> Result<()> {
        if open.is_empty() {
            return Ok(());
        }
        if let Some(ref ws_arc) = self.lighter_ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.can_submit_via_ws() {
                let mut first_err: Option<anyhow::Error> = None;
                for o in open {
                    if let Err(err) = lt
                        .cancel_order_ws_preferred(o.order_index, Some(&mut *ws), now_ms)
                        .await
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                }
                return first_err.map_or(Ok(()), Err);
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        let actions: Vec<_> = open
            .iter()
            .map(|o| BatchAction::Cancel(o.order_index))
            .collect();
        let mut first_err: Option<anyhow::Error> = None;
        for chunk in actions.chunks(50) {
            if let Err(err) = lt.execute_batch(chunk.to_vec()).await.inspect_err(|err| {
                let _ = self.waf_breaker.observe_error(err, now_ms);
            }) && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    }
}

pub(crate) use super::portfolio_slot::fetch_lighter_funding_waf_aware;

/// Perform one HTTP GET JSON request without retries on HTTP 405 / AWS WAF.
pub(crate) async fn get_json_waf_aware<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<T> {
    crate::exchanges::lighter::rest_guard::get_json_waf_aware(client, url, &[], waf_breaker, now_ms)
        .await
}

/// Resolve `OrderLookup::Unknown` by falling back to numeric `orderStatus(oid)` and
/// the local `HyperliquidPrivateWs` `orderUpdates` cache before failing reconciliation.
pub(crate) async fn resolve_hl_cancel_lookup(
    hl_info: &HyperliquidInfo,
    hl_account: &str,
    hl_ws: Option<&SharedHlPrivateWs>,
    cloid: &str,
    resting_oid: u64,
    initial: OrderLookup,
) -> OrderLookup {
    if !matches!(initial, OrderLookup::Unknown) {
        return initial;
    }
    if let Ok(found @ OrderLookup::Found(_)) = hl_info.order_by_oid(hl_account, resting_oid).await {
        return found;
    }
    hl_ws
        .and_then(|ws| ws.lookup_order(cloid, resting_oid))
        .map_or(initial, OrderLookup::Found)
}
