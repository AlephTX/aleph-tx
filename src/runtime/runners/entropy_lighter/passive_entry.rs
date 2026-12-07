use super::live_exec::{LiveExecCtx, LiveLegOrder};
use super::reconcile::verify_hl_resting_cancel_terminal_with_watermark;
use super::venues::{LiveHandles, fetch_live_books};
use super::{ShmBookFeed, check_kill_switch};
use crate::live_hedge::IocIdentity;
use crate::runtime::app_harness::ShutdownLatch;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use aleph_domain::{Clock, SystemClock};
use aleph_exec::{ExecutionIntentKind, OmsTimeInForce};
use anyhow::Result;
use rust_decimal::Decimal;
use std::future::{Future, pending};
use std::path::Path;
use std::time::Duration;

pub(crate) struct PassiveEntryMonitor<'a> {
    pub(crate) shm_feed: &'a mut Option<ShmBookFeed>,
    pub(crate) latch: &'a ShutdownLatch,
}

pub(crate) fn passive_wait_budget_for_order(
    ctx: &LiveExecCtx<'_>,
    order: &LiveLegOrder<'_>,
) -> Option<Duration> {
    (order.time_in_force == OmsTimeInForce::Alo).then(|| {
        let is_entry = order.intent_kind == ExecutionIntentKind::RiskIncreasingEntry;
        let wait_ms = ctx.handles.cfg.track02_extensions.map_or(0, |ext| {
            if is_entry && ext.leg1_passive_wait_ms > 0 {
                ext.leg1_passive_wait_ms
            } else {
                ext.hybrid_max_passive_wait_ms
            }
        });
        Duration::from_millis(wait_ms)
    })
}

