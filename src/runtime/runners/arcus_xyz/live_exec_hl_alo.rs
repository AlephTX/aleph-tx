//! Passive Hyperliquid ALO (`Post-Only`) Leg-1 lifecycle for `SequentialBounded` execution.
//!
//! Avoids the Hyperliquid HIP-3 IOC taker speedbump (~400 ms) and lowers HL fee from 0.90 bp to
//! 0.30 bp while supervising resting quotes against real-time SHM Arcus hedge edge, private WS
//! order updates, TTL expiry, and graceful shutdown signals.

use super::budget::{SubmitBudgetUpdate, update_multi_bucket_submit_budget};
use super::live_exec::ShutdownSignalProbe;
use super::live_reconcile::{LiveMutableState, LiveStaticCtx};
use super::venues::{
    BudgetVenue, RECONCILE_MAX_ATTEMPTS, ShmBookFeed, Valuation, VenueSnapshot,
    reconcile_backoff_ms, reconcile_both_venues_positions,
};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, OpenOrder as HlOpenOrder, OrderLookup as HlOrderLookup,
    UserFill, cancel_hl_by_cloid_ws_or_rest_traced,
};
use crate::live_hedge::{IocIdentity, LookupOutcome, account_confirmed_fill, classify_lookup};
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::runners::entropy_lighter::venues::is_fresh_leg_book;
use crate::runtime::runners::entropy_lighter::ws_state::resolve_hl_cancel_lookup;
use crate::strategy::arcus_xyz_basis::{HlLegIntent, VerifiedLegTerminal, to_normalized_pair};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::future::pending;
use std::str::FromStr;
use std::time::Duration;

/// Authoritative terminal outcome of a resting Hyperliquid ALO Leg-1 order.
pub(super) struct HlAloResolution {
    pub(super) proof: VerifiedLegTerminal,
    pub(super) snap: VenueSnapshot,
    pub(super) fill_observed_mono_ns: u64,
    pub(super) outcome_tag: &'static str,
    pub(super) hl_halted: bool,
}

/// Passive touch price on Hyperliquid so an ALO order rests on our side without crossing.
pub(super) fn hl_alo_passive_price(hl_is_buy: bool, v: &Valuation) -> Decimal {
    if hl_is_buy {
        v.hl.bbo.bid
    } else {
        v.hl.bbo.ask
    }
}

/// Compute a strictly non-crossing Hyperliquid ALO price, optionally stepping inside a wide HL
/// spread up to `1 tick` shy of the opposite HL touch while preserving `target_edge_bp` against
/// Arcus touch so the resting quote sits at `#1` queue priority without crossing.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_hl_alo_passive_price(
    asset: &crate::exchanges::hyperliquid::PerpAsset,
    hl_bid: Decimal,
    hl_ask: Decimal,
    arc_bid: Decimal,
    arc_ask: Decimal,
    hl_is_buy: bool,
    improve_inside_spread: bool,
    target_edge_bp: f64,
) -> Decimal {
    let join_px = if hl_is_buy { hl_bid } else { hl_ask };
    if !improve_inside_spread
        || hl_bid <= Decimal::ZERO
        || hl_ask <= hl_bid
        || !target_edge_bp.is_finite()
    {
        return join_px;
    }
    let Some(edge_frac) = Decimal::from_f64_retain(target_edge_bp / 10_000.0) else {
        return join_px;
    };
    if hl_is_buy {
        let Some(tick) = asset.price_tick_at(hl_ask) else {
            return join_px;
        };
        let max_non_cross = hl_ask - tick;
        if max_non_cross <= hl_bid || arc_bid <= Decimal::ZERO {
            return join_px;
        }
        let denom = Decimal::ONE + edge_frac;
        if denom <= Decimal::ZERO {
            return join_px;
        }
        let econ_cap = arc_bid / denom;
        let raw = max_non_cross.min(econ_cap).max(hl_bid);
        let Some(dp) = asset.price_decimals_at(raw) else {
            return join_px;
        };
        let q = raw
            .round_dp_with_strategy(dp, rust_decimal::RoundingStrategy::ToNegativeInfinity)
            .normalize();
        if q >= hl_bid && q < hl_ask {
            q
        } else {
            join_px
        }
    } else {
        let Some(tick) = asset.price_tick_at(hl_bid) else {
            return join_px;
        };
        let min_non_cross = hl_bid + tick;
        if min_non_cross >= hl_ask || arc_ask <= Decimal::ZERO {
            return join_px;
        }
        let factor = Decimal::ONE + edge_frac;
        if factor <= Decimal::ZERO {
            return join_px;
        }
        let econ_floor = arc_ask * factor;
        let raw = min_non_cross.max(econ_floor).min(hl_ask);
        let Some(dp) = asset.price_decimals_at(raw) else {
            return join_px;
        };
        let q = raw
            .round_dp_with_strategy(dp, rust_decimal::RoundingStrategy::ToPositiveInfinity)
            .normalize();
        if q <= hl_ask && q > hl_bid {
            q
        } else {
            join_px
        }
    }
}

