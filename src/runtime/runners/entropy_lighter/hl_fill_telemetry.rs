use super::venues::LiveHandles;
use super::ws_state::SharedHlPrivateWs;
use crate::exchanges::hyperliquid::{HyperliquidInfo, UserFill};
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::telemetry_sink::basis::{BasisTelemetry, PendingHlFill};
use aleph_domain::{Clock, SystemClock};
use rust_decimal::Decimal;
use std::time::Duration;

const HL_FILL_REST_FALLBACK_AGE_MS: u64 = 2_000;
const HL_FILL_REST_COOLDOWN_MS: u64 = 5_000;
const HL_FILL_PENDING_TTL_MS: u64 = 300_000;
const HL_FILL_REST_LOOKBACK_MS: u64 = 60_000;
const HL_FILL_SHUTDOWN_WS_WAIT: Duration = Duration::from_millis(500);
const HL_FILL_SHUTDOWN_REST_WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct AsyncHlRestFillPoller {
    last_rest_poll_ms: u64,
    hl_waf_breaker: RestWafCircuitBreaker,
    in_flight: Option<tokio::task::JoinHandle<anyhow::Result<Vec<UserFill>>>>,
}

impl Drop for AsyncHlRestFillPoller {
    fn drop(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

pub(crate) fn resolved_hl_oid(
    meta_hl_oid: Option<u64>,
    lookup: Option<&crate::exchanges::hyperliquid::OrderLookup>,
) -> Option<u64> {
    meta_hl_oid.or(match lookup {
        Some(crate::exchanges::hyperliquid::OrderLookup::Found(loc)) => Some(loc.order.oid),
        _ => None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_or_enqueue_hl_fills(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
    coin: &str,
    oid: u64,
    client_order_id: &str,
    is_buy: bool,
    terminal_size: Decimal,
    now_ms: u64,
) -> bool {
    if terminal_size <= Decimal::ZERO || oid == 0 {
        return false;
    }
    if let Some(ws) = hl_ws {
        let fills = ws.fills_for(client_order_id, oid);
        if sink.verified_hl_fills(coin, oid, client_order_id, is_buy, terminal_size, &fills) {
            sink.remove_pending_hl_fill(oid, client_order_id);
            return true;
        }
    }
    sink.enqueue_pending_hl_fill(PendingHlFill {
        coin: coin.to_owned(),
        order_id: oid,
        client_order_id: client_order_id.to_owned(),
        is_buy,
        terminal_size,
        settled_ms: now_ms,
    });
    false
}

pub(crate) fn flush_pending_hl_fills_from_ws(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
) -> usize {
    let Some(ws) = hl_ws else {
        return 0;
    };
    let pending = sink.pending_hl_fills_snapshot();
    let mut flushed = 0usize;
    for item in pending {
        let fills = ws.fills_for(&item.client_order_id, item.order_id);
        if sink.verified_hl_fills(
            &item.coin,
            item.order_id,
            &item.client_order_id,
            item.is_buy,
            item.terminal_size,
            &fills,
        ) {
            sink.remove_pending_hl_fill(item.order_id, &item.client_order_id);
            flushed += 1;
        }
    }
    flushed
}

fn evict_expired_pending_hl_fills(sink: &BasisTelemetry, now_ms: u64) {
    sink.retain_pending_hl_fills(|item| {
        let expired = now_ms.saturating_sub(item.settled_ms) > HL_FILL_PENDING_TTL_MS;
        if expired {
            tracing::warn!(
                order_id = item.order_id,
                client_order_id = item.client_order_id,
                settled_ms = item.settled_ms,
                now_ms,
                "dropping expired pending HL fill telemetry entry"
            );
        }
        !expired
    });
}

fn apply_rest_fills_to_pending(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
    rest_fills: &[UserFill],
    pending: &[PendingHlFill],
) -> usize {
    let mut by_oid = std::collections::HashMap::<u64, Vec<&UserFill>>::new();
    let mut by_cloid = std::collections::HashMap::<&str, Vec<&UserFill>>::new();
    for fill in rest_fills {
        by_oid.entry(fill.oid).or_default().push(fill);
        if let Some(cloid) = fill.cloid.as_deref() {
            by_cloid.entry(cloid).or_default().push(fill);
        }
    }
    let mut flushed = 0usize;
    for item in pending {
        let mut combined = hl_ws
            .map(|ws| ws.fills_for(&item.client_order_id, item.order_id))
            .unwrap_or_default();
        combined.extend(
            by_oid
                .get(&item.order_id)
                .into_iter()
                .flatten()
                .map(|f| (*f).clone()),
        );
        combined.extend(
            by_cloid
                .get(item.client_order_id.as_str())
                .into_iter()
                .flatten()
                .filter(|f| f.oid != item.order_id)
                .map(|f| (*f).clone()),
        );
        let verified = sink.verified_hl_fills(
            &item.coin,
            item.order_id,
            &item.client_order_id,
            item.is_buy,
            item.terminal_size,
            &combined,
        );
        if verified {
            sink.remove_pending_hl_fill(item.order_id, &item.client_order_id);
            flushed += 1;
        }
    }
    flushed
}

// Hyperliquid time-range endpoints may stop at 500 distinct blocks or 2,000 rows.
// The next page includes the boundary millisecond. Trade identity handles its repeated rows.
async fn fetch_pending_hl_fills(
    info: &HyperliquidInfo,
    account: &str,
    mut start_ms: u64,
    pending: &[PendingHlFill],
) -> anyhow::Result<Vec<UserFill>> {
    use std::collections::HashSet;
    let orders: HashSet<_> = pending.iter().map(|p| p.order_id).collect();
    let clients: HashSet<_> = pending.iter().map(|p| p.client_order_id.as_str()).collect();
    let mut observed = Vec::new();
    for _ in 0..5 {
        let page = info.user_fills_by_time(account, start_ms, None).await?;
        let page_count = page.len();
        let newest = page.iter().map(|fill| fill.time).max();
        observed.extend(page.into_iter().filter(|f| {
            orders.contains(&f.oid) || f.cloid.as_deref().is_some_and(|c| clients.contains(c))
        }));
        if page_count < 500 {
            break;
        }
        let Some(newest) = newest.filter(|t| *t >= start_ms) else {
            break;
        };
        // A saturated millisecond has no finer public cursor. Other orders can still
        // be proved on later pages; an incomplete terminal quantity stays pending.
        start_ms = if newest == start_ms {
            let Some(next) = newest.checked_add(1) else {
                break;
            };
            next
        } else {
            newest
        };
    }
    Ok(observed)
}

async fn flush_pending_hl_fills_via_rest(
    sink: &BasisTelemetry,
    hl_info: &HyperliquidInfo,
    hl_account: &str,
    hl_ws: Option<&SharedHlPrivateWs>,
    waf_breaker: &RestWafCircuitBreaker,
    now_ms: u64,
) -> usize {
    let pending = sink.pending_hl_fills_snapshot();
    if pending.is_empty() || waf_breaker.ensure_rest_allowed().is_err() {
        return 0;
    }
    let min_settled_ms = pending
        .iter()
        .map(|item| item.settled_ms)
        .min()
        .unwrap_or(now_ms);
    let start_time_ms = min_settled_ms.saturating_sub(HL_FILL_REST_LOOKBACK_MS);
    let rest_fills =
        match fetch_pending_hl_fills(hl_info, hl_account, start_time_ms, &pending).await {
            Ok(fills) => fills,
            Err(err) => {
                waf_breaker.observe_error(&err, now_ms);
                tracing::warn!(
                    error = %err,
                    pending = pending.len(),
                    "pending HL fill REST fallback failed"
                );
                return 0;
            }
        };
    apply_rest_fills_to_pending(sink, hl_ws, &rest_fills, &pending)
}

async fn harvest_in_flight_rest_poll(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
    now_ms: u64,
    poller: &mut AsyncHlRestFillPoller,
) {
    let Some(handle) = poller.in_flight.take() else {
        return;
    };
    if !handle.is_finished() {
        poller.in_flight = Some(handle);
        return;
    }
    poller.last_rest_poll_ms = poller.last_rest_poll_ms.max(now_ms);
    match handle.await {
        Ok(Ok(rest_fills)) => {
            let pending = sink.pending_hl_fills_snapshot();
            let _ = apply_rest_fills_to_pending(sink, hl_ws, &rest_fills, &pending);
        }
        Ok(Err(err)) => {
            poller.hl_waf_breaker.observe_error(&err, now_ms);
            tracing::warn!(error = %err, "background HL fill REST fallback failed");
        }
        Err(err) => {
            tracing::warn!(error = %err, "background HL fill REST fallback task failed");
        }
    }
}

pub(crate) async fn flush_pending_hl_fills(
    sink: &BasisTelemetry,
    handles: &LiveHandles,
    now_ms: u64,
    poller: &mut AsyncHlRestFillPoller,
) {
    flush_pending_hl_fills_inner(
        sink,
        handles.ws.hl_ws.as_ref(),
        &handles.hl_info,
        &handles.hl_account,
        now_ms,
        poller,
    )
    .await;
}

async fn flush_pending_hl_fills_inner(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
    hl_info: &HyperliquidInfo,
    hl_account: &str,
    now_ms: u64,
    poller: &mut AsyncHlRestFillPoller,
) {
    harvest_in_flight_rest_poll(sink, hl_ws, now_ms, poller).await;
    if sink.pending_hl_fill_count() == 0 {
        if let Some(handle) = poller.in_flight.take() {
            handle.abort();
        }
        return;
    }
    flush_pending_hl_fills_from_ws(sink, hl_ws);
    evict_expired_pending_hl_fills(sink, now_ms);
    let pending = sink.pending_hl_fills_snapshot();
    if pending.is_empty() {
        if let Some(handle) = poller.in_flight.take() {
            handle.abort();
        }
        return;
    }
    let need_rest = pending.iter().any(|item| {
        hl_ws.is_none() || now_ms.saturating_sub(item.settled_ms) >= HL_FILL_REST_FALLBACK_AGE_MS
    });
    let cooldown_elapsed = poller.last_rest_poll_ms == 0
        || now_ms.saturating_sub(poller.last_rest_poll_ms) >= HL_FILL_REST_COOLDOWN_MS;
    if poller.in_flight.is_none()
        && need_rest
        && cooldown_elapsed
        && poller.hl_waf_breaker.ensure_rest_allowed().is_ok()
    {
        let min_settled_ms = pending
            .iter()
            .map(|item| item.settled_ms)
            .min()
            .unwrap_or(now_ms);
        let start_time_ms = min_settled_ms.saturating_sub(HL_FILL_REST_LOOKBACK_MS);
        poller.last_rest_poll_ms = now_ms;
        let hl_info = hl_info.clone();
        let hl_account = hl_account.to_owned();
        poller.in_flight = Some(tokio::spawn(async move {
            fetch_pending_hl_fills(&hl_info, &hl_account, start_time_ms, &pending).await
        }));
    }
}

pub(crate) async fn drain_pending_hl_fills_on_shutdown(
    sink: &BasisTelemetry,
    handles: &LiveHandles,
    clock: &SystemClock,
    poller: &mut AsyncHlRestFillPoller,
) {
    drain_pending_hl_fills_inner(
        sink,
        handles.ws.hl_ws.as_ref(),
        &handles.hl_info,
        &handles.hl_account,
        clock.now_unix_ms(),
        HL_FILL_SHUTDOWN_WS_WAIT,
        HL_FILL_SHUTDOWN_REST_WAIT,
        poller,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn drain_pending_hl_fills_inner(
    sink: &BasisTelemetry,
    hl_ws: Option<&SharedHlPrivateWs>,
    hl_info: &HyperliquidInfo,
    hl_account: &str,
    now_ms: u64,
    ws_wait: Duration,
    rest_wait: Duration,
    poller: &mut AsyncHlRestFillPoller,
) {
    harvest_in_flight_rest_poll(sink, hl_ws, now_ms, poller).await;
    if sink.pending_hl_fill_count() == 0 {
        if let Some(handle) = poller.in_flight.take() {
            handle.abort();
        }
        return;
    }
    flush_pending_hl_fills_from_ws(sink, hl_ws);
    if sink.pending_hl_fill_count() > 0
        && let Some(ws) = hl_ws
    {
        let deadline = tokio::time::Instant::now() + ws_wait;
        loop {
            let notified = ws.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            flush_pending_hl_fills_from_ws(sink, Some(ws));
            if sink.pending_hl_fill_count() == 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, notified).await.is_err() {
                break;
            }
        }
        flush_pending_hl_fills_from_ws(sink, Some(ws));
    }
    if sink.pending_hl_fill_count() == 0 {
        if let Some(handle) = poller.in_flight.take() {
            handle.abort();
        }
        return;
    }
    let rest_deadline = tokio::time::Instant::now() + rest_wait;
    let poll_started_ms = poller.last_rest_poll_ms;
    let mut should_issue_fresh_rest = true;
    let mut need_index_lag_pause = false;
    if let Some(mut handle) = poller.in_flight.take() {
        let remaining = rest_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, &mut handle).await {
            Ok(Ok(Ok(rest_fills))) => {
                let pending = sink.pending_hl_fills_snapshot();
                let _ = apply_rest_fills_to_pending(sink, hl_ws, &rest_fills, &pending);
                let after = sink.pending_hl_fills_snapshot();
                if !after.is_empty() {
                    need_index_lag_pause =
                        after.iter().all(|item| item.settled_ms < poll_started_ms);
                    should_issue_fresh_rest = true;
                } else {
                    should_issue_fresh_rest = false;
                }
            }
            Ok(Ok(Err(err))) => {
                poller.hl_waf_breaker.observe_error(&err, now_ms);
                should_issue_fresh_rest = poller.hl_waf_breaker.ensure_rest_allowed().is_ok();
                tracing::warn!(error = %err, "shutdown HL fill REST fallback failed");
            }
            Ok(Err(err)) => {
                should_issue_fresh_rest = false;
                tracing::warn!(error = %err, "shutdown HL fill REST fallback task failed");
            }
            Err(_) => {
                handle.abort();
                should_issue_fresh_rest = false;
                tracing::warn!(
                    wait_ms = rest_wait.as_millis() as u64,
                    "shutdown HL fill REST wait timed out"
                );
            }
        }
    }
    if should_issue_fresh_rest && sink.pending_hl_fill_count() > 0 {
        if need_index_lag_pause {
            let lag_wait = Duration::from_millis(120)
                .min(rest_deadline.saturating_duration_since(tokio::time::Instant::now()));
            if !lag_wait.is_zero() {
                tokio::time::sleep(lag_wait).await;
            }
        }
        let remaining = rest_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero()
            || tokio::time::timeout(
                remaining,
                flush_pending_hl_fills_via_rest(
                    sink,
                    hl_info,
                    hl_account,
                    hl_ws,
                    &poller.hl_waf_breaker,
                    now_ms,
                ),
            )
            .await
            .is_err()
        {
            tracing::warn!(
                wait_ms = rest_wait.as_millis() as u64,
                "shutdown HL fill REST fallback timed out"
            );
        }
    }
    let rem = sink.pending_hl_fill_count();
    if rem > 0 {
        tracing::warn!(
            pending_count = rem,
            "shutdown completed with unverified HL fill telemetry"
        );
    }
}

pub(in crate::runtime::runners) use crate::telemetry_sink::basis::SettledLighterFill as ShutdownSettledLighterFill;

pub(in crate::runtime::runners) fn push_settled_lighter_fill(
    out: &mut Vec<ShutdownSettledLighterFill>,
    client_id: &str,
    coi: Option<i64>,
    is_buy: bool,
    filled_qty: Decimal,
) {
    if filled_qty > Decimal::ZERO
        && let Some(coi) = coi.filter(|&id| id > 0)
    {
        out.push(ShutdownSettledLighterFill {
            client_id: client_id.to_owned(),
            coi,
            is_buy,
            filled_qty,
        });
    }
}

pub(in crate::runtime::runners) fn record_shutdown_lighter_ws_fills(
    sink: &BasisTelemetry,
    settled: &ShutdownSettledLighterFill,
    fills: &[crate::exchanges::lighter::private_ws::LighterWsFill],
) -> bool {
    sink.verified_lighter_fills(
        &settled.client_id,
        settled.coi,
        settled.is_buy,
        settled.filled_qty,
        "USD",
        fills,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::runtime::runners) fn record_shutdown_settled_leg_fill(
    telemetry: Option<&BasisTelemetry>,
    hl_ws: Option<&SharedHlPrivateWs>,
    settled_lighter: &mut Vec<ShutdownSettledLighterFill>,
    hl_coin: &str,
    meta: &super::reconcile::TrackedOrderMeta,
    hl_oid: Option<u64>,
    filled: Decimal,
    now_ms: u64,
) {
    let Some(sink) = telemetry else {
        return;
    };
    if filled <= Decimal::ZERO {
        return;
    }
    match meta.leg {
        crate::strategy::sequential_basis::SequentialLeg::Entropy => {
            if let Some(oid) = hl_oid {
                record_or_enqueue_hl_fills(
                    sink,
                    hl_ws,
                    hl_coin,
                    oid,
                    &meta.client_id,
                    meta.is_buy,
                    filled,
                    now_ms,
                );
            }
        }
        crate::strategy::sequential_basis::SequentialLeg::Lighter => {
            push_settled_lighter_fill(
                settled_lighter,
                &meta.client_id,
                meta.lighter_coi,
                meta.is_buy,
                filled,
            );
        }
    }
}

type LighterWs =
    std::sync::Arc<tokio::sync::Mutex<crate::exchanges::lighter::ws_session::LighterWsSession>>;

pub(in crate::runtime::runners) fn record_or_enqueue_lighter_fill(
    sink: &BasisTelemetry,
    client_id: &str,
    coi: i64,
    is_buy: bool,
    filled_qty: Decimal,
    fills: &[crate::exchanges::lighter::private_ws::LighterWsFill],
    now_ms: u64,
) {
    if filled_qty <= Decimal::ZERO || coi <= 0 {
        return;
    }
    let order = ShutdownSettledLighterFill {
        client_id: client_id.to_owned(),
        coi,
        is_buy,
        filled_qty,
    };
    if !sink.pending_lighter.lock().accepts(&order) {
        return;
    }
    if record_shutdown_lighter_ws_fills(sink, &order, fills) {
        sink.pending_lighter.lock().remove(&order);
    } else {
        sink.pending_lighter.lock().enqueue(order, now_ms);
    }
}

pub(in crate::runtime::runners) fn flush_one_lighter_fill(
    sink: &BasisTelemetry,
    ws: Option<&LighterWs>,
    now_ms: u64,
    shutdown: bool,
) {
    let Some(mut cache) = ws.and_then(|socket| socket.try_lock().ok()) else {
        return;
    };
    let Some(order) = sink.pending_lighter.lock().next(now_ms, shutdown) else {
        return;
    };
    // During trading only the existing event consumers may drain the WS. They
    // deliver unmatched fills, order updates and risk watermarks to the runner.
    if shutdown {
        let _ = cache.drain_events(now_ms);
    }
    let fills = cache.fills_for_coi(order.coi);
    drop(cache);
    if record_shutdown_lighter_ws_fills(sink, &order, &fills) {
        sink.pending_lighter.lock().remove(&order);
    }
}

pub(in crate::runtime::runners) fn record_shutdown_lighter_fills(
    sink: &BasisTelemetry,
    settled: &[ShutdownSettledLighterFill],
    now_ms: u64,
) {
    let mut queue = sink.pending_lighter.lock();
    for order in settled {
        queue.enqueue(order.clone(), now_ms);
    }
}

pub(in crate::runtime::runners) async fn drain_pending_lighter_fills(
    sink: &BasisTelemetry,
    ws: Option<&LighterWs>,
    now_ms: u64,
) {
    if ws.is_none() {
        return;
    }
    let start = tokio::time::Instant::now();
    let deadline = start + HL_FILL_SHUTDOWN_WS_WAIT;
    loop {
        let count = sink.pending_lighter.lock().retryable_len();
        if count == 0 {
            return;
        }
        for _ in 0..count {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let now_ms = now_ms.saturating_add(start.elapsed().as_millis() as u64);
            flush_one_lighter_fill(sink, ws, now_ms, true);
        }
        if sink.pending_lighter.lock().retryable_len() == 0 {
            return;
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(25)).min(deadline),
        )
        .await;
    }
}

#[cfg(test)]
#[path = "hl_fill_telemetry_tests.rs"]
mod tests;