// A cancel trigger only ends the passive wait. The caller still sends the
// exact-identity cancel and holds the reservation until reconciliation succeeds.
enum RestingOutcome {
    Cancel(&'static str),
    Terminal((Decimal, u64)),
}

async fn wait_until_cancel_or_terminal(
    budget: Duration,
    shutdown: impl Future<Output = &'static str>,
    edge: impl Future<Output = &'static str>,
    terminal: impl Future<Output = Result<(Decimal, u64)>>,
) -> Result<RestingOutcome> {
    tokio::select! {
        biased;
        confirmed = terminal => confirmed.map(RestingOutcome::Terminal),
        _ = tokio::time::sleep(budget) => Ok(RestingOutcome::Cancel("passive_wait_expired")),
        reason = shutdown => Ok(RestingOutcome::Cancel(reason)),
        reason = edge => Ok(RestingOutcome::Cancel(reason)),
    }
}

pub(crate) async fn wait_for_resting_leg(
    ctx: &LiveExecCtx<'_>,
    identity: &IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
    budget: Duration,
    monitor: Option<PassiveEntryMonitor<'_>>,
) -> Result<Option<(Decimal, u64)>> {
    if budget.is_zero() {
        return Ok(None);
    }
    let handles = ctx.handles;
    let terminal = poll_resting_terminal(handles, identity, resting_oid, before_pos);
    let outcome = if let Some(monitor) = monitor {
        wait_until_cancel_or_terminal(
            budget,
            wait_for_shutdown(monitor.latch, handles.cfg.kill_switch_path.as_deref()),
            wait_for_hedge_edge(monitor.shm_feed, handles, ctx.clock, identity),
            terminal,
        )
        .await?
    } else {
        wait_until_cancel_or_terminal(budget, pending(), pending(), terminal).await?
    };
    match outcome {
        RestingOutcome::Cancel(reason) => {
            tracing::info!(
                reason,
                resting_oid,
                "ending passive leg wait before reconciliation"
            );
            Ok(None)
        }
        RestingOutcome::Terminal(confirmed) => Ok(Some(confirmed)),
    }
}

async fn wait_for_shutdown(latch: &ShutdownLatch, kill_switch_path: Option<&Path>) -> &'static str {
    loop {
        if latch.is_triggered() {
            return "shutdown_signal";
        }
        if check_kill_switch(kill_switch_path).is_some() {
            return "kill_switch";
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_hedge_edge(
    feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    clock: &SystemClock,
    identity: &IocIdentity<'_>,
) -> &'static str {
    let cfg = &handles.cfg;
    let Some(floor) = cfg
        .track02_extensions
        .and_then(|ext| ext.leg1_passive_cancel_edge_floor_bps)
    else {
        return pending().await;
    };
    let fees = cfg.passive_leg1_roundtrip_fee_bps();
    let book_config = cfg.to_basis_core_config();
    loop {
        let (primary, hedge) = if let Some(shm) = feed.as_mut() {
            let Some(books) = shm.read_books(cfg, clock.now_unix_ms()) else {
                return "stale_passive_entry_books";
            };
            books
        } else {
            let Ok(books) = fetch_live_books(feed, handles, cfg, clock.now_unix_ms(), clock).await
            else {
                return "missing_passive_entry_books";
            };
            books
        };
        if book_config
            .book_problem(clock.now_unix_ms(), &primary, &hedge)
            .is_some()
        {
            return "stale_passive_entry_books";
        }
        match passive_leg1_net_edge_bps(identity.is_buy, identity.limit_price, &hedge, fees) {
            Some(edge) if edge < floor => return "passive_entry_net_edge_below_floor",
            None => return "invalid_passive_entry_net_edge",
            Some(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }
}

async fn poll_resting_terminal(
    handles: &LiveHandles,
    identity: &IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
) -> Result<(Decimal, u64)> {
    let hl_ws = handles.ws.hl_ws.as_ref();
    let mut last_lost = hl_ws.map_or(0, |ws| ws.stream_lost_count());
    let mut initial_rest_checked = false;
    loop {
        if let Some(ws) = hl_ws
            && ws.is_ready()
        {
            let lost_now = ws.stream_lost_count();
            let need_gap_sync = lost_now != last_lost;
            last_lost = lost_now;
            let notified = ws.notified();
            if let Some(loc) = ws.lookup_order(identity.cloid, resting_oid)
                && loc.status != "open"
                && let Ok(dex_state) = handles
                    .hl_info
                    .account_state_for_dex(&handles.hl_account, &handles.cfg.hl_dex)
                    .await
                && let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                    identity,
                    Some(resting_oid),
                    before_pos,
                    &crate::exchanges::hyperliquid::OrderLookup::Found(loc),
                    &[],
                    &dex_state,
                    &handles.hl_market.asset.name,
                )?
            {
                return Ok((confirmed, dex_state.time));
            }
            if !need_gap_sync {
                let _ = tokio::time::timeout(Duration::from_millis(500), notified).await;
                continue;
            }
        } else if !initial_rest_checked {
            initial_rest_checked = true;
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        if let Ok(open_orders) = handles
            .hl_info
            .open_orders_for_dex(&handles.hl_account, &handles.cfg.hl_dex)
            .await
        {
            let still_open = open_orders
                .iter()
                .any(|o| o.cloid.as_deref() == Some(identity.cloid) || o.oid == resting_oid);
            if !still_open
                && let Ok((lookup, dex_state)) = tokio::try_join!(
                    handles
                        .hl_info
                        .order_by_client_id(&handles.hl_account, identity.cloid),
                    handles
                        .hl_info
                        .account_state_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
                )
                && let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                    identity,
                    Some(resting_oid),
                    before_pos,
                    &lookup,
                    &open_orders,
                    &dex_state,
                    &handles.hl_market.asset.name,
                )?
            {
                return Ok((confirmed, dex_state.time));
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn deadline_is_independent_of_slow_rest() {
        let budget = Duration::from_millis(500);
        let start = Instant::now();
        let outcome = wait_until_cancel_or_terminal(budget, pending(), pending(), pending())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            RestingOutcome::Cancel("passive_wait_expired")
        ));
        assert_eq!(start.elapsed(), budget);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_stuck_order_and_book_queries() {
        let latch = ShutdownLatch::new();
        let trigger = latch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(23)).await;
            trigger.trigger();
        });
        let start = Instant::now();
        let outcome = wait_until_cancel_or_terminal(
            Duration::from_millis(500),
            wait_for_shutdown(&latch, None),
            pending(),
            pending(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RestingOutcome::Cancel("shutdown_signal")));
        assert_eq!(start.elapsed(), Duration::from_millis(40));
    }

    #[tokio::test(start_paused = true)]
    async fn hedge_edge_can_cancel_before_the_budget_expires() {
        let start = Instant::now();
        let outcome = wait_until_cancel_or_terminal(
            Duration::from_millis(500),
            pending(),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                "passive_entry_net_edge_below_floor"
            },
            pending(),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            RestingOutcome::Cancel("passive_entry_net_edge_below_floor")
        ));
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }
}