/// Asset-aware HL ALO price honoring `hl_leg1_passive_improve_inside_spread`.
pub(super) fn hl_alo_passive_price_for_asset(
    ctx: &LiveStaticCtx<'_>,
    v: &Valuation,
    hl_is_buy: bool,
    reduce_only: bool,
) -> Decimal {
    let target_edge_bp = if reduce_only {
        ctx.cfg.exit_bp
    } else {
        ctx.cfg.total_roundtrip_fee_bps()
            + ctx
                .cfg
                .oneleg_recovery
                .hl_leg1_passive_cancel_edge_floor_bps
                .max(0.0)
    };
    compute_hl_alo_passive_price(
        &ctx.handles.hl_market.asset,
        v.hl.bbo.bid,
        v.hl.bbo.ask,
        v.arc.bid_px,
        v.arc.ask_px,
        hl_is_buy,
        ctx.cfg
            .oneleg_recovery
            .hl_leg1_passive_improve_inside_spread,
        target_edge_bp,
    )
}

/// Whether `execute_sequential_hl_first` should send an `HlTif::Alo` quote for this action.
///
/// For `reduce_only` exits, if the live gross close edge at the passive touch is already below
/// `cfg.exit_bp` (which happens on `max_hold_ms` / Kalman time-stop forced exits), we fall back
/// to IOC so urgent exits are never delayed by passive waiting.
pub(super) fn should_use_hl_alo(
    ctx: &LiveStaticCtx<'_>,
    v: &Valuation,
    hl_is_buy: bool,
    reduce_only: bool,
    timed_out: bool,
) -> bool {
    if (reduce_only && timed_out) || !ctx.cfg.oneleg_recovery.use_hl_leg1_passive(reduce_only) {
        return false;
    }
    if !reduce_only {
        return true;
    }
    let passive_px = hl_alo_passive_price(hl_is_buy, v);
    let (arc_norm, _) = to_normalized_pair(&v.arc, &v.hl, v.hl_rx);
    passive_leg1_net_edge_bps(hl_is_buy, passive_px, &arc_norm, 0.0)
        .is_some_and(|edge| edge >= ctx.cfg.exit_bp)
}

/// Compute volume-weighted average fill price from cached WS fills when they cover `confirmed`.
pub(super) fn vwap_from_ws_fills(fills: &[UserFill], confirmed: Decimal) -> Option<Decimal> {
    if confirmed <= Decimal::ZERO || fills.is_empty() {
        return None;
    }
    let mut sum_qty = Decimal::ZERO;
    let mut sum_notional = Decimal::ZERO;
    for f in fills {
        let px = Decimal::from_str(&f.px).ok()?;
        let sz = Decimal::from_str(&f.sz).ok()?;
        if px <= Decimal::ZERO || sz <= Decimal::ZERO {
            return None;
        }
        sum_qty += sz;
        sum_notional += px * sz;
    }
    if sum_qty == confirmed && sum_notional > Decimal::ZERO {
        Some((sum_notional / sum_qty).normalize())
    } else {
        None
    }
}

