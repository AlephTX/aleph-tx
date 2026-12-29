use super::live_exec::LiveExecCtx;
use super::reconcile::verify_hl_resting_cancel_terminal_with_watermark;
use super::venues::{LiveHandles, fetch_live_books};
use super::{ShmBookFeed, check_kill_switch};
use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder, UserFill};
use crate::live_hedge::IocIdentity;
use crate::runtime::app_harness::ShutdownLatch;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use aleph_domain::{Clock, SystemClock};
use anyhow::Result;
use rust_decimal::Decimal;
use std::future::{Future, pending};
use std::path::Path;
use std::time::Duration;

pub(crate) struct PassiveEntryMonitor<'a> {
    pub(crate) shm_feed: &'a mut Option<ShmBookFeed>,
    pub(crate) latch: &'a ShutdownLatch,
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
    terminal: impl Future<Output = Result<RestingOutcome>>,
) -> Result<RestingOutcome> {
    tokio::select! {
        biased;
        outcome = terminal => outcome,
        _ = tokio::time::sleep(budget) => Ok(RestingOutcome::Cancel("passive_wait_expired")),
        reason = shutdown => Ok(RestingOutcome::Cancel(reason)),
        reason = edge => Ok(RestingOutcome::Cancel(reason)),
    }
}

fn open_order_is_partially_filled(order: &OpenOrder, order_size: Decimal) -> bool {
    if let Ok(rem) = order.sz.parse::<Decimal>()
        && rem >= Decimal::ZERO
        && rem < order_size
    {
        return order
            .original_size
            .as_deref()
            .and_then(|s| s.parse::<Decimal>().ok())
            .is_none_or(|orig| orig == order_size);
    }
    false
}

fn resting_order_partially_filled(
    loc: Option<&LocatedOrder>,
    fills: &[UserFill],
    order_size: Decimal,
) -> bool {
    if let Some(loc) = loc
        && loc.status == "open"
        && open_order_is_partially_filled(&loc.order, order_size)
    {
        return true;
    }
    let filled_sum: Decimal = fills
        .iter()
        .filter_map(|f| f.sz.parse::<Decimal>().ok())
        .filter(|&q| q > Decimal::ZERO)
        .sum();
    filled_sum > Decimal::ZERO && filled_sum < order_size
}

const WS_FAST_TERMINAL_FILL_GRACE_MS: u64 = 40;

/// Dual-channel private WS fast-terminal confirmation for resting Hyperliquid ALO fills.
///
/// Requires BOTH `orderUpdates` (`classify_lookup` -> `Terminal { filled > 0 }`) AND
/// `userFills` (`ws_fills`) to agree on identity, side, coin, oid, and exact cumulative
/// filled quantity. Zero-fill cancels and any discrepancy return `Ok(None)` so the caller
/// falls back to the REST clearinghouse watermark check.
fn verify_hl_ws_fast_terminal(
    identity: &IocIdentity<'_>,
    resting_oid: u64,
    located: &LocatedOrder,
    ws_fills: &[UserFill],
) -> Result<Option<Decimal>> {
    anyhow::ensure!(
        located.order.oid == resting_oid,
        "Hyperliquid WS terminal lookup disagrees with the acknowledged order ID"
    );
    let filled = match crate::live_hedge::classify_lookup(identity, located)? {
        crate::live_hedge::LookupOutcome::Terminal { filled, .. } => filled,
        crate::live_hedge::LookupOutcome::Open { .. } => return Ok(None),
    };
    if filled <= Decimal::ZERO || ws_fills.is_empty() {
        return Ok(None);
    }
    let expected_side = if identity.is_buy { "B" } else { "A" };
    let mut ws_sum = Decimal::ZERO;
    for fill in ws_fills {
        if fill.oid != resting_oid
            || fill.coin != identity.coin
            || fill.side != expected_side
            || fill
                .cloid
                .as_deref()
                .is_some_and(|c| !c.eq_ignore_ascii_case(identity.cloid))
        {
            return Ok(None);
        }
        let Ok(sz) = fill.sz.parse::<Decimal>() else {
            return Ok(None);
        };
        if sz <= Decimal::ZERO {
            return Ok(None);
        }
        ws_sum += sz;
    }
    Ok((ws_sum == filled).then_some(filled))
}