/// Authoritative terminal proof for a resting/canceled Hyperliquid ALO order.
///
/// Mirrors `verify_hl_leg_terminal` watermark invariants while accepting `Resting` -> terminal
/// transitions (`filled`, `canceled`, etc.) once the order is absent from `open_orders` and the
/// clearinghouse watermark covers `status_timestamp`.
pub(super) fn verify_hl_alo_terminal(
    intent: &HlLegIntent,
    expected_oid: Option<u64>,
    lookup: &HlOrderLookup,
    open_orders: &[HlOpenOrder],
    inv_xyz: Decimal,
    hl_account_time_ms: u64,
    avg_price_override: Option<Decimal>,
) -> Result<Option<VerifiedLegTerminal>> {
    let lookup_oid = match lookup {
        HlOrderLookup::Found(loc) => Some(loc.order.oid),
        HlOrderLookup::Unknown => None,
    };
    if open_orders.iter().any(|o| {
        o.cloid.as_deref() == Some(intent.cloid.as_str())
            || expected_oid == Some(o.oid)
            || lookup_oid == Some(o.oid)
    }) {
        return Ok(None);
    }
    let located = match lookup {
        HlOrderLookup::Found(loc) => loc,
        HlOrderLookup::Unknown => return Ok(None),
    };
    if let Some(oid) = expected_oid {
        ensure!(
            located.order.oid == oid,
            "Hyperliquid ALO terminal lookup oid {} differs from resting ack oid {oid}",
            located.order.oid
        );
    }
    let (at_ms, filled) = match classify_lookup(
        &IocIdentity {
            cloid: &intent.cloid,
            coin: &intent.coin,
            is_buy: intent.is_buy,
            size: intent.qty,
            limit_price: intent.limit_price,
            sent_at_ms: intent.sent_at_ms,
        },
        located,
    )? {
        LookupOutcome::Open { .. } => return Ok(None),
        LookupOutcome::Terminal { at_ms, filled } => (at_ms, filled),
    };
    let Some(confirmed_fill) = account_confirmed_fill(
        intent.is_buy,
        intent.prev_inv_xyz,
        intent.qty,
        at_ms,
        filled,
        inv_xyz,
        hl_account_time_ms,
    )?
    else {
        return Ok(None);
    };
    let avg_price =
        (confirmed_fill > Decimal::ZERO).then(|| avg_price_override.unwrap_or(intent.limit_price));
    Ok(Some(VerifiedLegTerminal {
        arcus_fee_quote: None,
        status: located.status.clone(),
        filled_qty: confirmed_fill,
        avg_price,
        terminal_at_ms: Some(at_ms),
        account_time_ms: Some(hl_account_time_ms),
    }))
}

enum AloWaitOutcome {
    Terminal {
        proof: VerifiedLegTerminal,
        snap: Box<VenueSnapshot>,
        fill_observed_mono_ns: u64,
    },
    Cancel(&'static str),
}

fn alo_edge_threshold_and_fees(ctx: &LiveStaticCtx<'_>, reduce_only: bool) -> (f64, f64) {
    let floor = ctx
        .cfg
        .oneleg_recovery
        .hl_leg1_passive_cancel_edge_floor_bps;
    if reduce_only {
        (ctx.cfg.exit_bp - floor, 0.0)
    } else {
        (floor, ctx.cfg.total_roundtrip_fee_bps())
    }
}

async fn wait_for_probe_shutdown(probe: &ShutdownSignalProbe<'_>) -> &'static str {
    loop {
        if let Some(sig) = probe.active_signal() {
            return sig;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_arcus_hedge_edge_floor(
    ctx: &LiveStaticCtx<'_>,
    shm_feed: Option<&mut ShmBookFeed>,
    intent: &HlLegIntent,
    reduce_only: bool,
) -> &'static str {
    let Some(shm) = shm_feed else {
        return pending().await;
    };
    let (threshold_bp, fee_bps) = alo_edge_threshold_and_fees(ctx, reduce_only);
    let arc_ex_id = ctx.cfg.shm_book_feed.arcus_exchange_id;
    let max_arc_age = ctx.cfg.max_arcus_book_age_ms;
    let skew = ctx.cfg.max_venue_clock_skew_ms;
    let poll_ms = ctx.cfg.poll_interval_ms.max(20);
    loop {
        let now_ms = ctx.clock.now_unix_ms();
        let Some(raw) = shm.inner.read_exchange(arc_ex_id) else {
            return "alo_missing_shm_arcus_book";
        };
        let Some(rx_ms) = raw.feeder_receipt_ms else {
            return "alo_missing_shm_arcus_receipt";
        };
        let Ok(arc_norm) = NormalizedLegBook::from_l1(
            raw.source_ms,
            rx_ms,
            raw.bid_px,
            raw.bid_sz,
            raw.ask_px,
            raw.ask_sz,
        ) else {
            return "alo_invalid_shm_arcus_book";
        };
        if !is_fresh_leg_book(&arc_norm, now_ms, max_arc_age, skew) {
            return "alo_stale_shm_arcus_book";
        }
        match passive_leg1_net_edge_bps(intent.is_buy, intent.limit_price, &arc_norm, fee_bps) {
            Some(edge) if edge < threshold_bp => return "alo_edge_below_floor",
            None => return "alo_invalid_edge",
            Some(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
    }
}

async fn poll_resting_alo_terminal(
    ctx: &LiveStaticCtx<'_>,
    intent: &HlLegIntent,
    resting_oid: u64,
) -> Result<(VerifiedLegTerminal, VenueSnapshot, u64)> {
    let hl_ws = ctx.handles.hl_private_ws.as_ref();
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
            if let Some(loc) = ws.lookup_order(&intent.cloid, resting_oid)
                && loc.status != "open"
            {
                let observed_mono_ns = ctx.clock.now_monotonic_ns().0;
                for wm_try in 0..4 {
                    if let Ok(snap) = reconcile_both_venues_positions(ctx.handles, ctx.cfg).await {
                        let fills = ws.fills_for(&intent.cloid, resting_oid);
                        let vwap = vwap_from_ws_fills(&fills, intent.qty);
                        if let Some(proof) = verify_hl_alo_terminal(
                            intent,
                            Some(resting_oid),
                            &HlOrderLookup::Found(loc.clone()),
                            &[],
                            snap.inv_xyz,
                            snap.hl_account_time_ms,
                            vwap,
                        )? {
                            let final_vwap = vwap_from_ws_fills(&fills, proof.filled_qty);
                            let mut proof = proof;
                            if proof.filled_qty > Decimal::ZERO && final_vwap.is_some() {
                                proof.avg_price = final_vwap;
                            }
                            return Ok((proof, snap, observed_mono_ns));
                        }
                    }
                    if wm_try + 1 < 4 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            if !need_gap_sync {
                let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
                continue;
            }
        } else if !initial_rest_checked {
            initial_rest_checked = true;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if let Ok(open_orders) = ctx
            .handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &ctx.cfg.hl_dex)
            .await
        {
            let still_open = open_orders
                .iter()
                .any(|o| o.cloid.as_deref() == Some(intent.cloid.as_str()) || o.oid == resting_oid);
            if !still_open
                && let Ok((lookup, snap)) = tokio::try_join!(
                    ctx.handles
                        .hl_info
                        .order_by_client_id(&ctx.handles.hl_account, &intent.cloid),
                    reconcile_both_venues_positions(ctx.handles, ctx.cfg),
                )
            {
                let observed_mono_ns = ctx.clock.now_monotonic_ns().0;
                let lookup = resolve_hl_cancel_lookup(
                    &ctx.handles.hl_info,
                    &ctx.handles.hl_account,
                    hl_ws,
                    &intent.cloid,
                    resting_oid,
                    lookup,
                )
                .await;
                if let Some(proof) = verify_hl_alo_terminal(
                    intent,
                    Some(resting_oid),
                    &lookup,
                    &open_orders,
                    snap.inv_xyz,
                    snap.hl_account_time_ms,
                    None,
                )? {
                    return Ok((proof, snap, observed_mono_ns));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn send_fast_cancel_by_cloid(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    cloid: &str,
    budget_source: &'static str,
) -> (Result<()>, bool) {
    let wire = match CancelByCloidWire::new(ctx.handles.hl_market.asset_id, cloid) {
        Ok(w) => w,
        Err(err) => return (Err(err), false),
    };
    let action = match CancelByCloidAction::new(vec![wire]) {
        Ok(a) => a.with_fast(true),
        Err(err) => return (Err(err), false),
    };
    let sent_ms = ctx.clock.now_unix_ms();
    let res = cancel_hl_by_cloid_ws_or_rest_traced(
        ctx.handles.hl_ws_exec.as_ref(),
        &ctx.handles.hl_trading,
        &action,
        Some(ctx.clock),
    )
    .await;
    let is_rl = res
        .as_ref()
        .err()
        .is_some_and(|e| looks_like_rate_limit_error(&format!("{e:#}")));
    let halted = update_multi_bucket_submit_budget(
        SubmitBudgetUpdate {
            venue: BudgetVenue::Hl,
            source: budget_source,
            now_ms: if is_rl {
                ctx.clock.now_unix_ms()
            } else {
                sent_ms
            },
            submit_ok: res.is_ok(),
            rate_limited: is_rl,
            order_rate_limited_flag: &mut state.hl_order_rate_limited,
        },
        &mut state.order_budget,
    );
    (res.map(|_| ()), halted)
}

/// Supervise a resting Hyperliquid ALO order until it fills/terminates, edge drops below floor,
/// TTL expires, or shutdown is signaled; then fast-cancel and authoritatively verify terminal state.
pub(super) async fn settle_resting_hl_alo(
    ctx: &LiveStaticCtx<'_>,
    state: &mut LiveMutableState,
    probe: &ShutdownSignalProbe<'_>,
    intent: &HlLegIntent,
    resting_oid: u64,
    reduce_only: bool,
) -> Result<HlAloResolution> {
    let wait_budget = Duration::from_millis(ctx.cfg.oneleg_recovery.hl_leg1_passive_wait_ms);
    let outcome = if wait_budget.is_zero() {
        AloWaitOutcome::Cancel("alo_zero_wait")
    } else {
        tokio::select! {
            biased;
            term = poll_resting_alo_terminal(ctx, intent, resting_oid) => {
                let (proof, snap, fill_observed_mono_ns) = term?;
                AloWaitOutcome::Terminal { proof, snap: Box::new(snap), fill_observed_mono_ns }
            }
            _ = tokio::time::sleep(wait_budget) => AloWaitOutcome::Cancel("alo_wait_expired"),
            sig = wait_for_probe_shutdown(probe) => AloWaitOutcome::Cancel(sig),
            reason = wait_for_arcus_hedge_edge_floor(ctx, state.shm_feed.as_mut(), intent, reduce_only) => {
                AloWaitOutcome::Cancel(reason)
            }
        }
    };

    let cancel_reason = match outcome {
        AloWaitOutcome::Terminal {
            proof,
            snap,
            fill_observed_mono_ns,
        } => {
            let outcome_tag = if proof.filled_qty > Decimal::ZERO {
                "alo_resting_filled"
            } else {
                "alo_resting_terminal_zero"
            };
            tracing::info!(
                cloid = %intent.cloid,
                resting_oid,
                filled = %proof.filled_qty,
                outcome_tag,
                "HL ALO Leg-1 terminated during passive wait"
            );
            return Ok(HlAloResolution {
                proof,
                snap: *snap,
                fill_observed_mono_ns,
                outcome_tag,
                hl_halted: false,
            });
        }
        AloWaitOutcome::Cancel(reason) => reason,
    };

    tracing::info!(
        cloid = %intent.cloid,
        resting_oid,
        cancel_reason,
        "ending HL ALO passive wait; issuing fast cancelByCloid"
    );
    let (cancel_res, mut hl_halted) =
        send_fast_cancel_by_cloid(ctx, state, &intent.cloid, "seq_hl_alo_cancel").await;
    let cancel_err = cancel_res.err().map(|e| format!("{e:#}"));
    let hl_ws = ctx.handles.hl_private_ws.as_ref();

    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        let mut is_rate_limit = false;
        let round = tokio::try_join!(
            ctx.handles
                .hl_info
                .order_by_client_id(&ctx.handles.hl_account, &intent.cloid),
            ctx.handles
                .hl_info
                .open_orders_for_dex(&ctx.handles.hl_account, &ctx.cfg.hl_dex),
            reconcile_both_venues_positions(ctx.handles, ctx.cfg),
        );
        match round {
            Ok((lookup, open_orders, snap)) => {
                let still_open = open_orders.iter().any(|o| {
                    o.cloid.as_deref() == Some(intent.cloid.as_str()) || o.oid == resting_oid
                });
                if still_open {
                    if attempt >= 1 && attempt % 2 == 1 {
                        let (_, retry_halted) = send_fast_cancel_by_cloid(
                            ctx,
                            state,
                            &intent.cloid,
                            "seq_hl_alo_cancel_retry",
                        )
                        .await;
                        hl_halted |= retry_halted;
                    }
                } else {
                    let lookup = resolve_hl_cancel_lookup(
                        &ctx.handles.hl_info,
                        &ctx.handles.hl_account,
                        hl_ws,
                        &intent.cloid,
                        resting_oid,
                        lookup,
                    )
                    .await;
                    let ws_fills = hl_ws
                        .map(|ws| ws.fills_for(&intent.cloid, resting_oid))
                        .unwrap_or_default();
                    if let Some(mut proof) = verify_hl_alo_terminal(
                        intent,
                        Some(resting_oid),
                        &lookup,
                        &open_orders,
                        snap.inv_xyz,
                        snap.hl_account_time_ms,
                        None,
                    )? {
                        if proof.filled_qty > Decimal::ZERO
                            && let Some(vwap) = vwap_from_ws_fills(&ws_fills, proof.filled_qty)
                        {
                            proof.avg_price = Some(vwap);
                        }
                        let fill_observed_mono_ns = ctx.clock.now_monotonic_ns().0;
                        let outcome_tag = if proof.filled_qty > Decimal::ZERO {
                            "alo_cancel_race_filled"
                        } else {
                            "alo_canceled_zero_fill"
                        };
                        tracing::info!(
                            cloid = %intent.cloid,
                            resting_oid,
                            cancel_reason,
                            filled = %proof.filled_qty,
                            outcome_tag,
                            "HL ALO Leg-1 reconciled after fast cancel"
                        );
                        return Ok(HlAloResolution {
                            proof,
                            snap,
                            fill_observed_mono_ns,
                            outcome_tag,
                            hl_halted,
                        });
                    }
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                is_rate_limit = looks_like_rate_limit_error(&msg);
                if attempt + 1 >= RECONCILE_MAX_ATTEMPTS {
                    return match cancel_err {
                        Some(ce) => Err(err).context(format!(
                            "HL ALO cancel ({ce}) + watermark reconcile failed for {} (oid={resting_oid})",
                            intent.cloid
                        )),
                        None => Err(err),
                    };
                }
            }
        }
        if attempt + 1 < RECONCILE_MAX_ATTEMPTS {
            let delay_ms = reconcile_backoff_ms(attempt, is_rate_limit);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }

    match cancel_err {
        Some(ce) => bail!(
            "HL ALO cancel ({ce}) failed and reconciliation did not confirm terminal proof for {} (oid={resting_oid}); keeping restart barrier armed",
            intent.cloid
        ),
        None => bail!(
            "HL ALO order {} (oid={resting_oid}) remained non-terminal after fast cancel; keeping restart barrier armed",
            intent.cloid
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::{PerpAsset, PerpOrder, TimeInForce as HlTif};
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn asset(sz_decimals: u32) -> PerpAsset {
        PerpAsset {
            name: "xyz:NET".to_owned(),
            sz_decimals,
            max_leverage: 10,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        }
    }

    fn valid_alo(a: &PerpAsset, is_buy: bool, px: Decimal) -> bool {
        a.validate_order(&PerpOrder {
            is_buy,
            limit_price: px,
            size: d("0.10"),
            reduce_only: true,
            time_in_force: HlTif::Alo,
            client_order_id: None,
        })
        .is_ok()
    }

    #[test]
    fn inside_spread_alo_improves_buy_exit_to_front_of_queue_without_crossing() {
        let a = asset(2);
        // Live NET-USD 21:25:40Z scenario: HL 322.87 / 323.63, Arcus bid 323.997 -> +11.6 bp!
        let px = compute_hl_alo_passive_price(
            &a,
            d("322.87"),
            d("323.63"),
            d("323.997"),
            d("324.10"),
            true,
            true,
            0.0,
        );
        assert_eq!(px, d("323.62"));
        assert!(valid_alo(&a, true, px));
    }

    #[test]
    fn inside_spread_alo_respects_arcus_economic_cap_and_floor() {
        let a = asset(2);
        let buy_px = compute_hl_alo_passive_price(
            &a,
            d("325.00"),
            d("325.41"),
            d("325.20"),
            d("325.30"),
            true,
            true,
            0.0,
        );
        assert_eq!(buy_px, d("325.2"));
        let sell_px = compute_hl_alo_passive_price(
            &a,
            d("56.80"),
            d("56.97"),
            d("56.82"),
            d("56.85"),
            false,
            true,
            0.0,
        );
        assert_eq!(sell_px, d("56.85"));
    }

    #[test]
    fn inside_spread_alo_joins_touch_on_one_tick_spread_and_when_disabled() {
        let a = asset(2);
        let one_tick = compute_hl_alo_passive_price(
            &a,
            d("101.35"),
            d("101.36"),
            d("101.40"),
            d("101.42"),
            true,
            true,
            0.0,
        );
        assert_eq!(one_tick, d("101.35"));
        let disabled = compute_hl_alo_passive_price(
            &a,
            d("322.87"),
            d("323.63"),
            d("323.997"),
            d("324.10"),
            true,
            false,
            0.0,
        );
        assert_eq!(disabled, d("322.87"));
        let boundary_sell = compute_hl_alo_passive_price(
            &a,
            d("99.99"),
            d("100.00"),
            d("99.95"),
            d("99.96"),
            false,
            true,
            0.0,
        );
        assert!(boundary_sell > d("99.99") && boundary_sell <= d("100.00"));
        assert!(valid_alo(&a, false, boundary_sell));
    }
}