pub(crate) async fn wait_for_resting_leg(
    ctx: &LiveExecCtx<'_>,
    identity: &IocIdentity<'_>,
    is_entry: bool,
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
            wait_for_hedge_edge(monitor.shm_feed, handles, ctx.clock, identity, is_entry),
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
    is_entry: bool,
) -> &'static str {
    let cfg = &handles.cfg;
    let Some((threshold_bp, fees)) = cfg.passive_leg1_cancel_threshold_and_fees(is_entry) else {
        return pending().await;
    };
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
            books.books
        };
        if book_config
            .book_problem(clock.now_unix_ms(), &primary, &hedge)
            .is_some()
        {
            return "stale_passive_entry_books";
        }
        match passive_leg1_net_edge_bps(identity.is_buy, identity.limit_price, &hedge, fees) {
            Some(edge) if edge < threshold_bp => return "passive_entry_net_edge_below_floor",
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
) -> Result<RestingOutcome> {
    let hl_ws = handles.ws.hl_ws.as_ref();
    let cancel_on_partial = handles
        .cfg
        .track02_extensions
        .is_some_and(|ext| ext.leg1_passive_cancel_on_partial_fill);
    let mut last_lost = hl_ws.map_or(0, |ws| ws.stream_lost_count());
    let mut initial_rest_checked = false;
    loop {
        if let Some(ws) = hl_ws
            && ws.is_ready()
        {
            let lost_now = ws.stream_lost_count();
            let need_gap_sync = lost_now != last_lost;
            last_lost = lost_now;
            let mut notified = Some(ws.notified());
            let loc = ws.lookup_order(identity.cloid, resting_oid);
            let ws_fills = ws.fills_for(identity.cloid, resting_oid);
            if cancel_on_partial
                && resting_order_partially_filled(loc.as_ref(), &ws_fills, identity.size)
            {
                return Ok(RestingOutcome::Cancel("passive_partial_fill"));
            }
            if let Some(loc) = loc
                && loc.status != "open"
            {
                let mut fast_confirmed = if !need_gap_sync {
                    verify_hl_ws_fast_terminal(identity, resting_oid, &loc, &ws_fills)?
                } else {
                    None
                };
                if fast_confirmed.is_none()
                    && !need_gap_sync
                    && let Some(n) = notified.take()
                {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(WS_FAST_TERMINAL_FILL_GRACE_MS),
                        n,
                    )
                    .await;
                    let latest_loc = ws
                        .lookup_order(identity.cloid, resting_oid)
                        .unwrap_or_else(|| loc.clone());
                    let latest_fills = ws.fills_for(identity.cloid, resting_oid);
                    fast_confirmed = verify_hl_ws_fast_terminal(
                        identity,
                        resting_oid,
                        &latest_loc,
                        &latest_fills,
                    )?;
                }
                if let Some(confirmed) = fast_confirmed {
                    tracing::info!(
                        cloid = identity.cloid,
                        resting_oid,
                        filled = %confirmed,
                        status = %loc.status,
                        "confirmed resting HL leg terminal via private WS without REST roundtrip"
                    );
                    return Ok(RestingOutcome::Terminal((confirmed, 0)));
                }
                if let Ok(dex_state) = handles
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
                    return Ok(RestingOutcome::Terminal((confirmed, dex_state.time)));
                }
            }
            if !need_gap_sync {
                match notified {
                    Some(n) => {
                        let _ = tokio::time::timeout(Duration::from_millis(500), n).await;
                    }
                    None => {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(500), ws.notified()).await;
                    }
                }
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
            let open_match = open_orders
                .iter()
                .find(|o| o.cloid.as_deref() == Some(identity.cloid) || o.oid == resting_oid);
            if let Some(open_order) = open_match {
                if cancel_on_partial && open_order_is_partially_filled(open_order, identity.size) {
                    return Ok(RestingOutcome::Cancel("passive_partial_fill"));
                }
            } else if let Ok((lookup, dex_state)) = tokio::try_join!(
                handles
                    .hl_info
                    .order_by_client_id(&handles.hl_account, identity.cloid),
                handles
                    .hl_info
                    .account_state_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
            ) && let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                identity,
                Some(resting_oid),
                before_pos,
                &lookup,
                &open_orders,
                &dex_state,
                &handles.hl_market.asset.name,
            )? {
                return Ok(RestingOutcome::Terminal((confirmed, dex_state.time)));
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

    #[tokio::test(start_paused = true)]
    async fn partial_fill_signal_cancels_before_budget_expires() {
        let ord_sz = Decimal::new(10, 1);
        let mk_loc = |sz: &str, orig: Option<&str>, status: &str| LocatedOrder {
            order: OpenOrder {
                coin: "io:NVDA".to_owned(),
                side: "B".to_owned(),
                limit_px: "130.0".to_owned(),
                sz: sz.to_owned(),
                oid: 7,
                timestamp: 1_000,
                cloid: Some("0x0007".to_owned()),
                original_size: orig.map(str::to_owned),
            },
            status: status.to_owned(),
            status_timestamp: 1_010,
        };
        assert!(!resting_order_partially_filled(
            Some(&mk_loc("1.0", Some("1.0"), "open")),
            &[],
            ord_sz,
        ));
        assert!(resting_order_partially_filled(
            Some(&mk_loc("0.4", Some("1.0"), "open")),
            &[],
            ord_sz,
        ));
        assert!(!resting_order_partially_filled(
            Some(&mk_loc("0.4", Some("2.0"), "open")),
            &[],
            ord_sz,
        ));
        let partial_fill = UserFill {
            coin: "io:NVDA".to_owned(),
            px: "130.0".to_owned(),
            sz: "0.3".to_owned(),
            side: "B".to_owned(),
            time: 1_010,
            oid: 7,
            tid: 1,
            fee: "0.0".to_owned(),
            fee_token: Some("USDC".to_owned()),
            crossed: false,
            cloid: Some("0x0007".to_owned()),
            closed_pnl: None,
        };
        assert!(resting_order_partially_filled(
            None,
            &[partial_fill],
            ord_sz
        ));

        let start = Instant::now();
        let outcome = wait_until_cancel_or_terminal(
            Duration::from_millis(500),
            pending(),
            pending(),
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(RestingOutcome::Cancel("passive_partial_fill"))
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            RestingOutcome::Cancel("passive_partial_fill")
        ));
        assert_eq!(start.elapsed(), Duration::from_millis(30));
    }

    #[test]
    fn ws_fast_terminal_requires_dual_channel_exact_fill_agreement() {
        let identity = IocIdentity {
            cloid: "0x0007",
            coin: "io:NVDA",
            is_buy: true,
            size: Decimal::new(10, 1),
            limit_price: Decimal::new(1300, 1),
            sent_at_ms: 1_000,
        };
        let mk_loc = |sz: &str, status: &str, oid: u64| LocatedOrder {
            order: OpenOrder {
                coin: "io:NVDA".to_owned(),
                side: "B".to_owned(),
                limit_px: "130.0".to_owned(),
                sz: sz.to_owned(),
                oid,
                timestamp: 1_000,
                cloid: Some("0x0007".to_owned()),
                original_size: Some("1.0".to_owned()),
            },
            status: status.to_owned(),
            status_timestamp: 1_020,
        };
        let mk_fill = |sz: &str, tid: u64, side: &str| UserFill {
            coin: "io:NVDA".to_owned(),
            px: "130.0".to_owned(),
            sz: sz.to_owned(),
            side: side.to_owned(),
            time: 1_015,
            oid: 7,
            tid,
            fee: "0.0".to_owned(),
            fee_token: Some("USDC".to_owned()),
            crossed: false,
            cloid: Some("0x0007".to_owned()),
            closed_pnl: None,
        };

        // Full fill matching userFills sum across 2 constituent fills -> fast terminal OK.
        let full = mk_loc("0.0", "filled", 7);
        assert_eq!(
            verify_hl_ws_fast_terminal(
                &identity,
                7,
                &full,
                &[mk_fill("0.4", 1, "B"), mk_fill("0.6", 2, "B")],
            )
            .unwrap(),
            Some(Decimal::new(10, 1))
        );

        // Missing or partial userFills -> fall back to REST (Ok(None)).
        assert_eq!(
            verify_hl_ws_fast_terminal(&identity, 7, &full, &[mk_fill("0.4", 1, "B")]).unwrap(),
            None
        );

        // Side mismatch in userFills -> fail closed to REST (Ok(None)).
        assert_eq!(
            verify_hl_ws_fast_terminal(&identity, 7, &full, &[mk_fill("1.0", 1, "A")]).unwrap(),
            None
        );

        // Zero-fill cancel -> fall back to REST watermark check (Ok(None)).
        let canceled_zero = mk_loc("1.0", "canceled", 7);
        assert_eq!(
            verify_hl_ws_fast_terminal(&identity, 7, &canceled_zero, &[]).unwrap(),
            None
        );

        // OID mismatch -> hard error.
        let wrong_oid = mk_loc("0.0", "filled", 99);
        assert!(
            verify_hl_ws_fast_terminal(&identity, 7, &wrong_oid, &[mk_fill("1.0", 1, "B")])
                .is_err()
        );
    }
}
